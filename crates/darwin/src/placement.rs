//! Which processors a program's threads run on (Linux).
//!
//! A game's frame rate is often its main thread's speed, and a thread shares a
//! processor core's units with whatever runs on the core's other hardware thread.
//! `ROSEMARY_MAIN_THREAD_CORE` keeps every other thread of the process off one of the
//! fastest cores, and moves background threads to `ROSEMARY_SPARE_CPUS`.
//!
//! The main thread's own affinity is left as it was: threads and processes it starts
//! inherit it, and must not be confined to one core. The kernel therefore moves it away
//! now and then, and it moves itself back as it presents a frame.
//!
//! With `auto`, both arrangements take turns while the main thread limits the frame
//! rate, and the faster one stays.

use crate::pthread::BACKGROUND_NICE;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

type Cpus = BTreeSet<usize>;

static FRAMES: AtomicU64 = AtomicU64::new(0);
static LAYOUT: OnceLock<Layout> = OnceLock::new();
/// Whether the main thread has a core to go back to.
static RESERVED: AtomicBool = AtomicBool::new(false);

/// Counts a frame the program presents. The first one starts the placement, so a
/// process that draws nothing never has any.
pub fn frame() {
    static START: Once = Once::new();
    FRAMES.fetch_add(1, Ordering::Relaxed);
    START.call_once(start);
    if RESERVED.load(Ordering::Acquire)
        && let Some(layout) = LAYOUT.get()
        && MAIN.with(|main| *main)
    {
        // SAFETY: takes nothing and returns a processor's number.
        let mut cpu = unsafe { libc::sched_getcpu() };
        if !layout.main.contains(&(cpu as usize)) {
            // The thread itself does this, so nothing it starts can inherit the core.
            confine(std::process::id(), &layout.main);
            confine(std::process::id(), &layout.all);
            // SAFETY: as above.
            cpu = unsafe { libc::sched_getcpu() };
        }
        crate::scout::frame(cpu as usize);
    }
}

thread_local! {
    // SAFETY: returns the calling thread's id.
    static MAIN: bool = unsafe { libc::gettid() } as u32 == std::process::id();
}

/// How long one arrangement is watched at a time, and how much of its start is left
/// out while threads settle on their new processors.
const TURN: Duration = Duration::from_secs(3);
const SETTLE: Duration = Duration::from_millis(500);
/// Pairs of turns before a verdict, and after which there is none this time.
const FEWEST_PAIRS: usize = 8;
const MOST_PAIRS: usize = 60;
/// Standard errors the mean must be from zero. The verdict is looked for after every
/// pair, so this is stricter than a single look would need.
const CERTAINTY: f64 = 3.5;
/// The share of a turn the main thread must run for its speed to be what limits the
/// frame rate. Below it, frames wait for a limit, the screen or the GPU.
const BUSY: f64 = 0.75;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Arrangement {
    Shared,
    Reserved,
}

struct Layout {
    /// What the process was started with.
    all: Cpus,
    /// The reserved core's processors.
    main: Cpus,
    /// `all` without `main`.
    others: Cpus,
    /// Where background threads go.
    spare: Cpus,
}

impl Layout {
    /// `cores` are the hardware threads of each core with how fast it is.
    fn new(all: Cpus, cores: &[(Cpus, u64)], spare: Cpus) -> Option<Self> {
        // One for the main thread, one for the thread recording its Metal commands
        // beside it, and one for the program's workers.
        const FEWEST_CORES: usize = 3;
        if cores.len() < FEWEST_CORES {
            return None;
        }
        // Of equals the last: the first processors tend to serve interrupts.
        let main = cores.iter().max_by_key(|(_, speed)| *speed)?.0.clone();
        let others: Cpus = all.difference(&main).copied().collect();
        let spare: Cpus = spare.difference(&all).copied().collect();
        let spare = if spare.is_empty() {
            others.clone()
        } else {
            spare
        };
        Some(Self {
            all,
            main,
            others,
            spare,
        })
    }

    fn target(&self, arrangement: Arrangement, main_thread: bool, nice: i32) -> &Cpus {
        match arrangement {
            Arrangement::Shared => &self.all,
            Arrangement::Reserved if main_thread => &self.all,
            Arrangement::Reserved if nice >= BACKGROUND_NICE => &self.spare,
            Arrangement::Reserved => &self.others,
        }
    }

    /// Whether a thread's affinity is one this module gives, or the inherited one. Any
    /// other was asked for by the thread itself.
    fn ours(&self, cpus: &Cpus) -> bool {
        [&self.all, &self.others, &self.spare].contains(&cpus)
    }
}

