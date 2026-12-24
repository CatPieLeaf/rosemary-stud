//! The UserNotifications framework, for a launcher that shows a program's
//! notifications on the host's desktop.
//!
//! `ROSEMARY_USER_NOTIFICATIONS=PATH`: a socket the launcher listens on at
//! `PATH`. A process connects with its first notification and stays connected.
//! Each message, either way, is fields separated by U+001F and ended by U+0000:
//!
//! * `add`, identifier, title, subtitle, body, picture's host path, then an
//!   identifier and a title for each button;
//! * `remove`, identifier;
//! * from the launcher, `response`, identifier, action's identifier.
//!
//! Without the variable a program is told the user turned notifications off.

use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::props::{self, properties};

pub const USER_NOTIFICATIONS_ENV: &str = "ROSEMARY_USER_NOTIFICATIONS";

const DEFAULT_ACTION: &str = "com.apple.UNNotificationDefaultActionIdentifier";
const DISMISS_ACTION: &str = "com.apple.UNNotificationDismissActionIdentifier";

/// `UNAuthorizationStatusDenied` and `UNAuthorizationStatusAuthorized`.
const DENIED: usize = 1;
const AUTHORIZED: usize = 2;
/// `UNNotificationSettingDisabled` and `UNNotificationSettingEnabled`.
const DISABLED: usize = 1;
const ENABLED: usize = 2;
/// `UNAlertStyleBanner`.
const ALERT_STYLE_BANNER: usize = 1;
/// `UNNotificationPresentationOptionAlert` and its successor, `Banner`.
const PRESENT_ALERT: usize = 1 << 2 | 1 << 4;

const CLASSES: &[(&CStr, Option<&CStr>)] = &[
    (c"UNUserNotificationCenter", None),
    (c"UNNotificationSettings", None),
    (c"UNNotificationContent", None),
    (
        c"UNMutableNotificationContent",
        Some(c"UNNotificationContent"),
    ),
    (c"UNNotificationRequest", None),
    (c"UNNotificationAttachment", None),
    (c"UNNotificationAction", None),
    (c"UNNotificationCategory", None),
    (c"UNNotificationSound", None),
    (c"UNNotification", None),
    (c"UNNotificationResponse", None),
];

fn class(name: &CStr) -> &'static objc::class::Class {
    objc::class::lookup(name).expect("registered by bootstrap")
}

fn new(name: &CStr) -> Id {
    objc::object::create_instance(class(name), 0)
}

/// An NSString's text; empty for nil.
fn text(string: Id) -> String {
    match string.is_null() {
        true => String::new(),
        // SAFETY: the callers' strings are NSStrings.
        false => {
            String::from_utf8_lossy(&unsafe { foundation::string::bytes(string) }).into_owned()
        }
    }
}

/// Give `receiver` a value for a property the guest can only read.
fn set(receiver: Id, name: &str, value: Id) {
    objc::arc::set_associated_with_policy(
        receiver,
        objc::sel::get(name) as *const c_void,
        value,
        1,
    );
}

fn set_text(receiver: Id, name: &str, value: &str) {
    let string = foundation::string::from_str(value);
    set(receiver, name, string);
    objc::arc::release(string);
}

fn responds(object: Id, sel: &str) -> bool {
    // SAFETY: a live object, or nil, which has no class.
    !object.is_null()
        && unsafe { objc::object::class_of(object) }
            .is_some_and(|c| c.method(objc::sel::get(sel)).is_some())
}

// The notifications posted and still up, by identifier: what a response is
// answered with. Each value is a retained UNNotification.
static POSTED: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
static CONNECTION: Mutex<Option<UnixStream>> = Mutex::new(None);

fn note(identifier: &str, notification: Option<Id>) {
    let mut posted = POSTED.lock().unwrap_or_else(|e| e.into_inner());
    let posted = posted.get_or_insert_default();
    let old = match notification {
        Some(new) => posted.insert(identifier.to_string(), objc::arc::retain(new) as usize),
        None => posted.remove(identifier),
    };
    if let Some(old) = old {
        objc::arc::release(old as Id);
    }
}

