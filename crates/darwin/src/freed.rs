//! Keeps freed memory a program takes back again and again (Linux).
//!
//! An allocator hands memory it does not use to the system with `MADV_FREE_REUSABLE`
//! and says `MADV_FREE_REUSE` as it takes it back. macOS leaves the pages in place until
//! memory runs short, so that costs next to nothing; dropping them has every page
//! faulted in and zeroed again. Keeping all of them would have the program hold what it
//! never asks for again. So as much is kept as it was seen to take back: the ceiling
//! starts at nothing, follows that at once when it grows, and slowly when it shrinks.
//!
//! What is kept is marked `MADV_FREE`: the system takes it when memory runs short, and
//! never a page written since. No mistake made here can cost the program its data.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, Once};
use std::time::Duration;

/// How long the program's use is looked at before the ceiling may shrink, by half of
/// what was not needed.
const LOOK: Duration = Duration::from_secs(60);

static FREED: Mutex<Freed> = Mutex::new(Freed::new());

#[derive(Clone, Copy)]
struct Range {
    end: usize,
    kept: bool,
}

/// The memory which was handed back and not taken again.
struct Freed {
    ranges: BTreeMap<usize, Range>,
    /// The bytes of `ranges`, and of those which are kept.
    bytes: usize,
    kept: usize,
    /// The most `bytes` was during this look.
    most: usize,
    /// The most the program took back during this look.
    needed: usize,
    ceiling: usize,
}

impl Freed {
    const fn new() -> Self {
        Self {
            ranges: BTreeMap::new(),
            bytes: 0,
            kept: 0,
            most: 0,
            needed: 0,
            ceiling: 0,
        }
    }

    fn add(&mut self, start: usize, end: usize, kept: bool) {
        self.ranges.insert(start, Range { end, kept });
        self.bytes += end - start;
        self.kept += if kept { end - start } else { 0 };
    }

    /// Forgets what is known of `start..end`, and returns how many bytes that was.
    fn remove(&mut self, start: usize, end: usize) -> usize {
        let before = self.bytes;
        while let Some((&at, &range)) = self.ranges.range(..end).next_back()
            && range.end > start
        {
            self.ranges.remove(&at);
            self.bytes -= range.end - at;
            self.kept -= if range.kept { range.end - at } else { 0 };
            let (left, right) = (at < start, range.end > end);
            if left {
                self.add(at, start, range.kept);
            }
            if right {
                self.add(end, range.end, range.kept);
            }
        }
        before - self.bytes
    }

    /// The program hands `start..end` back. Whether to keep it.
    fn hand_back(&mut self, start: usize, end: usize) -> bool {
        self.remove(start, end);
        let keep = self.kept + (end - start) <= self.ceiling;
        self.add(start, end, keep);
        self.most = self.most.max(self.bytes);
        keep
    }

    /// The program takes `start..end` for use again.
    fn take(&mut self, start: usize, end: usize) {
        if self.remove(start, end) != 0 {
            self.needed = self.needed.max(self.most - self.bytes);
            self.ceiling = self.ceiling.max(self.needed);
        }
    }

    /// `start..end` is unmapped.
    fn forget(&mut self, start: usize, end: usize) {
        let gone = self.remove(start, end);
        self.most -= gone;
    }

    /// Ends a look, and returns the ranges which are to be kept no longer.
    fn look(&mut self) -> Vec<(usize, usize)> {
        self.ceiling = self.needed + (self.ceiling - self.needed) / 2;
        self.needed = 0;
        self.most = self.bytes;
        let mut dropped = Vec::new();
        for (&start, range) in self.ranges.iter_mut().filter(|(_, range)| range.kept) {
            if self.kept <= self.ceiling {
                break;
            }
            range.kept = false;
            self.kept -= range.end - start;
            dropped.push((start, range.end));
        }
        dropped
    }
}

fn freed() -> MutexGuard<'static, Freed> {
    FREED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The table's lock, for [`crate::mach::fork`]: the child of a fork may use its
/// allocator before it starts another program.
pub(crate) fn hold_for_fork() -> impl std::any::Any {
    freed()
}

/// The advice for memory the program hands back.
pub(crate) fn hand_back(at: *mut c_void, len: usize) -> i32 {
    match freed().hand_back(at as usize, (at as usize).saturating_add(len)) {
        true => libc::MADV_FREE,
        false => libc::MADV_DONTNEED,
    }
}

