use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

pub mod darwin {
    pub const PROT_NONE: i32 = 0x00;
    pub const PROT_READ: i32 = 0x01;
    pub const PROT_WRITE: i32 = 0x02;
    pub const PROT_EXEC: i32 = 0x04;

    pub const MAP_SHARED: i32 = 0x0001;
    pub const MAP_PRIVATE: i32 = 0x0002;
    pub const MAP_FIXED: i32 = 0x0010;
    pub const MAP_RENAME: i32 = 0x0020;
    pub const MAP_NORESERVE: i32 = 0x0040;
    pub const MAP_NOEXTEND: i32 = 0x0100;
    pub const MAP_HASSEMAPHORE: i32 = 0x0200;
    pub const MAP_NOCACHE: i32 = 0x0400;
    pub const MAP_JIT: i32 = 0x0800;
    pub const MAP_ANON: i32 = 0x1000;
    pub const MAP_RESILIENT_CODESIGN: i32 = 0x2000;
    pub const MAP_RESILIENT_MEDIA: i32 = 0x4000;
    pub const MAP_32BIT: i32 = 0x8000;
    pub const MAP_TRANSLATED_ALLOW_EXECUTE: i32 = 0x0002_0000;
    pub const MAP_UNIX03: i32 = 0x0004_0000;

    pub const MADV_NORMAL: i32 = 0;
    pub const MADV_RANDOM: i32 = 1;
    pub const MADV_SEQUENTIAL: i32 = 2;
    pub const MADV_WILLNEED: i32 = 3;
    pub const MADV_DONTNEED: i32 = 4;
    pub const MADV_FREE: i32 = 5;
    pub const MADV_ZERO_WIRED_PAGES: i32 = 6;
    pub const MADV_FREE_REUSABLE: i32 = 7;
    pub const MADV_FREE_REUSE: i32 = 8;
    pub const MADV_CAN_REUSE: i32 = 9;
    pub const MADV_PAGEOUT: i32 = 10;

    pub const MS_ASYNC: i32 = 0x0001;
    pub const MS_INVALIDATE: i32 = 0x0002;
    pub const MS_KILLPAGES: i32 = 0x0004;
    pub const MS_DEACTIVATE: i32 = 0x0008;
    pub const MS_SYNC: i32 = 0x0010;
}

/// The end of the addresses a Mac ever gives a process mappings at, on either
/// architecture: x86-64's lower canonical half, which also bounds arm64's
/// `MACH_VM_MAX_ADDRESS`. Programs size tables by it; mimalloc's page map
/// covers exactly this much.
pub const USER_ADDRESS_END: u64 = 1 << 47;

/// Whether `flags` asks for anonymous memory, in Darwin's spelling.
///
/// Asked separately from [`map_flags`] because the descriptor has to be dealt
/// with too: on Darwin an anonymous mapping's `fd` argument is not a descriptor
/// at all but a VM tag, and Linux's `mmap` validates it.
#[inline(always)]
pub fn is_anonymous(flags: i32) -> bool {
    flags & darwin::MAP_ANON != 0
}

/// The `fd` to give the host for a guest's `(flags, fd)`.
///
/// `-1` for an anonymous mapping, whatever the guest passed. Darwin encodes a VM
/// tag there - `VM_MAKE_TAG(tag)`, a small integer shifted up by 24 - and Linux
/// wants either a real descriptor or `-1`. The tag is purely advisory
/// bookkeeping for `vmmap(1)`, so there is nothing to carry across.
pub fn map_fd(flags: i32, fd: i32) -> i32 {
    match is_anonymous(flags) {
        true => -1,
        false => fd,
    }
}

