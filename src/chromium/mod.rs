//! The Chromium engine, through the Chromium Embedded Framework (CEF): for
//! sites WebKitGTK can't show, like those that play Widevine DRM video.
//!
//! CEF starts the first time a tab needs it, and runs in this process on
//! GTK's main loop: CEF asks for its work to be done (an external message
//! pump), and it is, from the main loop. Its pages are drawn off-screen and
//! shown in GTK widgets, which pass on the input; see [`View`].
//!
//! Chromium's other processes (pages, GPU, network) are this program,
//! started again with a `--type` argument: [`subprocess`] runs them.
//!
//! What the engines share: cookies are kept the same both ways (see
//! [`cookies`]); history, permissions, downloads, the Bitwarden vault and
//! ad blocking are uberweb's own. Site storage (local storage, IndexedDB)
//! and the cache are each engine's own.

mod app;
mod cookies;
mod input;
mod net;
mod renderer;
mod storage;
mod surface;
mod view;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::*;
use webkit6::glib;

use crate::config::{self, Config, Engine};
use crate::tab::Context;
use crate::toasts;

pub use view::{View, set_color_scheme};

/// Where the CEF build is: its resources, locales and libcef.so. Set at
/// build time, by the flake.
const CEF_DIR: &str = env!("CEF_PATH");

/// Runs this process as one of Chromium's: a page, GPU or utility
/// process. Returns its exit code, or `None` in the browser's own process.
/// Called first thing in `main`.
pub fn subprocess() -> Option<i32> {
    if !std::env::args().skip(1).any(|a| a.starts_with("--type=")) {
        return None;
    }
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = args::Args::new();
    let mut app = app::new();
    Some(execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    ))
}

/// The engine, once started. CEF can only start once in a process, so it
/// is the process's, like CEF itself.
struct Started {
    config: Rc<Config>,
    /// CEF's own folder: its profile, or a temporary one.
    root: PathBuf,
    /// The root is deleted at shutdown: in ephemeral mode.
    temporary: bool,
    /// Whether browsers can be made: CEF's context is up, and WebKit's
    /// cookies are copied over.
    ready: Cell<bool>,
    /// Run once ready.
    waiting: RefCell<Vec<Box<dyn FnOnce()>>>,
    cookies: cookies::Sync,
    /// The arguments CEF was started with, kept as CEF refers to them.
    _args: args::Args,
}

thread_local! {
    static STARTED: RefCell<Option<Rc<Started>>> = const { RefCell::new(None) };
    /// Whether starting failed, so it isn't tried again.
    static FAILED: Cell<bool> = const { Cell::new(false) };
    /// Whether CEF's context is up: it can be before `initialize` returns.
    static CONTEXT_UP: Cell<bool> = const { Cell::new(false) };
}

fn started() -> Option<Rc<Started>> {
    STARTED.with(|s| s.borrow().clone())
}

/// The Chromium engine as the tabs see it: started when a tab first
/// needs it.
pub struct Lazy {
    config: Rc<Config>,
}

impl Lazy {
    pub fn new(config: Rc<Config>) -> Self {
        Self { config }
    }

    /// Starts CEF unless it runs, and returns whether it does.
    fn start(&self, ctx: &Context) -> bool {
        if started().is_some() {
            return true;
        }
        if FAILED.with(Cell::get) {
            return false;
        }
        match start(self.config.clone(), ctx) {
            Ok(engine) => {
                STARTED.with(|s| s.replace(Some(engine)));
                if CONTEXT_UP.with(Cell::get) {
                    context_ready();
                }
                true
            }
            Err(e) => {
                FAILED.with(|f| f.set(true));
                toasts::say(None, &format!("Chromium can't start: {e}"));
                eprintln!("uberweb: Chromium can't start: {e}");
                false
            }
        }
    }

    /// Makes both engines' cookies the same, before a tab shows a page with
    /// `to`. Nothing to do while Chromium isn't running: it gets WebKit's
    /// cookies when it starts.
    pub async fn sync_cookies(&self, _to: Engine) {
        if let Some(engine) = started() {
            engine.cookies.sync().await;
        }
    }
}

