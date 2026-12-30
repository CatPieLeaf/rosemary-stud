//! `ROSEMARY_HEALTH_LOG=1`: how the program is doing, for a launcher's log.
//!
//! Once a minute, one line with the frame rate and what may be limiting it.
//! A line when a window, the display or who has the pointer changes, at most
//! one a second for each. Input is only counted: no key, text or name is kept.
//! When the program stops answering or drawing, what each of its threads is
//! waiting in, and a line when it goes on. Everything is read from `/proc`:
//! no thread is stopped or signalled for it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::read_to_string;
use std::os::unix::fs::FileExt as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_secs(1);
const LINE_EVERY: Duration = Duration::from_secs(60);
/// When desktops call a window unresponsive, and doubled for each report after
/// the first, so that two of them tell a wait from slow progress.
const UNRESPONSIVE: Duration = Duration::from_secs(5);
/// How much of a stack is searched for callers, and how many are named.
const STACK_BYTES: usize = 16 << 10;
const CALLERS: usize = 16;

/// The last frame, in nanoseconds since the first, the longest time between two
/// since the last line, and how many there were.
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static LONGEST_GAP: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static FIRST: OnceLock<Option<Instant>> = OnceLock::new();

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ROSEMARY_HEALTH_LOG").as_deref() == Ok("1"))
}

/// What each thing last noted is, and whether that was logged.
static NOTES: Mutex<BTreeMap<String, (String, bool)>> = Mutex::new(BTreeMap::new());

/// `what` is now `state`: logged at the next tick, if it is news by then.
pub fn note(what: String, state: String) {
    if !enabled() {
        return;
    }
    let mut notes = NOTES.lock().expect("health notes");
    if notes.get(&what).is_none_or(|(known, _)| *known != state) {
        notes.insert(what, (state, false));
    }
}

fn log_notes() {
    let mut fresh = Vec::new();
    for (what, (state, logged)) in NOTES.lock().expect("health notes").iter_mut() {
        if !std::mem::replace(logged, true) {
            fresh.push(format!("rosemary: health: {what}: {state}\n"));
        }
    }
    if !fresh.is_empty() {
        eprint!("{}", fresh.concat());
    }
}

/// The video memory in use and the most the driver will give, in bytes.
type VideoMemory = Box<dyn Fn() -> (u64, u64) + Send + Sync>;
static VIDEO_MEMORY: OnceLock<VideoMemory> = OnceLock::new();

pub fn video_memory_from(source: impl Fn() -> (u64, u64) + Send + Sync + 'static) {
    if enabled() {
        let _ = VIDEO_MEMORY.set(Box::new(source));
    }
}

static MOUSE_EVENTS: AtomicU64 = AtomicU64::new(0);
static KEY_EVENTS: AtomicU64 = AtomicU64::new(0);

/// An event the desktop sent, before the program sees it.
pub(crate) fn event(event: &sdl3::video::Event) {
    use sdl3::video::{self, Event, flags};
    let window = match event {
        Event::MouseMotion { .. } | Event::MouseButton { .. } | Event::MouseWheel { .. } => {
            MOUSE_EVENTS.fetch_add(1, Relaxed);
            return;
        }
        Event::Key { .. } => {
            KEY_EVENTS.fetch_add(1, Relaxed);
            return;
        }
        _ if !enabled() => return,
        Event::Quit => {
            eprintln!("rosemary: health: the desktop asked the program to quit");
            return;
        }
        Event::WindowClosed { window } => {
            eprintln!("rosemary: health: window {window} was asked to close");
            return;
        }
        Event::WindowResized { window, .. }
        | Event::WindowState { window }
        | Event::WindowFocus { window, .. }
        | Event::WindowDisplayChanged { window }
        | Event::WindowBackingChanged { window } => *window,
        _ => return,
    };
    let handle = video::window_from_id(window);
    if handle.is_null() {
        return;
    }
    // Menus and tooltips come and go too often to say.
    let shown = video::window_flags(handle);
    if shown & (flags::TOOLTIP | flags::POPUP_MENU) != 0 {
        return;
    }
    let mut state = String::new();
    if let (Some((width, height)), Some((wide, high))) = (
        video::window_size(handle),
        video::window_size_in_pixels(handle),
    ) {
        let _ = write!(state, "{width}x{height} ({wide}x{high} pixels)");
    }
    for (flag, name) in [
        (flags::FULLSCREEN, "full screen"),
        (flags::HIDDEN, "hidden"),
        (flags::MINIMIZED, "minimised"),
        (flags::MAXIMIZED, "maximised"),
        (flags::INPUT_FOCUS, "focused"),
        (flags::MOUSE_RELATIVE, "holds the mouse"),
    ] {
        if shown & flag != 0 {
            let _ = write!(state, ", {name}");
        }
    }
    note(format!("window {window}"), state);
}

