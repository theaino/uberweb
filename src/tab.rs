//! A tab's page, shown by one of two engines: WebKit, or Chromium for sites
//! WebKit can't show, like those that play DRM video.
//!
//! Which engine shows a page: the one the config's `engine { sites }` gives
//! its site, else the one remembered for it (a site whose page wanted DRM
//! in WebKit is remembered for Chromium, in `engines.tsv` in the data
//! folder), else the default. A tab switches engines when it navigates to
//! a site of the other one: to a site's own engine on any navigation, but
//! back to the default only on navigations the user starts, typing an
//! address or clicking a link, so a site's redirects (as when logging in)
//! stay in the engine they began in. Tabs a page opened (popups, which the
//! page may talk to) never switch. Switching a tab by hand (the
//! `switch-engine` action) keeps it in that engine until it's switched back.
//!
//! The view a tab switched away from is kept, so Back returns to it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use webkit6::{gdk, glib, gtk, prelude::*};

use crate::chromium;
use crate::config::{self, Config, Engine};
use crate::{toasts, web, webkit};

/// Draws icons the engines can't.
const ICON_JS: &str = include_str!("icon.js");

/// What a tab tells its window.
pub enum Event {
    /// Its title, address, icon, loading state, history, zoom or engine
    /// changed.
    Changed,
    /// The page's title changed.
    Title,
    /// It started or stopped playing audio, or was muted or unmuted.
    Audio,
    /// A new page was committed, at this address.
    Committed(String),
    /// The page finished loading.
    Finished,
    /// The page opened `tab`, which goes after it; selected if `select`.
    Open(Rc<Tab>, bool),
    /// A link to open in a new tab, which the page needn't talk to:
    /// selected if `true` (a link to a new window), else in the background
    /// (a Ctrl- or middle-click).
    OpenUri(String, bool),
    /// The page asked to close its tab.
    Close,
    /// The page entered or left fullscreen.
    Fullscreen(bool),
}

type Handler = Rc<dyn Fn(&Rc<Tab>, Event)>;

/// A boxed future for a script's result.
pub type Script = Pin<Box<dyn Future<Output = Result<String, String>>>>;

/// How a navigation started, for whether it may switch engines.
#[derive(Clone, Copy, Debug)]
pub struct Navigation {
    /// The user typed the address or clicked a link.
    pub by_user: bool,
    /// A redirect of another navigation.
    pub redirect: bool,
    /// A GET: a form's POST can't be sent again in the other engine.
    pub get: bool,
    /// Back, Forward or Reload: the page is in this engine's history.
    pub history: bool,
}

/// What all tabs share.
pub struct Context {
    pub config: Rc<Config>,
    pub webkit: webkit::Shared,
    pub chromium: chromium::Lazy,
    pub answers: Rc<web::Answers>,
    pub choices: Choices,
}

impl Context {
    pub fn new(config: Rc<Config>, answers: Rc<web::Answers>) -> Rc<Self> {
        Rc::new(Self {
            webkit: webkit::Shared::new(&config),
            chromium: chromium::Lazy::new(config.clone()),
            choices: Choices::open(
                (!config.ephemeral).then(|| config::data_dir().join("engines.tsv")),
            ),
            answers,
            config,
        })
    }

    /// The engine for `uri` if one is picked for its site: by the config,
    /// or else remembered.
    pub fn chosen(&self, uri: &str) -> Option<Engine> {
        let host = web_host(uri)?;
        self.config
            .engine
            .pinned(&host)
            .or_else(|| self.choices.get(&host))
    }

    /// The engine to open `uri` with.
    pub fn engine_for(&self, uri: &str) -> Engine {
        self.chosen(uri).unwrap_or(self.config.engine.default)
    }
}

/// The icon in icon.js's answer. In Chromium the page could have made it up,
/// so only what icon.js makes is taken: a PNG of 64 by 64 pixels.
fn drawn_icon(base64: &str) -> Option<gdk::Texture> {
    let png = glib::base64_decode(base64);
    let size = png.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?.get(..8)?;
    if size != [0, 0, 0, 64, 0, 0, 0, 64] {
        return None;
    }
    gdk::Texture::from_bytes(&glib::Bytes::from_owned(png)).ok()
}