/// Runs `f` once CEF is ready to make browsers.
fn when_ready(f: impl FnOnce() + 'static) {
    match started() {
        Some(engine) if engine.ready.get() => f(),
        Some(engine) => engine.waiting.borrow_mut().push(Box::new(f)),
        None => {}
    }
}

fn start(config: Rc<Config>, ctx: &Context) -> Result<Rc<Started>, String> {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let exe = std::env::current_exe().map_err(|e| format!("can't find uberweb's executable: {e}"))?;
    let (root, temporary) = if config.ephemeral {
        let base = glib::user_runtime_dir();
        remove_stale_profiles(&base);
        (base.join(format!("{TEMPORARY_PREFIX}{}", std::process::id())), true)
    } else {
        (config::data_dir().join("chromium"), false)
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("can't create {}: {e}", root.display()))?;
    if let Some(widevine) = &config.engine.widevine {
        widevine_hint(&root, widevine)?;
    }

    if !temporary {
        forget_permissions(&root.join("Default/Preferences"));
        storage::forget_history(&root.join("Default"));
    }

    net::configure(&config.adblock);

    let path = |p: &std::path::Path| CefString::from(p.to_string_lossy().as_ref());
    let cef_dir = PathBuf::from(CEF_DIR);
    let settings = Settings {
        browser_subprocess_path: path(&exe),
        external_message_pump: 1,
        windowless_rendering_enabled: 1,
        root_cache_path: path(&root),
        // Empty: in memory only.
        cache_path: if temporary { CefString::default() } else { path(&root) },
        resources_dir_path: path(&cef_dir),
        locales_dir_path: path(&cef_dir.join("locales")),
        log_file: path(&root.join("chromium.log")),
        log_severity: LogSeverity::from(sys::cef_log_severity_t::LOGSEVERITY_WARNING),
        // White until a page paints, as in WebKit.
        background_color: 0xffff_ffff,
        ..Default::default()
    };
    let args = args::Args::new();
    let mut app = app::new();
    let before = app::newest_source();
    let signals = app::Signals::save();
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) != 1
    {
        return Err(format!(
            "CEF failed to initialize; see {}",
            root.join("chromium.log").display()
        ));
    }
    app::drop_chromium_sources(before);
    signals.restore();
    app::start_pump();
    Ok(Rc::new(Started {
        cookies: cookies::Sync::new(&ctx.webkit.session),
        config,
        root,
        temporary,
        ready: Cell::new(false),
        waiting: RefCell::default(),
        _args: args,
    }))
}

/// Tells CEF where the Widevine CDM is: CEF's component updater finds it
/// through this file, as it would one it had downloaded.
fn widevine_hint(root: &std::path::Path, widevine: &std::path::Path) -> Result<(), String> {
    let dir = root.join("WidevineCdm");
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let hint = serde_json::json!({ "Path": widevine.to_string_lossy() }).to_string();
    let file = dir.join("latest-component-updated-widevine-cdm");
    std::fs::write(&file, hint).map_err(|e| format!("can't write {}: {e}", file.display()))
}

/// Drops the permissions Chromium keeps in its profile's `preferences`:
/// it wouldn't ask uberweb again, whose own answers and config decide.
fn forget_permissions(preferences: &Path) {
    let Ok(text) = std::fs::read_to_string(preferences) else { return };
    if let Some(text) = without_permissions(&text)
        && let Err(e) = std::fs::write(preferences, text)
    {
        eprintln!("uberweb: {}: {e}", preferences.display());
    }
}

/// The preferences without the permissions uberweb asks for, or `None` if
/// they have none (or aren't readable).
fn without_permissions(text: &str) -> Option<String> {
    let mut preferences: serde_json::Value = serde_json::from_str(text).ok()?;
    let exceptions = preferences
        .pointer_mut("/profile/content_settings/exceptions")?
        .as_object_mut()?;
    let mut changed = false;
    for name in [
        "geolocation",
        "geolocation_with_options",
        "notifications",
        "media_stream_camera",
        "media_stream_mic",
        "permission_autoblocking_data",
    ] {
        changed |= exceptions.remove(name).is_some();
    }
    changed.then(|| preferences.to_string())
}

