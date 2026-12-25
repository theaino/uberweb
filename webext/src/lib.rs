//! uberweb's web process extension: WebKit loads it into every page's
//! process, where it runs the adblock-rust engine that uberweb builds from
//! the filter lists.
//!
//! - Every request is checked: blocked, redirected to one of uBO's harmless
//!   stand-ins (`$redirect`), or stripped of tracking parameters
//!   (`$removeparam`). WebKit's `Sec-Fetch-Dest` header gives the request's
//!   type, which filters like `$script` need.
//! - Every frame gets uBO's scriptlets (`##+js(...)`) before the page's own
//!   scripts run, and the hiding filters WebKit's content blocker can't do:
//!   procedural ones (`:has-text(...)`), actions (`:remove()`, `:style(...)`)
//!   and ones for `example.*` sites.
//!
//! - Pages get stand-ins for Encrypted Media Extensions, which WebKitGTK is
//!   built without, that tell uberweb when the page goes to play DRM video,
//!   so it shows the page with Chromium.
//!
//! - Pages get a script that lets them take folders, which WebKitGTK's file
//!   choosers don't.
//!
//! uberweb passes the paths of the engine and the resources, the hosts to
//! leave alone, and whether to block and to watch for DRM, as
//! initialization data, and asks for a reload when the engine changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use adblock::Engine;
use adblock::request::Request;
use adblock::resources::Resource;
use webkit_web_process_extension6::{self as wk, glib, glib::prelude::*, javascriptcore as jsc};
use wk::glib::translate::{FromGlibPtrFull, FromGlibPtrNone, IntoGlib, ToGlibPtr};

/// Runs procedural filters and hides elements; see the file.
const COSMETIC_JS: &str = include_str!("cosmetic.js");
/// The script world the cosmetic filters run in, apart from the page's.
const WORLD: &str = "uberweb-adblock";
/// Sent by uberweb when the engine or resources changed.
const RELOAD_MESSAGE: &str = "adblock-reload";
/// Stands in for Encrypted Media Extensions; see the file.
const DRM_JS: &str = include_str!("drm.js");
/// Sent to uberweb when a page wants to play DRM video.
const DRM_MESSAGE: &str = "drm";
/// Lets pages take folders; see the file. Chromium's pages get it too.
const FOLDER_JS: &str = include_str!("folder.js");
/// Sent to uberweb as a page opens a file chooser.
const CHOOSE_FILES: &str = "choose-files";
const CHOOSE_FOLDER: &str = "choose-folder";
/// Sent by uberweb with the paths of the chosen folder's files.
const FOLDER_FILES: &str = "folder-files";

struct State {
    engine_path: PathBuf,
    resources_path: PathBuf,
    /// Hosts whose pages, and their subdomains' pages, are left alone.
    allow: Vec<String>,
    /// `None` until uberweb has built one, or when blocking is off.
    engine: Option<Engine>,
    /// Whether to block at all.
    block: bool,
    /// Whether pages get the DRM stand-ins.
    drm: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    /// To find a page by its id when its stand-ins report DRM.
    static EXTENSION: RefCell<Option<wk::WebProcessExtension>> = const { RefCell::new(None) };
    /// What takes the paths of the files of the folder a page last asked
    /// for, by the page's id.
    static FOLDERS: RefCell<HashMap<u64, jsc::Value>> = RefCell::default();
}

impl State {
    fn load(&mut self) {
        if !self.block {
            return;
        }
        self.engine = match load_engine(&self.engine_path, &self.resources_path) {
            Ok(engine) => Some(engine),
            Err(e) => {
                // Missing until uberweb first builds them.
                if self.engine_path.exists() {
                    eprintln!("uberweb-webext: {e}");
                }
                None
            }
        };
    }

    fn allows(&self, url: &str) -> bool {
        let Some(host) = host(url) else { return false };
        self.allow.iter().any(|allowed| {
            host == *allowed
                || host
                    .strip_suffix(allowed.as_str())
                    .is_some_and(|rest| rest.ends_with('.'))
        })
    }
}