fn service() -> Option<std::path::PathBuf> {
    std::env::var_os(USER_NOTIFICATIONS_ENV)
        .filter(|path| !path.is_empty())
        .map(Into::into)
}

/// A message's bytes; the separators cannot appear in a field.
fn message(fields: &[String]) -> Vec<u8> {
    let clean: Vec<String> = fields
        .iter()
        .map(|f| f.replace(['\u{1f}', '\0'], " "))
        .collect();
    let mut bytes = clean.join("\u{1f}").into_bytes();
    bytes.push(0);
    bytes
}

/// Send to the launcher, connecting first where there is no connection or the
/// launcher has gone since.
fn send(fields: &[String]) -> std::io::Result<()> {
    let bytes = message(fields);
    let mut connection = CONNECTION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(stream) = connection.as_mut()
        && stream.write_all(&bytes).is_ok()
    {
        return Ok(());
    }
    *connection = None;
    let path = service().ok_or(std::io::ErrorKind::NotFound)?;
    let mut stream = UnixStream::connect(path)?;
    let reader = stream.try_clone()?;
    std::thread::Builder::new()
        .name("rosemary-user-notifications".to_string())
        .spawn(move || {
            for message in BufReader::new(reader).split(0).map_while(Result::ok) {
                let message = String::from_utf8_lossy(&message).into_owned();
                if let ["response", identifier, action] =
                    message.split('\u{1f}').collect::<Vec<_>>()[..]
                {
                    let (identifier, action) = (identifier.to_string(), action.to_string());
                    on_main(move || respond(&identifier, &action));
                }
            }
        })?;
    stream.write_all(&bytes)?;
    *connection = Some(stream);
    Ok(())
}

fn run_on(queue: u64, work: impl FnOnce() + Send + 'static) {
    type Work = Box<dyn FnOnce() + Send>;
    unsafe extern "C" fn run(context: *mut c_void) {
        // SAFETY: the box leaked below, taken back once.
        let work = unsafe { Box::from_raw(context.cast::<Work>()) };
        let pool = objc::arc::pool_push();
        work();
        objc::arc::pool_pop(pool);
    }
    let work: Box<Work> = Box::new(Box::new(work));
    // SAFETY: `run` takes back the box this leaks, once.
    unsafe {
        darwin::dispatch::queue::async_f(
            queue,
            Box::into_raw(work) as u64,
            run as *const () as u64,
        );
    }
}

/// Where the centre calls its delegate.
fn on_main(work: impl FnOnce() + Send + 'static) {
    run_on(darwin::dispatch::queue::main_queue(), work);
}

/// A guest's completion handler, called once from a global queue as the
/// centre does: a caller may hold a lock around the request that it takes too.
struct Handler(usize);

impl Handler {
    fn copy(block: Id) -> Option<Handler> {
        (!block.is_null()).then(|| Handler(objc::block::copy(block) as usize))
    }

    fn answer(self, call: impl FnOnce(Id, usize) + Send + 'static) {
        // SAFETY: the global queue's identifier and flags are plain values.
        let queue = unsafe { darwin::dispatch::queue::get_global_queue(0, 0) };
        run_on(queue, move || {
            // SAFETY: a block literal, whose `invoke` is its third word, 16 bytes in.
            let invoke = unsafe { *((self.0 as *const u8).add(16) as *const usize) };
            if invoke != 0 {
                call(self.0 as Id, invoke);
            }
        });
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        objc::block::release(self.0 as Id);
    }
}

#[repr(C)]
struct Descriptor {
    reserved: u64,
    size: u64,
    signature: *const std::ffi::c_char,
}

/// A completion handler of the centre's own, which the delegate calls: marked
/// global with a signature, and leaked, since a delegate may keep it and
/// release it at any time after calling it.
#[repr(C)]
struct Completion {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const Descriptor,
    /// The notification a `willPresent` answer is about; retained, and taken by the answer.
    notification: std::sync::atomic::AtomicUsize,
}

