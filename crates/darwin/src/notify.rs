//! libnotify: named notifications, posted and polled by token.

use std::collections::HashMap;
use std::ffi::{CStr, c_char};
use std::sync::Mutex;

/// `<notify.h>`'s status codes.
const NOTIFY_STATUS_OK: u32 = 0;
const NOTIFY_STATUS_INVALID_NAME: u32 = 1;
const NOTIFY_STATUS_INVALID_TOKEN: u32 = 2;

struct Registration {
    name: String,
    /// Whether a post has arrived since the last check; set at registration,
    /// as libnotify reports the first check as a change.
    posted: bool,
}

#[derive(Default)]
struct Notifications {
    next: i32,
    tokens: HashMap<i32, Registration>,
    state: HashMap<String, u64>,
}

static NOTIFICATIONS: Mutex<Option<Notifications>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Notifications) -> R) -> R {
    let mut guard = NOTIFICATIONS.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(Notifications::default))
}

fn name_of(name: *const c_char) -> Option<String> {
    (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
}

// FIXME (ACCURACY): notifications stay within this process; macOS carries them
// between processes through notifyd.
unsafe extern "C" fn register_check(name: *const c_char, token: *mut i32) -> u32 {
    let Some(name) = name_of(name) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if token.is_null() {
        return NOTIFY_STATUS_INVALID_TOKEN;
    }
    let id = with(|n| {
        n.next += 1;
        n.tokens.insert(n.next, Registration { name, posted: true });
        n.next
    });
    unsafe { token.write(id) };
    NOTIFY_STATUS_OK
}

unsafe extern "C" fn check(token: i32, changed: *mut i32) -> u32 {
    let posted = with(|n| n.tokens.get_mut(&token).map(|r| std::mem::take(&mut r.posted)));
    match posted {
        Some(posted) => {
            if !changed.is_null() {
                unsafe { changed.write(posted as i32) };
            }
            NOTIFY_STATUS_OK
        }
        None => NOTIFY_STATUS_INVALID_TOKEN,
    }
}

unsafe extern "C" fn post(name: *const c_char) -> u32 {
    let Some(name) = name_of(name) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    with(|n| n.tokens.values_mut().filter(|r| r.name == name).for_each(|r| r.posted = true));
    NOTIFY_STATUS_OK
}

extern "C" fn cancel(token: i32) -> u32 {
    match with(|n| n.tokens.remove(&token)) {
        Some(_) => NOTIFY_STATUS_OK,
        None => NOTIFY_STATUS_INVALID_TOKEN,
    }
}

unsafe extern "C" fn get_state(token: i32, state: *mut u64) -> u32 {
    let value = with(|n| {
        let name = &n.tokens.get(&token)?.name;
        Some(n.state.get(name).copied().unwrap_or(0))
    });
    match value {
        Some(value) => {
            if !state.is_null() {
                unsafe { state.write(value) };
            }
            NOTIFY_STATUS_OK
        }
        None => NOTIFY_STATUS_INVALID_TOKEN,
    }
}

extern "C" fn set_state(token: i32, state: u64) -> u32 {
    let set = with(|n| {
        let name = n.tokens.get(&token)?.name.clone();
        n.state.insert(name, state);
        Some(())
    });
    match set {
        Some(()) => NOTIFY_STATUS_OK,
        None => NOTIFY_STATUS_INVALID_TOKEN,
    }
}

// FIXME (ACCURACY): a monitored file never posts; nothing here watches it.
extern "C" fn monitor_file(token: i32, _path: *const c_char, _flags: i32) -> u32 {
    match with(|n| n.tokens.contains_key(&token)) {
        true => NOTIFY_STATUS_OK,
        false => NOTIFY_STATUS_INVALID_TOKEN,
    }
}

exports::exports! {
    functions in crate::library::SYSTEM_NOTIFY {
        "notify_register_check" | "notify_register_plain" => register_check,
        "notify_check" => check,
        "notify_post" => post,
        "notify_cancel" => cancel,
        "notify_get_state" => get_state,
        "notify_set_state" => set_state,
        "notify_monitor_file" => monitor_file,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_reports_a_post_once() {
        let mut token = 0;
        let mut changed = 0;
        unsafe { register_check(c"com.example.rosemary-test".as_ptr(), &mut token) };
        unsafe { check(token, &mut changed) };
        assert_eq!(changed, 1, "the first check");
        unsafe { check(token, &mut changed) };
        assert_eq!(changed, 0, "nothing posted since");
        unsafe { post(c"com.example.rosemary-test".as_ptr()) };
        unsafe { check(token, &mut changed) };
        assert_eq!(changed, 1, "after a post");
        assert_eq!(cancel(token), NOTIFY_STATUS_OK);
        assert_eq!(cancel(token), NOTIFY_STATUS_INVALID_TOKEN);
    }
}
