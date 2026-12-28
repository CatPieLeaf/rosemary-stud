//! An input-only band around a client-decorated window, outside its content, that
//! resizes it from its edges, as a desktop's own decorations do.
//!
//! SDL's surface ends at the window's content, so a resize zone on it eats into the
//! content. The band is a sub-surface of Rosemary's own reaching past the window's
//! edges, transparent and taking input only outside the content. The window geometry is
//! set to the content, so maximizing, tiling and snapping never count the band.

use crate::wayland_mask::{Client, DESTROY, Proxy, Runtime, client};
use crate::{Window, video};
use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::sync::Mutex;

// Request opcodes, as each interface's XML numbers them.
const COMPOSITOR_CREATE_SURFACE: u32 = 0;
const COMPOSITOR_CREATE_REGION: u32 = 1;
const SUBCOMPOSITOR_GET_SUBSURFACE: u32 = 1;
const SUBSURFACE_SET_POSITION: u32 = 1;
const SUBSURFACE_PLACE_BELOW: u32 = 3;
const SUBSURFACE_SET_DESYNC: u32 = 5;
const SURFACE_ATTACH: u32 = 1;
const SURFACE_DAMAGE: u32 = 2;
const SURFACE_SET_INPUT_REGION: u32 = 5;
const SURFACE_COMMIT: u32 = 6;
const REGION_ADD: u32 = 1;
const REGION_SUBTRACT: u32 = 2;
const SHM_CREATE_POOL: u32 = 0;
const POOL_CREATE_BUFFER: u32 = 0;
const POOL_DESTROY: u32 = 1;
const XDG_SURFACE_SET_WINDOW_GEOMETRY: u32 = 3;
const XDG_TOPLEVEL_RESIZE: u32 = 6;
const SHM_FORMAT_ARGB8888: u32 = 0;

/// `xdg_toplevel.resize_edge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Edge {
    Top = 1,
    Bottom = 2,
    Left = 4,
    TopLeft = 5,
    BottomLeft = 6,
    Right = 8,
    TopRight = 9,
    BottomRight = 10,
}

impl Edge {
    /// Cursor theme names for the edge, standard first, then the X11 core ones.
    fn cursor_names(self) -> [&'static std::ffi::CStr; 2] {
        match self {
            Edge::Top => [c"n-resize", c"top_side"],
            Edge::Bottom => [c"s-resize", c"bottom_side"],
            Edge::Left => [c"w-resize", c"left_side"],
            Edge::Right => [c"e-resize", c"right_side"],
            Edge::TopLeft => [c"nw-resize", c"top_left_corner"],
            Edge::TopRight => [c"ne-resize", c"top_right_corner"],
            Edge::BottomLeft => [c"sw-resize", c"bottom_left_corner"],
            Edge::BottomRight => [c"se-resize", c"bottom_right_corner"],
        }
    }

    /// `wp_cursor_shape_device_v1.shape` for the edge.
    pub fn cursor_shape(self) -> u32 {
        match self {
            Edge::Right => 18,
            Edge::Top => 19,
            Edge::TopRight => 20,
            Edge::TopLeft => 21,
            Edge::Bottom => 22,
            Edge::BottomRight => 23,
            Edge::BottomLeft => 24,
            Edge::Left => 25,
        }
    }
}

struct Band {
    parent: usize,
    xdg_surface: usize,
    xdg_toplevel: usize,
    surface: usize,
    subsurface: usize,
    buffer: usize,
    /// The window's logical size and the reach the band was last made for, or
    /// `None` while it is hidden.
    shown: Option<((i32, i32), i32, bool)>,
    /// The window geometry wanted (the window's size, band or not) and the one last set.
    geometry: Option<(i32, i32)>,
    geometry_set: Option<(i32, i32)>,
    /// While an interactive resize is under way: the size SDL's
    /// surface was last committed at, and when.
    resizing: Option<(Option<(i32, i32)>, Option<std::time::Instant>)>,
    /// KWin swallows the release that ends an interactive resize, so its seat keeps an
    /// implicit grab and pins the pointer to whichever of our surfaces it entered next.
    /// Pinned to the band, the band sees the pointer over the content: dropping our input
    /// regions for one motion makes KWin leave and re-enter, which picks the content.
    reroute: Reroute,
    /// The compositor tiles the window against at least one edge.
    tiled: bool,
    /// [`Mode::Framed`]: the window geometry is the frame's (libdecor sets its own), never
    /// set here.
    framed: bool,
}