fn completion(invoke: *const c_void, signature: &'static CStr, notification: Id) -> Id {
    let descriptor = Box::leak(Box::new(Descriptor {
        reserved: 0,
        size: size_of::<Completion>() as u64,
        signature: signature.as_ptr(),
    }));
    Box::leak(Box::new(Completion {
        isa: objc::class::ptr(class(c"__NSGlobalBlock__")) as *const c_void,
        // `BLOCK_IS_GLOBAL | BLOCK_HAS_SIGNATURE`.
        flags: 1 << 28 | 1 << 30,
        reserved: 0,
        invoke,
        descriptor,
        notification: std::sync::atomic::AtomicUsize::new(objc::arc::retain(notification) as usize),
    })) as *mut Completion as Id
}

unsafe extern "C" fn response_handled(_block: Id) {}

/// The delegate's answer to `willPresent`: shown when it asks for a banner.
unsafe extern "C" fn present(block: Id, options: usize) {
    // SAFETY: the block is one of `completion`'s.
    let notification = unsafe { &(*(block as *const Completion)).notification }
        .swap(0, std::sync::atomic::Ordering::AcqRel) as Id;
    if notification.is_null() {
        return;
    }
    if options & PRESENT_ALERT != 0 {
        show(notification);
    }
    objc::arc::release(notification);
}

/// `file://` attachments only; the first is the picture.
fn picture(content: Id) -> String {
    let attachments = props::object(content, "attachments");
    let Some(first) = items(attachments).first().copied() else {
        return String::new();
    };
    // SAFETY: `+attachmentWithIdentifier:URL:options:error:` keeps an NSURL.
    let path = unsafe { corefoundation::url::as_url(props::object(first, "uRL") as _) }
        .and_then(|url| url.file_path());
    path.map_or(String::new(), |path| {
        prefix::ns::host_path(&path).to_string_lossy().into_owned()
    })
}

/// The members of an NSArray or, in no order, an NSSet.
fn items(collection: Id) -> Vec<Id> {
    if collection.is_null() {
        return Vec::new();
    }
    // SAFETY: both answer `-count`, and an array `-objectAtIndex:`; a set gives its array.
    unsafe {
        let array = match responds(collection, "allObjects") {
            true => objc::msg_send!(collection, objc::sel::get("allObjects"); Id),
            false => collection,
        };
        let count = objc::msg_send!(array, objc::sel::get("count"); usize);
        (0..count)
            .map(|i| objc::msg_send!(array, objc::sel::get("objectAtIndex:"), i => usize; Id))
            .collect()
    }
}

/// The buttons of the category `identifier` names, as the program set it.
fn buttons(identifier: &str) -> Vec<String> {
    let categories = items(props::object(centre(), "notificationCategories"));
    let category = categories
        .into_iter()
        .find(|c| text(props::object(*c, "identifier")) == identifier);
    let actions = category.map_or(Vec::new(), |c| items(props::object(c, "actions")));
    actions
        .into_iter()
        .flat_map(|a| {
            [
                text(props::object(a, "identifier")),
                text(props::object(a, "title")),
            ]
        })
        .collect()
}

fn show(notification: Id) {
    let request = props::object(notification, "request");
    let content = props::object(request, "content");
    let identifier = text(props::object(request, "identifier"));
    let field = |name| text(props::object(content, name));
    let mut fields = vec![
        "add".to_string(),
        identifier.clone(),
        field("title"),
        field("subtitle"),
        field("body"),
        picture(content),
    ];
    fields.extend(buttons(&field("categoryIdentifier")));
    note(&identifier, Some(notification));
    if let Err(error) = send(&fields) {
        eprintln!("rosemary: appkit: {USER_NOTIFICATIONS_ENV}: {error}");
        note(&identifier, None);
    }
}

/// Whether the program is in front, where its delegate decides what is shown.
fn in_front() -> bool {
    crate::window::all()
        .into_iter()
        .filter_map(crate::window::facts)
        .any(|facts| facts.shown && facts.key)
}