/// The host `mmap` flags for a guest's Darwin ones.
///
/// Bits Darwin has and this host does not are dropped rather than refused: every
/// one of them is a hint - `MAP_NOCACHE` asks not to enter the page onto the
/// inactive list, `MAP_JIT` asks for a W^X exception the host does not enforce,
/// `MAP_RESILIENT_*` govern behaviour when the backing file goes away - and a
/// mapping made without the hint is still a correct mapping. Losing a hint costs
/// performance; refusing the call costs the program.
pub fn map_flags(flags: i32) -> i32 {
    #[cfg(target_os = "macos")]
    {
        flags
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut out = 0;
        // The three both sides agree on, by value as well as by meaning. Copied
        // through the host's own names so that agreement is asserted rather
        // than assumed.
        for (theirs, ours) in [
            (darwin::MAP_SHARED, libc::MAP_SHARED),
            (darwin::MAP_PRIVATE, libc::MAP_PRIVATE),
            (darwin::MAP_FIXED, libc::MAP_FIXED),
            // These two do *not* agree by value, and are the reason this
            // function exists.
            (darwin::MAP_ANON, libc::MAP_ANONYMOUS),
            // Zero, so dropped, on a host that always overcommits.
            (darwin::MAP_NORESERVE, starnix::memory::NORESERVE),
            #[cfg(target_arch = "x86_64")]
            (darwin::MAP_32BIT, libc::MAP_32BIT),
        ] {
            if flags & theirs != 0 {
                out |= ours;
            }
        }
        // Dropped, each with nothing on this host to carry it to:
        // `MAP_RENAME`, `MAP_NOEXTEND`, `MAP_HASSEMAPHORE`, `MAP_NOCACHE`,
        // `MAP_JIT`, `MAP_RESILIENT_CODESIGN`, `MAP_RESILIENT_MEDIA`,
        // `MAP_TRANSLATED_ALLOW_EXECUTE`, `MAP_UNIX03`.
        let _ = (
            darwin::MAP_RENAME,
            darwin::MAP_NOEXTEND,
            darwin::MAP_HASSEMAPHORE,
            darwin::MAP_NOCACHE,
            darwin::MAP_JIT,
            darwin::MAP_RESILIENT_CODESIGN,
            darwin::MAP_RESILIENT_MEDIA,
            darwin::MAP_TRANSLATED_ALLOW_EXECUTE,
            darwin::MAP_UNIX03,
        );
        out
    }
}

/// Whether an anonymous mapping's `fd` asks for superpages, which xnu's `mmap`
/// hands to `vm_map_enter` along with the tag, and which [`map_superpages`]
/// answers in place of the host's `mmap`.
/// `-1`, the usual anonymous `fd`, asks for nothing.
pub fn wants_superpages(flags: i32, fd: i32) -> bool {
    is_anonymous(flags) && fd != -1 && fd & crate::mach::local::VM_FLAGS_SUPERPAGE_MASK != 0
}

/// An anonymous `mmap` that [`wants_superpages`], with host protection `prot`.
/// Answers the mapping, or `MAP_FAILED` with `errno` set as xnu's `mmap` sets
/// it from `vm_map_enter`'s answer.
pub fn map_superpages(
    addr: *mut c_void,
    len: usize,
    prot: i32,
    flags: i32,
    fd: i32,
) -> *mut c_void {
    use crate::mach::kern::*;
    use crate::mach::local::{self, Backing, VM_FLAGS_ANYWHERE, VM_FLAGS_OVERWRITE};

    let page = starnix::system::page_size();
    let fixed = flags & darwin::MAP_FIXED != 0;
    let errno = match (len as u64).checked_next_multiple_of(page) {
        _ if fixed && addr as u64 & (page - 1) != 0 => libc::EINVAL,
        None | Some(0) => libc::EINVAL,
        Some(length) => {
            let (address, placement) = match fixed {
                true => (addr as u64, VM_FLAGS_OVERWRITE),
                false => (0, VM_FLAGS_ANYWHERE),
            };
            let backing = match flags & darwin::MAP_SHARED {
                0 => Backing::Private,
                _ => Backing::Shared,
            };
            let flags = placement | (fd & local::VM_FLAGS_SUPERPAGE_MASK);
            let placed = local::superpage_length(flags, length)
                .and_then(|length| local::place(address, length, 0, flags, backing, prot));
            match placed {
                Ok(placed) => return placed as *mut c_void,
                Err(KERN_INVALID_ADDRESS | KERN_NO_SPACE) => libc::ENOMEM,
                Err(KERN_PROTECTION_FAILURE) => libc::EACCES,
                Err(_) => libc::EINVAL,
            }
        }
    };
    starnix::errno::set(errno);
    libc::MAP_FAILED
}