impl Band {
    /// Whether the band is already as `target` and `mode` want it, with nothing pending.
    fn settled(&self, target: Option<((i32, i32), i32, bool)>, mode: Mode) -> bool {
        self.shown == target
            && self.resizing.is_none()
            && matches!(self.reroute, Reroute::Idle | Reroute::Dropped)
            && (self.framed || mode != Mode::Framed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reroute {
    Idle,
    Wanted,
    Dropped,
    Restore,
}

#[derive(Default)]
struct State {
    runtime: Option<Runtime>,
    bands: HashMap<usize, Band>,
    /// Loaded on first use, for compositors without `wp_cursor_shape_v1`.
    cursors: Option<Option<CursorTheme>>,
}

/// Resize cursors from the user's cursor theme through libwayland-cursor: one committed
/// surface per edge, with its hotspot.
struct CursorTheme {
    get_buffer: unsafe extern "C" fn(*mut c_void) -> Proxy,
    get_cursor: unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char) -> *mut WlCursor,
    theme: usize,
    surfaces: HashMap<u32, (usize, i32, i32)>,
}

#[repr(C)]
struct WlCursor {
    image_count: u32,
    images: *mut *mut WlCursorImage,
    name: *mut std::ffi::c_char,
}

#[repr(C)]
struct WlCursorImage {
    width: u32,
    height: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    delay: u32,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// How a window's band is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No band: fullscreen, hidden or not resizable.
    Hidden,
    /// Mapped but taking no input, for a maximized window, so its surface tree stays the
    /// same while the compositor moves it in and out of the maximized state.
    Inert,
    /// Resizes the window from its edges.
    Active,
    /// No band: the desktop frames and resizes the window. Its resizes are still followed,
    /// so the last frame is stretched through them as with a band.
    Framed,
}

fn wanted(size: Option<(i32, i32)>, reach: i32, mode: Mode) -> bool {
    mode != Mode::Hidden && reach > 0 && size.is_some()
}

/// What [`Band::shown`] should be for a window of `size` whose band is in `mode`.
fn band_target(size: Option<(i32, i32)>, reach: i32, mode: Mode, framed: bool) -> Option<((i32, i32), i32, bool)> {
    size.filter(|_| wanted(Some((0, 0)), reach, mode) && !framed && mode != Mode::Framed)
        .map(|size| (size, reach, mode == Mode::Active))
}

/// Puts `window`'s band, `reach` logical pixels wide, in `mode`. Video thread only, as
/// part of the event pump.
pub fn update(window: Window, mode: Mode, reach: i32) {
    if !video::is_video_thread() {
        return;
    }
    // Outside SDL's event dispatch: SDL sends its cursor again once the pointer has
    // left a band for a surface of SDL's.
    if crate::wayland::take_band_cursor_left() {
        video::reapply_cursor();
    }
    let Some(c) = client() else {
        return;
    };
    let Some((display, parent)) = video::wayland_surface(window) else {
        return;
    };
    let Some((xdg_surface, xdg_toplevel)) = video::wayland_xdg(window) else {
        return;
    };
    let size = video::window_size(window).filter(|(w, h)| *w > 0 && *h > 0);
    let wanted = wanted(size, reach, mode);

    // This runs on every turn that read input, and a present may hold the commit lock
    // for a whole refresh: it is waited for only when there is something to change.
    match STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|state| state.bands.get_mut(&(window as usize)))
    {
        None if !wanted => return,
        Some(band)
            if band.parent == parent as usize
                && band.xdg_toplevel == xdg_toplevel as usize
                && band.settled(band_target(size, reach, mode, band.framed), mode) =>
        {
            return;
        }
        _ => {}
    }
    // The commit lock before this module's, in the order the present path takes them.
    let _commits = crate::compositor::guard();
    let mut locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = locked.get_or_insert_with(State::default);
    let stale = state
        .bands
        .get(&(window as usize))
        .is_some_and(|band| band.parent != parent as usize || band.xdg_toplevel != xdg_toplevel as usize);
    if stale && let Some(band) = state.bands.remove(&(window as usize)) {
        // Its geometry goes with it; the new band sets it again.
        // SAFETY: the band's own proxies, destroyed once.
        unsafe { destroy(c, band) };
    }
    if !wanted && !state.bands.contains_key(&(window as usize)) {
        return;
    }
    if state.runtime.is_none() {
        // SAFETY: SDL's live display.
        state.runtime = unsafe { Runtime::initialize(c, display) };
    }
    let Some(rt) = state.runtime.as_ref() else {
        return;
    };
    if rt.display != display as usize {
        return;
    }
    if let std::collections::hash_map::Entry::Vacant(slot) = state.bands.entry(window as usize) {
        // SAFETY: requests on proxies bound from SDL's live display.
        let Some(band) = (unsafe { create(c, rt, parent, xdg_surface, xdg_toplevel) }) else {
            return;
        };
        // SAFETY: SDL's live xdg_toplevel, on the thread that dispatches its events.
        unsafe { watch_configure(c, xdg_toplevel) };
        slot.insert(band);
    }
    let band = state.bands.get_mut(&(window as usize)).expect("band inserted");
    band.framed |= mode == Mode::Framed;
    if size.is_some() {
        band.geometry = size;
    }
    // During a resize the swapchain presents nothing, so nothing commits SDL's surface,
    // and the viewport size SDL gave it for the new window size never takes effect. A
    // commit without a new buffer applies it: the compositor stretches the last frame.
    // SDL applies a resize's sizes only from its frame callbacks, which only come after a
    // commit: committing at least once a refresh keeps them coming, so the surface follows
    // the window instead of stalling at the size it had when a commit was last made.
    let refresh = std::time::Duration::from_secs_f64(1.0 / f64::from(video::cached_window_refresh_rate(window).unwrap_or(60.0)));
    let stretch_commit = size.is_some()
        && band
            .resizing
            .is_some_and(|(committed, at)| committed != size || at.is_none_or(|at| at.elapsed() >= refresh));
    if stretch_commit {
        // The geometry goes with the size: no present carries it during a resize, and the
        // compositor ends the resize at whatever geometry it last saw.
        set_geometry(c, band);
        // Damage too: the compositor sends a frame callback only for a surface it repaints,
        // and SDL takes a resize's next size only from that callback.
        // SAFETY: SDL's live surface, under the commit lock.
        unsafe {
            (c.marshal)(parent, SURFACE_DAMAGE, std::ptr::null(), 1, 0, 0i32, 0i32, i32::MAX, i32::MAX);
            (c.marshal)(parent, SURFACE_COMMIT, std::ptr::null(), 1, 0);
        }
        band.resizing = Some((size, Some(std::time::Instant::now())));
    }
    match band.reroute {
        Reroute::Wanted if band.shown.is_some() => {
            unsafe { drop_input(c, rt, band) };
            band.reroute = Reroute::Dropped;
            unsafe { (c.flush)(display) };
            return;
        }
        Reroute::Wanted => band.reroute = Reroute::Idle,
        Reroute::Restore => {
            unsafe { (c.marshal)(parent, SURFACE_SET_INPUT_REGION, std::ptr::null(), 1, 0, std::ptr::null_mut::<c_void>()) };
            band.shown = None;
            band.reroute = Reroute::Idle;
        }
        Reroute::Idle | Reroute::Dropped => {}
    }
    let target = band_target(size, reach, mode, band.framed);
    if band.shown == target {
        return;
    }
    // SAFETY: requests on the band's live proxies.
    unsafe { show(c, rt, band, target) };
    band.shown = target;
    // SAFETY: SDL's live display and this module's own queue.
    unsafe {
        (c.dispatch_queue_pending)(display, rt.queue as *mut c_void);
        (c.flush)(display);
    }
}

thread_local! {
    /// The commit lock, from a configure read by [`Polling`] until its end: `None`
    /// outside one, `Some(None)` in one no configure has come in.
    static POLLING: std::cell::RefCell<Option<Option<crate::compositor::Guard>>> =
        const { std::cell::RefCell::new(None) };
}

/// A turn of SDL's event dispatch without the commit lock: a configure takes it, and the
/// end of the turn lets go, so no present comes between SDL's acknowledgement of a size
/// and [`sync_geometry`].
pub struct Polling(());

impl Polling {
    pub fn begin() -> Self {
        POLLING.with_borrow_mut(|polling| *polling = Some(None));
        Self(())
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        POLLING.with_borrow_mut(|polling| drop(polling.take()));
    }
}

/// Sends every band window's geometry if its size changed. Called from the event pump
/// right after SDL dispatched its events, under the commit lock the configure took:
/// SDL acknowledges a new size there, and the geometry must reach the same commit as that
/// acknowledgement. A commit in between (a present from another thread) gives the
/// compositor the new size with the old geometry, and it places the window by the old one.
pub fn sync_geometry() {
    let Some(c) = client() else {
        return;
    };
    let changed = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|state| {
            state.bands.iter().any(|(window, band)| {
                video::window_size(*window as Window)
                    .is_some_and(|size| size.0 > 0 && size.1 > 0 && band.geometry_set != Some(size))
            })
        });
    if !changed {
        return;
    }
    // Before this module's lock, as in `update`.
    let _commits = crate::compositor::guard();
    let mut locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = locked.as_mut() else {
        return;
    };
    for (window, band) in state.bands.iter_mut() {
        if let Some(size) = video::window_size(*window as Window).filter(|(w, h)| *w > 0 && *h > 0) {
            band.geometry = Some(size);
        }
        // A new size outside an interactive resize (maximizing, restoring, tiling) is
        // committed now, with the acknowledgement SDL just made. Left to the next present,
        // it waits for the swapchain to be rebuilt, and a frame generation layer presents
        // frames of the old size in between: the compositor then holds the window at its
        // new place with its old surface and can leave stale pixels on screen.
        if set_geometry(c, band) && band.resizing.is_none() {
            // SAFETY: SDL's live surface, under the commit lock.
            unsafe {
                (c.marshal)(band.parent as Proxy, SURFACE_DAMAGE, std::ptr::null(), 1, 0, 0i32, 0i32, i32::MAX, i32::MAX);
                (c.marshal)(band.parent as Proxy, SURFACE_COMMIT, std::ptr::null(), 1, 0);
            }
        }
    }
}

