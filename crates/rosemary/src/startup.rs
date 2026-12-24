use crate::exec::Execution;
use crate::vm::VmError;

/// Run every initializer, in order.
pub fn run_initializers(exec: &dyn Execution) -> Result<usize, VmError> {
    crate::dyld::load_host_frameworks(exec.report());
    let (argc, argv, envp, apple) = exec.main_args();
    let mut ran = 0;
    // Reverse load order: see the module note.
    let images = &exec.report().images;
    let initializers: Vec<u64> = init_order(images)
        .into_iter()
        .flat_map(|at| images[at].initializers.iter().copied())
        .collect();
    exec.expect_calls(&initializers);
    for init in initializers {
        exec.call(init, &[argc, argv, envp, apple])?;
        ran += 1;
    }
    Ok(ran)
}

/// Store dyld's two entry points into each image's `__DATA,__dyld` section, as
/// the loader did before the program's first instruction; `crt1` of that era
/// calls through them.
/// dyld's order: every image after the images it depends on, starting from the
/// program; images nothing reaches follow in reverse load order.
fn init_order(images: &[machish::report::ImageReport]) -> Vec<usize> {
    fn visit(at: usize, images: &[machish::report::ImageReport], seen: &mut [bool], out: &mut Vec<usize>) {
        if std::mem::replace(&mut seen[at], true) {
            return;
        }
        for dependency in &images[at].dependencies {
            if let Some(next) = images.iter().position(|image| &image.name == dependency) {
                visit(next, images, seen, out);
            }
        }
        out.push(at);
    }
    let mut seen = vec![false; images.len()];
    let mut out = Vec::with_capacity(images.len());
    if !images.is_empty() {
        visit(0, images, &mut seen, &mut out);
    }
    out.extend((0..images.len()).rev().filter(|&at| !seen[at]));
    out
}

fn fill_dyld_sections(exec: &dyn Execution) {
    use darwin::bsd::{dyld_func_lookup, dyld_lazy_bind_helper};
    for addr in exec.report().images.iter().filter_map(|i| i.dyld_data) {
        let slot = addr as usize as *mut u64;
        // SAFETY: the section is part of a mapped, writable `__DATA` segment of
        // this process, and nothing of the guest has run yet.
        unsafe {
            slot.write_unaligned(dyld_lazy_bind_helper as *const () as usize as u64);
            slot.add(1)
                .write_unaligned(dyld_func_lookup as *const () as usize as u64);
        }
    }
}

/// dyld's `struct ProgramVars`, as a `crt1`-linked executable lays it out in
/// `__DATA,__program_vars`.
#[repr(C)]
struct ProgramVars {
    mh: *const std::ffi::c_void,
    nx_argc: *mut std::ffi::c_int,
    nx_argv: *mut *const *const std::ffi::c_char,
    environ: *mut *mut *mut std::ffi::c_char,
    progname: *mut *const std::ffi::c_char,
}

/// Fill the variables a `crt1`-linked executable defines for itself, as dyld
/// does before the first initializer: its `start` sets them only after every
/// initializer has run, and a library that binds `environ` flat - libswiftCore
/// does - finds the executable's.
fn fill_program_vars(exec: &dyn Execution) {
    let Some(addr) = exec.report().root().and_then(|root| root.program_vars) else {
        return;
    };
    let (argc, argv, _, _) = exec.main_args();
    let argv = argv as usize as *const *const std::ffi::c_char;
    // SAFETY: the section is part of the main executable's mapped, writable
    // `__DATA`, its pointers were slid with it, and each names a variable in
    // that same image. `argv` is the vector laid out on the guest's stack.
    unsafe {
        let vars = (addr as usize as *const ProgramVars).read_unaligned();
        *vars.nx_argc = argc as std::ffi::c_int;
        *vars.nx_argv = argv;
        darwin::env::adopt_program_variable(vars.environ);
        *vars.progname = match argc {
            0 => c"".as_ptr(),
            _ => progname(*argv),
        };
    }
}

/// libc's `__progname`: `argv[0]` past its last slash.
///
/// # Safety
///
/// `argv0` is a NUL-terminated string that lives as long as the process.
unsafe fn progname(argv0: *const std::ffi::c_char) -> *const std::ffi::c_char {
    let bytes = unsafe { std::ffi::CStr::from_ptr(argv0) }.to_bytes();
    let start = bytes.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    unsafe { argv0.add(start) }
}