/// Told that `[address, address + len)` is about to stop being readable -
/// unmapped, or mapped or protected without `PROT_READ` - so the runtime can stop
/// reading it first, as it may on another thread.
pub type RevokeHook = fn(address: u64, len: u64);

/// Told that `[address, address + len)` was just mapped or protected readable,
/// with host protection `prot`.
pub type RestoreHook = fn(address: u64, len: u64, prot: i32);

static REVOKE: AtomicUsize = AtomicUsize::new(0);
static RESTORE: AtomicUsize = AtomicUsize::new(0);

/// Install the runtime's readability hooks. Both must be async-signal-safe:
/// `vm_deallocate` from another task runs in a signal handler.
pub fn set_readability_hooks(revoke: RevokeHook, restore: RestoreHook) {
    REVOKE.store(revoke as usize, Ordering::Release);
    RESTORE.store(restore as usize, Ordering::Release);
}

/// Run `change`, which leaves `[address, address + len)` with host protection
/// `prot` when it succeeds, or unmapped when `prot` is `None`, telling the
/// runtime's hooks before and after.
pub fn changing<T>(
    address: u64,
    len: u64,
    prot: Option<i32>,
    change: impl FnOnce() -> T,
    succeeded: impl FnOnce(&T) -> bool,
) -> T {
    let readable = prot.filter(|prot| prot & libc::PROT_READ != 0);
    if readable.is_none()
        && let hook @ 1.. = REVOKE.load(Ordering::Acquire)
    {
        // SAFETY: only ever stored from a `RevokeHook`.
        let revoke = unsafe { std::mem::transmute::<usize, RevokeHook>(hook) };
        revoke(address, len);
    }
    let out = change();
    if let Some(prot) = readable
        && succeeded(&out)
        && let hook @ 1.. = RESTORE.load(Ordering::Acquire)
    {
        // SAFETY: only ever stored from a `RestoreHook`.
        let restore = unsafe { std::mem::transmute::<usize, RestoreHook>(hook) };
        restore(address, len, prot);
    }
    out
}

/// The host `PROT_*` bits for a guest's Darwin ones.
///
/// Bits other than read/write/execute are dropped rather than refused, since
/// xnu's `mprotect` masks them off too (`VM_PROT_COPY`, `VM_PROT_TRUSTED`, ...),
/// while Linux answers `EINVAL` for any bit it does not know.
pub fn prot_flags(prot: i32) -> i32 {
    #[cfg(target_os = "macos")]
    {
        prot
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut out = libc::PROT_NONE;
        for (theirs, ours) in [
            (darwin::PROT_READ, libc::PROT_READ),
            (darwin::PROT_WRITE, libc::PROT_WRITE),
            (darwin::PROT_EXEC, libc::PROT_EXEC),
        ] {
            if prot & theirs != 0 {
                out |= ours;
            }
        }
        out
    }
}

/// What a guest's `MADV_*` becomes on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advice {
    /// Ask the host, with this advice.
    Host(i32),
    /// Say nothing and succeed. Advice is advice, and Darwin's page-reuse family
    /// (`MADV_FREE_REUSE`, `MADV_CAN_REUSE`) exists to *undo* a
    /// `MADV_FREE_REUSABLE` before the pages are touched again - which under
    /// Linux's `MADV_FREE` is not something the caller has to say.
    Nothing,
    /// An advice neither side names: `EINVAL`, which is Darwin's own answer.
    /// Passing the number through would risk landing on an unrelated Linux
    /// advice that happens to share it.
    Invalid,
}