/// Sends `band`'s wanted window geometry if it is not the one last sent; it takes effect
/// with SDL's surface's next commit. Under the commit lock.
fn set_geometry(c: &Client, band: &mut Band) -> bool {
    let Some((width, height)) = band.geometry.filter(|size| band.geometry_set != Some(*size)) else {
        return false;
    };
    // Also under the desktop's own title bar: without a geometry the desktop measures every
    // surface of the window, the presentation one included, and only when SDL's surface
    // changes size - an un-maximize measured it before it shrank and kept the maximized size.
    // SAFETY: SDL's live xdg_surface.
    unsafe {
        (c.marshal)(
            band.xdg_surface as Proxy,
            XDG_SURFACE_SET_WINDOW_GEOMETRY,
            std::ptr::null(),
            1,
            0,
            0i32,
            0i32,
            width,
            height,
        );
    }
    band.geometry_set = band.geometry;
    true
}

pub fn edge_at(surface: usize, x: f32, y: f32) -> Option<(Edge, usize)> {
    let locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let band = locked.as_ref()?.bands.values().find(|band| band.surface == surface)?;
    let ((width, height), reach, true) = band.shown? else {
        return None;
    };
    let edge = classify((width as f32, height as f32), reach as f32, x, y)?;
    Some((edge, band.xdg_toplevel))
}