/// The host of an http(s) address, lowercase.
fn web_host(uri: &str) -> Option<String> {
    let uri = glib::Uri::parse(uri, glib::UriFlags::NONE).ok()?;
    if !matches!(uri.scheme().as_str(), "http" | "https") {
        return None;
    }
    Some(uri.host()?.trim_end_matches('.').to_ascii_lowercase()).filter(|h| !h.is_empty())
}

/// A new view of `engine` for the tab `weak`.
fn make_view(ctx: &Rc<Context>, engine: Engine, weak: &Weak<Tab>) -> View {
    match engine {
        Engine::WebKit => View::WebKit(webkit::new_view(ctx, None, weak)),
        Engine::Chromium => View::Chromium(chromium::View::new(ctx, weak.clone())),
    }
}

/// The engine views a tab can have.
#[derive(Clone)]
pub enum View {
    WebKit(webkit6::WebView),
    Chromium(Rc<chromium::View>),
}

impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::WebKit(a), Self::WebKit(b)) => a == b,
            (Self::Chromium(a), Self::Chromium(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl View {
    pub fn engine(&self) -> Engine {
        match self {
            Self::WebKit(_) => Engine::WebKit,
            Self::Chromium(_) => Engine::Chromium,
        }
    }

    fn widget(&self) -> gtk::Widget {
        match self {
            Self::WebKit(v) => v.clone().upcast(),
            Self::Chromium(v) => v.widget(),
        }
    }

    fn uri(&self) -> Option<String> {
        match self {
            Self::WebKit(v) => v.uri().map(String::from),
            Self::Chromium(v) => v.uri(),
        }
        .filter(|u| !u.is_empty())
    }

    fn close(&self) {
        match self {
            Self::WebKit(v) => v.try_close(),
            Self::Chromium(v) => v.close(),
        }
    }

    /// Pauses its video and audio, as it goes out of sight for good.
    fn pause_media(&self) {
        const PAUSE: &str = "document.querySelectorAll('video, audio').forEach((m) => m.pause()); return '';";
        let script = match self {
            Self::WebKit(v) => webkit::call(v, PAUSE, &[]),
            Self::Chromium(v) => v.call(PAUSE, &[]),
        };
        glib::spawn_future_local(async move {
            let _ = script.await;
        });
    }
}

/// Which way the view a tab switched away from is in its history.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Back,
    Forward,
}

pub struct Tab {
    ctx: Rc<Context>,
    /// The tab's page: holds the view.
    widget: adw::Bin,
    view: RefCell<View>,
    /// The view of the other engine, before or after this one in history.
    other: RefCell<Option<(View, Side)>>,
    handler: RefCell<Option<Handler>>,
    /// Opened by a page, which may be talking to it: stays in its engine.
    by_page: Cell<bool>,
    /// The engine the user switched the tab to, against the one its site
    /// has: it stays in it whatever it navigates to.
    forced: Cell<Option<Engine>>,
    /// Whether the page wanting DRM has been told about, so it's told once.
    drm_told: Cell<bool>,
    /// The page's icon as icon.js drew it, and the page's host.
    drawn_icon: RefCell<Option<(String, gdk::Texture)>>,
    weak: Weak<Tab>,
}

/// The tab of a page child.
const TAB_KEY: &str = "uberweb-tab";

impl Tab {
    /// A tab showing nothing yet, with `engine`.
    pub fn new(ctx: &Rc<Context>, engine: Engine) -> Rc<Self> {
        Self::build(ctx, false, |weak| make_view(ctx, engine, weak))
    }

    /// A tab a page opened, with `view` made for it by `opener`'s engine.
    pub fn opened(ctx: &Rc<Context>, make: impl FnOnce(&Weak<Tab>) -> View) -> Rc<Self> {
        Self::build(ctx, true, make)
    }

    fn build(ctx: &Rc<Context>, by_page: bool, make: impl FnOnce(&Weak<Tab>) -> View) -> Rc<Self> {
        let tab = Rc::new_cyclic(|weak: &Weak<Tab>| {
            let view = make(weak);
            let widget = adw::Bin::builder().child(&view.widget()).build();
            Self {
                ctx: ctx.clone(),
                widget,
                view: RefCell::new(view),
                other: RefCell::default(),
                handler: RefCell::default(),
                by_page: Cell::new(by_page),
                forced: Cell::new(None),
                drm_told: Cell::new(false),
                drawn_icon: RefCell::default(),
                weak: weak.clone(),
            }
        });
        // SAFETY: only ever read back as `Rc<Tab>`, by `of`.
        unsafe { tab.widget.set_data(TAB_KEY, tab.clone()) };
        tab
    }

    /// The tab whose page `widget` is.
    pub fn of(widget: &gtk::Widget) -> Option<Rc<Tab>> {
        // SAFETY: set by `build`, as an `Rc<Tab>`.
        unsafe { widget.data::<Rc<Tab>>(TAB_KEY).map(|t| t.as_ref().clone()) }
    }


    /// Whether a page opened the tab, and may be talking to it.
    pub fn by_page(&self) -> bool {
        self.by_page.get()
    }

    /// The page that opened the tab can't talk to it.
    pub fn no_opener(&self) {
        self.by_page.set(false);
    }

    /// What tells the tab's window about it: set once the tab is in one.
    pub fn connect(&self, handler: impl Fn(&Rc<Tab>, Event) + 'static) {
        self.handler.replace(Some(Rc::new(handler)));
    }

    /// Tells the window `event`, if it comes from the view shown.
    pub fn emit(&self, from: &View, event: Event) {
        if *self.view.borrow() != *from {
            return;
        }
        self.tell(event);
    }

    fn tell(&self, event: Event) {
        let handler = self.handler.borrow().clone();
        if let (Some(handler), Some(tab)) = (handler, self.weak.upgrade()) {
            handler(&tab, event);
        }
    }

    pub fn context(&self) -> &Rc<Context> {
        &self.ctx
    }

    /// The page: the widget in the tab.
    pub fn widget(&self) -> gtk::Widget {
        self.widget.clone().upcast()
    }

    /// The engine's widget, which takes the keyboard focus.
    pub fn view_widget(&self) -> gtk::Widget {
        self.view.borrow().widget()
    }

    pub fn view(&self) -> View {
        self.view.borrow().clone()
    }

    pub fn engine(&self) -> Engine {
        self.view.borrow().engine()
    }

    /// Whether the tab's view is `view`.
    pub fn shows(&self, view: &View) -> bool {
        *self.view.borrow() == *view
    }

    pub fn uri(&self) -> Option<String> {
        self.view.borrow().uri()
    }

    pub fn title(&self) -> Option<String> {
        match &*self.view.borrow() {
            View::WebKit(v) => v.title().map(String::from),
            View::Chromium(v) => v.title(),
        }
        .filter(|t| !t.is_empty())
    }

    /// The page's icon.
    pub fn favicon(&self) -> Option<gdk::Texture> {
        let icon = match &*self.view.borrow() {
            View::WebKit(v) => v.favicon(),
            View::Chromium(v) => v.favicon(),
        };
        icon.or_else(|| {
            let host = web_host(&self.uri()?)?;
            let drawn = self.drawn_icon.borrow();
            drawn.as_ref().filter(|(h, _)| *h == host).map(|(_, icon)| icon.clone())
        })
    }

    /// Draws the icon of the page in `from`, which its engine couldn't.
    pub fn draw_icon(&self, from: &View) {
        let host = from.uri().and_then(|uri| web_host(&uri));
        let Some(host) = host.filter(|_| self.shows(from)) else {
            return;
        };
        let png = self.call(ICON_JS, &[]);
        let (tab, from) = (self.weak.clone(), from.clone());
        glib::spawn_future_local(async move {
            let icon = png.await.ok().and_then(|png| drawn_icon(&png));
            if let Some(tab) = tab.upgrade() {
                tab.drawn_icon.replace(icon.map(|icon| (host, icon)));
                tab.emit(&from, Event::Changed);
            }
        });
    }

    pub fn is_loading(&self) -> bool {
        match &*self.view.borrow() {
            View::WebKit(v) => v.is_loading(),
            View::Chromium(v) => v.is_loading(),
        }
    }

    /// How far the page has loaded, from 0 to 1.
    pub fn progress(&self) -> f64 {
        match &*self.view.borrow() {
            View::WebKit(v) => v.estimated_load_progress(),
            View::Chromium(v) => v.progress(),
        }
    }

    pub fn can_go_back(&self) -> bool {
        let can = match &*self.view.borrow() {
            View::WebKit(v) => v.can_go_back(),
            View::Chromium(v) => v.can_go_back(),
        };
        can || matches!(&*self.other.borrow(), Some((_, Side::Back)))
    }

    pub fn can_go_forward(&self) -> bool {
        let can = match &*self.view.borrow() {
            View::WebKit(v) => v.can_go_forward(),
            View::Chromium(v) => v.can_go_forward(),
        };
        can || matches!(&*self.other.borrow(), Some((_, Side::Forward)))
    }

    pub fn go_back(&self) {
        let view = self.view();
        match &view {
            View::WebKit(v) if v.can_go_back() => v.go_back(),
            View::Chromium(v) if v.can_go_back() => v.go_back(),
            _ => self.step_to_other(Side::Back),
        }
    }

    pub fn go_forward(&self) {
        let view = self.view();
        match &view {
            View::WebKit(v) if v.can_go_forward() => v.go_forward(),
            View::Chromium(v) if v.can_go_forward() => v.go_forward(),
            _ => self.step_to_other(Side::Forward),
        }
    }

    /// Shows the other engine's view again, if it is on `side`.
    fn step_to_other(&self, side: Side) {
        let other = self.other.borrow().clone();
        let Some((other, _)) = other.filter(|(_, at)| *at == side) else {
            return;
        };
        let opposite = match side {
            Side::Back => Side::Forward,
            Side::Forward => Side::Back,
        };
        let current = self.view.replace(other.clone());
        current.pause_media();
        self.other.replace(Some((current, opposite)));
        // Where the user went back to is in the engine they left.
        self.forced.set(None);
        self.show(&other);
    }

    fn show(&self, view: &View) {
        let focused = self.widget.root().and_then(|r| r.focus()).is_some_and(|f| {
            f.is_ancestor(&self.widget)
        });
        self.widget.set_child(Some(&view.widget()));
        if focused {
            view.widget().grab_focus();
        }
        self.tell(Event::Changed);
        self.tell(Event::Audio);
    }

    pub fn reload(&self) {
        match &*self.view.borrow() {
            View::WebKit(v) => v.reload(),
            View::Chromium(v) => v.reload(),
        }
    }

    /// Reloads without using cached files.
    pub fn hard_reload(&self) {
        match &*self.view.borrow() {
            View::WebKit(v) => v.reload_bypass_cache(),
            View::Chromium(v) => v.hard_reload(),
        }
    }

    /// Opens the tab's page with the other engine, and keeps the tab in it
    /// until it is switched back.
    pub fn switch_engine(&self) {
        let Some(uri) = self.uri() else { return };
        if self.by_page.get() {
            toasts::say(
                Some(&self.widget()),
                "A page opened this tab and may be using it, so it stays in its engine",
            );
            return;
        }
        let engine = self.engine().other();
        self.forced
            .set((self.ctx.engine_for(&uri) != engine).then_some(engine));
        self.switch(engine, &uri);
    }

    pub fn stop(&self) {
        match &*self.view.borrow() {
            View::WebKit(v) => v.stop_loading(),
            View::Chromium(v) => v.stop(),
        }
    }

    /// Loads `uri`, switching to its engine first if it has another one.
    pub fn load(&self, uri: &str) {
        let engine = self
            .forced
            .get()
            .unwrap_or_else(|| self.ctx.engine_for(uri));
        if engine != self.engine() && !self.by_page.get() {
            self.switch(engine, uri);
            return;
        }
        match &*self.view.borrow() {
            View::WebKit(v) => v.load_uri(uri),
            View::Chromium(v) => v.load(uri),
        }
    }

    /// Whether to stop a navigation of the tab's page to `uri`, because
    /// another engine shows it; the tab then loads it with that one.
    pub fn navigating(&self, from: &View, uri: &str, how: Navigation) -> bool {
        if !self.shows(from) || self.by_page.get() || !how.get || how.history {
            return false;
        }
        let engine = match self.forced.get().or_else(|| self.ctx.chosen(uri)) {
            Some(engine) => engine,
            None if how.by_user && !how.redirect => self.ctx.config.engine.default,
            None => return false,
        };
        if engine == from.engine() {
            return false;
        }
        // Not while the engine is deciding about this navigation.
        let tab = self.weak.clone();
        let uri = uri.to_owned();
        glib::idle_add_local_once(move || {
            if let Some(tab) = tab.upgrade() {
                tab.switch(engine, &uri);
            }
        });
        true
    }

    /// Shows `uri` with `engine`: with the view kept from before, if that is
    /// one of `engine`'s, or else a new one.
    fn switch(&self, engine: Engine, uri: &str) {
        let kept = self
            .other
            .borrow()
            .as_ref()
            .filter(|(v, _)| v.engine() == engine)
            .map(|(v, _)| v.clone());
        let view = match kept {
            Some(view) => view,
            None => {
                if let Some((dropped, _)) = self.other.take() {
                    dropped.close();
                }
                make_view(&self.ctx, engine, &self.weak)
            }
        };
        let current = self.view.replace(view.clone());
        current.pause_media();
        self.other.replace(Some((current, Side::Back)));
        self.show(&view);
        // Cookies the other engine set are copied over first, so the page
        // finds the same logins.
        let ctx = self.ctx.clone();
        let uri = uri.to_owned();
        glib::spawn_future_local(async move {
            ctx.chromium.sync_cookies(engine).await;
            match &view {
                View::WebKit(v) => v.load_uri(&uri),
                View::Chromium(v) => v.load(&uri),
            }
        });
    }

    /// Called when the WebKit page wants to play DRM video, which WebKit
    /// can't: switches to Chromium and remembers the site for it, unless
    /// the config keeps the site in WebKit.
    pub fn wants_drm(&self, from: &View) {
        if !self.shows(from) || from.engine() != Engine::WebKit {
            return;
        }
        let Some(uri) = self.uri() else { return };
        let Some(host) = web_host(&uri) else { return };
        let engines = &self.ctx.config.engine;
        let near = self.widget();
        if !engines.drm_switch || engines.pinned(&host) == Some(Engine::WebKit) {
            if !self.drm_told.replace(true) {
                let why = if engines.drm_switch {
                    "the config keeps it in WebKit"
                } else {
                    "`drm-switch` is off"
                };
                toasts::say(
                    Some(&near),
                    &format!("{host} wants to play DRM video, which WebKit can't; {why}"),
                );
            }
            return;
        }
        // For the site and its subdomains: www.netflix.com is remembered as
        // netflix.com.
        let site = host.strip_prefix("www.").unwrap_or(&host).to_owned();
        if let Err(e) = self.ctx.choices.set(&site, Engine::Chromium) {
            toasts::say(
                Some(&near),
                &format!("Can't remember {site} for Chromium, so it lasts until uberweb closes: {e}"),
            );
        }
        self.forced.set(None);
        self.switch(Engine::Chromium, &uri);
        toasts::say(
            Some(&near),
            &format!("{site} plays DRM video, so it opens in Chromium from now on"),
        );
    }

    /// The other engine's view, if it was given up: a new page was
    /// committed in this one after going back to it.
    pub fn committed(&self, from: &View) {
        if !self.shows(from) {
            return;
        }
        let forward_gone = matches!(&*self.other.borrow(), Some((_, Side::Forward)))
            && match from {
                View::WebKit(v) => !v.can_go_forward(),
                View::Chromium(v) => !v.can_go_forward(),
            };
        if forward_gone && let Some((dropped, _)) = self.other.take() {
            dropped.close();
        }
    }

    pub fn zoom(&self) -> f64 {
        match &*self.view.borrow() {
            View::WebKit(v) => v.zoom_level(),
            View::Chromium(v) => v.zoom(),
        }
    }

    pub fn set_zoom(&self, zoom: f64) {
        match &*self.view.borrow() {
            View::WebKit(v) => v.set_zoom_level(zoom),
            View::Chromium(v) => v.set_zoom(zoom),
        }
    }

    pub fn is_muted(&self) -> bool {
        match &*self.view.borrow() {
            View::WebKit(v) => v.is_muted(),
            View::Chromium(v) => v.is_muted(),
        }
    }

    pub fn set_muted(&self, muted: bool) {
        match &*self.view.borrow() {
            View::WebKit(v) => v.set_is_muted(muted),
            View::Chromium(v) => v.set_muted(muted),
        }
    }

    pub fn is_playing_audio(&self) -> bool {
        match &*self.view.borrow() {
            View::WebKit(v) => v.is_playing_audio(),
            View::Chromium(v) => v.is_playing_audio(),
        }
    }

    /// Runs `code` as the body of an async function with `args` as its
    /// parameters, in the top frame, apart from the page's scripts where
    /// the engine can, and returns its result as a string.
    pub fn call(&self, code: &str, args: &[(&str, &str)]) -> Script {
        match &*self.view.borrow() {
            View::WebKit(v) => webkit::call(v, code, args),
            View::Chromium(v) => v.call(code, args),
        }
    }

    pub fn print(&self, window: &gtk::Window) {
        // The dialog runs its own loop, in which the tab may switch engines:
        // the view can't stay borrowed.
        let view = self.view.borrow().clone();
        match &view {
            View::WebKit(v) => {
                webkit6::PrintOperation::new(v).run_dialog(Some(window));
            }
            View::Chromium(v) => v.print(),
        }
    }

    pub fn toggle_devtools(&self) {
        match &*self.view.borrow() {
            View::WebKit(v) => {
                let Some(inspector) = v.inspector() else {
                    return;
                };
                // The inspector has its own web view only while it is open.
                if inspector.web_view().is_some() {
                    inspector.close();
                } else {
                    inspector.show();
                }
            }
            View::Chromium(v) => v.toggle_devtools(),
        }
    }

    /// Lets go of the tab's views, as it closes.
    pub fn close(&self) {
        self.handler.take();
        if let Some((other, _)) = self.other.take() {
            other.close();
        }
        self.view.borrow().close();
        // SAFETY: the data `build` set, as an `Rc<Tab>`; dropping it ends
        // the cycle between the tab and its widget.
        unsafe {
            let _: Option<Rc<Tab>> = self.widget.steal_data(TAB_KEY);
        }
    }
}

/// The engine picked for sites at runtime: those whose pages wanted DRM.
/// Stored as a tab-separated text file, one site per line:
/// `<host>\t<engine>`. The config's `engine { sites }` overrides it.
pub struct Choices {
    path: Option<PathBuf>,
    choices: RefCell<HashMap<String, Engine>>,
}

impl Choices {
    /// Reads the file at `path`; `None` keeps the choices in memory only.
    fn open(path: Option<PathBuf>) -> Self {
        let choices = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| text.lines().filter_map(parse_choice).collect())
            .unwrap_or_default();
        Self {
            path,
            choices: RefCell::new(choices),
        }
    }

    /// The engine picked for `host` or the closest of its domains.
    fn get(&self, host: &str) -> Option<Engine> {
        self.choices
            .borrow()
            .iter()
            .filter(|(site, _)| config::host_matches(host, site))
            .max_by_key(|(site, _)| site.len())
            .map(|(_, engine)| *engine)
    }

    /// Every choice, by site.
    pub fn list(&self) -> Vec<(String, Engine)> {
        let choices = self.choices.borrow();
        let mut list: Vec<_> = choices.iter().map(|(s, e)| (s.clone(), *e)).collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list
    }

    /// Forgets the choice for `site`.
    pub fn remove(&self, site: &str) -> std::io::Result<()> {
        self.choices.borrow_mut().remove(site);
        let Some(path) = &self.path else {
            return Ok(());
        };
        let lines = self.list().into_iter();
        let text: String = lines.map(|(s, e)| format_choice(&s, e)).collect();
        web::replace_file(path, &text)
    }

    fn set(&self, site: &str, engine: Engine) -> std::io::Result<()> {
        if self.choices.borrow_mut().insert(site.to_owned(), engine) == Some(engine) {
            return Ok(());
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(format_choice(site, engine).as_bytes())
    }
}

fn format_choice(site: &str, engine: Engine) -> String {
    format!("{site}\t{}\n", engine.name())
}

fn parse_choice(line: &str) -> Option<(String, Engine)> {
    let (site, engine) = line.split_once('\t')?;
    let engine = Engine::parse(engine.trim_end())?;
    (!site.is_empty()).then(|| (site.to_ascii_lowercase(), engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices() {
        let line = format_choice("netflix.com", Engine::Chromium);
        assert_eq!(line, "netflix.com\tchromium\n");
        assert_eq!(
            parse_choice(line.trim_end()),
            Some(("netflix.com".to_owned(), Engine::Chromium))
        );
        assert_eq!(parse_choice("a.test\tgecko"), None);
        assert_eq!(parse_choice("\tchromium"), None);
        let choices = Choices::open(None);
        choices.set("netflix.com", Engine::Chromium).unwrap();
        assert_eq!(choices.get("www.netflix.com"), Some(Engine::Chromium));
        assert_eq!(choices.get("notnetflix.com"), None);
        choices.remove("netflix.com").unwrap();
        assert_eq!(choices.get("netflix.com"), None);
    }

    #[test]
    fn web_hosts() {
        assert_eq!(web_host("https://WWW.Example.com./a").as_deref(), Some("www.example.com"));
        assert_eq!(web_host("file:///etc"), None);
        assert_eq!(web_host("about:blank"), None);
    }
}
