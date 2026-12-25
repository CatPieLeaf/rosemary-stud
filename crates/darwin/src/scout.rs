//! Fetches memory for the main thread before it asks for it (Linux, Intel).
//!
//! A game walks much of the same data every frame, and its main thread stands still for
//! whatever is not in the processor's caches. The processor can report which addresses
//! a thread's loads were slow at, for the process's own threads without privileges. A
//! learning thread keeps those addresses with the point in the frame they were needed
//! at, and the scout, on the other hardware thread of the core `placement` reserves,
//! prefetches them a little ahead. A prefetch changes no memory and cannot fault,
//! whatever the address has become since.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const LINE: u64 = 64;
/// Slow loads reported a second, at most.
const RATE: u64 = 8000;
/// How long a line stays known without a report.
const REMEMBERED: u64 = 30_000_000_000;
const RELEARN: Duration = Duration::from_secs(1);
const RING_PAGES: usize = 64;

/// When the latest frames began, by frame number.
static BEGAN: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
static FRAME: AtomicU64 = AtomicU64::new(0);
static MAIN_CPU: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SCOUT: OnceLock<std::thread::Thread> = OnceLock::new();
static LIST: Mutex<Option<Arc<Vec<Line>>>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Debug)]
struct Line {
    address: u64,
    /// Where in the frame it was needed, from 0 to 1.
    at: f32,
}

fn now() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is writable.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// The main thread begins a frame on processor `cpu`.
pub(crate) fn frame(cpu: usize) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let frame = FRAME.load(Ordering::Relaxed) + 1;
    BEGAN[frame as usize % BEGAN.len()].store(now(), Ordering::Relaxed);
    MAIN_CPU.store(cpu as u32, Ordering::Relaxed);
    FRAME.store(frame, Ordering::Release);
    if let Some(scout) = SCOUT.get() {
        scout.unpark();
    }
}

/// Starts the scout where `ROSEMARY_MEMORY_SCOUT` asks for it, for a main thread which
/// keeps to `core`. False where it does not run.
pub(crate) fn start(core: &std::collections::BTreeSet<usize>) -> bool {
    if std::env::var("ROSEMARY_MEMORY_SCOUT").as_deref() != Ok("1") {
        return false;
    }
    // Alone on its core the main thread would share it with the scout by turns.
    if core.len() < 2 {
        eprintln!("rosemary: no memory scout: the main thread's core has one hardware thread");
        return false;
    }
    let Some(loads) = Loads::open() else {
        let error = std::io::Error::last_os_error();
        eprintln!("rosemary: no memory scout: slow loads cannot be read ({error})");
        return false;
    };
    let core: Vec<usize> = core.iter().copied().collect();
    let spawn = |name: &str, body: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new().name(name.into()).spawn(body)
    };
    let Ok(scout) = spawn("rosemary-scout", Box::new(move || run(&core))) else {
        return false;
    };
    let _ = SCOUT.set(scout.thread().clone());
    if spawn("rosemary-learn", Box::new(move || learn(&loads))).is_err() {
        return false;
    }
    eprintln!("rosemary: a scout fetches memory for the main thread");
    true
}

/// Has the scout work while the main thread's core is reserved.
pub(crate) fn set_active(on: bool) {
    ACTIVE.store(on && SCOUT.get().is_some(), Ordering::Relaxed);
}

/// The main thread's loads, as the processor reports them.
struct Loads {
    /// Those answered from beyond the L2 cache.
    slow: Ring,
    /// Those the L2 cache answered, which keep a line known once the scout made it quick.
    quick: Ring,
}

struct Ring(*mut u8);

// SAFETY: the ring has one reader, which owns this.
unsafe impl Send for Ring {}

impl Loads {
    fn open() -> Option<Self> {
        // Named for the fast cores where there are two kinds.
        let kind = ["cpu_core", "cpu"].iter().find_map(|name| {
            let at = format!("/sys/bus/event_source/devices/{name}");
            // Listed only for Intel processors which report addresses.
            std::fs::metadata(format!("{at}/events/mem-loads")).ok()?;
            let kind = std::fs::read_to_string(format!("{at}/type")).ok()?;
            kind.trim().parse::<u32>().ok()
        })?;
        // `mem_load_retired.l2_miss` and `.l2_hit`, which report addresses. How long a load
        // took would not do: most long ones wait for a calculation, not for memory.
        const L2_MISS: u64 = 0x10d1;
        const L2_HIT: u64 = 0x02d1;
        Some(Self {
            slow: Ring::map(event(kind, L2_MISS)?)?,
            quick: Ring::map(event(kind, L2_HIT)?)?,
        })
    }
}