/// The program uses memory again.
pub(crate) fn take(at: *mut c_void, len: usize) {
    let ceiling = {
        let mut freed = freed();
        freed.take(at as usize, (at as usize).saturating_add(len));
        freed.ceiling
    };
    static LOOKS: Once = Once::new();
    if ceiling != 0 {
        LOOKS.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("rosemary-freed".into())
                .spawn(look);
        });
    }
}

/// Memory is unmapped.
pub(crate) fn forget(at: *mut c_void, len: usize) {
    freed().forget(at as usize, (at as usize).saturating_add(len));
}

fn look() {
    // SAFETY: names the calling thread; a refusal leaves its priority alone.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, crate::pthread::BACKGROUND_NICE) };
    let mut said = 0;
    loop {
        std::thread::sleep(LOOK);
        let (ceiling, dropped) = {
            let mut freed = freed();
            (freed.ceiling, freed.look())
        };
        drop_pages(&dropped);
        if ceiling > said {
            said = ceiling;
            eprintln!("rosemary: keeps up to {} MB of freed memory", ceiling >> 20);
        }
    }
}

/// Has the system take the pages of `ranges` now; a few it passes over stay its to take
/// when memory runs short. Not `MADV_DONTNEED`: the program may
/// have begun to use one meanwhile, and this leaves what was written.
fn drop_pages(ranges: &[(usize, usize)]) {
    for &(start, end) in ranges {
        // SAFETY: the advice changes no contents, and fails for what is not mapped.
        unsafe { libc::madvise(start as *mut c_void, end - start, libc::MADV_PAGEOUT) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_is_what_was_taken_back() {
        let mut freed = Freed::new();
        assert!(!freed.hand_back(0, 100), "nothing was taken back yet");
        freed.take(0, 60);
        assert_eq!((freed.ceiling, freed.bytes), (60, 40));
        assert!(freed.hand_back(0, 60));
        assert!(!freed.hand_back(200, 300), "above the ceiling");
        assert_eq!((freed.kept, freed.bytes), (60, 200));
        freed.take(1000, 2000);
        assert_eq!(freed.ceiling, 60, "memory which was never handed back");
    }

    #[test]
    fn unmapped_memory_is_not_taken_back() {
        let mut freed = Freed::new();
        freed.hand_back(0, 100);
        freed.forget(20, 80);
        assert_eq!(freed.ranges.keys().copied().collect::<Vec<_>>(), [0, 80]);
        freed.take(80, 100);
        assert_eq!((freed.ceiling, freed.bytes), (20, 20));
    }

    #[test]
    fn an_unused_ceiling_shrinks_by_halves_and_a_used_one_stays() {
        let mut freed = Freed::new();
        freed.hand_back(0, 100);
        freed.take(0, 100);
        freed.hand_back(0, 100);
        assert_eq!(freed.look(), [], "it was used during this look");
        assert_eq!(freed.look(), [(0, 100)]);
        assert_eq!((freed.ceiling, freed.kept, freed.bytes), (50, 0, 100));
    }

    #[test]
    fn kept_pages_stay_until_dropped_and_written_ones_after() {
        // SAFETY: only returns a number.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let len = 64 * page;
        let resident = |at: *mut c_void| {
            let mut pages = [0u8; 64];
            // SAFETY: one byte for each page of the mapping.
            assert_eq!(unsafe { libc::mincore(at, len, pages.as_mut_ptr()) }, 0);
            pages.iter().filter(|&&page| page & 1 != 0).count()
        };
        // SAFETY: a mapping of the test's own, used within its length.
        unsafe {
            let at = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(at, libc::MAP_FAILED);
            at.cast::<u8>().write_bytes(7, len);
            assert_eq!(libc::madvise(at, len, libc::MADV_FREE), 0);
            assert_eq!(resident(at), 64);
            at.cast::<u8>().write(9);
            drop_pages(&[(at as usize, at as usize + len)]);
            // Pages another processor has just queued are passed over.
            assert!(resident(at) < 64);
            assert_eq!(at.cast::<u8>().read(), 9);
            libc::munmap(at, len);
        }
    }
}
