#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::sync::OnceLock;

use objc::object::Id;

use crate::compositor::{Composition, Compositor};
use crate::wpe::{self, Api, Ptr};

pub struct Engine {
    pub api: &'static Api,
    /// Where WPE's views are shown: every view's pictures and input go
    /// through it.
    pub compositor: Compositor,
    /// The `WPEDisplay` on the compositor that every view is made on.
    pub display: usize,
    /// The `WebKitNetworkSession` every view shares, as every `WKWebView` with
    /// the default data store shares one cookie jar.
    pub session: usize,
    thread: u32,
}

static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();

/// The engine, started on first use; `None` where WPE WebKit is missing or
/// cannot open a display, or on a thread other than the one it runs on.
pub fn get() -> Option<&'static Engine> {
    let engine = ENGINE.get_or_init(|| {
        let started = start();
        if let Err(why) = &started {
            eprintln!("rosemary: webkit: web views will have no content: {why}");
        }
        started
    });
    let engine = engine.as_ref().ok()?;
    if engine.thread != darwin::pthread::id() {
        warn_once("a web view was used off the thread WPE WebKit runs on; ignored");
        return None;
    }
    Some(engine)
}

/// The engine if something has already started it, without starting it.
fn running() -> Option<&'static Engine> {
    let engine = ENGINE.get()?.as_ref().ok()?;
    (engine.thread == darwin::pthread::id()).then_some(engine)
}

fn start() -> Result<Engine, String> {
    if std::env::var_os("ROSEMARY_WEBKIT").is_some_and(|value| value == "0") {
        return Err("disabled by ROSEMARY_WEBKIT=0".to_string());
    }
    let api = wpe::api()?;
    if let Some(missing) = wpe::missing_program(api) {
        return Err(format!("WPE WebKit needs {missing}, which is not there"));
    }
    // WebKit names its sandboxed processes after the program; Flatpak's portal only accepts the app id.
    if let Some(app_id) = std::env::var_os("FLATPAK_ID") {
        let app_id = wpe::c_string(&app_id.to_string_lossy());
        // SAFETY: GLib copies the name.
        unsafe { (api.g_set_prgname)(app_id.as_ptr()) };
    }
    let composition = match std::env::var("ROSEMARY_WEBKIT_GPU").as_deref() {
        Ok("0") => Composition::Cpu,
        _ => Composition::Gpu(appkit::backing::importer()),
    };
    let compositor = Compositor::start(wake, composition)?;
    // WPE's display is the compositor, never the host's.
    let socket = wpe::c_string(&compositor.socket.to_string_lossy());
    // SAFETY: a new display, and the compositor's socket path, which it copies.
    // A CPU compositor takes only shared-memory frames, which WPE sends only when it has
    // no DRM device; LIBGL_ALWAYS_SOFTWARE is its one switch for that, read once.
    let software = (!compositor.gpu).then(|| std::env::var_os(SOFTWARE_RENDERING));
    if software.is_some() {
        unsafe { std::env::set_var(SOFTWARE_RENDERING, "1") };
    }
    let display = unsafe { (api.wpe_display_wayland_new)() };
    let mut error = std::ptr::null_mut();
    let connected =
        unsafe { (api.wpe_display_wayland_connect)(display, socket.as_ptr(), &mut error) } != 0;
    if let Some(previous) = software {
        unsafe { (api.wpe_display_get_drm_device)(display) };
        match previous {
            Some(value) => unsafe { std::env::set_var(SOFTWARE_RENDERING, value) },
            None => unsafe { std::env::remove_var(SOFTWARE_RENDERING) },
        }
    }
    // SAFETY: the error the call above may have set.
    if let Some((_, why)) = unsafe { wpe::take_error(api, error) } {
        return Err(format!("WPE could not connect to the web view compositor: {why}"));
    }
    if !connected {
        return Err("WPE could not connect to the web view compositor".to_string());
    }
    let identifier = foundation::bundle::main()
        .and_then(|bundle| bundle.identifier())
        .unwrap_or("rosemary")
        .to_string();
    let home = foundation::host_home_directory();
    let data = home.join("Library/WebKit").join(&identifier);
    let cache = home.join("Library/Caches").join(&identifier).join("WebKit");
    let data = wpe::c_string(&data.to_string_lossy());
    let cache = wpe::c_string(&cache.to_string_lossy());
    // SAFETY: two NUL-terminated paths, which the session copies.
    let session = unsafe { (api.webkit_network_session_new)(data.as_ptr(), cache.as_ptr()) };
    if session.is_null() {
        return Err("WPE WebKit made no network session".to_string());
    }
    let context = unsafe { (api.webkit_web_context_get_default)() };
    for path in DRIVER_REGISTRIES {
        let path = wpe::c_string(path);
        unsafe { (api.webkit_web_context_add_path_to_sandbox)(context, path.as_ptr(), 1) };
    }
    appkit::event::add_pump_hook(pump);
    Ok(Engine {
        api,
        compositor,
        display: display as usize,
        session: session as usize,
        thread: darwin::pthread::id(),
    })
}

