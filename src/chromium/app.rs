//! CEF's application object, for all of Chromium's processes, and the
//! message pump that runs CEF's work on GTK's main loop.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use cef::*;
use webkit6::{CookieAcceptPolicy, glib};

use crate::config::Config;

wrap_app! {
    struct UberwebApp;

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            // The browser process's: the others get theirs from it.
            let Some(line) = command_line else { return };
            if process_type.is_some_and(|t| !t.to_string().is_empty()) {
                return;
            }
            let switch = |name: &str, value: Option<&str>| match value {
                Some(value) => line.append_switch_with_value(
                    Some(&CefString::from(name)),
                    Some(&CefString::from(value)),
                ),
                None => line.append_switch(Some(&CefString::from(name))),
            };
            // Chromium loads GTK for its dialogs and theme: GTK 3 unless
            // told, which can't share a process with GTK 4.
            switch("gtk-version", Some("4"));
            // Not the desktop's keyring, which might ask to be unlocked.
            switch("password-store", Some("basic"));
            // Not `ozone-platform=headless`, though pages are drawn off-screen:
            // it also denies every permission without asking.
            // Don't restore Chromium's own sessions: uberweb has tabs.
            switch("disable-session-crashed-bubble", None);
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BrowserProcess::new())
        }

        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(super::renderer::handler())
        }
    }
}

pub fn new() -> App {
    UberwebApp::new()
}

wrap_browser_process_handler! {
    struct BrowserProcess;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            super::context_ready();
        }

        fn on_schedule_message_pump_work(&self, delay_ms: i64) {
            // From any of CEF's threads: the pump runs on the main thread.
            // Always later, even when called on it: CEF asks while it holds
            // locks, which its work would wait for. (`invoke` would run it
            // right here.)
            glib::timeout_add_once(Duration::ZERO, move || schedule(delay_ms));
        }

        fn default_request_context_handler(&self) -> Option<RequestContextHandler> {
            Some(super::net::handler())
        }
    }
}

/// Sets Chromium's preferences that the config decides.
pub fn set_preferences(config: &Config) {
    let Some(context) = request_context_get_global_context() else {
        return;
    };
    let set = |name: &str, fill: &dyn Fn(&Value)| {
        let Some(v) = value_create() else { return };
        fill(&v);
        if let Err(error) = set_preference(&context, name, &v) {
            eprintln!("uberweb: Chromium preference {name}: {error}");
        }
    };
    // Cookies: 1 blocks third-party ones; 2 blocks all.
    let (controls, cookies) = match config.cookies {
        CookieAcceptPolicy::Never => (1, 2),
        CookieAcceptPolicy::NoThirdParty => (1, 1),
        _ => (0, 1),
    };
    set("profile.cookie_controls_mode", &|v| {
        v.set_int(controls);
    });
    set("profile.default_content_setting_values.cookies", &|v| {
        v.set_int(cookies);
    });
    // uberweb has its own history, which can be cleared.
    set("history.saving_disabled", &|v| {
        v.set_bool(1);
    });
}

/// Sets the preference `name` of `context` to `value`. Through the C
/// function: cef-rs's `set_preference` fails without an error, and passes
/// CEF a copy of the error string, so a message is lost.
fn set_preference(context: &RequestContext, name: &str, value: &Value) -> Result<(), String> {
    let name = CefString::from(name);
    // SAFETY: the function is CEF's own, given its own context, a string
    // that outlives the call, a value with a reference of its own to take,
    // and an empty error string, which is cleared after.
    unsafe {
        let raw = ImplPreferenceManager::get_raw(context);
        let Some(f) = (*raw).set_preference else {
            return Err("not available".into());
        };
        let mut error: sys::cef_string_t = std::mem::zeroed();
        value.add_ref();
        let done = f(
            raw,
            cef::rc::ConvertParam::into_raw(&name),
            ImplValue::get_raw(value),
            &mut error,
        );
        let message = if error.str_.is_null() {
            String::new()
        } else {
            String::from_utf16_lossy(std::slice::from_raw_parts(error.str_, error.length))
        };
        sys::cef_string_utf16_clear(&mut error);
        if done == 1 { Ok(()) } else { Err(message) }
    }
}

/// The longest CEF goes without its work being done, in case it doesn't
/// ask: as CEF's own clients do.
const MAX_DELAY: Duration = Duration::from_millis(33);

struct Pump {
    running: Cell<bool>,
    timer: RefCell<Option<glib::SourceId>>,
    /// Doing CEF's work, which mustn't start again inside itself.
    busy: Cell<bool>,
    /// Asked for work while busy.
    again: Cell<bool>,
}

thread_local! {
    static PUMP: Pump = const {
        Pump {
            running: Cell::new(false),
            timer: RefCell::new(None),
            busy: Cell::new(false),
            again: Cell::new(false),
        }
    };
}