/// Compares the arrangements over pairs of turns.
#[derive(Default)]
struct Trial {
    /// ln(reserved frame rate / shared frame rate) of each pair.
    gains: Vec<f64>,
    first: Option<(Arrangement, f64)>,
}

impl Trial {
    /// The order swaps from pair to pair, so a scene getting steadily heavier does not
    /// favor either.
    fn next(&self) -> Arrangement {
        match (self.first, self.gains.len().is_multiple_of(2)) {
            (Some((Arrangement::Shared, _)), _) | (None, false) => Arrangement::Reserved,
            (Some((Arrangement::Reserved, _)), _) | (None, true) => Arrangement::Shared,
        }
    }

    fn turn(&mut self, arrangement: Arrangement, rate: Option<f64>) {
        let Some(rate) = rate else {
            self.first = None;
            return;
        };
        match self.first.take() {
            None => self.first = Some((arrangement, rate)),
            Some((Arrangement::Shared, shared)) => self.gains.push((rate / shared).ln()),
            Some((Arrangement::Reserved, reserved)) => self.gains.push((reserved / rate).ln()),
        }
    }

    fn mean(&self) -> f64 {
        self.gains.iter().sum::<f64>() / self.gains.len() as f64
    }

    fn verdict(&self) -> Option<Arrangement> {
        let count = self.gains.len();
        if count < FEWEST_PAIRS {
            return None;
        }
        let mean = self.mean();
        let variance = self
            .gains
            .iter()
            .map(|gain| (gain - mean).powi(2))
            .sum::<f64>()
            / (count - 1) as f64;
        let error = (variance / count as f64).sqrt();
        if mean.abs() <= CERTAINTY * error || mean == 0.0 {
            return None;
        }
        Some(if mean > 0.0 {
            Arrangement::Reserved
        } else {
            Arrangement::Shared
        })
    }
}

fn start() {
    let Ok(wanted) = std::env::var("ROSEMARY_MAIN_THREAD_CORE") else {
        return;
    };
    let auto = match wanted.as_str() {
        "1" => false,
        "auto" => true,
        _ => return,
    };
    // Counted before any thread is confined, as the count is the calling thread's.
    crate::sysctl::ncpu();
    crate::sysctl::physical_cpus();
    let _ = std::thread::Builder::new()
        .name("rosemary-cores".into())
        .spawn(move || run(auto));
}

fn run(auto: bool) {
    // SAFETY: names the calling thread; a refusal leaves its priority alone.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, BACKGROUND_NICE) };
    let Some(layout) = layout() else {
        eprintln!("rosemary: too few cores to reserve one for the main thread");
        return;
    };
    let layout = LAYOUT.get_or_init(|| layout);
    // The scout needs the core, so there is nothing to compare where it runs.
    let scouted = crate::scout::start(&layout.main);
    let result = (auto && !scouted).then(|| Saved::new(layout));
    let mut settled = match &result {
        None => Some(Arrangement::Reserved),
        Some(saved) => saved.read(),
    };
    if let Some(arrangement) = settled {
        say(layout, arrangement, None);
    }
    let mut trial = Trial::default();
    // Until a turn shows the main thread to be the limit, nothing takes turns.
    let mut limited = false;
    loop {
        let arrangement = match settled {
            Some(arrangement) => arrangement,
            None if limited => trial.next(),
            None => Arrangement::Shared,
        };
        arrange(layout, arrangement);
        if settled.is_some() {
            std::thread::sleep(TURN);
            continue;
        }
        std::thread::sleep(SETTLE);
        let rate = watch(TURN - SETTLE);
        if limited {
            trial.turn(arrangement, rate);
        }
        limited = rate.is_some();
        settled = trial.verdict();
        if let Some(verdict) = settled {
            say(layout, verdict, Some(&trial));
            if let Some(saved) = &result {
                saved.write(verdict);
            }
        } else if trial.gains.len() >= MOST_PAIRS {
            eprintln!(
                "rosemary: a core for the main thread makes no clear difference; not reserved"
            );
            settled = Some(Arrangement::Shared);
        }
    }
}

fn say(layout: &Layout, arrangement: Arrangement, trial: Option<&Trial>) {
    let measured = trial.map_or(String::new(), |trial| {
        let percent = (trial.mean().exp() - 1.0) * 100.0;
        format!(
            " ({percent:+.1}% frame rate with it, {} comparisons)",
            trial.gains.len()
        )
    });
    match arrangement {
        Arrangement::Reserved => {
            eprintln!(
                "rosemary: processors {:?} are the main thread's{measured}",
                layout.main
            )
        }
        Arrangement::Shared => {
            eprintln!("rosemary: the main thread has no core of its own{measured}")
        }
    }
}