/// The band saw the pointer where it has no edge, which only a pinned pointer does.
pub fn pointer_off_edge(surface: usize) {
    if let Some(band) = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|state| state.bands.values_mut().find(|band| band.surface == surface))
        && band.reroute == Reroute::Idle
    {
        band.reroute = Reroute::Wanted;
    }
}

/// The pointer left one of our surfaces: a band whose input was dropped takes it back.
pub fn pointer_left() {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for band in state.bands.values_mut().filter(|band| band.reroute == Reroute::Dropped) {
            band.reroute = Reroute::Restore;
        }
    }
}

/// The edge for a point outside the content of `window`, in window coordinates. A pointer
/// pinned to the window's own surface reports band positions this way.
pub fn edge_outside(window: Window, x: f32, y: f32) -> Option<Edge> {
    let locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let ((width, height), reach, true) = locked.as_ref()?.bands.get(&(window as usize))?.shown? else {
        return None;
    };
    let (width, height, reach) = (width as f32, height as f32, reach as f32);
    if (0.0..width).contains(&x) && (0.0..height).contains(&y) {
        return None;
    }
    classify((width, height), reach, x + reach, y + reach)
}

/// Whether the compositor tiles `window`: it is then sized like a maximized one.
pub fn tiled(window: Window) -> bool {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|state| state.bands.get(&(window as usize)))
        .is_some_and(|band| band.tiled)
}

/// A committed surface showing the theme's resize cursor for `edge`, and its hotspot.
pub fn themed_cursor(edge: Edge) -> Option<(usize, i32, i32)> {
    let c = client()?;
    let mut locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = locked.as_mut()?;
    let rt = state.runtime.as_ref()?;
    if state.cursors.is_none() {
        state.cursors = Some(unsafe { load_cursor_theme(rt) });
    }
    let theme = state.cursors.as_mut()?.as_mut()?;
    if let Some(&found) = theme.surfaces.get(&(edge as u32)) {
        return Some(found);
    }
    // SAFETY: libwayland-cursor's calls on its live theme; requests on proxies bound
    // from SDL's live display.
    unsafe {
        let cursor = edge
            .cursor_names()
            .iter()
            .map(|name| (theme.get_cursor)(theme.theme as *mut c_void, name.as_ptr()))
            .find(|cursor| !cursor.is_null())?;
        if (*cursor).image_count == 0 {
            return None;
        }
        let image = *(*cursor).images;
        let buffer = (theme.get_buffer)(image.cast());
        if buffer.is_null() {
            return None;
        }
        let surface = (c.marshal)(
            rt.compositor as Proxy,
            COMPOSITOR_CREATE_SURFACE,
            c.surface as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if surface.is_null() {
            return None;
        }
        let (width, height) = ((*image).width as i32, (*image).height as i32);
        (c.marshal)(surface, SURFACE_ATTACH, std::ptr::null(), 1, 0, buffer, 0i32, 0i32);
        (c.marshal)(surface, SURFACE_DAMAGE, std::ptr::null(), 1, 0, 0i32, 0i32, width, height);
        (c.marshal)(surface, SURFACE_COMMIT, std::ptr::null(), 1, 0);
        let found = (surface as usize, (*image).hotspot_x as i32, (*image).hotspot_y as i32);
        theme.surfaces.insert(edge as u32, found);
        Some(found)
    }
}

/// The user's cursor theme at `XCURSOR_SIZE`, as Xcursor reads both, or `None` without
/// libwayland-cursor.
// ponytail: buffer scale 1, so HiDPI outputs show it soft; bind wl_compositor v3 and
// set_buffer_scale if that matters.
unsafe fn load_cursor_theme(rt: &Runtime) -> Option<CursorTheme> {
    // libXcursor's own size when XCURSOR_SIZE is unset.
    const XCURSOR_DEFAULT_SIZE: i32 = 24;
    unsafe {
        let lib = libc::dlopen(c"libwayland-cursor.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return None;
        }
        let load = libc::dlsym(lib, c"wl_cursor_theme_load".as_ptr());
        let get_cursor = libc::dlsym(lib, c"wl_cursor_theme_get_cursor".as_ptr());
        let get_buffer = libc::dlsym(lib, c"wl_cursor_image_get_buffer".as_ptr());
        if load.is_null() || get_cursor.is_null() || get_buffer.is_null() {
            return None;
        }
        let load: unsafe extern "C" fn(*const std::ffi::c_char, i32, Proxy) -> *mut c_void =
            std::mem::transmute(load);
        let name = std::env::var("XCURSOR_THEME")
            .ok()
            .and_then(|name| std::ffi::CString::new(name).ok());
        let size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|size| size.trim().parse().ok())
            .filter(|size: &i32| *size > 0)
            .unwrap_or(XCURSOR_DEFAULT_SIZE);
        let theme = load(
            name.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
            size,
            rt.shm as Proxy,
        );
        (!theme.is_null()).then(|| CursorTheme {
            get_buffer: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> Proxy>(get_buffer),
            get_cursor: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char) -> *mut WlCursor,
            >(get_cursor),
            theme: theme as usize,
            surfaces: HashMap::new(),
        })
    }
}

