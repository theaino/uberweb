//! The WebKit engine: the views of tabs that show their page with WebKit,
//! and what they share.

use std::cell::Cell;
use std::rc::{Rc, Weak};

use webkit6::{
    LoadEvent, NavigationPolicyDecision, NavigationType, PolicyDecisionType,
    ResponsePolicyDecision, gdk, glib, prelude::*,
};

use crate::config::Config;
use crate::tab::{Context, Event, Navigation, Script, Tab, View};
use crate::{adblock, files, web};

/// The script world uberweb's own scripts run in, apart from the page's.
pub const WORLD: &str = "uberweb";

/// How long after a page loaded WebKit has to get its icon.
const ICON_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// The web process extension's file name.
const EXTENSION: &str = "libuberweb_webext.so";
/// Sent by the extension when a page wants to play DRM video.
const DRM_MESSAGE: &str = "drm";

/// What every WebKit view shares: the network session (cookies, site
/// storage, cache), settings, and the user content: the ad blocking rules.
pub struct Shared {
    pub session: webkit6::NetworkSession,
    pub settings: webkit6::Settings,
    pub content: webkit6::UserContentManager,
}

impl Shared {
    pub fn new(config: &Config) -> Self {
        // Before the session: setting up the extension starts WebKit.
        let extension = extension(config);
        let session = web::session(config);
        web::handle_downloads(&session, config.downloads.clone());

        let content = webkit6::UserContentManager::new();
        // WebKit drops a script world that nothing refers to, and find.js
        // keeps its state in its world between calls. A script for the
        // world keeps it alive.
        content.add_script(&webkit6::UserScript::for_world(
            "",
            webkit6::UserContentInjectedFrames::TopFrame,
            webkit6::UserScriptInjectionTime::End,
            WORLD,
            &[],
            &[],
        ));
        adblock::attach(&config.adblock, &content, extension);
        Self {
            session,
            settings: web::settings(),
            content,
        }
    }
}

/// Sets up the web process extension, which blocks ads and tells when a
/// page wants DRM video. `None` if it isn't found.
fn extension(config: &Config) -> Option<webkit6::WebContext> {
    let found = extension_dir().and_then(|extension_dir| {
        // Also starts WebKit, which must happen before the ad blocker runs
        // uBO's scriptlets in a JavaScriptCore context of its own: started
        // the other way round, WebKit aborts.
        let context = webkit6::WebContext::default()?;
        context.set_web_process_extensions_directory(&extension_dir.to_string_lossy());
        // Page processes run in a sandbox that only sees what it is given.
        let adblock = config.adblock.enabled && !config.adblock.lists.is_empty();
        if adblock {
            std::fs::create_dir_all(adblock::dir()).ok()?;
            context.add_path_to_sandbox(adblock::dir(), true);
        }
        let data = (
            adblock::engine_path().to_string_lossy().into_owned(),
            adblock::resources_path().to_string_lossy().into_owned(),
            config.adblock.allow.clone(),
            adblock,
            config.engine.drm_switch,
        );
        context.set_web_process_extensions_initialization_user_data(&data.to_variant());
        Some(context)
    });
    if found.is_none() {
        eprintln!(
            "uberweb: {EXTENSION} not found, so WebKit tabs don't switch to Chromium for DRM \
             video, and only WebKit's content blocker blocks ads: no scriptlets, redirects \
             or procedural filters"
        );
    }
    found
}

/// The folder with the web process extension: `../lib/uberweb` from the
/// executable when installed, or the executable's own folder in a Cargo
/// build.
fn extension_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    [bin.join("../lib/uberweb"), bin.to_path_buf()]
        .into_iter()
        .find(|dir| dir.join(EXTENSION).is_file())
}

/// A new view for the tab `tab`; `related` to the view of the page that
/// opened it, which it then shares a page process with.
pub fn new_view(ctx: &Rc<Context>, related: Option<&webkit6::WebView>, tab: &Weak<Tab>) -> webkit6::WebView {
    let shared = &ctx.webkit;
    let view = match related {
        Some(related) => webkit6::WebView::builder()
            .related_view(related)
            .settings(&shared.settings)
            .user_content_manager(&shared.content)
            .build(),
        None => webkit6::WebView::builder()
            .network_session(&shared.session)
            .settings(&shared.settings)
            .user_content_manager(&shared.content)
            .zoom_level(ctx.config.zoom)
            .build(),
    };
    connect(ctx, &view, tab);
    files::connect(&view);
    view
}