/// The host `madvise` advice for a guest's Darwin one.
pub fn advice(advice: i32) -> Advice {
    #[cfg(target_os = "macos")]
    {
        Advice::Host(advice)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Advice::Host(match advice {
            darwin::MADV_NORMAL => libc::MADV_NORMAL,
            darwin::MADV_RANDOM => libc::MADV_RANDOM,
            darwin::MADV_SEQUENTIAL => libc::MADV_SEQUENTIAL,
            darwin::MADV_WILLNEED => libc::MADV_WILLNEED,
            darwin::MADV_DONTNEED => libc::MADV_DONTNEED,
            // Same meaning, different number: keep the mapping, let the kernel
            // reclaim the pages, and do not promise their contents afterwards.
            darwin::MADV_FREE => libc::MADV_FREE,
            // Darwin takes reusable pages off the footprint at once. Linux's
            // `MADV_FREE` leaves them in RSS until memory runs short.
            #[cfg(target_os = "linux")]
            darwin::MADV_FREE_REUSABLE => libc::MADV_DONTNEED,
            #[cfg(not(target_os = "linux"))]
            darwin::MADV_FREE_REUSABLE => libc::MADV_FREE,
            // FreeBSD has no `MADV_PAGEOUT`. Its `MADV_DONTNEED` is the BSD
            // one - a hint that the range is not wanted soon, which keeps the
            // contents - so it asks for the same thing Darwin's does.
            #[cfg(target_os = "freebsd")]
            darwin::MADV_PAGEOUT => libc::MADV_DONTNEED,
            #[cfg(not(target_os = "freebsd"))]
            darwin::MADV_PAGEOUT => libc::MADV_PAGEOUT,
            darwin::MADV_ZERO_WIRED_PAGES | darwin::MADV_FREE_REUSE | darwin::MADV_CAN_REUSE => {
                return Advice::Nothing;
            }
            _ => return Advice::Invalid,
        })
    }
}

/// The host `msync` flags for a guest's Darwin ones.
pub fn sync_flags(flags: i32) -> i32 {
    #[cfg(target_os = "macos")]
    {
        flags
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut out = 0;
        for (theirs, ours) in [
            (darwin::MS_ASYNC, libc::MS_ASYNC),
            (darwin::MS_INVALIDATE, libc::MS_INVALIDATE),
            (darwin::MS_SYNC, libc::MS_SYNC),
        ] {
            if flags & theirs != 0 {
                out |= ours;
            }
        }
        // `MS_KILLPAGES` and `MS_DEACTIVATE` are Darwin's own; dropped.
        let _ = (darwin::MS_KILLPAGES, darwin::MS_DEACTIVATE);
        out
    }
}

/// The kernel's transparent huge page size, read once, or `None` where it
/// has none or will give this process none.
pub fn huge_page_size() -> Option<usize> {
    static SIZE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        if !starnix::memory::huge_pages_allowed() {
            return None;
        }
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|size: &usize| size.is_power_of_two())
    })
}