pub fn start_pump() {
    PUMP.with(|p| p.running.set(true));
    schedule(0);
}

pub fn stop_pump() {
    PUMP.with(|p| {
        p.running.set(false);
        if let Some(timer) = p.timer.take() {
            timer.remove();
        }
    });
}

/// Does CEF's work in `delay_ms`, or now if 0 or less.
fn schedule(delay_ms: i64) {
    let now = PUMP.with(|p| {
        if !p.running.get() {
            return false;
        }
        if p.busy.get() && delay_ms <= 0 {
            p.again.set(true);
            return false;
        }
        if let Some(timer) = p.timer.take() {
            timer.remove();
        }
        if delay_ms <= 0 {
            return true;
        }
        let delay = Duration::from_millis(delay_ms as u64).min(MAX_DELAY);
        p.timer.replace(Some(glib::timeout_add_local_once(delay, fired)));
        false
    });
    if now {
        work();
    }
}

fn fired() {
    PUMP.with(|p| p.timer.take());
    work();
}

/// Does CEF's work now, unless already doing it.
pub fn work() {
    let run = PUMP.with(|p| p.running.get() && !p.busy.replace(true));
    if !run {
        return;
    }
    do_message_loop_work();
    PUMP.with(|p| {
        p.busy.set(false);
        if !p.running.get() {
            return;
        }
        // Asked for more while working: soon, but not from in here.
        let delay = if p.again.take() { Duration::ZERO } else { MAX_DELAY };
        if p.timer.borrow().is_none() || delay.is_zero() {
            if let Some(timer) = p.timer.take() {
                timer.remove();
            }
            p.timer.replace(Some(glib::timeout_add_local_once(delay, fired)));
        }
    });
}

/// The id of the default main context's newest source: ids only grow.
pub fn newest_source() -> u32 {
    let id = glib::idle_add_local_once(|| {});
    let raw = id.as_raw();
    id.remove();
    raw
}

/// The handlers of SIGTERM, SIGINT and SIGHUP, which Chromium replaces
/// with its own when it starts: those exit without uberweb's shutdown.
/// uberweb's quit the application, which then shuts Chromium down.
pub struct Signals(Vec<(i32, Box<[u64; 64]>)>);

unsafe extern "C" {
    /// As `struct sigaction` is copied whole, it is passed as a buffer
    /// larger than any libc's: its layout doesn't matter.
    fn sigaction(signum: i32, act: *const [u64; 64], oldact: *mut [u64; 64]) -> i32;
}

impl Signals {
    pub fn save() -> Self {
        let saved = [15, 2, 1]
            .into_iter()
            .filter_map(|signal| {
                let mut action = Box::new([0u64; 64]);
                // SAFETY: only reads the handler, into a buffer big enough.
                (unsafe { sigaction(signal, std::ptr::null(), &mut *action) } == 0)
                    .then_some((signal, action))
            })
            .collect();
        Self(saved)
    }

    pub fn restore(self) {
        for (signal, action) in &self.0 {
            // SAFETY: the handler as read before, unchanged.
            unsafe { sigaction(*signal, &**action, std::ptr::null_mut()) };
        }
    }
}

/// Removes the sources Chromium added to the default main context, newer
/// than `before`. Chromium's message pump on the main thread is GLib's,
/// and adds a source to the default main context, the one GTK runs. Run by
/// Chromium, the source does its work; run by GTK, as with an external
/// pump, it does none, but asks to be polled again at once, so GTK's main
/// loop never sleeps. CEF's work is done through the external pump.
pub fn drop_chromium_sources(before: u32) {
    #[repr(C)]
    struct DlInfo {
        fname: *const std::ffi::c_char,
        fbase: *mut std::ffi::c_void,
        sname: *const std::ffi::c_char,
        saddr: *mut std::ffi::c_void,
    }
    unsafe extern "C" {
        fn dladdr(addr: *const std::ffi::c_void, info: *mut DlInfo) -> std::ffi::c_int;
    }
    let newest = newest_source();
    for id in before + 1..newest {
        // SAFETY: GLib's own lookup; the source and its functions are
        // read, and destroyed through GLib, while it is alive.
        unsafe {
            let source = glib::ffi::g_main_context_find_source_by_id(std::ptr::null_mut(), id);
            if source.is_null() {
                continue;
            }
            let funcs = (*source).source_funcs;
            let Some(prepare) = funcs.as_ref().and_then(|f| f.prepare) else {
                continue;
            };
            let mut info: DlInfo = std::mem::zeroed();
            if dladdr(prepare as *const _, &mut info) == 0 || info.fname.is_null() {
                continue;
            }
            let library = std::ffi::CStr::from_ptr(info.fname).to_string_lossy();
            if library.ends_with("/libcef.so") {
                glib::ffi::g_source_destroy(source);
            }
        }
    }
}