/// Tells `tab` what happens in `view`. The handlers refer to the tab
/// weakly: it holds the view.
fn connect(ctx: &Rc<Context>, view: &webkit6::WebView, tab: &Weak<Tab>) {
    let emit = |event: fn() -> Event| {
        let tab = tab.clone();
        move |view: &webkit6::WebView| {
            if let Some(tab) = tab.upgrade() {
                tab.emit(&View::WebKit(view.clone()), event());
            }
        }
    };
    view.connect_title_notify({
        let changed = emit(|| Event::Changed);
        let title = emit(|| Event::Title);
        move |view| {
            title(view);
            changed(view);
        }
    });
    view.connect_is_loading_notify(emit(|| Event::Changed));
    view.connect_favicon_notify(emit(|| Event::Changed));
    view.connect_zoom_level_notify(emit(|| Event::Changed));
    view.connect_uri_notify(emit(|| Event::Changed));
    view.connect_estimated_load_progress_notify(emit(|| Event::Changed));
    for property in ["is-playing-audio", "is-muted"] {
        let audio = emit(|| Event::Audio);
        view.connect_notify_local(Some(property), move |view, _| audio(view));
    }
    if let Some(history) = view.back_forward_list() {
        let changed = emit(|| Event::Changed);
        let view = view.downgrade();
        // Not wrapped by webkit6, so connected by name.
        history.connect_local("changed", false, move |_| {
            if let Some(view) = view.upgrade() {
                changed(&view);
            }
            None
        });
    }
    view.connect_load_changed({
        let tab = tab.clone();
        move |view, event| {
            let Some(tab) = tab.upgrade() else { return };
            let from = View::WebKit(view.clone());
            match event {
                LoadEvent::Finished => {
                    // Unless WebKit gets the icon itself, which it may still
                    // be doing.
                    let (tab_ref, view) = (Rc::downgrade(&tab), view.downgrade());
                    glib::timeout_add_local_once(ICON_WAIT, move || {
                        if let (Some(tab), Some(view)) = (tab_ref.upgrade(), view.upgrade())
                            && view.favicon().is_none()
                        {
                            tab.draw_icon(&View::WebKit(view));
                        }
                    });
                    tab.emit(&from, Event::Finished);
                }
                LoadEvent::Committed => {
                    tab.committed(&from);
                    if let Some(uri) = view.uri() {
                        tab.emit(&from, Event::Committed(uri.into()));
                    }
                }
                _ => {}
            }
        }
    });

    // Links with target="_blank" and window.open() open in a new tab.
    view.connect_create({
        let tab = tab.clone();
        let ctx = Rc::downgrade(ctx);
        move |view, _| {
            let (tab, ctx) = (tab.upgrade()?, ctx.upgrade()?);
            let opened = Tab::opened(&ctx, |weak| View::WebKit(new_view(&ctx, Some(view), weak)));
            let View::WebKit(new_view) = opened.view() else {
                return None;
            };
            tab.emit(&View::WebKit(view.clone()), Event::Open(opened, true));
            Some(new_view.upcast())
        }
    });
    // window.close() from the page closes its tab.
    view.connect_close(emit(|| Event::Close));
    view.connect_decide_policy({
        let tab = tab.clone();
        let reloaded = Cell::new(false);
        move |view, decision, kind| {
            if kind == PolicyDecisionType::Response && retry_lost_response(view, decision, &reloaded) {
                return true;
            }
            let Some(tab) = tab.upgrade() else {
                return false;
            };
            decide_policy(&tab, view, decision, kind)
        }
    });
    view.connect_permission_request({
        let ctx = Rc::downgrade(ctx);
        move |view, request| {
            ctx.upgrade()
                .is_some_and(|ctx| web::decide_webkit_permission(&ctx, view, request))
        }
    });
    view.connect_enter_fullscreen({
        let fullscreen = emit(|| Event::Fullscreen(true));
        move |view| {
            fullscreen(view);
            false
        }
    });
    view.connect_leave_fullscreen({
        let fullscreen = emit(|| Event::Fullscreen(false));
        move |view| {
            fullscreen(view);
            false
        }
    });
    view.connect_user_message_received({
        let tab = tab.clone();
        move |view, message| {
            if message.name().as_deref() != Some(DRM_MESSAGE) {
                return false;
            }
            if let Some(tab) = tab.upgrade() {
                tab.wants_drm(&View::WebKit(view.clone()));
            }
            true
        }
    });
}