/// Back a fresh private anonymous guest mapping with huge pages where the
/// kernel can: a game's heap is hundreds of megabytes of arenas, and with
/// small pages its loads spent a measurable share of the main thread walking
/// page tables. A mapping smaller than one huge page cannot hold one, and is
/// left alone; the kernel splits a huge page again wherever the guest later
/// gives part of it back.
pub(crate) fn advise_huge(addr: *mut c_void, len: usize) {
    #[cfg(target_os = "linux")]
    if huge_page_size().is_some_and(|huge| len >= huge) {
        // SAFETY: advice over a mapping the caller just made; it reads nothing.
        unsafe { libc::madvise(addr, len, libc::MADV_HUGEPAGE) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (addr, len);
}

/// Keeps the guest's heap on huge pages. Advice only lets the kernel use one
/// when a range is first touched and a free huge page is at hand; a heap
/// touched while memory was fragmented stays on small pages, and khugepaged
/// merges a few megabytes a pass - against gigabytes of game heap, whose
/// loads then spend their time walking page tables. This thread merges, at
/// khugepaged's own pace, every range of advised memory that is wholly
/// resident and not yet huge, so it never adds a page the guest did not touch.
#[cfg(target_os = "linux")]
pub(crate) fn start_collapsing() {
    let Some(huge) = huge_page_size() else {
        return;
    };
    let Some(pause) =
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/khugepaged/scan_sleep_millisecs")
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
    else {
        return;
    };
    let _ = std::thread::Builder::new().name("rosemary-thp".to_string()).spawn(move || {
        // The lowest priority there is: this work never competes with the
        // guest's own. On Linux `setpriority` with 0 is the calling thread.
        // SAFETY: a plain system call.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
        loop {
            std::thread::sleep(std::time::Duration::from_millis(pause));
            collapse_resident(huge);
        }
    });
}

/// One pass of [`start_collapsing`].
#[cfg(target_os = "linux")]
fn collapse_resident(huge: usize) {
    let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else {
        return;
    };
    // SAFETY: a plain query.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut resident = vec![0u8; huge / page];
    for (start, end) in mergeable(&smaps, huge) {
        let mut chunk = start.next_multiple_of(huge);
        while chunk + huge <= end {
            // SAFETY: a range inside a mapping the kernel just listed; mincore
            // reads nothing of it, and a mapping removed since only fails.
            let whole = unsafe {
                libc::mincore(chunk as *mut c_void, huge, resident.as_mut_ptr()) == 0
            } && resident.iter().all(|state| state & 1 != 0);
            if whole {
                // SAFETY: advice over memory already resident; a range already
                // huge, or one the kernel cannot merge, is left as it is.
                unsafe { libc::madvise(chunk as *mut c_void, huge, libc::MADV_COLLAPSE) };
            }
            chunk += huge;
        }
    }
}

/// The private anonymous writable mappings in `smaps` advised for huge pages
/// that hold at least one huge page's worth of small ones.
#[cfg(target_os = "linux")]
fn mergeable(smaps: &str, huge: usize) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    let (mut rss, mut anon_huge) = (0usize, 0usize);
    for line in smaps.lines() {
        let mut fields = line.split_whitespace();
        let Some(first) = fields.next() else { continue };
        if let Some((low, high)) = first.split_once('-')
            && let (Ok(low), Ok(high)) = (usize::from_str_radix(low, 16), usize::from_str_radix(high, 16))
        {
            let perms = fields.next().unwrap_or("");
            let inode = fields.nth(2).unwrap_or("");
            let named = fields.next().is_some();
            current = (perms.starts_with("rw") && perms.ends_with('p') && inode == "0" && !named)
                .then_some((low, high));
            (rss, anon_huge) = (0, 0);
            continue;
        }
        let kib = |fields: &mut std::str::SplitWhitespace| {
            fields.next().and_then(|n| n.parse::<usize>().ok()).unwrap_or(0) * 1024
        };
        match first {
            "Rss:" => rss = kib(&mut fields),
            "AnonHugePages:" => anon_huge = kib(&mut fields),
            "THPeligible:" => {
                if let Some(range) = current.take()
                    && fields.next() == Some("1")
                    && rss.saturating_sub(anon_huge) >= huge
                {
                    found.push(range);
                }
            }
            _ => {}
        }
    }
    found
}

/// `void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off)`
///
/// # Safety
///
/// The guest's own request. Every argument is passed to the host `mmap` as
/// given, apart from the three this module translates.
pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: usize,
    prot: i32,
    flags: i32,
    fd: i32,
    off: i64,
) -> *mut c_void {
    if wants_superpages(flags, fd) {
        return map_superpages(addr, len, prot_flags(prot), flags, fd);
    }
    // SAFETY: the caller's own arguments, with the protection and flags
    // rewritten into this host's spelling of the same request.
    let map = || unsafe {
        libc::mmap(
            addr,
            len,
            prot_flags(prot),
            map_flags(flags),
            map_fd(flags, fd),
            off as libc::off_t,
        )
    };
    let mapped = match flags & darwin::MAP_FIXED {
        0 => map(),
        _ => changing(addr as u64, len as u64, Some(prot_flags(prot)), map, |&p| {
            p != libc::MAP_FAILED
        }),
    };
    if mapped != libc::MAP_FAILED && is_anonymous(flags) && flags & darwin::MAP_PRIVATE != 0 {
        advise_huge(mapped, len);
    }
    mapped
}

