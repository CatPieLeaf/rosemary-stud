//! Keys, mouse buttons and controller inputs that act as others.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// `from:to` pairs separated by commas. A key is its `SDL_Scancode` in decimal, a mouse button
/// `mouse` and SDL's number, a controller input `pad` and its [`pad`] number.
pub const ENV: &str = "ROSEMARY_KEY_MAP";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Input {
    Key(u32),
    Mouse(u8),
    Pad(u8),
}

/// A controller's inputs in one numbering: its buttons as `SDL_GamepadButton` has them, then the
/// two halves of each `SDL_GamepadAxis`.
pub mod pad {
    pub const AXES: u8 = 32;
    pub const COUNT: u8 = AXES + 2 * crate::gamepad_axis::COUNT as u8;

    pub const fn half(axis: i32, negative: bool) -> u8 {
        AXES + 2 * axis as u8 + negative as u8
    }

    pub const fn is_input(code: u8) -> bool {
        code < crate::gamepad_button::COUNT as u8 || (code >= AXES && code < COUNT)
    }
}

type Pairs = Vec<(Input, Input)>;

fn parse_input(text: &str) -> Option<Input> {
    use crate::keycodes::scancode;
    if let Some(button) = text.strip_prefix("mouse") {
        // A button is a bit of SDL's 32-bit mask.
        return button.parse().ok().filter(|b| (1..=32).contains(b)).map(Input::Mouse);
    }
    if let Some(code) = text.strip_prefix("pad") {
        return code.parse().ok().filter(|c| pad::is_input(*c)).map(Input::Pad);
    }
    let key = text.parse().ok()?;
    ((scancode::A..scancode::LCTRL).contains(&key) && key != scancode::CAPSLOCK).then_some(Input::Key(key))
}

fn parse(value: &str) -> Option<Pairs> {
    let mut map = Pairs::new();
    for pair in value.split(',').map(str::trim).filter(|pair| !pair.is_empty()) {
        let (from, to) = pair.split_once(':')?;
        let (from, to) = (parse_input(from.trim())?, parse_input(to.trim())?);
        if map.iter().any(|(taken, _)| *taken == from) {
            return None;
        }
        map.push((from, to));
    }
    Some(map)
}

pub fn map() -> &'static [(Input, Input)] {
    static MAP: OnceLock<Pairs> = OnceLock::new();
    MAP.get_or_init(|| {
        let value = std::env::var(ENV).unwrap_or_default();
        parse(&value).unwrap_or_else(|| {
            eprintln!("rosemary: input: {ENV}={value} is not recognised; nothing is mapped");
            Pairs::new()
        })
    })
}

/// What is held, as what it was pressed as: typing may start before it is let go.
static HELD: Mutex<Pairs> = Mutex::new(Pairs::new());

fn held() -> std::sync::MutexGuard<'static, Pairs> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a press or release of `input` acts as. Nothing is mapped while text is being typed.
pub fn act(input: Input, down: bool, typing: bool) -> Input {
    act_with(map(), &mut held(), input, down, typing)
}

fn act_with(map: &[(Input, Input)], held: &mut Pairs, input: Input, down: bool, typing: bool) -> Input {
    let Some((_, to)) = map.iter().find(|(from, _)| *from == input) else {
        return input;
    };
    let before = held.iter().position(|(from, _)| *from == input);
    match (down, before) {
        // A repeat.
        (true, Some(at)) => held[at].1,
        (true, None) => {
            let to = if typing { input } else { *to };
            held.push((input, to));
            to
        }
        (false, Some(at)) => held.swap_remove(at).1,
        (false, None) => input,
    }
}

/// Whether an input that maps to something was pressed and not yet let go.
pub fn is_held(input: Input) -> bool {
    held().iter().any(|(from, _)| *from == input)
}

/// The inputs held as something else.
pub fn held_as_others() -> Pairs {
    held().iter().filter(|(from, to)| from != to).copied().collect()
}

/// Whether the program sees a key as held; `down` tells whether the keyboard's own is.
pub fn key_held(scancode: u32, down: impl Fn(u32) -> bool) -> bool {
    match map().is_empty() {
        true => down(scancode),
        false => key_held_with(&held(), scancode, down),
    }
}

fn key_held_with(held: &[(Input, Input)], scancode: u32, down: impl Fn(u32) -> bool) -> bool {
    let key = Input::Key(scancode);
    let own = held.iter().find(|(from, _)| *from == key).is_none_or(|(_, to)| *to == key);
    (own && down(scancode))
        || held.iter().any(|(from, to)| {
            *to == key
                && match from {
                    Input::Key(from) => down(*from),
                    _ => true,
                }
        })
}

/// `mask` without the mouse buttons held as something else.
pub fn own_buttons(mask: u32) -> u32 {
    if map().is_empty() {
        return mask;
    }
    held().iter().filter(|(from, to)| from != to).fold(mask, |mask, (from, _)| match from {
        Input::Mouse(button) => mask & !crate::mouse::mask(*button),
        _ => mask,
    })
}