/// On the main thread: ask the delegate when the program is in front, as a Mac
/// does, and otherwise show it.
fn deliver(request: Id) {
    let notification = objc::arc::autorelease(new(c"UNNotification"));
    set(notification, "request", request);
    // SAFETY: `+[NSDate date]`.
    set(notification, "date", unsafe {
        objc::msg_send!(objc::class::ptr(class(c"NSDate")) as Id, objc::sel::get("date"); Id)
    });
    if !in_front() {
        return show(notification);
    }
    const WILL_PRESENT: &str =
        "userNotificationCenter:willPresentNotification:withCompletionHandler:";
    let delegate = props::object(centre(), "delegate");
    if responds(delegate, WILL_PRESENT) {
        let answer = completion(present as *const c_void, c"v16@?0Q8", notification);
        // SAFETY: the delegate method's prototype.
        unsafe {
            objc::msg_send!(delegate, objc::sel::get(WILL_PRESENT),
                centre() => Id, notification => Id, answer => Id; ());
        }
    }
}

/// On the main thread: tell the delegate what the user did with a notification.
fn respond(identifier: &str, action: &str) {
    let notification = {
        let posted = POSTED.lock().unwrap_or_else(|e| e.into_inner());
        match posted.as_ref().and_then(|p| p.get(identifier)) {
            Some(found) => objc::arc::autorelease(objc::arc::retain(*found as Id)),
            None => return,
        }
    };
    note(identifier, None);
    if action == DISMISS_ACTION {
        // Told only to a category that asks for it, with an option no program here sets.
        return;
    }
    const DID_RECEIVE: &str =
        "userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:";
    let delegate = props::object(centre(), "delegate");
    if !responds(delegate, DID_RECEIVE) {
        return;
    }
    let response = objc::arc::autorelease(new(c"UNNotificationResponse"));
    set(response, "notification", notification);
    set_text(response, "actionIdentifier", action);
    let done = completion(
        response_handled as *const c_void,
        c"v8@?0",
        std::ptr::null_mut(),
    );
    // SAFETY: the delegate method's prototype.
    unsafe {
        objc::msg_send!(delegate, objc::sel::get(DID_RECEIVE),
            centre() => Id, response => Id, done => Id; ());
    }
}

fn centre() -> Id {
    static CENTRE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CENTRE.get_or_init(|| new(c"UNUserNotificationCenter") as usize) as Id
}

unsafe extern "C" fn current(_class: Id, _sel: Sel) -> Id {
    centre()
}

unsafe extern "C" fn request_authorization(_receiver: Id, _sel: Sel, _options: usize, handler: Id) {
    let Some(handler) = Handler::copy(handler) else {
        return;
    };
    let granted = service().is_some();
    handler.answer(move |block, invoke| {
        // SAFETY: the guest passed a `void (^)(BOOL, NSError *)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, u8, Id) = std::mem::transmute(invoke);
            f(block, granted as u8, std::ptr::null_mut());
        }
    });
}

unsafe extern "C" fn settings(_receiver: Id, _sel: Sel, handler: Id) {
    let Some(handler) = Handler::copy(handler) else {
        return;
    };
    let on = service().is_some();
    handler.answer(move |block, invoke| {
        let settings = objc::arc::autorelease(new(c"UNNotificationSettings"));
        props::set_integer_of(
            settings,
            "authorizationStatus",
            if on { AUTHORIZED } else { DENIED },
        );
        for name in ["alertSetting", "notificationCenterSetting", "soundSetting"] {
            props::set_integer_of(settings, name, if on { ENABLED } else { DISABLED });
        }
        props::set_integer_of(settings, "badgeSetting", DISABLED);
        props::set_integer_of(
            settings,
            "alertStyle",
            if on { ALERT_STYLE_BANNER } else { 0 },
        );
        // SAFETY: the guest passed a `void (^)(UNNotificationSettings *)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Id) = std::mem::transmute(invoke);
            f(block, settings);
        }
    });
}

/// `-addNotificationRequest:withCompletionHandler:`.
///
/// FIXME (ACCURACY): a request with a trigger is delivered at once; the trigger
/// classes are not provided.
unsafe extern "C" fn add(_receiver: Id, _sel: Sel, request: Id, handler: Id) {
    if !request.is_null() && service().is_some() {
        let request = objc::arc::retain(request) as usize;
        on_main(move || {
            deliver(request as Id);
            objc::arc::release(request as Id);
        });
    }
    if let Some(handler) = Handler::copy(handler) {
        handler.answer(|block, invoke| {
            // SAFETY: the guest passed a `void (^)(NSError *)`.
            unsafe {
                let f: unsafe extern "C" fn(Id, Id) = std::mem::transmute(invoke);
                f(block, std::ptr::null_mut());
            }
        });
    }
}

