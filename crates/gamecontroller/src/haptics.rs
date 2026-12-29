//! CoreHaptics, for the rumble motors of a game controller.
//!
//! Motors only have a strength, so a pattern is one continuous event that
//! starts at once. Anything else is refused with an `NSError`.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use foundation::boxed;
use objc::class::Class;
use objc::object::Id;
use objc::sel::Sel;

use crate::{Capability, Controller, trace_controller};

const ERROR_DOMAIN: &str = "com.apple.CoreHaptics";
/// `CHHapticErrorCodeEngineNotRunning`
const NOT_RUNNING: i64 = -4805;
/// `CHHapticErrorCodeNotSupported`
const NOT_SUPPORTED: i64 = -4809;

const INTENSITY: &str = "HapticIntensity";
const INTENSITY_CONTROL: &str = "HapticIntensityControl";
const CONTINUOUS: &str = "HapticContinuous";

pub const STRING_GLOBALS: &[(&str, &str)] = &[
    ("_CHHapticEventParameterIDHapticIntensity", INTENSITY),
    (
        "_CHHapticDynamicParameterIDHapticIntensityControl",
        INTENSITY_CONTROL,
    ),
    ("_CHHapticEventTypeHapticContinuous", CONTINUOUS),
    // A motor has no sharpness, so these two change nothing.
    (
        "_CHHapticEventParameterIDHapticSharpness",
        "HapticSharpness",
    ),
    (
        "_CHHapticDynamicParameterIDHapticSharpnessControl",
        "HapticSharpnessControl",
    ),
];

/// SDL stops a rumble by itself after 65 seconds at most.
const SENT_FOR: Duration = Duration::from_secs(60);
const RENEW_AFTER: Duration = Duration::from_secs(30);

/// The motors a locality covers, in the order of [`levels`].
type Motors = [bool; 4];
const HANDLES: Motors = [true, true, false, false];
const TRIGGERS: Motors = [false, false, true, true];

#[repr(C)]
pub(crate) struct Haptics {
    capability: Capability,
    controller: *mut Controller,
}

#[derive(Clone)]
struct Parameter {
    id: String,
    value: f32,
}

#[derive(Clone)]
struct Event {
    kind: String,
    intensity: f32,
    starts_at: f64,
    /// `None` for one that lasts until it is stopped.
    lasts: Option<Duration>,
}

#[derive(Clone)]
struct Pattern {
    event: Event,
    control: f32,
}

struct Engine {
    joystick: sdl3::JoystickId,
    motors: Motors,
    running: bool,
    stopped_handler: usize,
    reset_handler: usize,
}

impl Drop for Engine {
    fn drop(&mut self) {
        objc::block::release(self.stopped_handler as Id);
        objc::block::release(self.reset_handler as Id);
    }
}

struct Player {
    /// Retained.
    engine: Id,
    pattern: Pattern,
}

impl Drop for Player {
    fn drop(&mut self) {
        stop(|playing| playing.player == std::ptr::from_ref(self) as usize);
        objc::arc::release(self.engine);
    }
}

/// A player that has started and not stopped.
struct Playing {
    player: usize,
    engine: usize,
    joystick: sdl3::JoystickId,
    motors: Motors,
    strength: f32,
    until: Option<Instant>,
    sent: Instant,
}

/// Locked before `CONTROLLERS`, never after it.
static PLAYING: Mutex<Vec<Playing>> = Mutex::new(Vec::new());

/// How strongly each motor of `joystick` runs: the strongest player wins.
fn levels(playing: &[Playing], joystick: sdl3::JoystickId) -> [u16; 4] {
    std::array::from_fn(|motor| {
        let strength = playing
            .iter()
            .filter(|p| p.joystick == joystick && p.motors[motor])
            .map(|p| p.strength)
            .fold(0.0, f32::max);
        (strength * f32::from(u16::MAX)).round() as u16
    })
}