/// Opens Ctrl- and middle-clicked links in a background tab, has another
/// engine show what it shows, and downloads what can't be shown.
fn decide_policy(
    tab: &Rc<Tab>,
    view: &webkit6::WebView,
    decision: &webkit6::PolicyDecision,
    kind: PolicyDecisionType,
) -> bool {
    let from = View::WebKit(view.clone());
    match kind {
        PolicyDecisionType::NavigationAction | PolicyDecisionType::NewWindowAction => {
            let Some(action) = decision
                .downcast_ref::<NavigationPolicyDecision>()
                .and_then(|d| d.navigation_action())
            else {
                return false;
            };
            let Some(request) = action.request() else {
                return false;
            };
            let Some(uri) = request.uri().map(String::from) else {
                return false;
            };
            let clicked = action.navigation_type() == NavigationType::LinkClicked;
            let modifiers = gdk::ModifierType::from_bits_truncate(action.modifiers());
            if clicked
                && (action.mouse_button() == 2 || modifiers.contains(gdk::ModifierType::CONTROL_MASK))
            {
                decision.ignore();
                tab.emit(&from, Event::OpenUri(uri, false));
                return true;
            }
            if kind == PolicyDecisionType::NewWindowAction {
                // A clicked link to a new window, for a site another engine
                // shows: the new tab needn't share this one's page process.
                if clicked && tab.context().engine_for(&uri) != from.engine() {
                    decision.ignore();
                    tab.emit(&from, Event::OpenUri(uri, true));
                    return true;
                }
                return false;
            }
            let how = Navigation {
                by_user: clicked && action.is_user_gesture(),
                redirect: action.is_redirect(),
                get: request
                    .http_method()
                    .is_none_or(|m| m.eq_ignore_ascii_case("GET")),
                history: matches!(
                    action.navigation_type(),
                    NavigationType::BackForward | NavigationType::Reload
                ),
            };
            if tab.navigating(&from, &uri, how) {
                decision.ignore();
                return true;
            }
            false
        }
        PolicyDecisionType::Response => {
            let Some(response) = decision.downcast_ref::<ResponsePolicyDecision>() else {
                return false;
            };
            let attachment = response
                .response()
                .and_then(|r| r.http_headers())
                .and_then(|h| h.content_disposition())
                .is_some_and(|(disposition, _)| disposition == "attachment");
            if response.is_main_frame_main_resource()
                && (attachment || !response.is_mime_type_supported())
            {
                decision.download();
                return true;
            }
            false
        }
        _ => false,
    }
}

/// Runs `code` in `view`'s top frame, in uberweb's script world; see
/// [`Tab::call`].
pub fn call(view: &webkit6::WebView, code: &str, args: &[(&str, &str)]) -> Script {
    let dict = glib::VariantDict::new(None);
    for (name, value) in args {
        dict.insert(name, *value);
    }
    let future =
        view.call_async_javascript_function_future(code, Some(&dict.end()), Some(WORLD), None);
    Box::pin(async move {
        future
            .await
            .map(|value| value.to_str().to_string())
            .map_err(|e| e.to_string())
    })
}

/// Reloads a tab once when WebKit loses the page's response, which it hands
/// over empty: no status, URI or type. That happens on the first visit to a
/// page that a service worker answers from its navigation preload (YouTube)
/// and whose headers move it to a new web process: the response doesn't
/// make the move. Ignored, the tab stays blank; downloaded, it saves an
/// empty file. A reload starts in the new process and works. `reloaded`
/// is the tab's own: it allows one reload until a page loads normally.
fn retry_lost_response(
    view: &webkit6::WebView,
    decision: &webkit6::PolicyDecision,
    reloaded: &Cell<bool>,
) -> bool {
    let Some(response) = decision
        .downcast_ref::<ResponsePolicyDecision>()
        .filter(|r| r.is_main_frame_main_resource())
    else {
        return false;
    };
    // Non-HTTP pages (file:) have no status either, but have a URI.
    if response
        .response()
        .is_some_and(|r| r.status_code() != 0 || r.uri().is_some_and(|u| !u.is_empty()))
    {
        reloaded.set(false);
        return false;
    }
    decision.ignore();
    // Reloading a form's POST would send it again.
    let get = response
        .request()
        .and_then(|r| r.http_method())
        .is_none_or(|m| m.eq_ignore_ascii_case("GET"));
    if get && !reloaded.replace(true) {
        // After WebKit is done with this load, not inside its decision.
        let view = view.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(view) = view.upgrade() {
                view.reload();
            }
        });
    }
    true
}