/// Frames a second over `time`, or `None` when the main thread was not what limited it.
fn watch(time: Duration) -> Option<f64> {
    let (began, frames, ran) = (Instant::now(), FRAMES.load(Ordering::Relaxed), main_ran()?);
    std::thread::sleep(time);
    let wall = began.elapsed();
    let frames = FRAMES.load(Ordering::Relaxed) - frames;
    let busy = main_ran()?.saturating_sub(ran).as_secs_f64() / wall.as_secs_f64();
    (frames > 0 && busy >= BUSY).then(|| frames as f64 / wall.as_secs_f64())
}

fn main_ran() -> Option<Duration> {
    let text = std::fs::read_to_string(task(std::process::id()).join("schedstat")).ok()?;
    Some(Duration::from_nanos(text.split(' ').next()?.parse().ok()?))
}

fn task(thread: u32) -> PathBuf {
    PathBuf::from(format!("/proc/self/task/{thread}"))
}

fn arrange(layout: &Layout, arrangement: Arrangement) {
    let main = std::process::id();
    let Ok(threads) = std::fs::read_dir("/proc/self/task") else {
        return;
    };
    for thread in threads
        .flatten()
        .filter_map(|at| at.file_name().to_str()?.parse::<u32>().ok())
    {
        let Some(current) = affinity(thread) else {
            continue;
        };
        // SAFETY: reads one thread's niceness; one that ended reads as an error, -1.
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, thread) };
        let target = layout.target(arrangement, thread == main, nice);
        if current != *target && layout.ours(&current) {
            confine(thread, target);
        }
    }
    // A main thread which chose an affinity itself is left where it is.
    let reserved =
        arrangement == Arrangement::Reserved && affinity(main).as_ref() == Some(&layout.all);
    RESERVED.store(reserved, Ordering::Release);
    crate::scout::set_active(reserved);
}

fn affinity(thread: u32) -> Option<Cpus> {
    // SAFETY: an all-zero set is an empty one.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is writable for the size given.
    if unsafe { libc::sched_getaffinity(thread as i32, size_of_val(&set), &mut set) } != 0 {
        return None;
    }
    // SAFETY: every index is below the set's size.
    Some(
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
            .collect(),
    )
}

pub(crate) fn confine(thread: u32, cpus: &Cpus) {
    // SAFETY: an all-zero set is an empty one.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &cpu in cpus.iter().filter(|&&cpu| cpu < libc::CPU_SETSIZE as usize) {
        // SAFETY: the index is below the set's size.
        unsafe { libc::CPU_SET(cpu, &mut set) };
    }
    // SAFETY: reads `set`; a thread that ended meanwhile is an error with no effect.
    unsafe { libc::sched_setaffinity(thread as i32, size_of_val(&set), &set) };
}

fn layout() -> Option<Layout> {
    let all = affinity(std::process::id())?;
    let mut cores: Vec<(Cpus, u64)> = Vec::new();
    for &cpu in &all {
        if cores.iter().any(|(core, _)| core.contains(&cpu)) {
            continue;
        }
        let at = PathBuf::from(format!("/sys/devices/system/cpu/cpu{cpu}"));
        let read = |name: &str| std::fs::read_to_string(at.join(name)).ok();
        let core: Cpus = read("topology/thread_siblings_list")
            .and_then(|list| parse_list(&list))
            .unwrap_or_else(|| [cpu].into());
        let speed = ["acpi_cppc/highest_perf", "cpufreq/cpuinfo_max_freq"]
            .iter()
            .find_map(|name| read(name)?.trim().parse().ok())
            .unwrap_or(0);
        cores.push((core.intersection(&all).copied().collect(), speed));
    }
    let spare = std::env::var("ROSEMARY_SPARE_CPUS")
        .ok()
        .and_then(|list| parse_list(&list));
    Layout::new(all, &cores, spare.unwrap_or_default())
}

/// The kernel's list format, `0-3,8`.
fn parse_list(list: &str) -> Option<Cpus> {
    let mut cpus = Cpus::new();
    for part in list.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (first.parse::<usize>().ok()?, last.parse::<usize>().ok()?);
        if first > last || last >= libc::CPU_SETSIZE as usize {
            return None;
        }
        cpus.extend(first..=last);
    }
    Some(cpus)
}

/// The verdict `ROSEMARY_MAIN_THREAD_CORE_RESULT` keeps for later starts on the same
/// processors.
struct Saved {
    path: Option<PathBuf>,
    key: String,
}

impl Saved {
    fn new(layout: &Layout) -> Self {
        let brand = starnix::system::cpu_brand();
        Self {
            path: std::env::var_os("ROSEMARY_MAIN_THREAD_CORE_RESULT").map(PathBuf::from),
            key: format!("{brand:?} {:?} {:?}", layout.all, layout.spare),
        }
    }

