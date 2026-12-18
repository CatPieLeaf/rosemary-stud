//! A titled, resizable, full-size-content window with Metal content, driven from Rust,
//! for testing window behaviour (resize band, stretch, cursor, maximize) in a nested
//! compositor without a guest app. Local test tool; not part of Rosemary.

use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;
use std::ptr;

const TITLED: usize = 1;
const CLOSABLE: usize = 1 << 1;
const MINIATURIZABLE: usize = 1 << 2;
const RESIZABLE: usize = 1 << 3;
const FULL_SIZE_CONTENT: usize = 1 << 15;
const LOAD_CLEAR: u64 = 2;
const STORE_STORE: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct ClearColor {
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
}

thread_local! {
    static PUMP_MS: u64 = std::env::var("HARNESS_PUMP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Region3([u64; 3]);

fn main() {
    metal::bootstrap();
    let _pool = objc::arc::pool_push();

    let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_id_rect: unsafe extern "C" fn(Id, Sel, NSRect) -> Id =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_window_init: unsafe extern "C" fn(Id, Sel, NSRect, usize, usize, u8) -> Id =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_void: unsafe extern "C" fn(Id, Sel) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_void_id: unsafe extern "C" fn(Id, Sel, Id) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_void_size: unsafe extern "C" fn(Id, Sel, NSSize) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_void_u64: unsafe extern "C" fn(Id, Sel, u64) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_void_bool: unsafe extern "C" fn(Id, Sel, u8) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_clear: unsafe extern "C" fn(Id, Sel, ClearColor) =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let send_index: unsafe extern "C" fn(Id, Sel, u64) -> Id =
        unsafe { std::mem::transmute(objc::msg::entry()) };

    let rect = NSRect {
        origin: NSPoint { x: 200.0, y: 200.0 },
        size: NSSize {
            width: 800.0,
            height: 500.0,
        },
    };
    let window_cls = objc::class::lookup(c"NSWindow").expect("NSWindow");
    let window = objc::object::create_instance(window_cls, appkit::window::INSTANCE_SIZE);
    let window = unsafe {
        send_window_init(
            window,
            objc::sel::get("initWithContentRect:styleMask:backing:defer:"),
            rect,
            TITLED | CLOSABLE | MINIATURIZABLE | RESIZABLE | FULL_SIZE_CONTENT,
            0,
            0,
        )
    };
    assert!(!window.is_null());
    let sdl = unsafe { appkit::window::sdl_window(window) };
    assert!(!sdl.is_null());

    let view_cls = objc::class::lookup(c"NSView").expect("NSView");
    let view = objc::object::create_instance(view_cls, 0);
    let view = unsafe {
        send_id_rect(
            view,
            objc::sel::get("initWithFrame:"),
            NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: rect.size,
            },
        )
    };
    unsafe { send_void_id(window, objc::sel::get("setContentView:"), view) };
    let layer_cls = objc::class::lookup(c"CAMetalLayer").expect("CAMetalLayer");
    let layer = unsafe { send_id(objc::class::ptr(layer_cls) as Id, objc::sel::get("layer")) };
    unsafe { send_void_id(view, objc::sel::get("setLayer:"), layer) };
    let device = unsafe { metal::MTLCreateSystemDefaultDevice() };
    assert!(!device.is_null());
    unsafe {
        send_void_id(layer, objc::sel::get("setDevice:"), device);
        send_void_bool(layer, objc::sel::get("setFramebufferOnly:"), 0);
        send_void_id(
            window,
            objc::sel::get("makeKeyAndOrderFront:"),
            ptr::null_mut(),
        );
    }
    // Drawing runs on a thread of its own, as a game's renderer does, and the main thread
    // only pumps events; the window size is handed over through atomics.
    static WIDTH: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(800);
    static HEIGHT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(500);
    let (layer_addr, device_addr) = (layer as usize, device as usize);
    let main_thread = std::env::var_os("HARNESS_RENDER_MAIN").is_some();
    let render = move || {
        drop(darwin::tls::DarwinThread::enter());
        let (layer, device) = (layer_addr as Id, device_addr as Id);
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let pass_cls =
            objc::class::lookup(c"MTLRenderPassDescriptor").expect("MTLRenderPassDescriptor");
        let mut frame: u64 = 0;
        let mut last_size = (0, 0);
        move || {
            // HARNESS_FRAMES=N stands for a game that stops presenting, as Roblox does while
            // the desktop resizes its window: N frames, then none.
            let limit: Option<u64> = std::env::var("HARNESS_FRAMES")
                .ok()
                .and_then(|v| v.parse().ok());
            if limit.is_some_and(|limit| frame >= limit) {
                std::thread::sleep(std::time::Duration::from_millis(16));
                return;
            }
            let pool = objc::arc::pool_push();
            let size = (
                WIDTH.load(std::sync::atomic::Ordering::Relaxed),
                HEIGHT.load(std::sync::atomic::Ordering::Relaxed),
            );
            if size != last_size {
                println!("harness: frame {frame} drawable {}x{}", size.0, size.1);
                last_size = size;
            }
            unsafe {
                send_void_size(
                    layer,
                    objc::sel::get("setDrawableSize:"),
                    NSSize {
                        width: f64::from(size.0),
                        height: f64::from(size.1),
                    },
                );
            }
            let drawable = unsafe { send_id(layer, objc::sel::get("nextDrawable")) };
            if drawable.is_null() {
                println!("harness: no drawable at frame {frame}");
            }
            if !drawable.is_null() {
                if frame % 20 == 0 {
                    println!("harness: alive {frame}");
                }
                let texture = unsafe { send_id(drawable, objc::sel::get("texture")) };
                let pass = unsafe {
                    send_id(
                        objc::class::ptr(pass_cls) as Id,
                        objc::sel::get("renderPassDescriptor"),
                    )
                };
                let attachments = unsafe { send_id(pass, objc::sel::get("colorAttachments")) };
                let color = unsafe {
                    send_index(attachments, objc::sel::get("objectAtIndexedSubscript:"), 0)
                };
                let phase = (frame % 120) as f64 / 120.0;
                unsafe {
                    send_void_id(color, objc::sel::get("setTexture:"), texture);
                    send_void_u64(color, objc::sel::get("setLoadAction:"), LOAD_CLEAR);
                    send_void_u64(color, objc::sel::get("setStoreAction:"), STORE_STORE);
                    send_clear(
                        color,
                        objc::sel::get("setClearColor:"),
                        ClearColor {
                            red: phase,
                            green: 0.4,
                            blue: 1.0 - phase,
                            alpha: 1.0,
                        },
                    );
                    let command = send_id(queue, objc::sel::get("commandBuffer"));
                    let load: usize = std::env::var("HARNESS_GPU_COPIES")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    if load > 0 {
                        static BIG: std::sync::OnceLock<(usize, usize)> =
                            std::sync::OnceLock::new();
                        let (from, to) = *BIG.get_or_init(|| {
                            let make: unsafe extern "C" fn(Id, Sel, u64, usize, usize, u8) -> Id = std::mem::transmute(objc::msg::entry());
                            let cls = objc::class::lookup(c"MTLTextureDescriptor").expect("descriptor");
                            let device = send_id(queue, objc::sel::get("device"));
                            let one = || {
                                let d = make(objc::class::ptr(cls) as Id, objc::sel::get("texture2DDescriptorWithPixelFormat:width:height:mipmapped:"), 80, 4096, 4096, 0);
                                send_void_u64(d, objc::sel::get("setStorageMode:"), 2);
                                send_id_arg(device, objc::sel::get("newTextureWithDescriptor:"), d) as usize
                            };
                            (one(), one())
                        });
                        let blit = send_id(command, objc::sel::get("blitCommandEncoder"));
                        let copy: unsafe extern "C" fn(
                            Id,
                            Sel,
                            Id,
                            u64,
                            u64,
                            Region3,
                            Region3,
                            Id,
                            u64,
                            u64,
                            Region3,
                        ) = std::mem::transmute(objc::msg::entry());
                        for at in 0..load {
                            let (a, b) = if at % 2 == 0 { (from, to) } else { (to, from) };
                            copy(
                                blit,
                                objc::sel::get(
                                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                                ),
                                a as Id,
                                0,
                                0,
                                Region3([0, 0, 0]),
                                Region3([4096, 4096, 1]),
                                b as Id,
                                0,
                                0,
                                Region3([0, 0, 0]),
                            );
                        }
                        send_void(blit, objc::sel::get("endEncoding"));
                    }
                    let encoder = send_id_arg(
                        command,
                        objc::sel::get("renderCommandEncoderWithDescriptor:"),
                        pass,
                    );
                    send_void(encoder, objc::sel::get("endEncoding"));
                    send_void_id(command, objc::sel::get("presentDrawable:"), drawable);
                    send_void(command, objc::sel::get("commit"));
                }
                frame += 1;
            }
            objc::arc::pool_pop(pool);
            // About 60 frames a second, so the test does not load the machine.
            std::thread::sleep(std::time::Duration::from_millis(
                std::env::var("HARNESS_FRAME_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(16),
            ));
        }
    };
    let mut step: Option<Box<dyn FnMut()>> = None;
    if main_thread {
        // Drawing on the main thread, between event pumps, as Roblox does.
        step = Some(Box::new(render()));
    } else {
        std::thread::Builder::new()
            .name("harness-render".into())
            .spawn(move || {
                drop(darwin::tls::DarwinThread::enter());
                let mut step = render();
                loop {
                    step();
                }
            })
            .expect("render thread");
    }
    let mut pumps: Vec<f64> = Vec::new();
    let mut since = std::time::Instant::now();
    loop {
        let began = std::time::Instant::now();
        appkit::event::pump(ptr::null_mut());
        pumps.push(began.elapsed().as_secs_f64() * 1000.0);
        if since.elapsed().as_secs() >= 2 {
            pumps.sort_by(f64::total_cmp);
            let n = pumps.len();
            let stalls = pumps.iter().filter(|ms| **ms > 2.0).count();
            eprintln!(
                "PUMP n={n} median={:.2}ms p95={:.2}ms max={:.2}ms over2ms={stalls} stalled={:.0}ms/2s",
                pumps[n / 2],
                pumps[n * 95 / 100],
                pumps[n - 1],
                pumps.iter().filter(|ms| **ms > 2.0).sum::<f64>()
            );
            pumps.clear();
            since = std::time::Instant::now();
        }
        if let Some(step) = step.as_mut() {
            step();
        }
        if let Some((w, h)) = sdl3::video::window_size_in_pixels(sdl) {
            WIDTH.store(w, std::sync::atomic::Ordering::Relaxed);
            HEIGHT.store(h, std::sync::atomic::Ordering::Relaxed);
        }
        // HARNESS_PUMP_MS stands for a busy game main thread that turns its loop rarely.
        std::thread::sleep(std::time::Duration::from_millis(PUMP_MS.with(|ms| *ms)));
    }
}
