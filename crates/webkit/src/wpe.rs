use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

pub type Ptr = *mut c_void;

/// `GAsyncReadyCallback`.
pub type AsyncReady = unsafe extern "C" fn(source: Ptr, result: Ptr, data: Ptr);

#[repr(C)]
pub struct GError {
    pub domain: u32,
    pub code: c_int,
    pub message: *const c_char,
}

#[repr(C)]
pub struct GList {
    pub data: Ptr,
    pub next: *mut GList,
    pub prev: *mut GList,
}

/// `WebKitColor`.
#[repr(C)]
pub struct Color {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
}

pub const POLICY_DECISION_NAVIGATION_ACTION: c_int = 0;
pub const POLICY_DECISION_NEW_WINDOW_ACTION: c_int = 1;
pub const POLICY_DECISION_RESPONSE: c_int = 2;

pub const LOAD_STARTED: c_int = 0;
pub const LOAD_COMMITTED: c_int = 2;
pub const LOAD_FINISHED: c_int = 3;

pub const USER_CONTENT_INJECT_ALL_FRAMES: c_int = 0;
pub const USER_CONTENT_INJECT_TOP_FRAME: c_int = 1;
pub const USER_SCRIPT_INJECT_AT_DOCUMENT_START: c_int = 0;
pub const USER_SCRIPT_INJECT_AT_DOCUMENT_END: c_int = 1;

/// `WEBKIT_NETWORK_ERROR_CANCELLED`.
pub const NETWORK_ERROR_CANCELLED: c_int = 302;

pub const SCRIPT_DIALOG_ALERT: c_int = 0;
pub const SCRIPT_DIALOG_CONFIRM: c_int = 1;
pub const SCRIPT_DIALOG_PROMPT: c_int = 2;

macro_rules! api {
    ($( $name:ident: fn($($arg:ty),* $(,)?) $(-> $ret:ty)?; )*) => {
        #[allow(non_snake_case)]
        pub struct Api {
            $( pub $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?, )*
            /// Variadic, so spelled out rather than listed above.
            pub g_object_new: unsafe extern "C" fn(usize, *const c_char, ...) -> Ptr,
        }

        fn resolve(handle: Ptr) -> Result<Api, &'static str> {
            Ok(Api {
                // SAFETY: each field's type is the prototype its library
                // declares for the symbol of the same name.
                $( $name: unsafe { entry(handle, concat!(stringify!($name), "\0")) }
                    .ok_or(stringify!($name))?, )*
                g_object_new: unsafe { entry(handle, "g_object_new\0") }.ok_or("g_object_new")?,
            })
        }
    };
}