/// Give `joystick` its motor levels. False once it is disconnected.
fn send(playing: &mut [Playing], joystick: sdl3::JoystickId) -> bool {
    let [low, high, left, right] = levels(playing, joystick);
    trace_controller(format_args!(
        "rumble id={joystick} low={low} high={high} left={left} right={right}"
    ));
    let sent = crate::with_gamepad(joystick, |gamepad| {
        let ms = SENT_FOR.as_millis() as u32;
        // SAFETY: `with_gamepad` keeps the handle open during this call.
        unsafe {
            if sdl3::gamepad_properties(gamepad).trigger_rumble {
                sdl3::rumble_gamepad_triggers(gamepad, left, right, ms);
            }
            sdl3::rumble_gamepad(gamepad, low, high, ms);
        }
    });
    let now = Instant::now();
    for p in playing.iter_mut().filter(|p| p.joystick == joystick) {
        p.sent = now;
    }
    sent.is_some()
}

fn stop(matches: impl Fn(&Playing) -> bool) {
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = Vec::new();
    playing.retain(|p| {
        let stops = matches(p);
        if stops && !changed.contains(&p.joystick) {
            changed.push(p.joystick);
        }
        !stops
    });
    for joystick in changed {
        send(&mut playing, joystick);
    }
}

/// End the players whose time is over, and renew the others before SDL stops
/// them.
pub(crate) fn poll() {
    let now = Instant::now();
    stop(|p| p.until.is_some_and(|until| until <= now));
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(due) = playing.iter().find(|p| now >= p.sent + RENEW_AFTER) {
        let joystick = due.joystick;
        if !send(&mut playing, joystick) {
            playing.retain(|p| p.joystick != joystick);
        }
    }
}

fn text(string: Id) -> String {
    // SAFETY: callers pass a string argument of a CoreHaptics method, or nil.
    unsafe { corefoundation::string::as_string(string as CFTypeRef) }
        .map(|s| String::from_utf8_lossy(&s.utf8()).into_owned())
        .unwrap_or_default()
}

/// # Safety
///
/// `out` must be null or a writable `NSError **`.
unsafe fn fail(out: *mut Id, code: i64, why: &str) {
    trace_controller(format_args!("CoreHaptics: {why}"));
    if !out.is_null() {
        // SAFETY: the caller's obligation.
        unsafe { *out = foundation::error::make(ERROR_DOMAIN, code, why) };
    }
}

fn class<T: 'static>(name: &'static std::ffi::CStr) -> &'static Class {
    objc::class::lookup(name).unwrap_or_else(|| boxed::register::<T>(name, None))
}

fn engine_class() -> &'static Class {
    class::<Engine>(c"CHHapticEngine")
}
fn pattern_class() -> &'static Class {
    class::<Pattern>(c"CHHapticPattern")
}
fn event_class() -> &'static Class {
    class::<Event>(c"CHHapticEvent")
}
fn event_parameter_class() -> &'static Class {
    class::<Parameter>(c"CHHapticEventParameter")
}
fn dynamic_parameter_class() -> &'static Class {
    class::<Parameter>(c"CHHapticDynamicParameter")
}
/// The object behind Apple's `id<CHHapticPatternPlayer>`.
fn player_class() -> &'static Class {
    class::<Player>(c"__CHHapticPatternPlayer")
}

fn engine<'a>(object: Id) -> Option<&'a mut Engine> {
    // SAFETY: a receiver or a reference this module retains.
    unsafe { boxed::contents(object, engine_class()) }
}

fn player<'a>(object: Id) -> Option<&'a mut Player> {
    // SAFETY: a receiver.
    unsafe { boxed::contents(object, player_class()) }
}

/// The contents of every `T` in an `NSArray`.
///
/// # Safety
///
/// `array` must be null or a live object.
unsafe fn all<T: Clone + 'static>(array: Id, class: &'static Class) -> Vec<T> {
    // SAFETY: the caller's obligation, and an array's elements are live.
    unsafe { foundation::elements_of(array) }
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| unsafe { boxed::contents::<T>(e as Id, class) }.cloned())
        .collect()
}

fn value_of(parameters: &[Parameter], id: &str) -> Option<f32> {
    let found = parameters.iter().rev().find(|p| p.id == id)?;
    Some(found.value.clamp(0.0, 1.0))
}

pub(crate) fn make(controller: *mut Controller) -> Id {
    let class = objc::class::lookup(c"GCDeviceHaptics").expect("GameController is bootstrapped");
    // SAFETY: `Haptics` is the layout `bootstrap` registered.
    unsafe {
        let haptics: *mut Haptics = crate::allocate(class);
        if !haptics.is_null() {
            (*haptics).controller = controller;
        }
        haptics as Id
    }
}