pub fn resize(xdg_toplevel: usize, seat: *mut c_void, serial: u32, edge: Edge) {
    let Some(c) = client() else {
        return;
    };
    if let Some(band) = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|state| state.bands.values_mut().find(|band| band.xdg_toplevel == xdg_toplevel))
    {
        band.resizing = Some((None, None));
    }
    // SAFETY: SDL's live xdg_toplevel and a live wl_seat of the same display.
    unsafe {
        (c.marshal)(xdg_toplevel as Proxy, XDG_TOPLEVEL_RESIZE, std::ptr::null(), 1, 0, seat, serial, edge as u32);
    }
}

/// Which edge a point on the band resizes. `content` is the window's size; the band's
/// surface reaches `reach` past it on every side. A corner takes twice the reach along
/// each edge, so it is as easy to find as on a desktop's own decorations.
fn classify(content: (f32, f32), reach: f32, x: f32, y: f32) -> Option<Edge> {
    let (width, height) = (content.0 + 2.0 * reach, content.1 + 2.0 * reach);
    if x < 0.0 || y < 0.0 || x >= width || y >= height {
        return None;
    }
    let corner = 2.0 * reach;
    let left = x < corner;
    let right = x >= width - corner;
    let top = y < corner;
    let bottom = y >= height - corner;
    let on_band = x < reach || x >= width - reach || y < reach || y >= height - reach;
    if !on_band {
        return None;
    }
    Some(match (top, bottom, left, right) {
        (true, _, true, _) => Edge::TopLeft,
        (true, _, _, true) => Edge::TopRight,
        (_, true, true, _) => Edge::BottomLeft,
        (_, true, _, true) => Edge::BottomRight,
        _ if y < reach => Edge::Top,
        _ if y >= height - reach => Edge::Bottom,
        _ if x < reach => Edge::Left,
        _ => Edge::Right,
    })
}