api! {
    g_main_context_iteration: fn(Ptr, c_int) -> c_int;
    g_main_context_default: fn() -> Ptr;
    g_main_context_acquire: fn(Ptr) -> c_int;
    g_main_context_release: fn(Ptr);
    g_main_context_query: fn(Ptr, c_int, *mut c_int, *mut libc::pollfd, c_int) -> c_int;
    g_object_unref: fn(Ptr);
    g_object_ref: fn(Ptr) -> Ptr;
    g_signal_connect_data: fn(Ptr, *const c_char, Ptr, Ptr, Ptr, c_int) -> u64;
    g_signal_handlers_disconnect_matched: fn(Ptr, c_int, u32, u32, Ptr, Ptr, Ptr) -> u32;
    g_error_free: fn(*mut GError);
    g_quark_to_string: fn(u32) -> *const c_char;
    g_free: fn(Ptr);
    g_set_prgname: fn(*const c_char);
    g_list_free: fn(*mut GList);
    g_date_time_new_from_unix_utc: fn(i64) -> Ptr;
    g_date_time_to_unix: fn(Ptr) -> i64;
    g_date_time_unref: fn(Ptr);

    wpe_display_wayland_new: fn() -> Ptr;
    wpe_display_wayland_connect: fn(Ptr, *const c_char, *mut *mut GError) -> c_int;
    wpe_display_get_drm_device: fn(Ptr) -> Ptr;
    wpe_display_create_toplevel: fn(Ptr, u32) -> Ptr;
    wpe_view_get_toplevel: fn(Ptr) -> Ptr;
    wpe_view_set_toplevel: fn(Ptr, Ptr);
    wpe_view_map: fn(Ptr);
    wpe_view_wayland_get_wl_surface: fn(Ptr) -> Ptr;
    wpe_toplevel_resize: fn(Ptr, c_int, c_int) -> c_int;
    wl_proxy_get_id: fn(Ptr) -> u32;
    wpe_display_wayland_get_wl_display: fn(Ptr) -> Ptr;
    wl_display_roundtrip: fn(Ptr) -> c_int;

    webkit_web_view_get_type: fn() -> usize;
    webkit_web_view_get_wpe_view: fn(Ptr) -> Ptr;
    webkit_network_session_new: fn(*const c_char, *const c_char) -> Ptr;
    webkit_web_context_get_default: fn() -> Ptr;
    webkit_web_context_add_path_to_sandbox: fn(Ptr, *const c_char, c_int);
    webkit_network_session_get_cookie_manager: fn(Ptr) -> Ptr;
    webkit_user_content_manager_new: fn() -> Ptr;
    webkit_user_content_manager_add_script: fn(Ptr, Ptr);
    webkit_user_content_manager_remove_all_scripts: fn(Ptr);
    webkit_user_script_new: fn(*const c_char, c_int, c_int, *const *const c_char, *const *const c_char) -> Ptr;
    webkit_user_script_unref: fn(Ptr);
    webkit_user_content_manager_register_script_message_handler: fn(Ptr, *const c_char, *const c_char) -> c_int;
    webkit_user_content_manager_unregister_script_message_handler: fn(Ptr, *const c_char, *const c_char);
    webkit_web_view_can_go_back: fn(Ptr) -> c_int;
    webkit_web_view_can_go_forward: fn(Ptr) -> c_int;
    webkit_web_view_go_back: fn(Ptr);
    webkit_web_view_go_forward: fn(Ptr);
    webkit_web_view_get_settings: fn(Ptr) -> Ptr;
    webkit_web_view_set_zoom_level: fn(Ptr, f64);
    webkit_settings_set_user_agent: fn(Ptr, *const c_char);
    webkit_settings_set_enable_developer_extras: fn(Ptr, c_int);
    webkit_settings_set_enable_tabs_to_links: fn(Ptr, c_int);
    webkit_settings_set_media_playback_requires_user_gesture: fn(Ptr, c_int);
    webkit_settings_set_allow_file_access_from_file_urls: fn(Ptr, c_int);
    webkit_settings_set_allow_universal_access_from_file_urls: fn(Ptr, c_int);
    webkit_settings_set_enable_write_console_messages_to_stdout: fn(Ptr, c_int);
    webkit_web_view_load_request: fn(Ptr, Ptr);
    webkit_uri_request_new: fn(*const c_char) -> Ptr;
    webkit_uri_request_get_http_headers: fn(Ptr) -> Ptr;
    soup_message_headers_replace: fn(Ptr, *const c_char, *const c_char);
    webkit_web_view_load_html: fn(Ptr, *const c_char, *const c_char);
    webkit_web_view_reload: fn(Ptr);
    webkit_web_view_get_title: fn(Ptr) -> *const c_char;
    webkit_script_dialog_get_dialog_type: fn(Ptr) -> c_int;
    webkit_script_dialog_get_message: fn(Ptr) -> *const c_char;
    webkit_script_dialog_prompt_get_default_text: fn(Ptr) -> *const c_char;
    webkit_script_dialog_prompt_set_text: fn(Ptr, *const c_char);
    webkit_script_dialog_confirm_set_confirmed: fn(Ptr, c_int);
    webkit_web_view_stop_loading: fn(Ptr);
    webkit_web_view_get_uri: fn(Ptr) -> *const c_char;
    webkit_web_view_set_background_color: fn(Ptr, *const Color);
    webkit_web_view_execute_editing_command: fn(Ptr, *const c_char);
    webkit_web_view_evaluate_javascript: fn(Ptr, *const c_char, isize, *const c_char, *const c_char, Ptr, Option<AsyncReady>, Ptr);
    webkit_web_view_evaluate_javascript_finish: fn(Ptr, Ptr, *mut *mut GError) -> Ptr;
    webkit_policy_decision_use: fn(Ptr);
    webkit_policy_decision_ignore: fn(Ptr);
    webkit_navigation_policy_decision_get_navigation_action: fn(Ptr) -> Ptr;
    webkit_navigation_action_get_request: fn(Ptr) -> Ptr;
    webkit_navigation_action_get_navigation_type: fn(Ptr) -> c_int;
    webkit_uri_request_get_uri: fn(Ptr) -> *const c_char;
    webkit_response_policy_decision_get_response: fn(Ptr) -> Ptr;
    webkit_response_policy_decision_is_main_frame_main_resource: fn(Ptr) -> c_int;
    webkit_uri_response_get_status_code: fn(Ptr) -> u32;
    webkit_uri_response_get_uri: fn(Ptr) -> *const c_char;
    webkit_cookie_manager_get_all_cookies: fn(Ptr, Ptr, Option<AsyncReady>, Ptr);
    webkit_cookie_manager_get_all_cookies_finish: fn(Ptr, Ptr, *mut *mut GError) -> *mut GList;
    webkit_cookie_manager_add_cookie: fn(Ptr, Ptr, Ptr, Option<AsyncReady>, Ptr);
    webkit_cookie_manager_add_cookie_finish: fn(Ptr, Ptr, *mut *mut GError) -> c_int;
    webkit_cookie_manager_delete_cookie: fn(Ptr, Ptr, Ptr, Option<AsyncReady>, Ptr);
    webkit_cookie_manager_delete_cookie_finish: fn(Ptr, Ptr, *mut *mut GError) -> c_int;

    soup_cookie_new: fn(*const c_char, *const c_char, *const c_char, *const c_char, c_int) -> Ptr;
    soup_cookie_free: fn(Ptr);
    soup_cookie_get_name: fn(Ptr) -> *const c_char;
    soup_cookie_get_value: fn(Ptr) -> *const c_char;
    soup_cookie_get_domain: fn(Ptr) -> *const c_char;
    soup_cookie_get_path: fn(Ptr) -> *const c_char;
    soup_cookie_get_secure: fn(Ptr) -> c_int;
    soup_cookie_get_expires: fn(Ptr) -> Ptr;
    soup_cookie_set_secure: fn(Ptr, c_int);
    soup_cookie_set_expires: fn(Ptr, Ptr);

    jsc_value_is_undefined: fn(Ptr) -> c_int;
    jsc_value_is_null: fn(Ptr) -> c_int;
    jsc_value_is_string: fn(Ptr) -> c_int;
    jsc_value_is_number: fn(Ptr) -> c_int;
    jsc_value_is_boolean: fn(Ptr) -> c_int;
    jsc_value_to_string: fn(Ptr) -> *mut c_char;
    jsc_value_to_double: fn(Ptr) -> f64;
    jsc_value_to_boolean: fn(Ptr) -> c_int;
    jsc_value_to_json: fn(Ptr, u32) -> *mut c_char;
}