fn load_engine(engine_path: &PathBuf, resources_path: &PathBuf) -> Result<Engine, String> {
    let bytes = std::fs::read(engine_path)
        .map_err(|e| format!("can't read {}: {e}", engine_path.display()))?;
    let mut engine = Engine::default();
    engine
        .deserialize(&bytes)
        .map_err(|e| format!("can't load {}: {e:?}", engine_path.display()))?;
    let resources = std::fs::read(resources_path)
        .map_err(|e| format!("can't read {}: {e}", resources_path.display()))?;
    let resources: Vec<Resource> = serde_json::from_slice(&resources)
        .map_err(|e| format!("can't load {}: {e}", resources_path.display()))?;
    engine.use_resources(resources);
    Ok(engine)
}

fn host(url: &str) -> Option<String> {
    let uri = glib::Uri::parse(url, glib::UriFlags::NONE).ok()?;
    Some(uri.host()?.to_lowercase())
}

/// The entry point WebKit calls when it loads the extension.
///
/// # Safety
///
/// Called by WebKit with a valid extension and its initialization data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn webkit_web_process_extension_initialize_with_user_data(
    extension: *mut wk::ffi::WebKitWebProcessExtension,
    user_data: *const glib::ffi::GVariant,
) {
    let extension = unsafe { wk::WebProcessExtension::from_glib_none(extension) };
    let user_data = unsafe { glib::Variant::from_glib_none(user_data) };
    let Some((engine_path, resources_path, allow, block, drm)) =
        user_data.get::<(String, String, Vec<String>, bool, bool)>()
    else {
        eprintln!("uberweb-webext: unexpected initialization data {user_data}");
        return;
    };
    let mut state = State {
        engine_path: engine_path.into(),
        resources_path: resources_path.into(),
        allow,
        engine: None,
        block,
        drm,
    };
    state.load();
    STATE.with(|s| s.replace(Some(state)));
    EXTENSION.with(|e| e.replace(Some(extension.clone())));

    extension.connect_user_message_received(|_, message| {
        if message.name().as_deref() == Some(RELOAD_MESSAGE) {
            with_state(State::load);
        }
    });
    extension.connect_page_created(|_, page| {
        page.connect_user_message_received(|page, message| {
            if message.name().as_deref() != Some(FOLDER_FILES) {
                return false;
            }
            let paths = message.parameters().and_then(|p| p.get::<Vec<String>>());
            let take = FOLDERS.with(|f| f.borrow_mut().remove(&page.id()));
            if let (Some(take), Some(paths)) = (take, paths)
                && let Some(context) = take.context()
            {
                let paths: Vec<_> = paths.iter().map(String::as_str).collect();
                let _ = take.function_callv(&[jsc::Value::new_array_from_strv(&context, &paths)]);
                report_exception(&context);
            }
            message.send_reply(&wk::UserMessage::new(FOLDER_FILES, None));
            true
        });
        // Connected by name: the generated binding of `send-request` assumes
        // a redirect response, which is usually missing, and panics.
        page.connect_local("send-request", false, |values| {
            let page = values[0].get::<wk::WebPage>().ok()?;
            let request = values[1].get::<wk::URIRequest>().ok()?;
            let cancel = with_state(|state| check_request(state, &page, &request));
            Some(cancel.unwrap_or(false).to_value())
        });
    });
    if let Some(world) = wk::ScriptWorld::default() {
        let isolated = wk::ScriptWorld::with_name(WORLD);
        world.connect_window_object_cleared(move |world, page, frame| {
            with_state(|state| inject(state, world, &isolated, page, frame));
        });
    }
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

/// Blocks, redirects or rewrites a request as the engine says. Returns
/// whether to cancel it.
fn check_request(state: &State, page: &wk::WebPage, request: &wk::URIRequest) -> bool {
    let Some(engine) = &state.engine else {
        return false;
    };
    let Some(url) = request.uri() else {
        return false;
    };
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return false;
    }
    let headers = request.http_headers();
    let destination = headers
        .as_ref()
        .and_then(|h| h.one("Sec-Fetch-Dest"))
        .unwrap_or_default();
    let kind = request_type(&destination);
    // A page's own load comes from where the page is going, not from the
    // page it leaves.
    let page_url = if kind == "document" {
        url.to_string()
    } else {
        page.uri().map(String::from).unwrap_or_default()
    };
    if state.allows(&page_url) {
        return false;
    }
    let method = request
        .http_method()
        .map_or_else(|| "get".to_owned(), |m| m.to_lowercase());
    let Ok(adblock_request) = Request::new(&url, &page_url, kind, &method) else {
        return false;
    };
    let result = engine.check_network_request(&adblock_request);
    if result.should_block() {
        match result.redirect {
            Some(stand_in) => {
                request.set_uri(&stand_in);
                false
            }
            None => true,
        }
    } else {
        if let Some(rewritten) = result.rewritten_url {
            request.set_uri(&rewritten);
        }
        false
    }
}