unsafe fn create(c: &Client, rt: &Runtime, parent: Proxy, xdg_surface: Proxy, xdg_toplevel: Proxy) -> Option<Band> {
    // SAFETY: requests on proxies bound from SDL's live display.
    unsafe {
        let surface = (c.marshal)(
            rt.compositor as Proxy,
            COMPOSITOR_CREATE_SURFACE,
            c.surface as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if surface.is_null() {
            return None;
        }
        let subsurface = (c.marshal)(
            rt.subcompositor as Proxy,
            SUBCOMPOSITOR_GET_SUBSURFACE,
            c.subsurface as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
            parent,
        );
        if subsurface.is_null() {
            (c.marshal)(surface, 0, std::ptr::null(), 1, DESTROY);
            return None;
        }
        // Under the window, so nothing of it covers the content.
        (c.marshal)(subsurface, SUBSURFACE_PLACE_BELOW, std::ptr::null(), 1, 0, parent);
        (c.marshal)(subsurface, SUBSURFACE_SET_DESYNC, std::ptr::null(), 1, 0);
        Some(Band {
            parent: parent as usize,
            xdg_surface: xdg_surface as usize,
            xdg_toplevel: xdg_toplevel as usize,
            surface: surface as usize,
            subsurface: subsurface as usize,
            buffer: 0,
            shown: None,
            geometry: None,
            geometry_set: None,
            resizing: None,
            reroute: Reroute::Idle,
            tiled: false,
            framed: false,
        })
    }
}

/// Gives the band a transparent buffer and an input region of `target`'s size, or takes
/// both away for `None`.
unsafe fn show(c: &Client, rt: &Runtime, band: &mut Band, target: Option<((i32, i32), i32, bool)>) {
    let surface = band.surface as Proxy;
    // SAFETY: requests on the band's live proxies and SDL's live xdg_surface.
    unsafe {
        let Some(((width, height), reach, active)) = target else {
            (c.marshal)(surface, SURFACE_ATTACH, std::ptr::null(), 1, 0, std::ptr::null_mut::<c_void>(), 0i32, 0i32);
            (c.marshal)(surface, SURFACE_COMMIT, std::ptr::null(), 1, 0);
            if band.buffer != 0 {
                (c.marshal)(band.buffer as Proxy, 0, std::ptr::null(), 1, DESTROY);
                band.buffer = 0;
            }
            return;
        };
        let (outer_w, outer_h) = (width + 2 * reach, height + 2 * reach);
        let Some(buffer) = transparent_buffer(c, rt, (outer_w, outer_h)) else {
            return;
        };
        let region = (c.marshal)(
            rt.compositor as Proxy,
            COMPOSITOR_CREATE_REGION,
            c.region as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if !region.is_null() {
            if active {
                (c.marshal)(region, REGION_ADD, std::ptr::null(), 1, 0, 0i32, 0i32, outer_w, outer_h);
                (c.marshal)(region, REGION_SUBTRACT, std::ptr::null(), 1, 0, reach, reach, width, height);
            }
            (c.marshal)(surface, SURFACE_SET_INPUT_REGION, std::ptr::null(), 1, 0, region);
            (c.marshal)(region, 0, std::ptr::null(), 1, DESTROY);
        }
        (c.marshal)(band.subsurface as Proxy, SUBSURFACE_SET_POSITION, std::ptr::null(), 1, 0, -reach, -reach);
        (c.marshal)(surface, SURFACE_ATTACH, std::ptr::null(), 1, 0, buffer, 0i32, 0i32);
        (c.marshal)(surface, SURFACE_DAMAGE, std::ptr::null(), 1, 0, 0i32, 0i32, outer_w, outer_h);
        (c.marshal)(surface, SURFACE_COMMIT, std::ptr::null(), 1, 0);
        if band.buffer != 0 {
            (c.marshal)(band.buffer as Proxy, 0, std::ptr::null(), 1, DESTROY);
        }
        band.buffer = buffer as usize;
    }
}

/// A fully transparent ARGB buffer of `size` logical pixels.
unsafe fn drop_input(c: &Client, rt: &Runtime, band: &Band) {
    unsafe {
        let region = (c.marshal)(
            rt.compositor as Proxy,
            COMPOSITOR_CREATE_REGION,
            c.region as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if region.is_null() {
            return;
        }
        for surface in [band.surface, band.parent] {
            (c.marshal)(surface as Proxy, SURFACE_SET_INPUT_REGION, std::ptr::null(), 1, 0, region);
        }
        (c.marshal)(region, 0, std::ptr::null(), 1, DESTROY);
        (c.marshal)(band.surface as Proxy, SURFACE_COMMIT, std::ptr::null(), 1, 0);
        (c.marshal)(band.parent as Proxy, SURFACE_COMMIT, std::ptr::null(), 1, 0);
    }
}

unsafe fn transparent_buffer(c: &Client, rt: &Runtime, size: (i32, i32)) -> Option<Proxy> {
    let bytes = usize::try_from(size.0).ok()?.checked_mul(usize::try_from(size.1).ok()?)?.checked_mul(4)?;
    // SAFETY: an anonymous memfd, zeroed by ftruncate (transparent in premultiplied
    // ARGB), handed to the compositor.
    unsafe {
        let fd = libc::memfd_create(c"rosemary-wl-band".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return None;
        }
        if libc::ftruncate(fd, bytes as libc::off_t) != 0 {
            libc::close(fd);
            return None;
        }
        let pool = (c.marshal)(
            rt.shm as Proxy,
            SHM_CREATE_POOL,
            c.pool as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
            fd,
            bytes as c_int,
        );
        libc::close(fd);
        if pool.is_null() {
            return None;
        }
        let buffer = (c.marshal)(
            pool,
            POOL_CREATE_BUFFER,
            c.buffer as *const c_void,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
            0i32,
            size.0,
            size.1,
            size.0 * 4,
            SHM_FORMAT_ARGB8888,
        );
        (c.marshal)(pool, POOL_DESTROY, std::ptr::null(), 1, DESTROY);
        (!buffer.is_null()).then_some(buffer)
    }
}

unsafe fn destroy(c: &Client, band: Band) {
    let _commits = crate::compositor::guard();
    // SAFETY: the band's own proxies, destroyed once each.
    unsafe {
        for proxy in [band.subsurface, band.surface, band.buffer] {
            if proxy != 0 {
                (c.marshal)(proxy as Proxy, 0, std::ptr::null(), 1, DESTROY);
            }
        }
    }
}

/// Whether any window is being interactively resized right now.
pub fn any_resizing() -> bool {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|state| state.bands.values().any(|band| band.resizing.is_some()))
}

/// Whether `window` is being interactively resized right now: the swapchain then keeps
/// its old size and presents nothing until the resize ends.
pub fn resizing(window: Window) -> bool {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|state| state.bands.get(&(window as usize)))
        .is_some_and(|band| band.resizing.is_some())
}

/// Ends any band resize: the compositor hands the pointer back, with an enter, when the
/// interactive resize it was grabbed for is over.
pub fn pointer_returned() {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for band in state.bands.values_mut() {
            band.resizing = None;
        }
    }
}