/// # Safety
///
/// `T` must be the prototype the library declares for `name`, which must end
/// in a NUL.
unsafe fn entry<T: Copy>(handle: Ptr, name: &str) -> Option<T> {
    assert_eq!(
        size_of::<T>(),
        size_of::<Ptr>(),
        "an entry point is a bare function pointer"
    );
    let name = CStr::from_bytes_with_nul(name.as_bytes()).ok()?;
    // SAFETY: a handle from `dlopen` and a NUL-terminated name.
    let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if found.is_null() {
        return None;
    }
    Some(unsafe { *(&found as *const Ptr as *const T) })
}

/// The library's entry points, or why there are none.
/// Loads the library on a thread of its own, so that the first web view does
/// not wait on the main thread while hundreds of megabytes are read from disk
/// and relocated. `RTLD_LOCAL` keeps its symbols out of the global scope until
/// [`api`] asks for it, as it would have without this.
pub fn preload() {
    let _ = std::thread::Builder::new()
        .name("webkit-preload".into())
        .spawn(|| {
            // SAFETY: a NUL-terminated soname, never closed, as in `api`.
            unsafe {
                libc::dlopen(
                    c"libWPEWebKit-2.0.so.1".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                )
            };
        });
}

pub fn api() -> Result<&'static Api, &'static str> {
    static API: OnceLock<Result<Api, &'static str>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: a NUL-terminated soname. `RTLD_GLOBAL` and never closed, as
        // every other `dlopen` in this tree: the library's own threads and
        // callbacks outlive any point at which closing it would be safe.
        let handle = unsafe {
            libc::dlopen(
                c"libWPEWebKit-2.0.so.1".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_GLOBAL,
            )
        };
        if handle.is_null() {
            return Err("WPE WebKit (libWPEWebKit-2.0.so.1) is not installed");
        }
        resolve(handle)
    })
    .as_ref()
    .map_err(|missing| *missing)
}