/// Run initializers and then the entry point, returning `main`'s status.
pub fn run(exec: &dyn Execution) -> Result<i32, VmError> {
    tighten_timer_slack();
    reserve_descriptor_table();
    // Before anything the program can fault in, which is everything below. The
    // image map goes with it.
    crate::fault::install();
    crate::fault::note_images(exec.report());
    // Before any framework can ask a question about the main executable and get
    // an answer about this binary rather than the program's. See [`crate::compat`].
    #[cfg(target_os = "macos")]
    crate::compat::install();
    // Before the program's own code, because `SteamAPI_Init` asks the name
    // server for Steam and a service published after the question is not there.
    crate::steam::install();
    // Before the first initializer, which may read it: QtCore's do.
    #[cfg(not(target_os = "macos"))]
    if let Err(e) = darwin::commpage::install() {
        eprintln!("rosemary: no comm page: {e}");
    }
    say_image_map(exec);
    // Whatever this backend must do before any of the program's own code runs.
    exec.prepare()?;
    // Everything above is this runtime's own start-up, and a host library that
    // returns successfully is still entitled to leave `errno` wherever it likes:
    // the loader leaves `EPERM` here and `NSUserDefaults` leaves `EINVAL`. A real
    // process reaches its first initializer with a clean one, so the guest gets
    // a clean one - after this line every write to it is the guest's own.
    crate::thread::clear_errno();
    fill_dyld_sections(exec);
    fill_program_vars(exec);
    run_initializers(exec)?;
    let status = exec.enter_main()?;
    // `exit(main(...))`, as dyld's start does: the main thread's thread-local
    // terminators run before the process's `atexit` handlers.
    crate::tls::exit();
    Ok((status & 0xff) as i32)
}

/// Where each image ended up, under `ROSEMARY_TRACE_VM`.
///
/// Every guest address this runtime reports is slid by whatever `mmap` chose that run,
/// and a fault inside guest code is reported by a debugger - or by the guest's own
/// crash handler - as a bare number.
fn say_image_map(exec: &dyn Execution) {
    if !crate::shims::vmmap::tracing() {
        return;
    }
    for image in &exec.report().images {
        for seg in &image.segments {
            if seg.vmsize == 0 {
                continue;
            }
            eprintln!(
                "rosemary: image {:#x}..{:#x} {} {} (slide {:#x})",
                seg.vmaddr,
                seg.vmaddr.wrapping_add(seg.vmsize),
                seg.name,
                image.name.rsplit('/').next().unwrap_or(&image.name),
                image.slide,
            );
        }
    }
}

/// Run loop timers and timed waits are otherwise up to 50 us late.
fn tighten_timer_slack() {
    #[cfg(target_os = "linux")]
    {
        const ONE_NANOSECOND: libc::c_ulong = 1;
        // SAFETY: changes only this thread's slack, which its threads inherit.
        unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, ONE_NANOSECOND) };
    }
}

/// Grow the descriptor table to what a Darwin program may open, before there
/// are threads: Linux doubles it as descriptors are opened, and with threads
/// running the open that does it waits for every CPU, several milliseconds.
fn reserve_descriptor_table() {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        /// `OPEN_MAX` of Darwin's `<sys/syslimits.h>`.
        const DARWIN_OPEN_MAX: libc::rlim_t = 10240;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a live out pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
            return;
        }
        let last = limit.rlim_cur.min(DARWIN_OPEN_MAX).saturating_sub(1) as libc::c_int;
        let Ok(source) = std::fs::File::open("/dev/null") else {
            return;
        };
        // SAFETY: a live descriptor; the copy takes a free number and is
        // closed at once, which leaves the table grown.
        unsafe {
            let top = libc::fcntl(source.as_raw_fd(), libc::F_DUPFD_CLOEXEC, last);
            if top >= 0 {
                libc::close(top);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use machish::report::ImageReport;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_descriptor_table_holds_what_the_limit_allows() {
        super::reserve_descriptor_table();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a live out pointer.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) },
            0
        );
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        let size: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("FDSize:"))
            .and_then(|size| size.trim().parse().ok())
            .expect("FDSize");
        assert!(size >= limit.rlim_cur.min(10240), "{size}");
    }

    fn image(name: &str, dependencies: &[&str]) -> ImageReport {
        ImageReport {
            name: name.into(),
            dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn dependencies_initialize_before_their_dependents() {
        // Loaded breadth-first: libc++abi after libSystem, which both need.
        let images = [
            image("main", &["libc++", "libSystem"]),
            image("libc++", &["libc++abi", "libSystem"]),
            image("libSystem", &["libpthread"]),
            image("libc++abi", &["libSystem"]),
            image("libpthread", &["libSystem"]),
            image("stray", &[]),
        ];
        assert_eq!(super::init_order(&images), [4, 2, 3, 1, 0, 5]);
    }
}