/// The xdg_toplevel listener SDL installed, which [`watch_configure`] forwards every
/// event to, and the copy of it whose configure entry is [`configure`].
static SDL_LISTENER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static mut WATCHING_LISTENER: [usize; MAX_TOPLEVEL_EVENTS] = [0; MAX_TOPLEVEL_EVENTS];
/// xdg_toplevel's events up to version 6: configure, close, configure_bounds, wm_capabilities.
const MAX_TOPLEVEL_EVENTS: usize = 4;
const XDG_TOPLEVEL_STATE_MAXIMIZED: u32 = 1;
const XDG_TOPLEVEL_STATE_RESIZING: u32 = 3;
/// `tiled_left`, `tiled_right`, `tiled_top`, `tiled_bottom` (since xdg_toplevel v2).
const XDG_TOPLEVEL_STATES_TILED: [u32; 4] = [5, 6, 7, 8];

/// `struct wl_array`.
#[repr(C)]
struct WlArray {
    size: usize,
    alloc: usize,
    data: *const u32,
}

/// Sees every configure SDL's xdg_toplevel receives, so an interactive resize ends when
/// the compositor drops the resizing state, wherever the pointer was released. SDL keeps
/// that state to itself. libwayland has no call to replace a proxy's listener, so the
/// implementation slot of `struct wl_object` is swapped - only after checking that it
/// holds exactly what `wl_proxy_get_listener` reports, and every event still reaches SDL.
pub(crate) unsafe fn watch_configure(c: &Client, xdg_toplevel: Proxy) {
    // SAFETY: a live proxy; `wl_object` is { interface, implementation, id }, so the
    // listener sits one pointer in, which the comparison below confirms before any write.
    unsafe {
        let listener = (c.get_listener)(xdg_toplevel);
        let slot = xdg_toplevel.cast::<*const c_void>().add(1);
        if listener.is_null() || *slot != listener {
            return;
        }
        let watching = (&raw mut WATCHING_LISTENER).cast::<usize>();
        if std::ptr::eq(listener.cast::<usize>(), watching) {
            return;
        }
        let known = SDL_LISTENER.load(std::sync::atomic::Ordering::Acquire);
        if known == 0 {
            let entries = listener.cast::<usize>();
            for at in 0..MAX_TOPLEVEL_EVENTS {
                *watching.add(at) = *entries.add(at);
            }
            *watching = configure as unsafe extern "C" fn(*mut c_void, Proxy, i32, i32, *const WlArray) as usize;
            SDL_LISTENER.store(listener as usize, std::sync::atomic::Ordering::Release);
        } else if known != listener as usize {
            return;
        }
        *slot = watching.cast::<c_void>();
    }
}