/// One of the programs WPE WebKit starts that is not where it was built to find
/// it. It aborts the whole process when it cannot start one.
///
/// The library has no call that says where that is, only the paths in its
/// constants.
#[cfg(target_os = "linux")]
pub fn missing_program(api: &Api) -> Option<String> {
    unsafe extern "C" fn each(info: *mut libc::dl_phdr_info, _: libc::size_t, data: Ptr) -> c_int {
        // SAFETY: the loader's live description, and the argument given below.
        let (info, search) = unsafe { (&*info, &mut *data.cast::<(u64, Vec<String>)>()) };
        // SAFETY: the object's own program headers.
        let headers = unsafe { std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize) };
        let loaded = || headers.iter().filter(|header| header.p_type == libc::PT_LOAD);
        let inside = |header: &libc::Elf64_Phdr| {
            let start = info.dlpi_addr + header.p_vaddr;
            (start..start + header.p_memsz).contains(&search.0)
        };
        if !loaded().any(inside) {
            return 0;
        }
        for header in loaded().filter(|header| header.p_flags & (libc::PF_R | libc::PF_W) == libc::PF_R) {
            // SAFETY: a readable segment of a library that is never closed.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (info.dlpi_addr + header.p_vaddr) as *const u8,
                    header.p_filesz as usize,
                )
            };
            for name in ["/wpe-webkit-2.0\0", "/bwrap\0"] {
                search.1.extend(paths_ending(bytes, name.as_bytes()));
            }
        }
        1
    }
    let mut search = (api.webkit_network_session_new as usize as u64, Vec::new());
    // SAFETY: `each` runs before this returns, while `search` is alive.
    unsafe { libc::dl_iterate_phdr(Some(each), (&raw mut search).cast()) };
    // WebKit asks Flatpak for a sandbox, and has none inside another container.
    let sandboxed = !["/.flatpak-info", "/run/.containerenv", "/.dockerenv"]
        .iter()
        .any(|marker| std::path::Path::new(marker).exists());
    missing_of(&search.1, sandboxed, |path| path.exists())
}

#[cfg(not(target_os = "linux"))]
pub fn missing_program(_: &Api) -> Option<String> {
    None
}

/// The absolute paths in `bytes` that end in `name`, which ends in a NUL.
#[cfg(target_os = "linux")]
fn paths_ending(bytes: &[u8], name: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut from = 0;
    while from < bytes.len() {
        // SAFETY: both are live slices, given with their lengths.
        let at = unsafe {
            libc::memmem(
                bytes[from..].as_ptr().cast(),
                bytes.len() - from,
                name.as_ptr().cast(),
                name.len(),
            )
        };
        if at.is_null() {
            break;
        }
        let at = at as usize - bytes.as_ptr() as usize;
        let end = at + name.len() - 1;
        let start = bytes[..at].iter().rposition(|byte| *byte == 0).map_or(0, |nul| nul + 1);
        if bytes[start] == b'/' {
            found.extend(std::str::from_utf8(&bytes[start..end]).map(str::to_owned));
        }
        from = end;
    }
    found
}