/// The joystick of a `GCDeviceHaptics`, and the motors it has.
fn motors_of(haptics: Id) -> (sdl3::JoystickId, Motors) {
    // SAFETY: a controller made this receiver, and controllers are never freed.
    let joystick = unsafe { (*(*(haptics as *const Haptics)).controller).id };
    let properties = crate::with_gamepad(joystick, |gamepad| {
        // SAFETY: `with_gamepad` keeps the handle open during this call.
        unsafe { sdl3::gamepad_properties(gamepad) }
    })
    .unwrap_or_default();
    let (handles, triggers) = (properties.rumble, properties.trigger_rumble);
    (joystick, [handles, handles, triggers, triggers])
}

fn covered(locality: &str) -> Option<Motors> {
    Some(match locality {
        "Default" | "All" => [true; 4],
        "Handles" => HANDLES,
        "LeftHandle" => [true, false, false, false],
        "RightHandle" => [false, true, false, false],
        "Triggers" => TRIGGERS,
        "LeftTrigger" => [false, false, true, false],
        "RightTrigger" => [false, false, false, true],
        _ => return None,
    })
}

/// The motors a locality reaches on a controller, `None` when there are none.
fn reached(locality: &str, has: Motors) -> Option<Motors> {
    let covers = covered(locality)?;
    let motors: Motors = std::array::from_fn(|i| covers[i] && has[i]);
    motors.contains(&true).then_some(motors)
}

unsafe extern "C" fn supported_localities(receiver: Id, _sel: Sel) -> Id {
    let (_, has) = motors_of(receiver);
    let names: Vec<_> = crate::STRING_GLOBALS
        .iter()
        .filter(|(symbol, _)| symbol.starts_with("_GCHapticsLocality"))
        .filter(|(_, locality)| reached(locality, has).is_some())
        .map(|(_, locality)| corefoundation::base::interned_name(locality) as *const c_void)
        .collect();
    let set = corefoundation::collections::new_set(&names, Policy::from_type_callbacks());
    // SAFETY: a fresh set.
    unsafe { corefoundation::api::CFAutorelease(set) as Id }
}

unsafe extern "C" fn create_engine_with_locality(receiver: Id, _sel: Sel, locality: Id) -> Id {
    let locality = text(locality);
    let (joystick, has) = motors_of(receiver);
    let motors = reached(&locality, has);
    trace_controller(format_args!(
        "createEngineWithLocality: id={joystick} {locality:?} -> {motors:?}"
    ));
    let Some(motors) = motors else {
        return std::ptr::null_mut();
    };
    objc::arc::autorelease(boxed::make(
        engine_class(),
        Engine {
            joystick,
            motors,
            running: false,
            stopped_handler: 0,
            reset_handler: 0,
        },
    ))
}

unsafe extern "C" fn engine_start(receiver: Id, _sel: Sel, error: *mut Id) -> bool {
    let Some(engine) = engine(receiver) else {
        return false;
    };
    engine.running = crate::with_gamepad(engine.joystick, |_| ()).is_some();
    if !engine.running {
        // SAFETY: the guest's `NSError **`.
        unsafe { fail(error, NOT_RUNNING, "The controller is not connected.") };
    }
    engine.running
}

unsafe extern "C" fn engine_stop(receiver: Id, _sel: Sel, completion: Id) {
    if let Some(engine) = engine(receiver) {
        engine.running = false;
        stop(|p| p.engine == receiver as usize);
    }
    // SAFETY: null or a `void (^)(NSError *)`.
    unsafe {
        if let Some(invoke) = objc::block::invoke(completion) {
            let f: unsafe extern "C" fn(Id, Id) = std::mem::transmute(invoke);
            darwin::call_as_darwin!(f(completion, std::ptr::null_mut()));
        }
    }
}