/// `int munmap(void *addr, size_t len)`
///
/// # Safety
///
/// The guest's own request.
pub unsafe extern "C" fn munmap(addr: *mut c_void, len: usize) -> i32 {
    #[cfg(target_os = "linux")]
    crate::freed::forget(addr, len);
    // SAFETY: the caller's own range.
    changing(
        addr as u64,
        len as u64,
        None,
        || unsafe { libc::munmap(addr, len) },
        |&rc| rc == 0,
    )
}

/// `int mprotect(void *addr, size_t len, int prot)`
///
/// # Safety
///
/// The guest's own request.
pub unsafe extern "C" fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32 {
    let prot = prot_flags(prot);
    // SAFETY: the caller's own range, with the protection rewritten.
    let protect = || unsafe { libc::mprotect(addr, len, prot) };
    changing(addr as u64, len as u64, Some(prot), protect, |&rc| rc == 0)
}

/// `int madvise(void *addr, size_t len, int advice)`
///
/// # Safety
///
/// The guest's own request; advice never dereferences the range.
pub unsafe extern "C" fn madvise(addr: *mut c_void, len: usize, adv: i32) -> i32 {
    #[cfg(target_os = "linux")]
    if adv == darwin::MADV_FREE_REUSABLE {
        // SAFETY: as below.
        return unsafe { libc::madvise(addr, len, crate::freed::hand_back(addr, len)) };
    } else if adv == darwin::MADV_FREE_REUSE {
        crate::freed::take(addr, len);
        return 0;
    }
    let adv = match advice(adv) {
        Advice::Host(adv) => adv,
        Advice::Nothing => return 0,
        Advice::Invalid => {
            crate::errno::set(libc::EINVAL);
            return -1;
        }
    };
    // SAFETY: the caller's own range, with the advice rewritten.
    unsafe { libc::madvise(addr, len, adv) }
}

/// `int posix_madvise(void *addr, size_t len, int advice)`
///
/// Darwin's `POSIX_MADV_*` are its `MADV_*` under other names, and the same is
/// true here, so this is `madvise` with the POSIX return convention: the errno
/// value itself, rather than `-1` and `errno`.
///
/// # Safety
///
/// As [`madvise`].
pub unsafe extern "C" fn posix_madvise(addr: *mut c_void, len: usize, adv: i32) -> i32 {
    let host = match adv {
        darwin::MADV_NORMAL => libc::POSIX_MADV_NORMAL,
        darwin::MADV_RANDOM => libc::POSIX_MADV_RANDOM,
        darwin::MADV_SEQUENTIAL => libc::POSIX_MADV_SEQUENTIAL,
        darwin::MADV_WILLNEED => libc::POSIX_MADV_WILLNEED,
        darwin::MADV_DONTNEED => libc::POSIX_MADV_DONTNEED,
        _ => return libc::EINVAL,
    };
    // `posix_madvise` is not `madvise` with a different return convention:
    // Linux intentionally treats POSIX_MADV_DONTNEED as non-destructive,
    // whereas MADV_DONTNEED may discard private anonymous contents.
    // SAFETY: the caller's range and a translated POSIX advice.
    unsafe { libc::posix_madvise(addr, len, host) }
}