    fn read(&self) -> Option<Arrangement> {
        let text = std::fs::read_to_string(self.path.as_ref()?).ok()?;
        match text.strip_prefix(&self.key)?.trim() {
            "reserved" => Some(Arrangement::Reserved),
            "shared" => Some(Arrangement::Shared),
            _ => None,
        }
    }

    fn write(&self, verdict: Arrangement) {
        let Some(path) = &self.path else {
            return;
        };
        let word = match verdict {
            Arrangement::Reserved => "reserved",
            Arrangement::Shared => "shared",
        };
        if let Err(error) = std::fs::write(path, format!("{}\n{word}\n", self.key)) {
            eprintln!("rosemary: {}: {error}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpus(list: &str) -> Cpus {
        parse_list(list).unwrap()
    }

    fn hybrid() -> Layout {
        let cores: Vec<_> = ["0-1", "2-3", "4-5", "6-7"]
            .map(|core| (cpus(core), 59))
            .into();
        Layout::new(cpus("0-7"), &cores, cpus("8-11")).unwrap()
    }

    #[test]
    fn only_the_main_thread_may_use_its_core() {
        let layout = hybrid();
        assert_eq!(layout.main, cpus("6-7"));
        let on = |main, nice| layout.target(Arrangement::Reserved, main, nice).clone();
        assert_eq!(on(true, -5), cpus("0-7"));
        assert_eq!(on(false, 0), cpus("0-5"));
        assert_eq!(on(false, 5), cpus("0-5"));
        assert_eq!(on(false, BACKGROUND_NICE), cpus("8-11"));
        assert_eq!(*layout.target(Arrangement::Shared, false, 19), cpus("0-7"));
        assert!(!layout.ours(&cpus("3")));
    }

    #[test]
    fn the_fastest_core_is_taken_and_two_are_too_few() {
        let cores = [(cpus("0"), 4), (cpus("1"), 9), (cpus("2"), 4)];
        let layout = Layout::new(cpus("0-2"), &cores, Cpus::new()).unwrap();
        assert_eq!((layout.main, layout.spare), (cpus("1"), cpus("0,2")));
        assert!(Layout::new(cpus("0-1"), &cores[..2], Cpus::new()).is_none());
    }

    /// Runs a trial in a scene getting 1% heavier every turn, with uneven frame rates.
    fn tried(gain: f64) -> Trial {
        let mut trial = Trial::default();
        for turn in 0..2 * MOST_PAIRS {
            let arrangement = trial.next();
            let noise = [1.02, 0.97, 1.01, 0.99, 1.03, 0.98, 1.0][turn % 7];
            let mut rate = 100.0 * 0.99f64.powi(turn as i32) * noise;
            if arrangement == Arrangement::Reserved {
                rate *= gain;
            }
            trial.turn(arrangement, Some(rate));
            if trial.verdict().is_some() {
                break;
            }
        }
        trial
    }

    #[test]
    fn the_faster_arrangement_wins_and_equals_do_not() {
        assert_eq!(tried(1.10).verdict(), Some(Arrangement::Reserved));
        assert_eq!(tried(0.90).verdict(), Some(Arrangement::Shared));
        assert_eq!(tried(1.0).verdict(), None);
    }

    #[test]
    fn a_turn_the_main_thread_did_not_limit_drops_its_pair() {
        let mut trial = Trial::default();
        trial.turn(Arrangement::Shared, Some(60.0));
        trial.turn(Arrangement::Reserved, None);
        assert!(trial.gains.is_empty() && trial.first.is_none());
    }

    #[test]
    fn a_threads_own_affinity_is_kept_and_others_follow() {
        let Some(layout) = layout() else {
            return;
        };
        let (tell, told) = std::sync::mpsc::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let own = Cpus::from([*layout.all.first().unwrap()]);
        let worker = std::thread::spawn(move || {
            // SAFETY: returns the calling thread's id.
            tell.send(unsafe { libc::gettid() } as u32).unwrap();
            let _ = ended.recv();
        });
        let thread = told.recv().unwrap();
        arrange(&layout, Arrangement::Reserved);
        assert_eq!(affinity(thread).unwrap(), layout.others);
        arrange(&layout, Arrangement::Shared);
        assert_eq!(affinity(thread).unwrap(), layout.all);
        confine(thread, &own);
        arrange(&layout, Arrangement::Reserved);
        assert_eq!(affinity(thread).unwrap(), own);
        arrange(&layout, Arrangement::Shared);
        drop(end);
        worker.join().unwrap();
    }
}