// Nothing outside the guest stops or resets an engine here, so the two
// handlers are kept and never called.
unsafe extern "C" fn set_stopped_handler(receiver: Id, _sel: Sel, block: Id) {
    if let Some(engine) = engine(receiver) {
        crate::replace_block(&mut engine.stopped_handler, block);
    }
}
unsafe extern "C" fn stopped_handler(receiver: Id, _sel: Sel) -> Id {
    engine(receiver).map_or(0, |e| e.stopped_handler) as Id
}
unsafe extern "C" fn set_reset_handler(receiver: Id, _sel: Sel, block: Id) {
    if let Some(engine) = engine(receiver) {
        crate::replace_block(&mut engine.reset_handler, block);
    }
}
unsafe extern "C" fn reset_handler(receiver: Id, _sel: Sel) -> Id {
    engine(receiver).map_or(0, |e| e.reset_handler) as Id
}

unsafe extern "C" fn create_player(receiver: Id, _sel: Sel, pattern: Id, error: *mut Id) -> Id {
    // SAFETY: a guest argument, null or a live object.
    let Some(pattern) = (unsafe { boxed::contents::<Pattern>(pattern, pattern_class()) }) else {
        // SAFETY: the guest's `NSError **`.
        unsafe { fail(error, NOT_SUPPORTED, "A player needs a pattern.") };
        return std::ptr::null_mut();
    };
    objc::arc::autorelease(boxed::make(
        player_class(),
        Player {
            engine: objc::arc::retain(receiver),
            pattern: pattern.clone(),
        },
    ))
}

unsafe extern "C" fn init_parameter(receiver: Id, _sel: Sel, id: Id, value: f32) -> Id {
    let id = text(id);
    // SAFETY: a fresh instance of a parameter class.
    unsafe { boxed::fill(receiver, Parameter { id, value }) };
    receiver
}

// FIXME (ACCURACY): a parameter applies when it is sent, whatever its time.
unsafe extern "C" fn init_dynamic_parameter(
    receiver: Id,
    sel: Sel,
    id: Id,
    value: f32,
    _relative_time: f64,
) -> Id {
    // SAFETY: the same body as an event parameter.
    unsafe { init_parameter(receiver, sel, id, value) }
}

unsafe extern "C" fn init_event(
    receiver: Id,
    _sel: Sel,
    kind: Id,
    parameters: Id,
    relative_time: f64,
    duration: f64,
) -> Id {
    // SAFETY: a guest array, or nil.
    let parameters: Vec<Parameter> = unsafe { all(parameters, event_parameter_class()) };
    let event = Event {
        kind: text(kind),
        intensity: value_of(&parameters, INTENSITY).unwrap_or(1.0),
        starts_at: relative_time,
        // `GCHapticDurationInfinite` is out of a `Duration`'s range.
        lasts: Duration::try_from_secs_f64(duration).ok(),
    };
    // SAFETY: a fresh instance.
    unsafe { boxed::fill(receiver, event) };
    receiver
}

/// Why these events are not something a motor can play.
fn refusal(events: &[Event]) -> Option<&'static str> {
    match events {
        [event] if event.kind != CONTINUOUS => Some("Only continuous events are supported."),
        [event] if event.starts_at > 0.0 => Some("Delayed events are not supported."),
        [_] => None,
        _ => Some("A pattern must have one event."),
    }
}

unsafe extern "C" fn init_pattern(
    receiver: Id,
    _sel: Sel,
    events: Id,
    parameters: Id,
    error: *mut Id,
) -> Id {
    // SAFETY: guest arrays, or nil.
    let (events, parameters) = unsafe {
        (
            all::<Event>(events, event_class()),
            all::<Parameter>(parameters, dynamic_parameter_class()),
        )
    };
    if let Some(why) = refusal(&events) {
        // SAFETY: the guest's `NSError **`; a failed `init` gives up its receiver.
        unsafe { fail(error, NOT_SUPPORTED, why) };
        objc::arc::release(receiver);
        return std::ptr::null_mut();
    }
    let pattern = Pattern {
        event: events[0].clone(),
        control: value_of(&parameters, INTENSITY_CONTROL).unwrap_or(1.0),
    };
    // SAFETY: a fresh instance.
    unsafe { boxed::fill(receiver, pattern) };
    receiver
}