/// The program takes its next frame. The first starts the log, so that only a process
/// which draws has one.
pub fn frame() {
    let first = FIRST.get_or_init(|| {
        if !enabled() {
            return None;
        }
        std::thread::Builder::new()
            .name("rosemary-health".into())
            .spawn(watch)
            .ok()
            .map(|_| Instant::now())
    });
    if let Some(first) = first {
        FRAMES.fetch_add(1, Relaxed);
        let now = first.elapsed().as_nanos() as u64;
        LONGEST_GAP.fetch_max(now.saturating_sub(LAST_FRAME.swap(now, Relaxed)), Relaxed);
    }
}

/// When a counter last moved.
struct Progress {
    seen: u64,
    at: Instant,
}

impl Progress {
    fn new(seen: u64) -> Self {
        let at = Instant::now();
        Self { seen, at }
    }

    /// How long the counter has stood still.
    fn quiet(&mut self, now: u64) -> Duration {
        if now != self.seen {
            *self = Self::new(now);
        }
        self.at.elapsed()
    }
}

fn watch() {
    let main = std::process::id();
    let mut pumped = Progress::new(crate::event::pumps());
    let mut drawn = Progress::new(FRAMES.load(Relaxed));
    let mut next_report = UNRESPONSIVE;
    let mut stopped = Duration::ZERO;
    let mut minute = Minute::new(main);
    loop {
        std::thread::sleep(TICK);
        minute.tick();
        log_notes();
        let pump_quiet = pumped.quiet(crate::event::pumps());
        let draw_quiet = drawn.quiet(FRAMES.load(Relaxed));
        // Without focus a program may draw nothing, hidden or minimised.
        let draw_quiet = match crate::event::has_focus() {
            true => draw_quiet,
            false => Duration::ZERO,
        };
        let quiet = pump_quiet.max(draw_quiet);
        if quiet >= next_report {
            let what = match pump_quiet >= UNRESPONSIVE {
                true => "its main thread has not come back for events",
                false => "it answers, but has drawn nothing",
            };
            eprint!(
                "rosemary: health: not responding: {what} for {} s\n{}",
                quiet.as_secs(),
                threads(main)
            );
            next_report = quiet * 2;
            stopped = quiet;
        } else if quiet < UNRESPONSIVE && !stopped.is_zero() {
            eprintln!(
                "rosemary: health: responding again, after more than {} s",
                stopped.as_secs()
            );
            next_report = UNRESPONSIVE;
            stopped = Duration::ZERO;
        }
        if minute.at.elapsed() >= LINE_EVERY {
            eprintln!("rosemary: health: {}", minute.line());
            minute = Minute::new(main);
        }
    }
}

/// `/proc/<pid>/task/<tid>/schedstat`: nanoseconds run, and nanoseconds ready
/// to run while no processor was free.
fn scheduled(task: &str) -> (u64, u64) {
    let text = read_to_string(format!("{task}/schedstat")).unwrap_or_default();
    let mut fields = text.split_whitespace().map(|f| f.parse().unwrap_or(0));
    (fields.next().unwrap_or(0), fields.next().unwrap_or(0))
}

/// The process's processor time, in nanoseconds.
fn process_time() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is writable.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Nanoseconds the GPU's busiest engine worked for this process, from the
/// kernel drivers that count them.
fn gpu_time() -> Option<u64> {
    let mut clients: HashMap<String, HashMap<String, u64>> = HashMap::new();
    for entry in std::fs::read_dir("/proc/self/fdinfo").ok()?.flatten() {
        let text = read_to_string(entry.path()).unwrap_or_default();
        let Some(client) = field(&text, "drm-client-id:") else {
            continue;
        };
        // Every descriptor of one client says the same.
        let engines = clients.entry(client.to_string()).or_default();
        for line in text.lines().filter(|l| l.starts_with("drm-engine-")) {
            let mut words = line.split_whitespace();
            if let (Some(name), Some(Ok(busy)), Some("ns")) =
                (words.next(), words.next().map(str::parse), words.next())
            {
                engines.insert(name.to_string(), busy);
            }
        }
    }
    let mut engines: HashMap<String, u64> = HashMap::new();
    for (name, busy) in clients.into_values().flatten() {
        *engines.entry(name).or_default() += busy;
    }
    // Nothing counted: the frames are drawn by a driver that does not say.
    engines.into_values().max().filter(|&busy| busy > 0)
}

/// The first word after `name`.
fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let line = text.lines().find_map(|l| l.strip_prefix(name))?;
    line.split_whitespace().next()
}