/// Whether a controller input is mapped, or mapped to.
pub fn has_pad() -> bool {
    map().iter().any(|(from, to)| matches!(from, Input::Pad(_)) || matches!(to, Input::Pad(_)))
}

/// The controller inputs held by a key or a mouse button, a bit each.
static PRESSED_PADS: AtomicU64 = AtomicU64::new(0);

pub fn press_pad(code: u8, down: bool) {
    match down {
        true => PRESSED_PADS.fetch_or(1 << code, Ordering::Relaxed),
        false => PRESSED_PADS.fetch_and(!(1 << code), Ordering::Relaxed),
    };
}

/// How far a controller input the program reads is pressed, 0 to 1, from how far its own are.
pub(crate) fn pad_value(code: u8, own: impl Fn(u8) -> f32) -> f32 {
    pad_value_with(map(), PRESSED_PADS.load(Ordering::Relaxed), code, own)
}

fn pad_value_with(map: &[(Input, Input)], pressed: u64, code: u8, own: impl Fn(u8) -> f32) -> f32 {
    let input = Input::Pad(code);
    let itself = match map.iter().any(|(from, _)| *from == input) {
        true => 0.0,
        false => own(code),
    };
    map.iter()
        .filter(|(_, to)| *to == input)
        .filter_map(|(from, _)| match from {
            Input::Pad(from) => Some(own(*from)),
            _ => None,
        })
        .fold(itself.max((pressed >> code & 1) as f32), f32::max)
}

/// Whether an analogue input counts as pressed: from halfway, as a resting stick is never at 0.
pub fn is_pressed(value: f32) -> bool {
    value >= 0.5
}

#[cfg(test)]
mod tests {
    use super::Input::*;
    use super::*;

    #[test]
    fn a_map_is_one_input_to_one_input() {
        assert_eq!(parse("8:9, 9:8"), Some(vec![(Key(8), Key(9)), (Key(9), Key(8))]));
        assert_eq!(
            parse("mouse4:44,8:mouse1,pad0:pad1,pad43:8"),
            Some(vec![(Mouse(4), Key(44)), (Key(8), Mouse(1)), (Pad(0), Pad(1)), (Pad(43), Key(8))])
        );
        assert_eq!(parse(""), Some(vec![]));
        for bad in [
            "8", "8:9,8:10", "8:224", "225:8", "57:8", "8:9999", "e:f", "mouse0:8", "mouse33:8", "pad26:8", "pad44:8",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_input_is_let_go_as_it_was_pressed() {
        let (map, mut held) = ([(Key(8), Key(9)), (Mouse(4), Key(9))], Pairs::new());
        assert_eq!(act_with(&map, &mut held, Key(10), true, false), Key(10));
        assert_eq!(act_with(&map, &mut held, Key(8), true, false), Key(9));
        assert!(key_held_with(&held, 9, |code| code == 8) && !key_held_with(&held, 8, |code| code == 8));
        // Typing began meanwhile.
        assert_eq!(act_with(&map, &mut held, Key(8), false, true), Key(9));
        assert!(held.is_empty());
        assert_eq!(act_with(&map, &mut held, Key(8), true, true), Key(8));
        assert!(key_held_with(&held, 8, |code| code == 8) && !key_held_with(&held, 9, |code| code == 8));
        assert_eq!(act_with(&map, &mut held, Key(8), false, false), Key(8));
        assert_eq!(act_with(&map, &mut held, Mouse(4), true, false), Key(9));
        assert!(key_held_with(&held, 9, |_| false));
        assert_eq!(act_with(&map, &mut held, Mouse(4), false, false), Key(9));
        assert!(!key_held_with(&held, 9, |_| false));
    }

    #[test]
    fn a_controller_input_reads_as_what_is_mapped_to_it() {
        // A and B swapped, the left stick's right half as the right trigger, a key as Y.
        let right = pad::half(crate::gamepad_axis::LEFT_X, false);
        let trigger = pad::half(crate::gamepad_axis::RIGHT_TRIGGER, false);
        let map = [(Pad(0), Pad(1)), (Pad(1), Pad(0)), (Pad(right), Pad(trigger)), (Key(8), Pad(3))];
        let own = |code: u8| if code == 0 { 1.0 } else if code == right { 0.25 } else { 0.0 };
        assert_eq!(pad_value_with(&map, 0, 0, own), 0.0);
        assert_eq!(pad_value_with(&map, 0, 1, own), 1.0);
        assert_eq!(pad_value_with(&map, 0, right, own), 0.0);
        assert_eq!(pad_value_with(&map, 0, trigger, own), 0.25);
        assert_eq!(pad_value_with(&map, 1 << 3, 3, own), 1.0);
    }
}