impl Ring {
    fn map(reports: i32) -> Option<Self> {
        // SAFETY: a new shared mapping of the descriptor's ring.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                (RING_PAGES + 1) * page(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                reports,
                0,
            )
        };
        (at != libc::MAP_FAILED).then(|| Self(at.cast()))
    }

    /// Calls `each` with the time and address of every load since the last call.
    fn drain(&self, mut each: impl FnMut(u64, u64)) {
        const HEAD: usize = 1024;
        const TAIL: usize = 1032;
        const SAMPLE: u32 = 9;
        let size = RING_PAGES * page();
        // SAFETY: the mapping lives as long as the process; the kernel writes the data
        // before the head, and does not write over what lies past the tail.
        unsafe {
            let head = self.0.add(HEAD).cast::<u64>().read_volatile();
            fence(Ordering::Acquire);
            let mut tail = self.0.add(TAIL).cast::<u64>().read_volatile();
            let word = |at: u64| {
                self.0
                    .add(page() + at as usize % size)
                    .cast::<u64>()
                    .read_volatile()
            };
            while tail < head {
                let header = word(tail);
                if header as u32 == SAMPLE {
                    each(word(tail + 8), word(tail + 16));
                }
                tail += (header >> 48).max(8);
            }
            fence(Ordering::Release);
            self.0.add(TAIL).cast::<u64>().write_volatile(tail);
        }
    }
}

fn page() -> usize {
    // SAFETY: only returns a number.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Has the main thread's loads which count as `config`, in user mode, reported.
fn event(kind: u32, config: u64) -> Option<i32> {
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HYPERVISOR: u64 = 1 << 6;
    const FREQUENCY: u64 = 1 << 10;
    const PRECISE: u64 = 2 << 15;
    const USE_CLOCK: u64 = 1 << 25;
    const TIME_ADDRESS: u64 = 1 << 2 | 1 << 3;
    const CLOSE_ON_EXEC: u64 = 1 << 3;
    // `struct perf_event_attr`, in words.
    let mut attr = [0u64; 16];
    attr[0] = u64::from(kind) | (size_of_val(&attr) as u64) << 32;
    attr[1] = config;
    attr[2] = RATE;
    attr[3] = TIME_ADDRESS;
    attr[5] = EXCLUDE_KERNEL | EXCLUDE_HYPERVISOR | FREQUENCY | PRECISE | USE_CLOCK;
    attr[11] = (libc::CLOCK_MONOTONIC as u64) << 32;
    let main = std::process::id() as i32;
    // SAFETY: `attr` is a description of the size it says.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            attr.as_ptr(),
            main,
            -1,
            -1,
            CLOSE_ON_EXEC,
        )
    };
    (fd >= 0).then_some(fd as i32)
}

/// Which lines the main thread needs, and when.
#[derive(Default)]
struct Known(HashMap<u64, (u64, f32)>);

impl Known {
    fn report(&mut self, time: u64, address: u64, slow: bool, began: &[u64]) {
        let next = began.partition_point(|&start| start <= time);
        let (Some(&start), Some(&end)) = (
            next.checked_sub(1).and_then(|at| began.get(at)),
            began.get(next),
        ) else {
            return;
        };
        let at = (time - start) as f32 / (end - start) as f32;
        let line = address / LINE;
        if slow {
            self.0.insert(line, (time, at));
        } else if let Some(known) = self.0.get_mut(&line) {
            known.0 = time;
        }
    }

    fn list(&mut self, now: u64) -> Vec<Line> {
        self.0.retain(|_, (seen, _)| *seen + REMEMBERED > now);
        let mut list: Vec<Line> = self
            .0
            .iter()
            .map(|(line, &(_, at))| Line {
                address: line * LINE,
                at,
            })
            .collect();
        list.sort_by(|a, b| a.at.total_cmp(&b.at));
        list
    }
}