/// `int msync(void *addr, size_t len, int flags)`
///
/// # Safety
///
/// The guest's own request.
pub unsafe extern "C" fn msync(addr: *mut c_void, len: usize, flags: i32) -> i32 {
    // SAFETY: the caller's own range, with the flags rewritten.
    unsafe { libc::msync(addr, len, sync_flags(flags)) }
}

// `mlock`, `munlock` and `mincore` are deliberately absent: none of them takes
// a flag word that diverges, so each is a genuine passthrough and is claimed as
// one in `crate::passthrough`.
exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "mmap" => mmap,
        "munmap" => munmap,
        "mprotect" => mprotect,
        "madvise" => madvise,
        "posix_madvise" => posix_madvise,
        "msync" => msync,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bug this module was written for: an anonymous private mapping, which
    /// is what every allocator asks for and what Darwin spells with a bit Linux
    /// reads as something else entirely.
    #[test]
    fn an_anonymous_mapping_is_anonymous_on_this_host() {
        let flags = darwin::MAP_PRIVATE | darwin::MAP_ANON;
        assert!(is_anonymous(flags));
        // mimalloc passes `VM_MAKE_TAG(100)` where Linux wants a descriptor.
        assert_eq!(map_fd(flags, 100 << 24), -1);

        #[cfg(not(target_os = "macos"))]
        {
            let host = map_flags(flags);
            assert_eq!(host & libc::MAP_ANONYMOUS, libc::MAP_ANONYMOUS);
            assert_eq!(host & libc::MAP_PRIVATE, libc::MAP_PRIVATE);
            #[cfg(target_os = "linux")]
            assert_eq!(host & libc::MAP_EXECUTABLE, 0, "0x1000 is not a hint here");
        }
    }

    /// End to end, because the translation only matters if the mapping happens.
    #[test]
    fn a_translated_request_returns_usable_memory() {
        let len = 64 * 1024;
        // SAFETY: an anonymous read-write mapping of our own, unmapped below.
        let p = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                darwin::MAP_PRIVATE | darwin::MAP_ANON,
                100 << 24,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "errno {}", crate::errno::get());
        // SAFETY: `len` bytes of readable, writable memory just obtained.
        unsafe {
            std::ptr::write_bytes(p.cast::<u8>(), 0xA5, len);
            assert_eq!(*p.cast::<u8>().add(len - 1), 0xA5);
            // And the advice family over the same range, which must not fail.
            assert_eq!(madvise(p, len, darwin::MADV_FREE), 0);
            assert_eq!(madvise(p, len, darwin::MADV_FREE_REUSE), 0);
            libc::munmap(p, len);
        }
    }

    /// Darwin's `MAP_NORESERVE` is Linux's `MAP_32BIT`, and a 32-bit mapping is
    /// not what a guest hinting at overcommit asked for.
    #[test]
    #[cfg(not(any(target_os = "macos", target_os = "freebsd")))]
    fn noreserve_does_not_become_a_32_bit_mapping() {
        let host = map_flags(darwin::MAP_PRIVATE | darwin::MAP_ANON | darwin::MAP_NORESERVE);
        assert_eq!(host & libc::MAP_NORESERVE, libc::MAP_NORESERVE);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(host & libc::MAP_32BIT, 0);
    }

    /// `MS_SYNC` is `0x10` on Darwin and `4` here; unrewritten it is no bit at
    /// all, and `msync` with no bits set is `EINVAL`.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn the_msync_mode_survives() {
        assert_eq!(sync_flags(darwin::MS_SYNC), libc::MS_SYNC);
        assert_eq!(sync_flags(darwin::MS_ASYNC), libc::MS_ASYNC);
        assert_eq!(
            sync_flags(darwin::MS_INVALIDATE | darwin::MS_SYNC),
            libc::MS_INVALIDATE | libc::MS_SYNC
        );
    }

    /// The two halves of Darwin's page-reuse protocol: the one that means
    /// something here, and the one that does not and must still succeed.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_reuse_family_maps_onto_dropped_pages_or_onto_nothing() {
        assert_eq!(advice(darwin::MADV_FREE), Advice::Host(libc::MADV_FREE));
        assert_eq!(
            advice(darwin::MADV_FREE_REUSABLE),
            Advice::Host(libc::MADV_DONTNEED)
        );
        assert_eq!(advice(darwin::MADV_FREE_REUSE), Advice::Nothing);
        assert_eq!(advice(darwin::MADV_CAN_REUSE), Advice::Nothing);
        assert_eq!(
            advice(darwin::MADV_DONTNEED),
            Advice::Host(libc::MADV_DONTNEED)
        );
        assert_eq!(
            advice(9999),
            Advice::Invalid,
            "an advice neither side names"
        );
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn mprotect_drops_protection_bits_the_host_would_refuse() {
        // `VM_PROT_COPY`, which xnu masks off and Linux rejects.
        let prot = darwin::PROT_READ | darwin::PROT_WRITE | 0x10;
        assert_eq!(prot_flags(prot), libc::PROT_READ | libc::PROT_WRITE);
        assert_eq!(prot_flags(darwin::PROT_NONE), libc::PROT_NONE);
    }

    #[test]
    fn posix_advice_rejects_the_non_posix_madvise_tail() {
        // SAFETY: invalid advice is rejected before the range is inspected.
        assert_eq!(
            unsafe { posix_madvise(core::ptr::null_mut(), 0, darwin::MADV_FREE) },
            libc::EINVAL
        );
    }

    #[test]
    fn posix_dontneed_does_not_discard_private_anonymous_contents() {
        let len = 4096;
        // SAFETY: an anonymous mapping owned and released by this test.
        unsafe {
            let p = mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                darwin::MAP_PRIVATE | darwin::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            p.cast::<u8>().write(0xa5);
            assert_eq!(posix_madvise(p, len, darwin::MADV_DONTNEED), 0);
            assert_eq!(p.cast::<u8>().read(), 0xa5);
            libc::munmap(p, len);
        }
    }

    #[test]
    fn a_misaligned_fixed_superpage_mapping_is_einval() {
        let flags = darwin::MAP_PRIVATE | darwin::MAP_ANON | darwin::MAP_FIXED;
        // `VM_FLAGS_SUPERPAGE_SIZE_2MB`.
        let fd = 2 << 16;
        assert!(wants_superpages(flags, fd));
        assert!(!wants_superpages(flags, -1));
        let p = map_superpages(
            std::ptr::dangling_mut::<c_void>(),
            2 << 20,
            libc::PROT_READ,
            flags,
            fd,
        );
        assert_eq!(p, libc::MAP_FAILED);
        assert_eq!(starnix::errno::get(), libc::EINVAL);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod collapse_tests {
    use super::mergeable;

    /// Only advised private anonymous writable mappings holding a huge
    /// page's worth of small pages are merged.
    #[test]
    fn mergeable_picks_advised_anonymous_heap_with_small_pages() {
        let smaps = "\
7f0000000000-7f0040000000 rw-p 00000000 00:00 0
Rss:              483000 kB
AnonHugePages:     56000 kB
THPeligible:    1
7f0040000000-7f0050000000 rw-p 00000000 00:00 0
Rss:              262144 kB
AnonHugePages:    262144 kB
THPeligible:    1
7f0050000000-7f0060000000 rw-p 00000000 00:00 0
Rss:              100000 kB
AnonHugePages:         0 kB
THPeligible:    0
7f0060000000-7f0070000000 rw-p 00000000 00:2a 1234 /tmp/file
Rss:              100000 kB
AnonHugePages:         0 kB
THPeligible:    1
7f0070000000-7f0080000000 r--p 00000000 00:00 0
Rss:              100000 kB
AnonHugePages:         0 kB
THPeligible:    1
";
        assert_eq!(mergeable(smaps, 2 << 20), vec![(0x7f0000000000, 0x7f0040000000)]);
    }
}