/// `paths` hold WebKit's program and data folders, which have one name, and
/// the sandbox's program. Finding none of a kind says nothing about it.
#[cfg(target_os = "linux")]
fn missing_of(
    paths: &[String],
    sandboxed: bool,
    exists: impl Fn(&std::path::Path) -> bool,
) -> Option<String> {
    let (sandbox, folders): (Vec<_>, Vec<_>) = paths
        .iter()
        .map(std::path::PathBuf::from)
        .partition(|path| path.ends_with("bwrap"));
    let processes: Vec<_> = folders.iter().map(|folder| folder.join("WPENetworkProcess")).collect();
    let sandbox = if sandboxed { sandbox } else { Vec::new() };
    [processes, sandbox]
        .iter()
        .find(|kind| !kind.is_empty() && !kind.iter().any(|path| exists(path)))
        .map(|kind| {
            let names: Vec<_> = kind.iter().map(|path| path.display().to_string()).collect();
            names.join(" or ")
        })
}

/// A C string the library owns, copied.
///
/// # Safety
///
/// `text` must be null or a NUL-terminated string.
pub unsafe fn text(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

/// A C string for passing in, with interior NULs dropped rather than
/// truncating the text at the first one.
pub fn c_string(text: &str) -> std::ffi::CString {
    std::ffi::CString::new(text.replace('\0', "")).expect("NULs were removed")
}

/// Take a `GError` out-parameter's message and free it.
///
/// # Safety
///
/// `error` must be null or a `GError` the caller owns.
pub unsafe fn take_error(api: &Api, error: *mut GError) -> Option<(c_int, String)> {
    if error.is_null() {
        return None;
    }
    let taken = unsafe { ((*error).code, text((*error).message)) };
    // SAFETY: as above; the error is not read again.
    unsafe { (api.g_error_free)(error) };
    Some(taken)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_program_webkit_would_abort_without_is_named() {
        let library = b"\0x\0/usr/share/wpe-webkit-2.0\0/a/libexec/wpe-webkit-2.0\0/a/libexec/wpe-webkit-2.0/more\0no/bwrap\0/a/bin/bwrap\0";
        let mut paths = paths_ending(library, b"/wpe-webkit-2.0\0");
        assert_eq!(paths, ["/usr/share/wpe-webkit-2.0", "/a/libexec/wpe-webkit-2.0"]);
        paths.extend(paths_ending(library, b"/bwrap\0"));
        assert_eq!(paths.len(), 3);
        let with = |there: &'static [&'static str]| {
            let paths = paths.clone();
            move |sandboxed| missing_of(&paths, sandboxed, |path| there.iter().any(|t| path == std::path::Path::new(t)))
        };
        let process = "/a/libexec/wpe-webkit-2.0/WPENetworkProcess";
        assert_eq!(with(&["/a/libexec/wpe-webkit-2.0/WPENetworkProcess", "/a/bin/bwrap"])(true), None);
        assert_eq!(with(&["/a/libexec/wpe-webkit-2.0/WPENetworkProcess"])(true).as_deref(), Some("/a/bin/bwrap"));
        assert_eq!(with(&["/a/libexec/wpe-webkit-2.0/WPENetworkProcess"])(false), None);
        assert!(with(&["/a/bin/bwrap"])(true).unwrap().contains(process));
        assert_eq!(missing_of(&[], true, |_| false), None);
    }

    #[test]
    fn an_installed_webkit_has_its_programs() {
        let Ok(api) = api() else {
            return;
        };
        assert_eq!(missing_program(api), None);
    }
}