fn withdraw(identifiers: Vec<String>) {
    for identifier in identifiers {
        note(&identifier, None);
        // A launcher that has gone took its notifications along.
        let _ = send(&["remove".to_string(), identifier]);
    }
}

unsafe extern "C" fn remove(_receiver: Id, _sel: Sel, identifiers: Id) {
    let posted = POSTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(Vec::new(), |p| p.keys().cloned().collect());
    let wanted: Vec<String> = items(identifiers).into_iter().map(text).collect();
    withdraw(posted.into_iter().filter(|i| wanted.contains(i)).collect());
}

unsafe extern "C" fn remove_all(_receiver: Id, _sel: Sel) {
    withdraw(
        POSTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(Vec::new(), |p| p.keys().cloned().collect()),
    );
}

/// Nothing waits for a trigger here.
unsafe extern "C" fn remove_pending(_receiver: Id, _sel: Sel, _identifiers: Id) {}
unsafe extern "C" fn remove_all_pending(_receiver: Id, _sel: Sel) {}

unsafe extern "C" fn make_request(
    _class: Id,
    _sel: Sel,
    identifier: Id,
    content: Id,
    trigger: Id,
) -> Id {
    let request = new(c"UNNotificationRequest");
    set_text(request, "identifier", &text(identifier));
    set(request, "content", content);
    set(request, "trigger", trigger);
    objc::arc::autorelease(request)
}

unsafe extern "C" fn make_attachment(
    _class: Id,
    _sel: Sel,
    identifier: Id,
    url: Id,
    _options: Id,
    error: *mut Id,
) -> Id {
    if !error.is_null() {
        // SAFETY: the caller's `NSError **`.
        unsafe { *error = std::ptr::null_mut() };
    }
    let attachment = new(c"UNNotificationAttachment");
    set_text(attachment, "identifier", &text(identifier));
    set(attachment, "uRL", url);
    objc::arc::autorelease(attachment)
}

unsafe extern "C" fn attachment_url(receiver: Id, _sel: Sel) -> Id {
    props::object(receiver, "uRL")
}

unsafe extern "C" fn make_action(
    _class: Id,
    _sel: Sel,
    identifier: Id,
    title: Id,
    options: usize,
) -> Id {
    let action = new(c"UNNotificationAction");
    set_text(action, "identifier", &text(identifier));
    set_text(action, "title", &text(title));
    props::set_integer_of(action, "options", options);
    objc::arc::autorelease(action)
}

unsafe extern "C" fn make_category(
    _class: Id,
    _sel: Sel,
    identifier: Id,
    actions: Id,
    intents: Id,
    options: usize,
) -> Id {
    let category = new(c"UNNotificationCategory");
    set_text(category, "identifier", &text(identifier));
    set(category, "actions", actions);
    set(category, "intentIdentifiers", intents);
    props::set_integer_of(category, "options", options);
    objc::arc::autorelease(category)
}

unsafe extern "C" fn default_sound(_class: Id, _sel: Sel) -> Id {
    static SOUND: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SOUND.get_or_init(|| new(c"UNNotificationSound") as usize) as Id
}

/// A text of a notification's content: empty rather than nil until it is set.
unsafe extern "C" fn content_text(receiver: Id, sel: Sel) -> Id {
    // SAFETY: the property's getter.
    let found = unsafe { props::get_object(receiver, sel) };
    match found.is_null() {
        true => objc::arc::autorelease(foundation::string::from_str("")),
        false => found,
    }
}