unsafe extern "C" fn configure(data: *mut c_void, toplevel: Proxy, width: i32, height: i32, states: *const WlArray) {
    // SAFETY: libwayland hands the event's array, alive for this call.
    let current = unsafe {
        match states.as_ref() {
            Some(states) if !states.data.is_null() => {
                std::slice::from_raw_parts(states.data, states.size / size_of::<u32>())
            }
            _ => &[],
        }
    };
    let maximized = current.contains(&XDG_TOPLEVEL_STATE_MAXIMIZED);
    let resizing = current.contains(&XDG_TOPLEVEL_STATE_RESIZING);
    let tiled = current.iter().any(|state| XDG_TOPLEVEL_STATES_TILED.contains(state));
    let _commits = crate::compositor::guard();
    POLLING.with_borrow_mut(|polling| {
        if let Some(held) = polling {
            held.get_or_insert_with(crate::compositor::guard);
        }
    });
    let mut ended = false;
    // The compositor's state, not our own request: SDL's hit test and compositor
    // shortcuts start resizes too.
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for band in state.bands.values_mut().filter(|band| band.xdg_toplevel == toplevel as usize) {
            band.tiled = tiled;
            if !resizing {
                ended |= band.resizing.take().is_some();
            } else if band.resizing.is_none() {
                band.resizing = Some((None, None));
            }
        }
    }
    let original = SDL_LISTENER.load(std::sync::atomic::Ordering::Acquire);
    if original != 0 {
        // SAFETY: SDL's own configure handler, with the arguments it was sent.
        unsafe {
            let sdl: unsafe extern "C" fn(*mut c_void, Proxy, i32, i32, *const WlArray) =
                std::mem::transmute(*(original as *const usize));
            // SDL drops a size equal to the last one configured, even when the program has
            // resized the window since: maximized, made normal at a size of its own and
            // maximized again, the window counted as maximized but stayed small. Another
            // height first makes it take the real one.
            if maximized && width > 0 && height > 0 {
                sdl(data, toplevel, width, height.saturating_add(1), states);
            }
            sdl(data, toplevel, width, height, states);
        }
    }
    if ended {
        commit_final_size(toplevel);
    }
    crate::wayland_present::configured(toplevel as usize);
}

/// Commits SDL's surface at the size a resize ended at, as soon as SDL has taken it. The
/// next frame at that size comes only after the swapchain is rebuilt, and until a commit
/// the surface keeps its old, larger size over the band, which then takes no presses.
fn commit_final_size(toplevel: Proxy) {
    let Some(c) = client() else {
        return;
    };
    let mut locked = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = locked.as_mut() else {
        return;
    };
    for (window, band) in state.bands.iter_mut().filter(|(_, band)| band.xdg_toplevel == toplevel as usize) {
        if let Some(size) = video::window_size(*window as Window).filter(|(w, h)| *w > 0 && *h > 0) {
            band.geometry = Some(size);
        }
        set_geometry(c, band);
        // SAFETY: SDL's live surface, under the commit lock `configure` holds.
        unsafe {
            (c.marshal)(band.parent as Proxy, SURFACE_DAMAGE, std::ptr::null(), 1, 0, 0i32, 0i32, i32::MAX, i32::MAX);
            (c.marshal)(band.parent as Proxy, SURFACE_COMMIT, std::ptr::null(), 1, 0);
        }
    }
}

/// Ends `window`'s band resize, for when nothing told it so: see the swapchain's idle check.
pub fn end_resize(window: Window) {
    if let Some(band) = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|state| state.bands.get_mut(&(window as usize)))
    {
        band.resizing = None;
    }
}

/// Destroys `window`'s band; for a window SDL is about to destroy.
pub fn forget(window: Window) {
    let _commits = crate::compositor::guard();
    let removed = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|state| state.bands.remove(&(window as usize)));
    if let (Some(band), Some(c)) = (removed, client()) {
        // SAFETY: the band's own proxies, destroyed once.
        unsafe { destroy(c, band) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_band_with_nothing_to_change_is_settled() {
        let size = Some((800, 600));
        let mut band = Band {
            parent: 0,
            xdg_surface: 0,
            xdg_toplevel: 0,
            surface: 0,
            subsurface: 0,
            buffer: 0,
            shown: None,
            geometry: None,
            geometry_set: None,
            resizing: None,
            reroute: Reroute::Idle,
            tiled: false,
            framed: false,
        };
        let target = |mode| band_target(size, 10, mode, false);
        assert!(!band.settled(target(Mode::Active), Mode::Active));
        band.shown = target(Mode::Active);
        assert!(band.settled(target(Mode::Active), Mode::Active));
        // A maximized window's band takes no input; a resize keeps committing.
        assert!(!band.settled(target(Mode::Inert), Mode::Inert));
        band.resizing = Some((None, None));
        assert!(!band.settled(target(Mode::Active), Mode::Active));
    }

    #[test]
    fn the_band_resizes_from_the_edge_it_lies_on_and_leaves_the_content_alone() {
        let content = (400.0, 300.0);
        let reach = 10.0;
        assert_eq!(classify(content, reach, 200.0, 2.0), Some(Edge::Top));
        assert_eq!(classify(content, reach, 200.0, 315.0), Some(Edge::Bottom));
        assert_eq!(classify(content, reach, 3.0, 150.0), Some(Edge::Left));
        assert_eq!(classify(content, reach, 415.0, 150.0), Some(Edge::Right));
        assert_eq!(classify(content, reach, 2.0, 2.0), Some(Edge::TopLeft));
        assert_eq!(classify(content, reach, 15.0, 2.0), Some(Edge::TopLeft), "a corner reaches along the edge");
        assert_eq!(classify(content, reach, 418.0, 318.0), Some(Edge::BottomRight));
        assert_eq!(classify(content, reach, 200.0, 150.0), None, "the content is the window's");
    }
}