/// Ephemeral profiles are `<runtime dir>/<this><pid>`.
const TEMPORARY_PREFIX: &str = "uberweb-chromium-";

/// Removes the ephemeral profiles in `base` of uberwebs that are gone
/// without removing theirs: ones that crashed or were killed.
fn remove_stale_profiles(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(TEMPORARY_PREFIX)) else {
            continue;
        };
        if pid.parse::<u32>().is_ok() && !Path::new("/proc").join(pid).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Called once CEF's context is up, and once the engine is started if the
/// context came up first, inside `initialize`: copies WebKit's cookies
/// over, then makes the browsers waiting for it.
fn context_ready() {
    CONTEXT_UP.with(|c| c.set(true));
    let Some(engine) = started() else { return };
    app::set_preferences(&engine.config);
    glib::spawn_future_local(async move {
        engine.cookies.import().await;
        engine.ready.set(true);
        let waiting = engine.waiting.take();
        for f in waiting {
            f();
        }
    });
}

/// Shuts CEF down if it runs: closes its browsers, copies its last
/// cookies to WebKit, and waits for both, a few seconds at most. Called
/// when the application quits, after GTK's main loop.
pub fn shutdown() {
    let Some(engine) = started() else { return };
    let deadline = Instant::now() + Duration::from_secs(3);
    let main = glib::MainContext::default();
    let synced = Rc::new(Cell::new(!engine.ready.get()));
    {
        let synced = synced.clone();
        let engine = engine.clone();
        glib::spawn_future_local(async move {
            engine.cookies.sync().await;
            synced.set(true);
        });
    }
    while !synced.get() && Instant::now() < deadline {
        main.iteration(false);
        app::work();
        std::thread::sleep(Duration::from_millis(2));
    }
    view::close_all();
    while view::count() + storage::open_browsers() > 0 && Instant::now() < deadline {
        main.iteration(false);
        app::work();
        std::thread::sleep(Duration::from_millis(2));
    }
    app::stop_pump();
    STARTED.with(|s| s.take());
    cef::shutdown();
    if engine.temporary {
        let _ = std::fs::remove_dir_all(&engine.root);
    }
}

/// A future that a callback on any thread completes: for CEF's callbacks.
pub struct Oneshot<T>(Arc<Mutex<OneshotState<T>>>);

struct OneshotState<T> {
    value: Option<T>,
    waker: Option<std::task::Waker>,
}

/// Completes a [`Oneshot`]; dropped unused, it leaves it pending.
pub struct Complete<T>(Arc<Mutex<OneshotState<T>>>);

pub fn oneshot<T>() -> (Oneshot<T>, Complete<T>) {
    let state = Arc::new(Mutex::new(OneshotState {
        value: None,
        waker: None,
    }));
    (Oneshot(state.clone()), Complete(state))
}

impl<T> Complete<T> {
    pub fn complete(self, value: T) {
        let waker = {
            let mut state = self.0.lock().unwrap();
            state.value = Some(value);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> std::future::Future for Oneshot<T> {
    type Output = T;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<T> {
        let mut state = self.0.lock().unwrap();
        match state.value.take() {
            Some(value) => std::task::Poll::Ready(value),
            None => {
                state.waker = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

/// `s` as a Rust string.
fn string(s: &CefStringUserfree) -> String {
    CefString::from(s).to_string()
}

fn opt_string(s: Option<&CefString>) -> String {
    s.map(ToString::to_string).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgets_permissions() {
        let kept = without_permissions(
            r#"{"a":1,"profile":{"content_settings":{"exceptions":{"geolocation":{"https://a.test:443,*":{"setting":2}},"cookies":{"x":1}}}}}"#,
        );
        let expected = r#"{"a":1,"profile":{"content_settings":{"exceptions":{"cookies":{"x":1}}}}}"#;
        assert_eq!(kept.as_deref(), Some(expected));
        assert_eq!(without_permissions(expected), None);
        assert_eq!(without_permissions("not json"), None);
    }
}