unsafe extern "C" fn player_start(receiver: Id, _sel: Sel, _at: f64, error: *mut Id) -> bool {
    let Some(player) = player(receiver) else {
        return false;
    };
    let Some(engine) = engine(player.engine).filter(|e| e.running) else {
        // SAFETY: the guest's `NSError **`.
        unsafe { fail(error, NOT_RUNNING, "The haptic engine is not running.") };
        return false;
    };
    let now = Instant::now();
    let id = std::ptr::from_ref(player) as usize;
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    playing.retain(|p| p.player != id);
    playing.push(Playing {
        player: id,
        engine: player.engine as usize,
        joystick: engine.joystick,
        motors: engine.motors,
        strength: player.pattern.event.intensity * player.pattern.control,
        until: player.pattern.event.lasts.and_then(|d| now.checked_add(d)),
        sent: now,
    });
    send(&mut playing, engine.joystick);
    true
}

unsafe extern "C" fn player_stop(receiver: Id, _sel: Sel, _at: f64, _error: *mut Id) -> bool {
    unsafe { player_cancel(receiver, _sel, _error) }
}

unsafe extern "C" fn player_cancel(receiver: Id, _sel: Sel, _error: *mut Id) -> bool {
    if let Some(player) = player(receiver) {
        let id = std::ptr::from_ref(player) as usize;
        stop(|p| p.player == id);
    }
    true
}

unsafe extern "C" fn player_send_parameters(
    receiver: Id,
    _sel: Sel,
    parameters: Id,
    _at: f64,
    _error: *mut Id,
) -> bool {
    let Some(player) = player(receiver) else {
        return false;
    };
    // SAFETY: a guest array, or nil.
    let parameters: Vec<Parameter> = unsafe { all(parameters, dynamic_parameter_class()) };
    let Some(control) = value_of(&parameters, INTENSITY_CONTROL) else {
        return true;
    };
    player.pattern.control = control;
    let id = std::ptr::from_ref(player) as usize;
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = playing.iter_mut().find(|p| p.player == id) {
        p.strength = player.pattern.event.intensity * control;
        let joystick = p.joystick;
        send(&mut playing, joystick);
    }
    true
}