fn bootstrap() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        crate::bootstrap();
        for (name, parent) in CLASSES {
            corefoundation::base::abstract_class(name, parent.map(class));
        }
        let centre = class(c"UNUserNotificationCenter");
        class_methods!(centre, { "currentNotificationCenter" => current, c"@16@0:8" });
        properties!(centre, {
            assigned "delegate", "setDelegate:";
            copied "notificationCategories", "setNotificationCategories:";
        });
        methods!(centre, {
            "requestAuthorizationWithOptions:completionHandler:" => request_authorization, c"v32@0:8Q16@?24";
            "getNotificationSettingsWithCompletionHandler:" => settings, c"v24@0:8@?16";
            "addNotificationRequest:withCompletionHandler:" => add, c"v32@0:8@16@?24";
            "removeDeliveredNotificationsWithIdentifiers:" => remove, c"v24@0:8@16";
            "removeAllDeliveredNotifications" => remove_all, c"v16@0:8";
            "removePendingNotificationRequestsWithIdentifiers:" => remove_pending, c"v24@0:8@16";
            "removeAllPendingNotificationRequests" => remove_all_pending, c"v16@0:8";
        });
        let settings = class(c"UNNotificationSettings");
        for name in [
            "authorizationStatus",
            "alertSetting",
            "notificationCenterSetting",
            "soundSetting",
            "badgeSetting",
            "alertStyle",
        ] {
            settings.replace_method(objc::sel::get(name), props::get_integer as *const c_void, c"q16@0:8");
        }
        let content = class(c"UNNotificationContent");
        properties!(content, {
            retained "attachments", "setAttachments:";
            copied "userInfo", "setUserInfo:";
            retained "sound", "setSound:";
            retained "badge", "setBadge:";
            copied "title", "setTitle:";
            copied "subtitle", "setSubtitle:";
            copied "body", "setBody:";
            copied "categoryIdentifier", "setCategoryIdentifier:";
            copied "threadIdentifier", "setThreadIdentifier:";
        });
        for name in ["title", "subtitle", "body", "categoryIdentifier", "threadIdentifier"] {
            content.replace_method(objc::sel::get(name), content_text as *const c_void, c"@16@0:8");
        }
        class_methods!(class(c"UNNotificationRequest"), {
            "requestWithIdentifier:content:trigger:" => make_request, c"@40@0:8@16@24@32";
        });
        class_methods!(class(c"UNNotificationAttachment"), {
            "attachmentWithIdentifier:URL:options:error:" => make_attachment, c"@48@0:8@16@24@32^@40";
        });
        methods!(class(c"UNNotificationAttachment"), { "URL" => attachment_url, c"@16@0:8" });
        class_methods!(class(c"UNNotificationAction"), {
            "actionWithIdentifier:title:options:" => make_action, c"@40@0:8@16@24Q32";
        });
        class_methods!(class(c"UNNotificationCategory"), {
            "categoryWithIdentifier:actions:intentIdentifiers:options:" => make_category, c"@48@0:8@16@24@32Q40";
        });
        class_methods!(class(c"UNNotificationSound"), { "defaultSound" => default_sound, c"@16@0:8" });
        for (name, readable) in [
            (c"UNNotificationRequest", &["identifier", "content", "trigger"][..]),
            (c"UNNotificationAttachment", &["identifier"]),
            (c"UNNotificationAction", &["identifier", "title"]),
            (c"UNNotificationCategory", &["identifier", "actions", "intentIdentifiers"]),
            (c"UNNotification", &["request", "date"]),
            (c"UNNotificationResponse", &["notification", "actionIdentifier"]),
        ] {
            for property in readable {
                class(name).replace_method(objc::sel::get(property), props::get_object as *const c_void, c"@16@0:8");
            }
        }
    });
}