/// adblock-rust's request type for a `Sec-Fetch-Dest` value.
fn request_type(destination: &str) -> &'static str {
    match destination {
        "document" => "document",
        "iframe" | "frame" | "fencedframe" => "sub_frame",
        "script" | "worker" | "sharedworker" | "serviceworker" | "audioworklet"
        | "paintworklet" => "script",
        "style" | "xslt" => "stylesheet",
        "image" => "image",
        "font" => "font",
        "audio" | "video" | "track" => "media",
        "object" | "embed" => "object",
        "report" => "csp_report",
        // fetch(), XMLHttpRequest, and also beacons and pings.
        "empty" => "xmlhttprequest",
        "websocket" => "websocket",
        _ => "other",
    }
}

/// Runs a new document's scriptlets in the page's own world, and its
/// cosmetic filters in a world of their own.
fn inject(
    state: &State,
    world: &wk::ScriptWorld,
    isolated: &wk::ScriptWorld,
    page: &wk::WebPage,
    frame: &wk::Frame,
) {
    if state.drm
        && let Some(context) = frame.js_context_for_script_world(world)
    {
        drm_stand_ins(&context, page.id());
    }
    if let Some(context) = frame.js_context_for_script_world(world) {
        take_folders(&context, page.id());
    }
    let Some(engine) = &state.engine else { return };
    let Some(url) = frame.uri().filter(|u| u.starts_with("http")) else {
        return;
    };
    let page_url = page
        .uri()
        .map(String::from)
        .unwrap_or_else(|| url.to_string());
    if state.allows(&page_url) || state.allows(&url) {
        return;
    }
    let resources = engine.url_cosmetic_resources(&url);

    if !resources.injected_script.is_empty()
        && let Some(context) = frame.js_context_for_script_world(world)
    {
        // In a function of its own, so the page can't see or replace the
        // scriptlets' helpers. uBO's scriptlets expect `scriptletGlobals`.
        evaluate(
            &context,
            &format!(
                "(function () {{ const scriptletGlobals = {{}};\n{}\n}})();",
                resources.injected_script
            ),
        );
    }

    if (!resources.hide_selectors.is_empty() || !resources.procedural_actions.is_empty())
        && let Some(context) = frame.js_context_for_script_world(isolated)
    {
        let hide: Vec<&String> = resources.hide_selectors.iter().collect();
        let procedural: Vec<serde_json::Value> = resources
            .procedural_actions
            .iter()
            .filter_map(|json| serde_json::from_str(json).ok())
            .collect();
        let arguments = serde_json::to_string(&(hide, procedural)).expect("serializes");
        evaluate(&context, &format!("({COSMETIC_JS})(...{arguments});"));
    }
}