/// Install the classes and methods. Called once, by [`crate::bootstrap`].
pub(crate) fn bootstrap() {
    let methods = |class: &'static Class,
                   methods: &[(&str, *const c_void, &'static std::ffi::CStr)]| {
        for (name, implementation, types) in methods {
            class.replace_method(objc::sel::get(name), *implementation, types);
        }
    };
    methods(
        crate::register(c"GCDeviceHaptics", None, size_of::<Haptics>()),
        &[
            (
                "supportedLocalities",
                supported_localities as *const c_void,
                c"@16@0:8",
            ),
            (
                "createEngineWithLocality:",
                create_engine_with_locality as *const c_void,
                c"@24@0:8@16",
            ),
        ],
    );
    methods(
        engine_class(),
        &[
            (
                "startAndReturnError:",
                engine_start as *const c_void,
                c"B24@0:8^@16",
            ),
            (
                "stopWithCompletionHandler:",
                engine_stop as *const c_void,
                c"v24@0:8@?16",
            ),
            (
                "createPlayerWithPattern:error:",
                create_player as *const c_void,
                c"@32@0:8@16^@24",
            ),
            (
                "stoppedHandler",
                stopped_handler as *const c_void,
                c"@?16@0:8",
            ),
            (
                "setStoppedHandler:",
                set_stopped_handler as *const c_void,
                c"v24@0:8@?16",
            ),
            ("resetHandler", reset_handler as *const c_void, c"@?16@0:8"),
            (
                "setResetHandler:",
                set_reset_handler as *const c_void,
                c"v24@0:8@?16",
            ),
        ],
    );
    methods(
        event_parameter_class(),
        &[(
            "initWithParameterID:value:",
            init_parameter as *const c_void,
            c"@28@0:8@16f24",
        )],
    );
    methods(
        dynamic_parameter_class(),
        &[(
            "initWithParameterID:value:relativeTime:",
            init_dynamic_parameter as *const c_void,
            c"@36@0:8@16f24d28",
        )],
    );
    methods(
        event_class(),
        &[(
            "initWithEventType:parameters:relativeTime:duration:",
            init_event as *const c_void,
            c"@48@0:8@16@24d32d40",
        )],
    );
    methods(
        pattern_class(),
        &[(
            "initWithEvents:parameters:error:",
            init_pattern as *const c_void,
            c"@40@0:8@16@24^@32",
        )],
    );
    methods(
        player_class(),
        &[
            (
                "startAtTime:error:",
                player_start as *const c_void,
                c"B32@0:8d16^@24",
            ),
            (
                "stopAtTime:error:",
                player_stop as *const c_void,
                c"B32@0:8d16^@24",
            ),
            (
                "cancelAndReturnError:",
                player_cancel as *const c_void,
                c"B24@0:8^@16",
            ),
            (
                "sendParameters:atTime:error:",
                player_send_parameters as *const c_void,
                c"B40@0:8@16d24^@32",
            ),
        ],
    );
}

/// The symbols CoreHaptics.framework exports.
pub fn data_symbols() -> Vec<(String, u64)> {
    crate::bootstrap();
    let mut out = crate::class_symbols(&[
        "CHHapticEngine",
        "CHHapticPattern",
        "CHHapticEvent",
        "CHHapticEventParameter",
        "CHHapticDynamicParameter",
    ]);
    out.extend(corefoundation::base::string_globals(STRING_GLOBALS));
    out
}

/// Resolve a CoreHaptics data symbol, with or without Mach-O's underscore.
pub fn symbol(name: &str) -> Option<u64> {
    crate::find_symbol(data_symbols(), name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    fn event(kind: &str, starts_at: f64) -> Event {
        Event {
            kind: kind.into(),
            intensity: 1.0,
            starts_at,
            lasts: None,
        }
    }

    #[test]
    fn a_pattern_a_motor_cannot_play_is_refused() {
        assert_eq!(refusal(&[event(CONTINUOUS, 0.0)]), None);
        assert!(refusal(&[]).is_some());
        assert!(refusal(&[event("HapticTransient", 0.0)]).is_some());
        assert!(refusal(&[event(CONTINUOUS, 1.0)]).is_some());
        assert!(refusal(&[event(CONTINUOUS, 0.0), event(CONTINUOUS, 0.0)]).is_some());
    }

    #[test]
    fn a_locality_reaches_only_the_motors_the_controller_has() {
        assert_eq!(reached("Handles", HANDLES), Some(HANDLES));
        assert_eq!(reached("Default", HANDLES), Some(HANDLES));
        assert_eq!(reached("Triggers", HANDLES), None);
        assert_eq!(
            reached("RightTrigger", [true; 4]),
            Some([false, false, false, true])
        );
        assert_eq!(reached("Elsewhere", [true; 4]), None);
    }

    #[test]
    fn the_strongest_player_sets_a_motors_level() {
        let playing = |joystick, motors, strength| Playing {
            player: 0,
            engine: 0,
            joystick,
            motors,
            strength,
            until: None,
            sent: Instant::now(),
        };
        let all = [
            playing(1, HANDLES, 0.5),
            playing(1, [true, false, false, false], 1.0),
            playing(2, TRIGGERS, 1.0),
        ];
        assert_eq!(levels(&all, 1), [65535, 32768, 0, 0]);
        assert_eq!(levels(&all, 2), [0, 0, 65535, 65535]);
        assert_eq!(levels(&all, 3), [0; 4]);
    }

    /// `objc_msgSend` with this signature.
    macro_rules! send {
        ($object:expr, $sel:literal $(, $arg:expr => $type:ty)* ; $result:ty) => {{
            let f: unsafe extern "C" fn(Id, Sel $(, $type)*) -> $result =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            unsafe { f($object, objc::sel::get($sel) $(, $arg)*) }
        }};
    }

    fn alloc(name: &CStr) -> Id {
        objc::object::create_instance(objc::class::lookup(name).expect("a class"), 0)
    }

    fn string(symbol: &str) -> Id {
        let find = STRING_GLOBALS.iter().chain(crate::STRING_GLOBALS);
        let (_, text) = find.clone().find(|(s, _)| *s == symbol).expect("a symbol");
        corefoundation::base::interned_name(text) as Id
    }

    fn array(object: Id) -> Id {
        corefoundation::collections::new_array(
            &[object as *const c_void],
            Policy::from_type_callbacks(),
            false,
        ) as Id
    }

    /// The calls SDL's GameController driver makes to rumble a controller.
    #[test]
    fn sdls_rumble_calls_reach_the_motors() {
        if !sdl3::available() || !sdl3::virtual_joystick::available() {
            return;
        }
        static LEVELS: Mutex<Vec<(u16, u16)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn rumble(_: *mut c_void, low: u16, high: u16) -> bool {
            LEVELS.lock().unwrap().push((low, high));
            true
        }
        let last = || LEVELS.lock().unwrap().last().copied();
        assert!(crate::sdl_ready());
        let joystick = sdl3::virtual_joystick::attach(&sdl3::virtual_joystick::Desc {
            kind: 1,
            naxes: 6,
            nbuttons: 15,
            rumble: Some(rumble),
            ..Default::default()
        })
        .expect("virtual gamepad attachment");
        crate::bootstrap();
        crate::sync_devices(false);
        let controller = crate::CONTROLLERS
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.id == joystick)
            .map(|r| r.object as Id)
            .expect("the virtual gamepad is a GCController");

        let haptics = send!(controller, "haptics"; Id);
        let localities = send!(haptics, "supportedLocalities"; Id);
        let has = |name| send!(localities, "containsObject:", string(name) => Id; bool);
        assert!(has("_GCHapticsLocalityHandles"));
        assert!(!has("_GCHapticsLocalityTriggers"));

        let mut error: Id = std::ptr::null_mut();
        let error = &raw mut error;
        let engine_at = |name| send!(haptics, "createEngineWithLocality:", string(name) => Id; Id);
        assert!(engine_at("_GCHapticsLocalityLeftTrigger").is_null());
        let motor = |name| {
            let engine = engine_at(name);
            let started = send!(engine, "startAndReturnError:", error => *mut Id; bool);
            assert!(started);
            let strength = send!(
                alloc(c"CHHapticEventParameter"), "initWithParameterID:value:",
                string("_CHHapticEventParameterIDHapticIntensity") => Id, 1.0 => f32; Id
            );
            let event = send!(
                alloc(c"CHHapticEvent"), "initWithEventType:parameters:relativeTime:duration:",
                string("_CHHapticEventTypeHapticContinuous") => Id, array(strength) => Id,
                0.0 => f64, f64::INFINITY => f64; Id
            );
            let pattern = send!(
                alloc(c"CHHapticPattern"), "initWithEvents:parameters:error:",
                array(event) => Id, std::ptr::null_mut() => Id, error => *mut Id; Id
            );
            let player = send!(
                engine, "createPlayerWithPattern:error:",
                pattern => Id, error => *mut Id; Id
            );
            assert!(!player.is_null());
            (engine, player)
        };
        let set = |player, value: f32| {
            let control = send!(
                alloc(c"CHHapticDynamicParameter"), "initWithParameterID:value:relativeTime:",
                string("_CHHapticDynamicParameterIDHapticIntensityControl") => Id,
                value => f32, 0.0 => f64; Id
            );
            let sent = send!(
                player, "sendParameters:atTime:error:",
                array(control) => Id, 0.0 => f64, error => *mut Id; bool
            );
            assert!(sent);
        };
        let start =
            |player| send!(player, "startAtTime:error:", 0.0 => f64, error => *mut Id; bool);

        let (low_engine, low) = motor("_GCHapticsLocalityLeftHandle");
        let (_, high) = motor("_GCHapticsLocalityRightHandle");
        set(low, 1.0);
        assert_eq!(last(), None, "a parameter alone starts nothing");
        assert!(start(low));
        assert_eq!(last(), Some((65535, 0)));
        set(high, 0.5);
        assert!(start(high));
        assert_eq!(last(), Some((65535, 32768)));
        set(low, 0.25);
        assert_eq!(last(), Some((16384, 32768)));
        let stopped = send!(high, "stopAtTime:error:", 0.0 => f64, error => *mut Id; bool);
        assert!(stopped);
        assert_eq!(last(), Some((16384, 0)));
        send!(low_engine, "stopWithCompletionHandler:", std::ptr::null_mut() => Id; ());
        assert_eq!(last(), Some((0, 0)));
        assert!(!start(low), "its engine has stopped");
        assert!(unsafe { !(*error).is_null() });

        assert!(sdl3::virtual_joystick::detach(joystick));
        crate::sync_devices(false);
        let restarted = send!(low_engine, "startAndReturnError:", error => *mut Id; bool);
        assert!(!restarted, "the controller is gone");
    }
}