fn learn(loads: &Loads) {
    // SAFETY: names the calling thread; a refusal leaves its priority alone.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, crate::pthread::BACKGROUND_NICE) };
    let mut known = Known::default();
    let mut waiting = Vec::new();
    let mut listed = now();
    loop {
        // Well inside the time the ring of frames covers.
        std::thread::sleep(Duration::from_millis(50));
        loads
            .slow
            .drain(|time, address| waiting.push((time, address, true)));
        loads
            .quick
            .drain(|time, address| waiting.push((time, address, false)));
        let mut began: Vec<u64> = BEGAN
            .iter()
            .map(|at| at.load(Ordering::Relaxed))
            .filter(|&at| at != 0)
            .collect();
        began.sort_unstable();
        let last = began.last().copied().unwrap_or(0);
        // Loads of the frame still being made wait for its end.
        waiting.retain(|&(time, address, slow)| {
            if time >= last {
                return true;
            }
            known.report(time, address, slow, &began);
            false
        });
        let time = now();
        if !ACTIVE.load(Ordering::Relaxed) {
            waiting.clear();
        } else if time - listed > RELEARN.as_nanos() as u64 {
            listed = time;
            let list = Arc::new(known.list(time));
            *LIST.lock().unwrap_or_else(|e| e.into_inner()) = Some(list);
        }
    }
}

/// How many lines are fetched at a time: half of what the core's L2 cache holds, so that
/// one part is used while the next arrives.
fn part(cpu: usize) -> usize {
    let size = std::fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/cache/index2/size"
    ))
    .ok()
    .and_then(|text| text.trim().strip_suffix('K')?.parse::<usize>().ok())
    .unwrap_or(256);
    size * 1024 / LINE as usize / 2
}

fn run(core: &[usize]) {
    let part = part(core[0]);
    let on = Cell::new(u32::MAX);
    let mut done = 0;
    loop {
        let frame = FRAME.load(Ordering::Acquire);
        if frame == done || !ACTIVE.load(Ordering::Relaxed) {
            std::thread::park();
            continue;
        }
        done = frame;
        let main = MAIN_CPU.load(Ordering::Relaxed);
        if on.replace(main) != main {
            let others = core
                .iter()
                .copied()
                .filter(|&cpu| cpu != main as usize)
                .collect();
            // SAFETY: returns the calling thread's id.
            crate::placement::confine(unsafe { libc::gettid() } as u32, &others);
        }
        let list = LIST.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(list) = list else {
            continue;
        };
        let began = |frame: u64| BEGAN[frame as usize % BEGAN.len()].load(Ordering::Relaxed);
        let start = began(frame);
        let length = start.saturating_sub(began(frame - 1));
        let parts: Vec<&[Line]> = list.chunks(part).collect();
        for (index, lines) in parts.iter().enumerate() {
            // The first two at once, and each later one as the main thread reaches the
            // one before it.
            if index > 1 {
                let due = start + (length as f64 * f64::from(parts[index - 1][0].at)) as u64;
                std::thread::sleep(Duration::from_nanos(due.saturating_sub(now())));
            }
            for line in *lines {
                prefetch(line.address);
            }
            if FRAME.load(Ordering::Relaxed) != frame {
                break;
            }
        }
    }
}

fn prefetch(address: u64) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a prefetch is a hint which never faults, whatever the address.
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T1, _mm_prefetch};
        _mm_prefetch::<_MM_HINT_T1>(address as *const i8)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let _ = address;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_lines_are_listed_in_the_order_a_frame_needs_them() {
        let mut known = Known::default();
        let began = [1000, 2000, 3000];
        known.report(2750, 0x1010, true, &began);
        known.report(1250, 0x2000, true, &began);
        known.report(1500, 0x3000, false, &began);
        known.report(500, 0x4000, true, &began);
        known.report(3500, 0x5000, true, &began);
        let line = |address, at| Line { address, at };
        assert_eq!(known.list(3000), [line(0x2000, 0.25), line(0x1000, 0.75)]);
    }

    #[test]
    fn a_line_made_quick_stays_known_and_an_unused_one_goes() {
        let mut known = Known::default();
        let later = REMEMBERED + 1500;
        known.report(1100, 0x1000, true, &[1000, 2000]);
        known.report(1100, 0x2000, true, &[1000, 2000]);
        known.report(later, 0x1000, false, &[later - 100, later + 100]);
        let left: Vec<u64> = known.list(later).iter().map(|line| line.address).collect();
        assert_eq!(left, [0x1000]);
    }
}