/// Gives the frame of `context`, in page `page`, the DRM stand-ins, with a
/// native function to report with: passed to them, never put where the
/// page's scripts could call it.
fn drm_stand_ins(context: &jsc::Context, page: u64) {
    unsafe extern "C" fn report(page: glib::ffi::gpointer) {
        let page = page as u64;
        tell_uberweb(page, DRM_MESSAGE);
    }
    let Some(install) = context.evaluate(DRM_JS).filter(|v| v.is_function()) else {
        if let Some(exception) = context.exception() {
            eprintln!("uberweb-webext: {}", exception.to_str());
            context.clear_exception();
        }
        return;
    };
    // SAFETY: `report` takes the user data alone, as a callback without
    // parameters does, and the page id it is given needs no freeing.
    let report = unsafe {
        let callback: unsafe extern "C" fn(glib::ffi::gpointer) = report;
        jsc::Value::from_glib_full(jsc::ffi::jsc_value_new_functionv(
            context.to_glib_none().0,
            std::ptr::null(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(glib::ffi::gpointer),
                unsafe extern "C" fn(),
            >(callback)),
            page as glib::ffi::gpointer,
            None,
            glib::Type::UNIT.into_glib(),
            0,
            std::ptr::null_mut(),
        ))
    };
    let _ = install.function_callv(&[report]);
    if let Some(exception) = context.exception() {
        eprintln!("uberweb-webext: {}", exception.to_str());
        context.clear_exception();
    }
}

/// Lets the frame of `context`, in page `page`, take folders.
fn take_folders(context: &jsc::Context, page: u64) {
    unsafe extern "C" fn ask(take: *mut jsc::ffi::JSCValue, page: glib::ffi::gpointer) {
        let page = page as u64;
        // SAFETY: JavaScriptCore passes the argument, a value, to borrow.
        let take = unsafe { jsc::Value::from_glib_none(take) };
        let folder = take.is_function();
        FOLDERS.with(|f| {
            if folder {
                f.borrow_mut().insert(page, take)
            } else {
                f.borrow_mut().remove(&page)
            }
        });
        tell_uberweb(page, if folder { CHOOSE_FOLDER } else { CHOOSE_FILES });
    }
    let Some(install) = context.evaluate(FOLDER_JS).filter(|v| v.is_function()) else {
        report_exception(context);
        return;
    };
    // SAFETY: `ask` takes a value, as the one parameter type says, and the
    // user data, and the page id it is given needs no freeing.
    let ask = unsafe {
        let callback: unsafe extern "C" fn(*mut jsc::ffi::JSCValue, glib::ffi::gpointer) = ask;
        let mut parameters = [jsc::Value::static_type().into_glib()];
        jsc::Value::from_glib_full(jsc::ffi::jsc_value_new_functionv(
            context.to_glib_none().0,
            std::ptr::null(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(*mut jsc::ffi::JSCValue, glib::ffi::gpointer),
                unsafe extern "C" fn(),
            >(callback)),
            page as glib::ffi::gpointer,
            None,
            glib::Type::UNIT.into_glib(),
            1,
            parameters.as_mut_ptr(),
        ))
    };
    let _ = install.function_callv(&[ask]);
    report_exception(context);
}

/// Sends uberweb a message from the page with the id `page`.
fn tell_uberweb(page: u64, message: &str) {
    if let Some(page) = EXTENSION.with(|e| e.borrow().as_ref().and_then(|e| e.page(page))) {
        page.send_message_to_view(
            &wk::UserMessage::new(message, None),
            None::<&wk::gio::Cancellable>,
            |_| {},
        );
    }
}

fn evaluate(context: &jsc::Context, script: &str) {
    context.evaluate(script);
    report_exception(context);
}

fn report_exception(context: &jsc::Context) {
    if let Some(exception) = context.exception() {
        eprintln!("uberweb-webext: {}", exception.to_str());
        context.clear_exception();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_hosts_and_subdomains() {
        let state = State {
            engine_path: PathBuf::new(),
            resources_path: PathBuf::new(),
            allow: vec!["good.test".to_owned()],
            engine: None,
            block: true,
            drm: false,
        };
        assert!(state.allows("https://good.test/page"));
        assert!(state.allows("https://www.good.test:8080/"));
        assert!(!state.allows("https://notgood.test/"));
        assert!(!state.allows("https://good.test.evil/"));
    }

    #[test]
    fn maps_request_types() {
        assert_eq!(request_type("script"), "script");
        assert_eq!(request_type("empty"), "xmlhttprequest");
        assert_eq!(request_type("iframe"), "sub_frame");
        assert_eq!(request_type(""), "other");
    }
}