fn kilobytes(text: &str, name: &str) -> f64 {
    field(text, name)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// Mouse events, key events, changes of who has the pointer, and how many of
/// those the desktop refused.
fn input() -> [u64; 4] {
    let (locks, refused) = sdl3::video::relative_mouse_changes();
    [
        MOUSE_EVENTS.load(Relaxed),
        KEY_EVENTS.load(Relaxed),
        locks,
        refused + sdl3::pointer::missed_warps(),
    ]
}

/// What one line is counted from.
struct Minute {
    at: Instant,
    main: String,
    frames: u64,
    last_frames: u64,
    slowest: u64,
    scheduled: (u64, u64),
    process: u64,
    gpu: Option<u64>,
    input: [u64; 4],
    clock: Vec<u64>,
}

impl Minute {
    fn new(main: u32) -> Self {
        let main = format!("/proc/self/task/{main}");
        LONGEST_GAP.store(0, Relaxed);
        let frames = FRAMES.load(Relaxed);
        Self {
            at: Instant::now(),
            frames,
            last_frames: frames,
            slowest: u64::MAX,
            scheduled: scheduled(&main),
            process: process_time(),
            gpu: gpu_time(),
            input: input(),
            clock: Vec::new(),
            main,
        }
    }

    fn tick(&mut self) {
        let frames = FRAMES.load(Relaxed);
        self.slowest = self.slowest.min(frames - self.last_frames);
        self.last_frames = frames;
        // The clock of the processor the main thread is on.
        let stat = read_to_string(format!("{}/stat", self.main)).unwrap_or_default();
        let cpu = stat.rsplit(") ").next().and_then(|s| s.split(' ').nth(36));
        let clock = cpu.and_then(|cpu| {
            let of = |what| {
                read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/{what}"))
                    .ok()?
                    .trim()
                    .parse::<u64>()
                    .ok()
            };
            Some(of("scaling_cur_freq")? * 100 / of("cpuinfo_max_freq")?.max(1))
        });
        self.clock.extend(clock);
    }

    fn line(&self) -> String {
        let nanos = self.at.elapsed().as_nanos() as f64;
        let share = |now: u64, then: u64| now.saturating_sub(then) as f64 * 100.0 / nanos;
        let frames = FRAMES.load(Relaxed) - self.frames;
        let (ran, waited) = scheduled(&self.main);
        let mut line = format!(
            "{:.0} fps, slowest second {}, longest pause {} ms; main thread {:.0}% busy, \
             {:.0}% waiting for a processor; process {:.0}%",
            frames as f64 * 1e9 / nanos,
            self.slowest,
            LONGEST_GAP.load(Relaxed) / 1_000_000,
            share(ran, self.scheduled.0),
            share(waited, self.scheduled.1),
            share(process_time(), self.process),
        );
        if !self.clock.is_empty() {
            let mean = self.clock.iter().sum::<u64>() / self.clock.len() as u64;
            let _ = write!(line, "; clock {mean}% of its highest");
        }
        if let (Some(now), Some(then)) = (gpu_time(), self.gpu) {
            let _ = write!(line, "; GPU {:.0}%", share(now, then));
        }
        if let Some(memory) = VIDEO_MEMORY.get() {
            let (used, most) = memory();
            let _ = write!(
                line,
                "; video memory {:.1} of {:.1} GB",
                used as f64 / 1e9,
                most as f64 / 1e9
            );
        }
        let now = input();
        let [mouse, keys, locks, refused] = std::array::from_fn(|i| now[i] - self.input[i]);
        let _ = write!(
            line,
            "; {mouse} mouse and {keys} key events, mouse lock changed {locks} times, {refused} refused"
        );
        let status = read_to_string("/proc/self/status").unwrap_or_default();
        let system = read_to_string("/proc/meminfo").unwrap_or_default();
        let _ = write!(
            line,
            "; memory {:.1} GB, {:.1} GB swapped out, {:.1} GB free",
            kilobytes(&status, "VmRSS:") / 1e6,
            kilobytes(&status, "VmSwap:") / 1e6,
            kilobytes(&system, "MemAvailable:") / 1e6,
        );
        // Shares of the last minute in which something on the system waited.
        for what in ["cpu", "memory", "io"] {
            let text = read_to_string(format!("/proc/pressure/{what}")).unwrap_or_default();
            if let Some(some) = text
                .split_whitespace()
                .find_map(|w| w.strip_prefix("avg60="))
            {
                let _ = write!(line, "; {what} pressure {some}%");
            }
        }
        line
    }
}

/// An executable part of the address space.
struct Code {
    start: u64,
    end: u64,
    offset: u64,
    /// The file's name, without its folders; empty where there is none.
    file: String,
}

fn code() -> Vec<Code> {
    let maps = read_to_string("/proc/self/maps").unwrap_or_default();
    maps.lines().filter_map(parse_code).collect()
}

fn parse_code(line: &str) -> Option<Code> {
    let hex = |s| u64::from_str_radix(s, 16).ok();
    let mut words = line.split_whitespace();
    let (start, end) = words.next()?.split_once('-')?;
    if !words.next()?.contains('x') {
        return None;
    }
    let offset = hex(words.next()?)?;
    let path = words.skip(2).collect::<Vec<_>>().join(" ");
    let file = path.rsplit('/').next().unwrap_or_default().to_string();
    Some(Code {
        start: hex(start)?,
        end: hex(end)?,
        offset,
        file,
    })
}

/// `address` as a file and an offset in it, where it is in code.
fn place(code: &[Code], address: u64) -> Option<String> {
    let at = code.iter().find(|c| (c.start..c.end).contains(&address))?;
    Some(match at.file.is_empty() {
        true => format!("{address:#x}"),
        false => format!("{}+{:#x}", at.file, address - at.start + at.offset),
    })
}

/// Whether the seven bytes before an address end in a call instruction, which
/// tells a return address from any other number on a stack.
pub fn follows_call(before: &[u8; 7]) -> bool {
    // `call rel32`, and `call r/m64` in each length it has.
    before[2] == 0xe8
        || [5, 4, 3, 1, 0]
            .iter()
            .any(|&at| before[at] == 0xff && before[at + 1] >> 3 & 7 == 2)
}

/// Each thread's state, what it waits in, and its likely callers, innermost
/// first. Threads that say the same share a line; the main one is first.
fn threads(main: u32) -> String {
    let code = code();
    let memory = std::fs::File::open("/proc/self/mem").ok();
    let mut same: BTreeMap<(bool, String), Vec<String>> = BTreeMap::new();
    // SAFETY: takes nothing and cannot fail.
    let own = unsafe { libc::gettid() } as u32;
    for entry in std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some(thread) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if thread == own {
            continue;
        }
        let read = |what: &str| {
            read_to_string(entry.path().join(what))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let stat = read("stat");
        let mut text = stat
            .rsplit(") ")
            .next()
            .unwrap_or_default()
            .chars()
            .take(1)
            .collect::<String>();
        let _ = write!(text, " {}", read("wchan"));
        // Blocked: the call's number, its arguments, the stack pointer and the
        // program counter. A running thread says only that it runs.
        let call = read("syscall");
        let words: Vec<&str> = call.split(' ').collect();
        let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let _ = write!(text, " call {}", words[0]);
        if let ([.., stack, counter], Some(memory)) = (&words[..], &memory)
            && let (Some(stack), Some(counter)) = (hex(stack), hex(counter))
        {
            let mut callers: Vec<String> = place(&code, counter).into_iter().collect();
            let mut bytes = vec![0; STACK_BYTES];
            let got = memory.read_at(&mut bytes, stack).unwrap_or(0);
            for word in bytes[..got].as_chunks::<8>().0 {
                let address = u64::from_le_bytes(*word);
                let mut before = [0; 7];
                if callers.len() < CALLERS
                    && let Some(place) = place(&code, address)
                    && memory.read_exact_at(&mut before, address - 7).is_ok()
                    && follows_call(&before)
                {
                    callers.push(place);
                }
            }
            let _ = write!(text, ": {}", callers.join(" < "));
        }
        same.entry((thread != main, text))
            .or_default()
            .push(read("comm"));
    }
    let mut out = String::new();
    for ((_, text), mut names) in same {
        let count = names.len();
        names.sort();
        names.dedup();
        let _ = writeln!(
            out,
            "rosemary: health:   {count}x {} {text}",
            names.join(",")
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_thread_is_named_with_its_callers() {
        let (send, receive) = std::sync::mpsc::channel::<()>();
        let waiting = std::thread::Builder::new()
            .name("waits-here".into())
            .spawn(move || receive.recv())
            .unwrap();
        let deadline = Instant::now() + UNRESPONSIVE;
        let line = loop {
            let text = threads(std::process::id());
            let line = text
                .lines()
                .find(|l| l.contains("waits-here") && l.contains(" < "));
            if let Some(line) = line {
                break line.to_string();
            }
            assert!(Instant::now() < deadline, "{text}");
            std::thread::sleep(Duration::from_millis(1));
        };
        drop(send);
        let _ = waiting.join();
        assert!(line.contains(" S ") && line.contains("+0x"), "{line}");
    }

    #[test]
    fn a_call_is_told_from_other_bytes() {
        assert!(follows_call(&[0, 0, 0xe8, 1, 2, 3, 4]));
        assert!(follows_call(&[0, 0, 0, 0, 0, 0xff, 0xd0]));
        assert!(!follows_call(&[0x90; 7]));
    }

    #[test]
    fn a_minute_says_what_it_measured() {
        let mut minute = Minute::new(std::process::id());
        minute.tick();
        let line = minute.line();
        assert!(
            line.contains(" fps, slowest second 0") && line.contains("GB free"),
            "{line}"
        );
    }
}