/// WebKit and GTK can both probe graphics drivers on a small app fiber.
pub(crate) fn with_large_stack<T>(f: impl FnOnce() -> T) -> std::io::Result<T> {
    // musl lacks the ucontext functions needed to switch stacks.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if !pthread_stack_has_room() {
        return with_stack(f);
    }
    Ok(f())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
/// Match the host main thread's usual stack allowance.
const HOST_STACK_SIZE: usize = 8 * 1024 * 1024;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackMapping {
    base: *mut libc::c_void,
    len: usize,
    stack: *mut libc::c_void,
    stack_len: usize,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl StackMapping {
    fn new() -> std::io::Result<Self> {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let guard = page as usize;
        let stack_len = HOST_STACK_SIZE.next_multiple_of(guard);
        let len = guard + stack_len;
        // SAFETY: an anonymous reservation owned by this value.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the stack is the writable part of our reservation.
        // The lower page remains guarded.
        let stack = unsafe { base.cast::<u8>().add(guard).cast() };
        if unsafe { libc::mprotect(stack, stack_len, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
            let error = std::io::Error::last_os_error();
            unsafe { libc::munmap(base, len) };
            return Err(error);
        }
        Ok(Self {
            base,
            len,
            stack,
            stack_len,
        })
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Drop for StackMapping {
    fn drop(&mut self) {
        // SAFETY: this value owns the mapping.
        unsafe { libc::munmap(self.base, self.len) };
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackTask {
    invoke: unsafe fn(*mut libc::c_void),
    context: *mut libc::c_void,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
thread_local! {
    static STACK_TASK: Cell<*mut StackTask> = const { Cell::new(std::ptr::null_mut()) };
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
extern "C" fn run_stack_task() {
    let task = STACK_TASK.with(Cell::get);
    if task.is_null() {
        std::process::abort();
    }
    // SAFETY: `with_stack` publishes a live task until this context returns.
    unsafe { ((*task).invoke)((*task).context) };
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackCall<'a, T> {
    f: Option<Box<dyn FnOnce() -> T + 'a>>,
    result: std::mem::MaybeUninit<Result<T, Box<dyn std::any::Any + Send>>>,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe fn invoke_stack_call<T>(context: *mut libc::c_void) {
    // SAFETY: `context` points to the live `StackCall` in `with_stack`.
    let call = unsafe { &mut *context.cast::<StackCall<'_, T>>() };
    let f = call.f.take().expect("stack task runs once");
    call.result
        .write(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn with_stack<T>(f: impl FnOnce() -> T) -> std::io::Result<T> {
    use std::mem::MaybeUninit;

    let stack = StackMapping::new()?;
    let mut caller = MaybeUninit::<libc::ucontext_t>::zeroed();
    let mut callee = MaybeUninit::<libc::ucontext_t>::zeroed();
    // SAFETY: `getcontext` initializes the context used as the new stack's template.
    if unsafe { libc::getcontext(callee.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: initialized above; the stack mapping and caller context outlive the switch.
    unsafe {
        let callee = callee.assume_init_mut();
        callee.uc_stack.ss_sp = stack.stack;
        callee.uc_stack.ss_size = stack.stack_len;
        callee.uc_stack.ss_flags = 0;
        callee.uc_link = caller.as_mut_ptr();
        libc::makecontext(callee, run_stack_task, 0);
    }

    let mut call: StackCall<'_, T> = StackCall {
        f: Some(Box::new(f)),
        result: MaybeUninit::uninit(),
    };
    let mut task = StackTask {
        invoke: invoke_stack_call::<T>,
        context: (&mut call as *mut StackCall<'_, T>).cast(),
    };
    let previous = STACK_TASK.with(|active| active.replace(&mut task));
    // SAFETY: `caller` is filled before `callee` returns through `uc_link`.
    let result = unsafe { libc::swapcontext(caller.as_mut_ptr(), callee.as_ptr()) };
    STACK_TASK.with(|active| active.set(previous));
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the task returned through `uc_link`, after writing its result.
    match unsafe { call.result.assume_init_read() } {
        Ok(value) => Ok(value),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn pthread_stack_has_room() -> bool {
    use std::mem::MaybeUninit;

    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `pthread_getattr_np` initializes `attr` on success.
    if unsafe { libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: the successful call above initialized it.
    let mut attr = unsafe { attr.assume_init() };
    let (mut base, mut size) = (std::ptr::null_mut(), 0);
    // SAFETY: `attr` is initialized and both out-pointers are valid.
    let result = unsafe { libc::pthread_attr_getstack(&attr, &mut base, &mut size) };
    // SAFETY: `attr` was initialized by `pthread_getattr_np` and is no longer used.
    unsafe { libc::pthread_attr_destroy(&mut attr) };
    if result != 0 {
        return false;
    }
    let base = base as usize;
    let Some(end) = base.checked_add(size) else {
        return false;
    };
    let marker = 0u8;
    let here = std::ptr::addr_of!(marker) as usize;
    (base..end).contains(&here) && here - base >= HOST_STACK_SIZE
}

/// Get the main thread to the pump, from the compositor's thread.
const SOFTWARE_RENDERING: &str = "LIBGL_ALWAYS_SOFTWARE";

/// Where the host's EGL driver (glvnd) and its GBM platform are registered. The web
/// process's sandbox reaches them only through `/usr/share`, which a relocated WPE (an
/// AppImage's) replaces with its own; without them NVIDIA's driver is never loaded.
const DRIVER_REGISTRIES: [&str; 2] = ["/usr/share/glvnd", "/usr/share/egl"];

/// Gives `LIBGL_ALWAYS_SOFTWARE` a value meaning off (WPE and Mesa both read "0" so), so
/// `start` only ever replaces a value. Adding a variable while other threads read the
/// environment can free the array under them (glibc before 2.41). Call before any thread.
pub fn reserve_environment() {
    if std::env::var_os(SOFTWARE_RENDERING).is_none() {
        // SAFETY: the process has one thread.
        unsafe { std::env::set_var(SOFTWARE_RENDERING, "0") };
    }
}

fn wake() {
    corefoundation::runloop::main().wake();
}

pub fn warn_once(message: &str) {
    static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if !warned.iter().any(|seen| seen == message) {
        eprintln!("rosemary: webkit: {message}");
        warned.push(message.to_string());
    }
}

pub fn tracing() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("ROSEMARY_TRACE_WEBKIT").is_some())
}

thread_local! {
    static DEFERRED: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Run `work` at the next turn of the pump.
///
/// For a completion handler WebKit calls asynchronously: calling one before
/// the method that took it has returned is a reentrancy its caller does not
/// expect.
pub fn defer(work: impl FnOnce() + 'static) {
    DEFERRED.with(|deferred| deferred.borrow_mut().push(Box::new(work)));
}

fn pump() {
    let Some(engine) = running() else {
        return;
    };
    let pool = objc::arc::pool_push();
    // Bounded, as `drain_main` is: a context that always has work would
    // otherwise keep the run loop from ever getting back to input and drawing.
    for _ in 0..64 {
        // SAFETY: the default context, iterated on the thread WPE runs on.
        if unsafe { (engine.api.g_main_context_iteration)(std::ptr::null_mut(), 0) } == 0 {
            break;
        }
    }
    let work = DEFERRED.with(|deferred| std::mem::take(&mut *deferred.borrow_mut()));
    for item in work {
        item();
    }
    crate::web_view::tick(engine);
    watch_glib(engine.api);
    restore_guest_gl();
    objc::arc::pool_pop(pool);
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod stack_tests {
    use super::*;

    #[inline(never)]
    fn stack_marker() -> usize {
        let marker = 0u8;
        std::ptr::addr_of!(marker) as usize
    }

    #[test]
    fn stack_switch_uses_the_same_thread_and_restores_the_caller() {
        let thread = unsafe { libc::pthread_self() };
        let caller_stack = stack_marker();
        let result = with_stack(|| {
            assert_eq!(unsafe { libc::pthread_self() }, thread);
            assert_ne!(stack_marker(), caller_stack);
            42
        })
        .expect("switch stack");
        assert_eq!(result, 42);
        assert_eq!(stack_marker(), caller_stack);
    }

    #[test]
    fn stack_switch_resumes_panics_on_the_callers_stack() {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_stack::<()>(|| panic!("test panic")).expect("switch stack");
        }));
        assert!(panic.is_err());
    }

    #[test]
    fn large_stack_switches_again_when_called_from_a_fiber() {
        let caller = unsafe { libc::pthread_self() };
        let result = with_stack(|| {
            let outer = stack_marker();
            with_large_stack(|| {
                assert_ne!(stack_marker(), outer);
                assert_eq!(unsafe { libc::pthread_self() }, caller);
                42
            })
            .expect("switch to a larger stack")
        })
        .expect("switch to a fiber");
        assert_eq!(result, 42);
    }

    #[test]
    fn large_stack_switches_from_a_small_pthread_stack() {
        let thread = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let caller = unsafe { libc::pthread_self() };
                let outer = stack_marker();
                with_large_stack(|| {
                    assert_ne!(stack_marker(), outer);
                    assert_eq!(unsafe { libc::pthread_self() }, caller);
                })
                .expect("switch to a larger stack");
                assert_eq!(stack_marker(), outer);
            })
            .expect("start a small-stack thread");
        thread.join().expect("small-stack thread");
    }
}

/// WebKit's side in this process (its web process's messages, network replies, the web view
/// compositor's frame callbacks) runs on GLib's default context, which only turns when the
/// client pumps its events. An idle client sleeps a slice between pumps, and every web frame
/// crosses the context twice, so each waited for those slices. What the context waits on is
/// handed to a watcher thread, which wakes the client's run loop as soon as any of it is ready.
///
/// Only `g_main_context_query`, never `g_main_context_prepare`: a source's prepare can start
/// something its check has to finish (WPE's Wayland source registers as a reader of its display,
/// and libwayland then waits for that reader before anyone else may read), and a prepare with no
/// check after it left the next roundtrip waiting forever. The query reports the descriptors and
/// the timeout the last iteration's own prepare worked out, and arms GLib's wakeup descriptor for
/// work added from other threads.
fn watch_glib(api: &wpe::Api) {
    let context = unsafe { (api.g_main_context_default)() };
    if context.is_null() || unsafe { (api.g_main_context_acquire)(context) } == 0 {
        return;
    }
    let priority = c_int::MAX;
    let mut timeout: c_int = -1;
    let empty = libc::pollfd { fd: -1, events: 0, revents: 0 };
    let mut fds = vec![empty; 16];
    loop {
        let wanted = unsafe {
            (api.g_main_context_query)(context, priority, &mut timeout, fds.as_mut_ptr(), fds.len() as c_int)
        };
        let wanted = usize::try_from(wanted).unwrap_or(0);
        if wanted <= fds.len() {
            fds.truncate(wanted);
            break;
        }
        fds.resize(wanted, empty);
    }
    unsafe { (api.g_main_context_release)(context) };
    glib_watcher::watch(fds, timeout);
}

#[cfg(target_os = "linux")]
mod glib_watcher {
    use std::ffi::c_int;
    use std::sync::{Condvar, Mutex, OnceLock};

    struct Watch {
        fds: Vec<libc::pollfd>,
        timeout: c_int,
        generation: u64,
    }

    struct Watcher {
        watch: Mutex<Watch>,
        changed: Condvar,
        /// Written when a newer set replaces the one being polled.
        interrupt: c_int,
    }

    fn watcher() -> Option<&'static Watcher> {
        static WATCHER: OnceLock<Option<Watcher>> = OnceLock::new();
        WATCHER
            .get_or_init(|| {
                let interrupt = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
                if interrupt < 0 {
                    return None;
                }
                let spawned = std::thread::Builder::new()
                    .name("rosemary-glib-watch".into())
                    .spawn(run);
                spawned.is_ok().then_some(Watcher {
                    watch: Mutex::new(Watch { fds: Vec::new(), timeout: -1, generation: 0 }),
                    changed: Condvar::new(),
                    interrupt,
                })
            })
            .as_ref()
    }

    pub(super) fn watch(fds: Vec<libc::pollfd>, timeout: c_int) {
        let Some(watcher) = watcher() else {
            return;
        };
        {
            let mut watch = watcher.watch.lock().unwrap_or_else(|e| e.into_inner());
            watch.fds = fds;
            watch.timeout = timeout;
            watch.generation += 1;
        }
        watcher.changed.notify_one();
        let one: u64 = 1;
        unsafe { libc::write(watcher.interrupt, (&one as *const u64).cast(), 8) };
    }

    fn run() {
        let watcher = loop {
            if let Some(watcher) = watcher() {
                break watcher;
            }
            std::thread::yield_now();
        };
        let mut seen = 0;
        loop {
            let (mut fds, timeout, generation) = {
                let mut watch = watcher.watch.lock().unwrap_or_else(|e| e.into_inner());
                while watch.generation == seen {
                    watch = watcher.changed.wait(watch).unwrap_or_else(|e| e.into_inner());
                }
                (watch.fds.clone(), watch.timeout, watch.generation)
            };
            fds.push(libc::pollfd { fd: watcher.interrupt, events: libc::POLLIN, revents: 0 });
            let polled = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            let interrupted = fds.last().is_some_and(|fd| fd.revents & libc::POLLIN != 0);
            if interrupted {
                let mut drained: u64 = 0;
                unsafe { libc::read(watcher.interrupt, (&mut drained as *mut u64).cast(), 8) };
            }
            let ready = fds[..fds.len() - 1].iter().any(|fd| fd.revents != 0);
            if ready || (polled == 0 && !interrupted) {
                // Woken once per set; the pump that follows hands over the next.
                seen = generation;
                super::wake();
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod glib_watcher {
    pub(super) fn watch(_fds: Vec<libc::pollfd>, _timeout: std::ffi::c_int) {}
}

/// WPE binds EGL directly, bypassing SDL's TLS. Unbind before restoring the
/// guest's binding; otherwise SDL may skip the native bind because its cached
/// pointers match.
fn restore_guest_gl() {
    let context = sdl3::video::gl_current_context();
    let window = sdl3::video::gl_current_window();
    if !context.is_null() && !sdl3::video::egl::backs(context) {
        sdl3::video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
        if !sdl3::video::gl_make_current(window, context) {
            warn_once("could not restore the guest OpenGL context after web rendering");
        }
    }
}

/// A guest block kept past the call that passed it.
pub struct Block(usize);

impl Block {
    pub fn copy(block: Id) -> Option<Block> {
        (!block.is_null()).then(|| Block(objc::block::copy(block) as usize))
    }

    fn invoke(&self) -> usize {
        // SAFETY: a block literal, whose `invoke` is its third word.
        unsafe { *((self.0 as *const u8).add(BLOCK_INVOKE_OFFSET) as *const usize) }
    }

    /// Call a `void (^)(id)`.
    pub fn call1(&self, first: Id) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        // SAFETY: the caller took this block for a handler of this prototype.
        unsafe {
            let f: unsafe extern "C" fn(Id, Id) = std::mem::transmute(invoke);
            f(self.0 as Id, first);
        }
    }

    /// Call a `void (^)(id, id)`.
    pub fn call2(&self, first: Id, second: Id) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        unsafe {
            let f: unsafe extern "C" fn(Id, Id, Id) = std::mem::transmute(invoke);
            f(self.0 as Id, first, second);
        }
    }

    /// Call a `void (^)(void)`.
    pub fn call0(&self) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        unsafe {
            let f: unsafe extern "C" fn(Id) = std::mem::transmute(invoke);
            f(self.0 as Id);
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        objc::block::release(self.0 as Id);
    }
}

/// `isa`, `flags`, `reserved`, then `invoke`.
const BLOCK_INVOKE_OFFSET: usize = 16;

#[repr(C)]
struct Descriptor {
    reserved: u64,
    size: u64,
}

/// A block made here for a guest to call, carrying `context` after the
/// literal's fields.
#[repr(C)]
pub struct HostBlock<T> {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const Descriptor,
    pub context: T,
}

/// A block whose `invoke` is `invoke`, which receives the block itself first.
///
/// Marked global, so a guest's copy of it is the block itself and a release
/// does nothing. It is leaked: a guest may hold it, and release it, after it has
/// been called, and a few words per navigation is the price of never freeing
/// it under someone.
pub fn host_block<T>(invoke: *const c_void, context: T) -> Id {
    let isa = objc::class::lookup(c"__NSGlobalBlock__")
        .map(|class| objc::class::ptr(class) as *const c_void)
        .expect("registered by `objc::block`");
    let descriptor = Box::leak(Box::new(Descriptor {
        reserved: 0,
        size: size_of::<HostBlock<T>>() as u64,
    }));
    Box::leak(Box::new(HostBlock {
        isa,
        // `BLOCK_IS_GLOBAL`.
        flags: 1 << 28,
        reserved: 0,
        invoke,
        descriptor,
        context,
    })) as *mut HostBlock<T> as Id
}

/// Whether `object` answers `selector`, asked the way a caller would ask, so
/// that a proxy's forwarding is honoured.
pub fn responds(object: Id, selector: &str) -> bool {
    if object.is_null() {
        return false;
    }
    // SAFETY: a live object; `-respondsToSelector:` is `BOOL (id, SEL, SEL)`.
    unsafe {
        let send: unsafe extern "C" fn(Id, objc::sel::Sel, objc::sel::Sel) -> u8 =
            std::mem::transmute(objc::msg::entry());
        send(
            object,
            objc::sel::get("respondsToSelector:"),
            objc::sel::get(selector),
        ) != 0
    }
}

/// An autoreleased string.
pub fn string(text: &str) -> Id {
    objc::arc::autorelease(foundation::string::from_str(text))
}

/// A string object's text, or empty for nil.
pub fn text_of(string: Id) -> String {
    if string.is_null() {
        return String::new();
    }
    // SAFETY: null or a string object, which every caller passes.
    String::from_utf8_lossy(&unsafe { foundation::string::bytes(string) }).into_owned()
}

/// Release a GObject reference held as an address.
pub fn unref(api: &Api, object: usize) {
    if object != 0 {
        // SAFETY: a reference the caller owns.
        unsafe { (api.g_object_unref)(object as Ptr) };
    }
}

#[cfg(all(test, target_os = "linux"))]
mod gl_tests {
    use super::*;

    #[test]
    #[ignore = "requires a host EGL driver"]
    fn web_rendering_restores_native_gl_even_when_sdl_cached_state_matches() {
        appkit::bootstrap();
        let window = sdl3::video::create_window(
            c"GL restoration test",
            2,
            2,
            sdl3::video::flags::OPENGL | sdl3::video::flags::HIDDEN,
        )
        .expect("GL window");
        let guest = sdl3::video::gl_create_context(window).expect("guest context");
        let foreign = sdl3::video::gl_create_context(window).expect("foreign context");
        assert!(sdl3::video::egl::backs(foreign), "test needs EGL");
        assert!(sdl3::video::gl_make_current(window, guest));
        let symbol = |name: &std::ffi::CStr| {
            // SAFETY: a static symbol name in the EGL driver already loaded by SDL.
            let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            assert!(!address.is_null(), "missing {name:?}");
            address
        };
        // SAFETY: checked EGL entry points, with their declared prototypes.
        unsafe {
            let current_display: unsafe extern "C" fn() -> Ptr =
                std::mem::transmute(symbol(c"eglGetCurrentDisplay"));
            let current_surface: unsafe extern "C" fn(u32) -> Ptr =
                std::mem::transmute(symbol(c"eglGetCurrentSurface"));
            let make_current: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> u32 =
                std::mem::transmute(symbol(c"eglMakeCurrent"));
            const EGL_DRAW: u32 = 0x3059;
            const EGL_READ: u32 = 0x305A;
            assert_ne!(
                make_current(
                    current_display(),
                    current_surface(EGL_DRAW),
                    current_surface(EGL_READ),
                    foreign
                ),
                0
            );
        }
        assert_eq!(sdl3::video::gl_current_context(), guest);
        assert!(sdl3::video::egl::backs(foreign));
        restore_guest_gl();
        assert_eq!(sdl3::video::gl_current_context(), guest);
        assert_eq!(sdl3::video::gl_current_window(), window);
        assert!(sdl3::video::egl::backs(guest));
        sdl3::video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
        sdl3::video::gl_destroy_context(foreign);
        sdl3::video::gl_destroy_context(guest);
        sdl3::video::destroy_window(window);
    }
}