/// What UserNotifications.framework exports.
pub fn data_symbols() -> Vec<(String, u64)> {
    bootstrap();
    let mut out = corefoundation::base::string_globals(&[
        ("_UNNotificationDefaultActionIdentifier", DEFAULT_ACTION),
        ("_UNNotificationDismissActionIdentifier", DISMISS_ACTION),
        ("_UNErrorDomain", "UNErrorDomain"),
    ]);
    for (name, _) in CLASSES {
        let (name, class) = (name.to_string_lossy(), class(name));
        out.push((
            format!("_OBJC_CLASS_$_{name}"),
            objc::class::ptr(class) as usize as u64,
        ));
        out.push((
            format!("_OBJC_METACLASS_$_{name}"),
            objc::class::ptr(class.metaclass()) as usize as u64,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    static HEARD: Mutex<Vec<String>> = Mutex::new(Vec::new());

    unsafe extern "C" fn heard(_receiver: Id, _sel: Sel, _centre: Id, response: Id, _done: Id) {
        let request = props::object(props::object(response, "notification"), "request");
        let line = format!(
            "{} {}",
            text(props::object(request, "identifier")),
            text(props::object(response, "actionIdentifier"))
        );
        HEARD.lock().unwrap().push(line);
    }

    /// A notification goes out whole, and a removal after it only when it was posted.
    #[test]
    fn a_posted_notification_reaches_the_launcher() {
        bootstrap();
        let path = std::env::temp_dir().join(format!("rosemary-un-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // SAFETY: nothing else in this test binary reads this variable.
        unsafe { std::env::set_var(USER_NOTIFICATIONS_ENV, &path) };

        let string = |s: &str| objc::arc::autorelease(foundation::string::from_str(s));
        let as_id = |name| objc::class::ptr(class(name)) as Id;
        let pool = objc::arc::pool_push();
        // SAFETY: each message with its own prototype.
        unsafe {
            let action = make_action(
                as_id(c"UNNotificationAction"),
                objc::sel::get("x"),
                string("join"),
                string("Join"),
                0,
            );
            let actions = corefoundation::collections::new_array(
                &[action as _],
                corefoundation::callbacks::Policy::from_type_callbacks(),
                false,
            ) as Id;
            let category = make_category(
                std::ptr::null_mut(),
                objc::sel::get("x"),
                string("c"),
                actions,
                std::ptr::null_mut(),
                0,
            );
            let set = corefoundation::collections::new_set(
                &[category as _],
                corefoundation::callbacks::Policy::from_type_callbacks(),
            ) as Id;
            objc::msg_send!(centre(), objc::sel::get("setNotificationCategories:"), set => Id; ());
            let content = new(c"UNMutableNotificationContent");
            assert_eq!(
                text(objc::msg_send!(content, objc::sel::get("title"); Id)),
                ""
            );
            objc::msg_send!(content, objc::sel::get("setTitle:"), string("Hi") => Id; ());
            objc::msg_send!(content, objc::sel::get("setBody:"), string("a\nb\u{1f}c") => Id; ());
            objc::msg_send!(content, objc::sel::get("setCategoryIdentifier:"), string("c") => Id; ());
            let request = make_request(
                std::ptr::null_mut(),
                objc::sel::get("x"),
                string("1"),
                content,
                std::ptr::null_mut(),
            );
            deliver(request);
            // Clicked: the delegate hears which button, once.
            let delegate = corefoundation::base::abstract_class(c"TestNotificationDelegate", None);
            methods!(delegate, {
                "userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:" => heard, c"v40@0:8@16@24@?32";
            });
            objc::msg_send!(centre(), objc::sel::get("setDelegate:"), new(c"TestNotificationDelegate") => Id; ());
            respond("1", "join");
            respond("1", "join");
            assert_eq!(*HEARD.lock().unwrap(), ["1 join"]);
            deliver(request);
            remove(
                centre(),
                objc::sel::get("x"),
                corefoundation::collections::new_array(
                    &[string("1") as _, string("2") as _],
                    corefoundation::callbacks::Policy::from_type_callbacks(),
                    false,
                ) as Id,
            );
        }
        objc::arc::pool_pop(pool);
        let mut got = BufReader::new(listener.accept().unwrap().0)
            .split(0)
            .map(|m| String::from_utf8(m.unwrap()).unwrap());
        for _ in 0..2 {
            assert_eq!(
                got.next().unwrap(),
                "add\u{1f}1\u{1f}Hi\u{1f}\u{1f}a\nb c\u{1f}\u{1f}join\u{1f}Join"
            );
        }
        assert_eq!(got.next().unwrap(), "remove\u{1f}1");
        let _ = std::fs::remove_file(&path);
    }
}
