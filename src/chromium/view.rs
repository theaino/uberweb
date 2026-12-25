//! A tab's page shown with Chromium: an off-screen browser, drawn in a
//! [`Surface`] that passes on the keyboard and mouse.
//!
//! CEF holds the handlers it calls (on its UI thread, the main thread),
//! and may let go of them on another thread, so they hold only the view's
//! number: the views are kept in a table on the main thread until their
//! browser closes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use cef::*;
use webkit6::{gdk, gio, glib, gtk};

use super::surface::Surface;
use super::{Complete, input, oneshot, opt_string, string};
use crate::config::{Engine, Permission};
use crate::tab::{self, Context, Event, Navigation, Script, Tab};
use crate::{files, toasts, web};

thread_local! {
    static VIEWS: RefCell<HashMap<u32, Rc<View>>> = RefCell::default();
    static NEXT_ID: Cell<u32> = const { Cell::new(1) };
    /// Downloads already told as finished or failed.
    static DOWNLOADS_TOLD: RefCell<HashSet<u32>> = RefCell::default();
}

fn view(id: u32) -> Option<Rc<View>> {
    VIEWS.with(|v| v.borrow().get(&id).cloned())
}

/// How many views have a browser, or are waiting for one.
pub fn count() -> usize {
    VIEWS.with(|v| v.borrow().len())
}

/// Makes every page light or dark, as uberweb is.
pub fn set_color_scheme() {
    let views: Vec<_> = VIEWS.with(|v| v.borrow().values().cloned().collect());
    for view in views {
        view.set_color_scheme();
    }
}

/// Closes every browser, at shutdown.
pub fn close_all() {
    let views: Vec<_> = VIEWS.with(|v| v.borrow().values().cloned().collect());
    for view in views {
        view.close();
    }
}

/// Chromium's zoom level for a zoom factor: each level is 20% more.
fn zoom_level(zoom: f64) -> f64 {
    zoom.ln() / 1.2f64.ln()
}

// Context menu items of uberweb's own.
const OPEN_LINK: i32 = 26500 + 1;
const COPY_LINK: i32 = 26500 + 2;

#[derive(Default)]
struct State {
    uri: String,
    title: String,
    loading: bool,
    back: bool,
    forward: bool,
    progress: f64,
    audible: bool,
    fullscreen: bool,
    favicon: Option<gdk::Texture>,
    /// The site the icon is of.
    favicon_host: String,
    /// Counts the pages and their icons, so late ones of earlier pages are
    /// ignored.
    favicon_for: u32,
}

/// The largest size to get page icons in: a tab's 16 pixels, on screens
/// with a scale of up to 4.
const FAVICON_SIZE: u32 = 64;

pub struct View {
    id: u32,
    ctx: Weak<Context>,
    /// Empty for developer tools.
    tab: Weak<Tab>,
    me: Weak<View>,
    surface: Surface,
    browser: RefCell<Option<Browser>>,
    state: RefCell<State>,
    /// The address to load once the browser is made.
    pending: RefCell<Option<String>>,
    calls: RefCell<HashMap<i32, Complete<Result<String, String>>>>,
    next_call: Cell<i32>,
    closing: Cell<bool>,
    zoom: Cell<f64>,
    muted: Cell<bool>,
    /// Popups the page is opening, by CEF's number, until made.
    popups: RefCell<HashMap<i32, Weak<View>>>,
    im: gtk::IMMulticontext,
    /// Handling a key press: text the input method commits is typed.
    in_key: Cell<bool>,
    typed: RefCell<String>,
    composing: Cell<bool>,
    /// Scrolling not yet sent, in fractions of pixels.
    scrolled: Cell<(f64, f64)>,
    pointer: Cell<(f64, f64)>,
    /// Takes files dragged over the page.
    files: gtk::DropTarget,
    /// Chromium was told of the files over the page.
    files_over: Cell<bool>,
    /// The page would take them where they are.
    files_wanted: Cell<bool>,
    /// The frame whose next file chooser is for a folder.
    folder: RefCell<Option<Frame>>,
    /// The keys pressed in the page and not released yet.
    keys_down: RefCell<HashSet<u32>>,
    dialog: RefCell<Option<adw::AlertDialog>>,
}

impl View {
    /// A view for `tab` with a browser of its own, made once Chromium has
    /// started.
    pub fn new(ctx: &Rc<Context>, tab: Weak<Tab>) -> Rc<Self> {
        let view = Self::make(ctx, tab);
        if ctx.chromium.start(ctx) {
            let weak = Rc::downgrade(&view);
            super::when_ready(move || {
                if let Some(view) = weak.upgrade() {
                    view.create();
                }
            });
        }
        view
    }

    /// A view whose browser CEF makes, with the client [`Self::client`]:
    /// popups and developer tools.
    fn make(ctx: &Rc<Context>, tab: Weak<Tab>) -> Rc<Self> {
        let id = NEXT_ID.with(|n| n.replace(n.get() + 1));
        let view = Rc::new_cyclic(|me| Self {
            id,
            ctx: Rc::downgrade(ctx),
            tab,
            me: me.clone(),
            surface: Surface::default(),
            browser: RefCell::default(),
            state: RefCell::default(),
            pending: RefCell::default(),
            calls: RefCell::default(),
            next_call: Cell::new(1),
            closing: Cell::new(false),
            zoom: Cell::new(ctx.config.zoom),
            muted: Cell::new(false),
            popups: RefCell::default(),
            im: gtk::IMMulticontext::new(),
            in_key: Cell::new(false),
            typed: RefCell::default(),
            composing: Cell::new(false),
            scrolled: Cell::new((0.0, 0.0)),
            pointer: Cell::new((0.0, 0.0)),
            files: gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY),
            files_over: Cell::new(false),
            files_wanted: Cell::new(false),
            folder: RefCell::default(),
            keys_down: RefCell::default(),
            dialog: RefCell::default(),
        });
        VIEWS.with(|v| v.borrow_mut().insert(id, view.clone()));
        view.connect_input();
        view
    }

    fn create(self: &Rc<Self>) {
        if self.closing.get() {
            VIEWS.with(|v| v.borrow_mut().remove(&self.id));
            return;
        }
        let Some(ctx) = self.ctx.upgrade() else { return };
        let url = self.pending.take().unwrap_or_else(|| "about:blank".to_owned());
        let window = WindowInfo::default().set_as_windowless(0);
        let mut extra = super::renderer::extra_info(&ctx.config);
        let mut client = self.client();
        let browser = browser_host_create_browser_sync(
            Some(&window),
            Some(&mut client),
            Some(&CefString::from(url.as_str())),
            Some(&browser_settings()),
            extra.as_mut(),
            None,
        );
        match browser {
            Some(browser) => self.attach(browser),
            None => toasts::say(Some(&self.widget()), "Chromium couldn't open the page"),
        }
    }

    /// Makes the page light or dark, as uberweb is. Through the developer
    /// tools' protocol: Chromium's own color scheme doesn't reach pages
    /// drawn off-screen. It stays set as the page changes.
    fn set_color_scheme(&self) {
        let Some(host) = self.host() else { return };
        let scheme = if adw::StyleManager::default().is_dark() {
            "dark"
        } else {
            "light"
        };
        let params = || {
            let feature = dictionary_value_create()?;
            let set = |key: &str, value: &str| {
                feature.set_string(
                    Some(&CefString::from(key)),
                    Some(&CefString::from(value)),
                )
            };
            set("name", "prefers-color-scheme");
            set("value", scheme);
            let features = list_value_create()?;
            features.set_dictionary(0, Some(&mut feature.clone()));
            let params = dictionary_value_create()?;
            params.set_list(
                Some(&CefString::from("features")),
                Some(&mut features.clone()),
            );
            Some(params)
        };
        host.execute_dev_tools_method(
            0,
            Some(&CefString::from("Emulation.setEmulatedMedia")),
            params().as_mut(),
        );
    }

    /// Takes `browser` as the view's, once.
    fn attach(&self, browser: Browser) {
        if self.browser.borrow().is_some() {
            return;
        }
        let host = browser.host();
        self.browser.replace(Some(browser));
        let Some(host) = host else { return };
        host.set_zoom_level(zoom_level(self.zoom.get()));
        host.set_audio_muted(self.muted.get() as _);
        self.set_color_scheme();
        host.was_hidden((!self.surface.is_mapped()) as _);
        host.was_resized();
        if self.surface.has_focus() {
            host.set_focus(1);
        }
        if let Some(url) = self.pending.take() {
            self.load(&url);
        }
    }

    fn client(&self) -> Client {
        Handlers::new(self.id)
    }

    fn rc(&self) -> Rc<Self> {
        self.me.upgrade().expect("in use")
    }

    fn host(&self) -> Option<BrowserHost> {
        self.browser.borrow().as_ref()?.host()
    }

    fn main_frame(&self) -> Option<Frame> {
        self.browser.borrow().as_ref()?.main_frame()
    }

    fn tab_view(&self) -> tab::View {
        tab::View::Chromium(self.rc())
    }

    /// Tells the tab `event`.
    fn emit(&self, event: Event) {
        if let Some(tab) = self.tab.upgrade() {
            tab.emit(&self.tab_view(), event);
        }
    }

    /// Tells the tab `event` from the main loop, not inside a CEF call: for
    /// events that may make or close browsers.
    fn emit_later(&self, event: Event) {
        let me = self.rc();
        glib::idle_add_local_once(move || me.emit(event));
    }

    pub fn widget(&self) -> gtk::Widget {
        self.surface.clone().upcast()
    }

    pub fn uri(&self) -> Option<String> {
        Some(self.state.borrow().uri.clone())
            .filter(|u| !u.is_empty())
            .or_else(|| self.pending.borrow().clone())
    }

    pub fn title(&self) -> Option<String> {
        Some(self.state.borrow().title.clone())
    }

    pub fn favicon(&self) -> Option<gdk::Texture> {
        self.state.borrow().favicon.clone()
    }

    /// Gets the page's icon: the first of `urls` that works.
    fn load_favicon(&self, wanted: u32, urls: Vec<String>) {
        let mut urls = urls.into_iter();
        let (Some(url), Some(host)) = (urls.next(), self.host()) else {
            self.set_favicon(None);
            if let Some(tab) = self.tab.upgrade() {
                tab.draw_icon(&self.tab_view());
            }
            return;
        };
        let mut then = Favicon::new(self.id, wanted, urls.collect());
        host.download_image(
            Some(&CefString::from(url.as_str())),
            1,
            FAVICON_SIZE,
            0,
            Some(&mut then),
        );
    }

    fn set_favicon(&self, icon: Option<gdk::Texture>) {
        self.state.borrow_mut().favicon = icon;
        self.emit(Event::Changed);
    }

    pub fn is_loading(&self) -> bool {
        self.state.borrow().loading
    }

    pub fn progress(&self) -> f64 {
        self.state.borrow().progress
    }

    pub fn can_go_back(&self) -> bool {
        self.state.borrow().back
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.borrow().forward
    }

    pub fn go_back(&self) {
        if let Some(b) = &*self.browser.borrow() {
            b.go_back();
        }
    }

    pub fn go_forward(&self) {
        if let Some(b) = &*self.browser.borrow() {
            b.go_forward();
        }
    }

    pub fn reload(&self) {
        if let Some(b) = &*self.browser.borrow() {
            b.reload();
        }
    }

    /// Reloads without using cached files.
    pub fn hard_reload(&self) {
        if let Some(b) = &*self.browser.borrow() {
            b.reload_ignore_cache();
        }
    }

    pub fn stop(&self) {
        if let Some(b) = &*self.browser.borrow() {
            b.stop_load();
        }
    }

    pub fn load(&self, uri: &str) {
        match self.main_frame() {
            Some(frame) => frame.load_url(Some(&CefString::from(uri))),
            None => {
                self.pending.replace(Some(uri.to_owned()));
            }
        }
    }

    pub fn zoom(&self) -> f64 {
        self.zoom.get()
    }

    pub fn set_zoom(&self, zoom: f64) {
        self.zoom.set(zoom);
        if let Some(host) = self.host() {
            host.set_zoom_level(zoom_level(zoom));
        }
        self.emit(Event::Changed);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.get()
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.set(muted);
        if let Some(host) = self.host() {
            host.set_audio_muted(muted as _);
        }
        self.emit(Event::Audio);
    }

    pub fn is_playing_audio(&self) -> bool {
        self.state.borrow().audible
    }

    /// Lets a tab a page opened switch engines like others, if the page
    /// can't talk to it: it was only a link to a new tab.
    fn check_opener(&self) {
        let tab = self.tab.clone();
        if !tab.upgrade().is_some_and(|t| t.by_page()) {
            return;
        }
        let opener = self.call("return window.opener ? 'yes' : 'no';", &[]);
        glib::spawn_future_local(async move {
            if opener.await.as_deref() == Ok("no")
                && let Some(tab) = tab.upgrade()
            {
                tab.no_opener();
            }
        });
    }

    /// Runs `code` in the top frame's page; see [`Tab::call`]. Chromium has
    /// no script worlds apart from the page's to run it in.
    pub fn call(&self, code: &str, args: &[(&str, &str)]) -> Script {
        let Some(frame) = self.main_frame() else {
            return Box::pin(async { Err("The page isn't loaded".to_owned()) });
        };
        let id = self.next_call.replace(self.next_call.get() + 1);
        let (result, complete) = oneshot();
        let Some(mut message) = process_message_create(Some(&CefString::from(super::renderer::CALL)))
        else {
            return Box::pin(async { Err("Can't reach the page".to_owned()) });
        };
        if let Some(list) = message.argument_list() {
            list.set_int(0, id);
            list.set_string(1, Some(&CefString::from(code)));
            let (mut names, mut values) = (list_value_create(), list_value_create());
            for (i, (name, value)) in args.iter().enumerate() {
                if let Some(n) = &names {
                    n.set_string(i, Some(&CefString::from(*name)));
                }
                if let Some(v) = &values {
                    v.set_string(i, Some(&CefString::from(*value)));
                }
            }
            list.set_list(2, names.as_mut());
            list.set_list(3, values.as_mut());
        }
        self.calls.borrow_mut().insert(id, complete);
        frame.send_process_message(
            ProcessId::from(sys::cef_process_id_t::PID_RENDERER),
            Some(&mut message),
        );
        Box::pin(result)
    }

    fn fail_calls(&self, why: &str) {
        let calls = std::mem::take(&mut *self.calls.borrow_mut());
        for (_, call) in calls {
            call.complete(Err(why.to_owned()));
        }
    }

    /// Prints the page: renders it to a PDF, which GTK's print dialog
    /// prints.
    pub fn print(&self) {
        let Some(host) = self.host() else { return };
        let path = glib::tmp_dir().join(format!(
            "uberweb-print-{}-{}.pdf",
            std::process::id(),
            glib::random_int()
        ));
        let settings = PdfPrintSettings {
            print_background: 1,
            ..Default::default()
        };
        let mut callback = PrintedPdf::new(self.id);
        host.print_to_pdf(
            Some(&CefString::from(path.to_string_lossy().as_ref())),
            Some(&settings),
            Some(&mut callback),
        );
    }

    fn print_pdf(&self, path: std::path::PathBuf) {
        let window = self.surface.root().and_downcast::<gtk::Window>();
        let file = gio::File::for_path(&path);
        gtk::PrintDialog::new().print_file(
            window.as_ref(),
            None::<&gtk::PrintSetup>,
            &file,
            None::<&gio::Cancellable>,
            move |result| {
                let _ = std::fs::remove_file(&path);
                if let Err(e) = result
                    && !e.matches(gtk::DialogError::Dismissed)
                    && !e.matches(gtk::DialogError::Cancelled)
                {
                    toasts::say(None, &format!("Can't print: {e}"));
                }
            },
        );
    }

    /// Chromium can't draw its developer tools off-screen, only in a window
    /// of its own; without that, CEF only has a debugging port, which would
    /// let any local program into the browser.
    pub fn toggle_devtools(&self) {
        toasts::say(
            Some(&self.widget()),
            "Chromium's developer tools can't be shown here; open the page with WebKit, from the menu or with `switch-engine`, to use its inspector",
        );
    }

    pub fn close(&self) {
        if self.closing.replace(true) {
            return;
        }
        if let Some(dialog) = self.dialog.take() {
            dialog.force_close();
        }
        self.fail_calls("The tab closed");
        match self.host() {
            Some(host) => host.close_browser(1),
            // Not made yet: `create` won't make it.
            None => {
                VIEWS.with(|v| v.borrow_mut().remove(&self.id));
            }
        }
    }

    /// The browser closed: lets go of it.
    fn closed(&self) {
        self.browser.take();
        self.fail_calls("The page closed");
        // Developer tools closed by the page or by CEF: their window too.
        if let Some(window) = self.surface.root().and_downcast::<gtk::Window>()
            && self.tab.upgrade().is_none()
            && window.child().as_ref() == Some(self.surface.upcast_ref())
        {
            window.destroy();
        }
        VIEWS.with(|v| v.borrow_mut().remove(&self.id));
    }
}

fn browser_settings() -> BrowserSettings {
    BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xffff_ffff,
        ..Default::default()
    }
}

/// Input: the surface's events, sent to the browser.
impl View {
    fn connect_input(&self) {
        let surface = &self.surface;
        let me = || self.me.clone();
        let with = |f: fn(&View)| {
            let me = me();
            move || {
                if let Some(me) = me.upgrade() {
                    f(&me);
                }
            }
        };
        surface.connect_resized(with(|me| {
            if let Some(host) = me.host() {
                host.notify_screen_info_changed();
                host.was_resized();
            }
        }));
        surface.connect_map({
            let f = with(|me| {
                if let Some(host) = me.host() {
                    host.was_hidden(0);
                }
            });
            move |_| f()
        });
        surface.connect_unmap({
            let f = with(|me| {
                if let Some(host) = me.host() {
                    host.was_hidden(1);
                }
            });
            move |_| f()
        });

        let focus = gtk::EventControllerFocus::new();
        focus.connect_enter({
            let f = with(|me| {
                me.im.focus_in();
                if let Some(host) = me.host() {
                    host.set_focus(1);
                }
            });
            move |_| f()
        });
        focus.connect_leave({
            let f = with(|me| {
                me.im.focus_out();
                me.keys_down.borrow_mut().clear();
                if let Some(host) = me.host() {
                    host.set_focus(0);
                }
            });
            move |_| f()
        });
        surface.add_controller(focus);

        let click = gtk::GestureClick::builder().button(0).build();
        click.connect_pressed({
            let me = me();
            move |click, n, x, y| {
                if let Some(me) = me.upgrade() {
                    me.surface.grab_focus();
                    me.click(click, n, x, y, false);
                }
            }
        });
        click.connect_released({
            let me = me();
            move |click, n, x, y| {
                if let Some(me) = me.upgrade() {
                    me.click(click, n, x, y, true);
                }
            }
        });
        surface.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion({
            let me = me();
            move |motion, x, y| {
                if let Some(me) = me.upgrade() {
                    me.pointer.set((x, y));
                    me.mouse_move(motion.current_event_state(), false);
                }
            }
        });
        motion.connect_leave({
            let me = me();
            move |motion| {
                if let Some(me) = me.upgrade() {
                    me.mouse_move(motion.current_event_state(), true);
                }
            }
        });
        surface.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll.connect_scroll({
            let me = me();
            move |scroll, dx, dy| {
                if let Some(me) = me.upgrade() {
                    me.scroll(scroll, dx, dy);
                }
                glib::Propagation::Stop
            }
        });
        surface.add_controller(scroll);

        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed({
            let me = me();
            move |keys, key, code, state| match me.upgrade() {
                Some(me) => me.key(keys, key, code, state, true),
                None => glib::Propagation::Proceed,
            }
        });
        keys.connect_key_released({
            let me = me();
            move |keys, key, code, state| {
                if let Some(me) = me.upgrade() {
                    me.key(keys, key, code, state, false);
                }
            }
        });
        surface.add_controller(keys);
        self.take_files();

        self.im.set_client_widget(Some(surface));
        self.im.connect_commit({
            let me = me();
            move |_, text| {
                if let Some(me) = me.upgrade() {
                    me.commit(text);
                }
            }
        });
        self.im.connect_preedit_changed({
            let me = me();
            move |im| {
                if let Some(me) = me.upgrade() {
                    me.preedit(im);
                }
            }
        });
    }

    fn mouse_event(&self, state: gdk::ModifierType) -> MouseEvent {
        let (x, y) = self.pointer.get();
        MouseEvent {
            x: x as i32,
            y: y as i32,
            modifiers: input::flags(state),
        }
    }

    fn click(&self, click: &gtk::GestureClick, n: i32, x: f64, y: f64, up: bool) {
        let Some(host) = self.host() else { return };
        let button = match click.current_button() {
            1 => sys::cef_mouse_button_type_t::MBT_LEFT,
            2 => sys::cef_mouse_button_type_t::MBT_MIDDLE,
            3 => sys::cef_mouse_button_type_t::MBT_RIGHT,
            // Back and forward buttons are the browser's.
            _ => return,
        };
        self.pointer.set((x, y));
        let event = self.mouse_event(click.current_event_state());
        host.send_mouse_click_event(Some(&event), MouseButtonType::from(button), up as _, n);
    }

    fn mouse_move(&self, state: gdk::ModifierType, leave: bool) {
        if let Some(host) = self.host() {
            host.send_mouse_move_event(Some(&self.mouse_event(state)), leave as _);
        }
    }

    /// Passes files dragged over the page, and dropped on it, to Chromium.
    fn take_files(&self) {
        let me = || self.me.clone();
        // Chromium wants the files when they enter, not only once dropped.
        self.files.set_preload(true);
        self.files.connect_value_notify({
            let me = me();
            move |_| {
                if let Some(me) = me.upgrade() {
                    me.drag_files();
                }
            }
        });
        let hover = || {
            let me = me();
            move |_: &gtk::DropTarget, x, y| {
                let Some(me) = me.upgrade() else {
                    return gdk::DragAction::empty();
                };
                me.pointer.set((x, y));
                me.drag_files();
                me.files_action()
            }
        };
        self.files.connect_enter(hover());
        self.files.connect_motion(hover());
        self.files.connect_leave({
            let me = me();
            move |_| {
                let Some(me) = me.upgrade() else { return };
                me.files_wanted.set(false);
                // Not after a drop, which ends the drag for Chromium.
                if me.files_over.replace(false)
                    && let Some(host) = me.host()
                {
                    host.drag_target_drag_leave();
                }
            }
        });
        self.files.connect_drop({
            let me = me();
            move |_, files, x, y| {
                let (Some(me), Ok(files)) = (me.upgrade(), files.get::<gdk::FileList>()) else {
                    return false;
                };
                me.pointer.set((x, y));
                if !me.drag_over(&files) {
                    return false;
                }
                me.files_over.set(false);
                me.files_wanted.set(false);
                let Some(host) = me.host() else { return false };
                me.surface.grab_focus();
                host.drag_target_drop(Some(&me.drag_event()));
                true
            }
        });
        self.surface.add_controller(self.files.clone());
    }

    /// Tells Chromium where the dragged files are, once they are known.
    fn drag_files(&self) {
        if let Some(files) = self.files.value_as::<gdk::FileList>() {
            self.drag_over(&files);
        }
    }

    /// Tells Chromium that `files` are at the pointer. `false` if it can't
    /// take them: none is on this computer, or there's no page yet.
    fn drag_over(&self, files: &gdk::FileList) -> bool {
        // The page may want to move them, and is let: the program they come
        // from is only ever told they were copied, so it doesn't delete them.
        let every = || DragOperationsMask::from(sys::cef_drag_operations_mask_t::DRAG_OPERATION_EVERY);
        let Some(host) = self.host() else { return false };
        if !self.files_over.get() {
            let paths: Vec<_> = files.files().iter().filter_map(|f| f.path()).collect();
            let Some(mut data) = drag_data_create().filter(|_| !paths.is_empty()) else {
                return false;
            };
            for path in paths {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                data.add_file(
                    Some(&CefString::from(path.to_string_lossy().as_ref())),
                    Some(&CefString::from(name.as_ref())),
                );
            }
            self.files_over.set(true);
            host.drag_target_drag_enter(Some(&mut data), Some(&self.drag_event()), every());
        }
        host.drag_target_drag_over(Some(&self.drag_event()), every());
        true
    }

    fn drag_event(&self) -> MouseEvent {
        self.mouse_event(self.files.current_event_state() | gdk::ModifierType::BUTTON1_MASK)
    }

    /// What dropping the files where they are would do.
    fn files_action(&self) -> gdk::DragAction {
        if self.files_wanted.get() {
            gdk::DragAction::COPY
        } else {
            gdk::DragAction::empty()
        }
    }

    /// Chromium answered whether the page wants the files where they are.
    fn set_files_wanted(&self, wanted: bool) {
        if !self.files_over.get() || self.files_wanted.replace(wanted) == wanted {
            return;
        }
        // The pointer may not move again to be told then.
        if let Some(drop) = self.files.current_drop() {
            let action = self.files_action();
            drop.status(action, action);
        }
    }

    fn scroll(&self, scroll: &gtk::EventControllerScroll, dx: f64, dy: f64) {
        let Some(host) = self.host() else { return };
        let state = scroll.current_event_state();
        // Pixels for a step of a wheel: as Chromium on Linux.
        const STEP: f64 = 53.0;
        let (mut dx, mut dy) = match scroll.unit() {
            gdk::ScrollUnit::Wheel => (dx * STEP, dy * STEP),
            _ => (dx, dy),
        };
        // Shift scrolls sideways.
        if state.contains(gdk::ModifierType::SHIFT_MASK) && dx == 0.0 {
            (dx, dy) = (dy, 0.0);
        }
        // Chromium's deltas point the other way, in whole pixels.
        let (rx, ry) = self.scrolled.get();
        let (x, y) = (rx - dx, ry - dy);
        let (sx, sy) = (x.trunc(), y.trunc());
        self.scrolled.set((x - sx, y - sy));
        if sx != 0.0 || sy != 0.0 {
            host.send_mouse_wheel_event(Some(&self.mouse_event(state)), sx as i32, sy as i32);
        }
    }

    fn key(
        &self,
        keys: &gtk::EventControllerKey,
        key: gdk::Key,
        code: u32,
        state: gdk::ModifierType,
        down: bool,
    ) -> glib::Propagation {
        let Some(host) = self.host() else {
            return glib::Propagation::Proceed;
        };
        // The Enter that closed a dialog is only released here: Chromium
        // would take that as Enter on what has the focus.
        if down {
            self.keys_down.borrow_mut().insert(code);
        } else if !self.keys_down.borrow_mut().remove(&code) {
            return glib::Propagation::Stop;
        }
        let event = keys.current_event();
        let base = event
            .as_ref()
            .and_then(|e| e.downcast_ref::<gdk::KeyEvent>())
            .and_then(|e| {
                self.surface
                    .display()
                    .map_keycode(code)?
                    .into_iter()
                    .find(|(k, _)| k.group() == e.layout() as i32 && k.level() == 0)
                    .map(|(_, key)| key)
            })
            .unwrap_or(key);
        let modifiers = input::flags(state) | input::key_flags(key);
        let unicode = |k: gdk::Key| k.to_unicode().map_or(0, utf16);
        let mut event_data = KeyEvent {
            type_: KeyEventType::from(if down {
                sys::cef_key_event_type_t::KEYEVENT_RAWKEYDOWN
            } else {
                sys::cef_key_event_type_t::KEYEVENT_KEYUP
            }),
            modifiers,
            windows_key_code: input::windows_key_code(base, code),
            native_key_code: code as i32,
            character: unicode(key),
            unmodified_character: unicode(base),
            ..Default::default()
        };
        if down && key == gdk::Key::Escape && self.state.borrow().fullscreen {
            host.exit_fullscreen(1);
        }
        host.send_key_event(Some(&event_data));
        if !down {
            return glib::Propagation::Stop;
        }

        // Text, through the input method, which composes accents and
        // other scripts: what it commits while handling the key is typed.
        self.in_key.set(true);
        let filtered = event.is_some_and(|e| self.im.filter_keypress(&e));
        self.in_key.set(false);
        let typed = self.typed.take();
        event_data.type_ = KeyEventType::from(sys::cef_key_event_type_t::KEYEVENT_CHAR);
        let control = state.contains(gdk::ModifierType::CONTROL_MASK);
        if !typed.is_empty() {
            for c in typed.encode_utf16() {
                event_data.character = c;
                host.send_key_event(Some(&event_data));
            }
        } else if !filtered {
            let character = if control {
                // Ctrl+A is 1, as on Windows, which Chromium expects.
                match base.to_unicode() {
                    Some(c) if c.is_ascii_alphabetic() => (c.to_ascii_lowercase() as u16) - 96,
                    _ => 0,
                }
            } else {
                event_data.character
            };
            if character != 0 {
                event_data.character = character;
                host.send_key_event(Some(&event_data));
            }
        }
        glib::Propagation::Stop
    }

    fn commit(&self, text: &str) {
        if self.in_key.get() && !self.composing.get() {
            self.typed.borrow_mut().push_str(text);
            return;
        }
        self.composing.set(false);
        if let Some(host) = self.host() {
            host.ime_commit_text(Some(&CefString::from(text)), Some(&INVALID_RANGE), 0);
        }
    }

    fn preedit(&self, im: &gtk::IMMulticontext) {
        let Some(host) = self.host() else { return };
        let (text, _, cursor) = im.preedit_string();
        if text.is_empty() {
            if self.composing.replace(false) {
                host.ime_cancel_composition();
            }
            return;
        }
        self.composing.set(true);
        let cursor = cursor.max(0) as u32;
        host.ime_set_composition(
            Some(&CefString::from(text.as_str())),
            None,
            Some(&INVALID_RANGE),
            Some(&Range {
                from: cursor,
                to: cursor,
            }),
        );
    }
}

const INVALID_RANGE: Range = Range {
    from: u32::MAX,
    to: u32::MAX,
};

fn utf16(c: char) -> u16 {
    let mut buf = [0; 2];
    match c.encode_utf16(&mut buf) {
        [one] => *one,
        _ => 0,
    }
}

/// The transition type of a navigation, read as a number: it holds flags
/// that the enum CEF's Rust binding has for it can't.
fn transition(request: &Request) -> u32 {
    let raw = request.get_raw();
    // SAFETY: `raw` is a live request. The function returns a C enum,
    // which is a u32 on Linux.
    unsafe {
        let Some(f) = (*raw).get_transition_type else {
            return 0;
        };
        let f: unsafe extern "C" fn(*mut sys::_cef_request_t) -> u32 = std::mem::transmute(f);
        f(raw)
    }
}

fn is_main(frame: Option<&mut Frame>) -> bool {
    frame.is_some_and(|f| f.is_main() == 1)
}

/// The strings of a list CEF passes. Takes it: its clones are empty.
fn strings(list: Option<&mut CefStringList>) -> Vec<String> {
    list.map(std::mem::take).into_iter().flatten().collect()
}

fn host_of(url: &str) -> String {
    glib::Uri::parse(url, glib::UriFlags::NONE)
        .ok()
        .and_then(|u| u.host())
        .map_or_else(String::new, |h| h.to_string())
}

wrap_client! {
    struct Handlers {
        id: u32,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(Render::new(self.id))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(Display::new(self.id))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(Load::new(self.id))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(LifeSpan::new(self.id))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(Requests::new(self.id))
        }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(ContextMenu::new(self.id))
        }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(JsDialogs::new(self.id))
        }
        fn dialog_handler(&self) -> Option<DialogHandler> {
            Some(FileDialogs::new(self.id))
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(Downloads::new(self.id))
        }
        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(Permissions::new(self.id))
        }
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(message)) = (view(self.id), message) else {
                return 0;
            };
            let Some(args) = message.argument_list() else { return 0 };
            match string(&message.name()).as_str() {
                super::renderer::REPLY => {
                    let id = args.int(0);
                    let value = string(&args.string(2));
                    let call = view.calls.borrow_mut().remove(&id);
                    if let Some(call) = call {
                        call.complete(if args.bool(1) == 1 { Ok(value) } else { Err(value) });
                    }
                    1
                }
                super::renderer::CHOOSE => {
                    let frame = frame.filter(|_| args.bool(0) == 1);
                    view.folder.replace(frame.map(|f| f.clone()));
                    1
                }
                super::renderer::AUDIO => {
                    view.state.borrow_mut().audible = args.bool(0) == 1;
                    view.emit(Event::Audio);
                    1
                }
                _ => 0,
            }
        }
    }
}

wrap_render_handler! {
    struct Render {
        id: u32,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let (width, height) = view(self.id).map_or((800, 600), |v| v.surface.view_size());
            if let Some(rect) = rect {
                *rect = Rect { x: 0, y: 0, width, height };
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            info: Option<&mut ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(info)) = (view(self.id), info) else {
                return 0;
            };
            let (width, height) = view.surface.view_size();
            let rect = Rect { x: 0, y: 0, width, height };
            info.device_scale_factor = view.surface.scale() as f32;
            info.depth = 24;
            info.depth_per_component = 8;
            info.rect = rect.clone();
            info.available_rect = rect;
            1
        }

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            view_x: ::std::os::raw::c_int,
            view_y: ::std::os::raw::c_int,
            screen_x: Option<&mut ::std::os::raw::c_int>,
            screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            // Popups are drawn in the view, so the view is the screen.
            if let (Some(x), Some(y)) = (screen_x, screen_y) {
                *x = view_x;
                *y = view_y;
                return 1;
            }
            0
        }

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            if show == 0 && let Some(view) = view(self.id) {
                view.surface.set_popup(None);
            }
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            if let (Some(view), Some(r)) = (view(self.id), rect) {
                view.surface.set_popup(Some((r.x, r.y, r.width, r.height)));
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            let Some(view) = view(self.id) else { return };
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let popup = *type_.as_ref() == sys::cef_paint_element_type_t::PET_POPUP;
            if popup && !view.surface.popup_shown() {
                return;
            }
            // SAFETY: CEF passes a BGRA buffer of `width` by `height`.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, width as usize * height as usize * 4) };
            view.surface.paint(popup, pixels, width, height);
        }

        fn update_drag_cursor(&self, _browser: Option<&mut Browser>, operation: DragOperationsMask) {
            if let Some(view) = view(self.id) {
                let none = sys::cef_drag_operations_mask_t::DRAG_OPERATION_NONE;
                view.set_files_wanted(*operation.as_ref() != none);
            }
        }

        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            let (Some(view), Some(bounds)) = (view(self.id), character_bounds) else {
                return;
            };
            if let Some(r) = bounds.last() {
                let rect = gdk::Rectangle::new(r.x, r.y, r.width, r.height);
                view.im.set_cursor_location(&rect);
            }
        }
    }
}

wrap_display_handler! {
    struct Display {
        id: u32,
    }

    impl DisplayHandler {
        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            let Some(view) = view(self.id) else { return };
            if is_main(frame) {
                view.state.borrow_mut().uri = opt_string(url);
                view.emit(Event::Changed);
            }
        }

        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(view) = view(self.id) else { return };
            view.state.borrow_mut().title = opt_string(title);
            view.emit(Event::Title);
            view.emit(Event::Changed);
        }

        fn on_favicon_urlchange(
            &self,
            _browser: Option<&mut Browser>,
            urls: Option<&mut CefStringList>,
        ) {
            let Some(view) = view(self.id) else { return };
            let urls = strings(urls);
            let wanted = {
                let mut state = view.state.borrow_mut();
                state.favicon_for += 1;
                state.favicon_for
            };
            view.load_favicon(wanted, urls);
        }

        fn on_fullscreen_mode_change(
            &self,
            _browser: Option<&mut Browser>,
            fullscreen: ::std::os::raw::c_int,
        ) {
            let Some(view) = view(self.id) else { return };
            view.state.borrow_mut().fullscreen = fullscreen != 0;
            view.emit_later(Event::Fullscreen(fullscreen != 0));
        }

        fn on_tooltip(
            &self,
            _browser: Option<&mut Browser>,
            text: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let Some(view) = view(self.id) else { return 0 };
            let text = text.map(|t| t.to_string()).filter(|t| !t.is_empty());
            view.surface.set_tooltip_text(text.as_deref());
            1
        }

        fn on_loading_progress_change(&self, _browser: Option<&mut Browser>, progress: f64) {
            let Some(view) = view(self.id) else { return };
            view.state.borrow_mut().progress = progress;
            view.emit(Event::Changed);
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: ::std::os::raw::c_ulong,
            type_: CursorType,
            custom: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            let Some(view) = view(self.id) else { return 0 };
            let kind = *type_.as_ref();
            let cursor = match custom {
                Some(info) if kind == sys::cef_cursor_type_t::CT_CUSTOM => custom_cursor(info),
                _ => gdk::Cursor::from_name(input::cursor_name(kind as u32), None),
            };
            view.surface.set_cursor(cursor.as_ref());
            1
        }
    }
}

// Takes a page's icon, or tries the `others` if it can't be had.
wrap_download_image_callback! {
    struct Favicon {
        id: u32,
        wanted: u32,
        others: Vec<String>,
    }

    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            _http_status_code: ::std::os::raw::c_int,
            image: Option<&mut Image>,
        ) {
            let Some(view) = view(self.id) else { return };
            if view.state.borrow().favicon_for != self.wanted {
                return;
            }
            match image.and_then(|image| texture(image)) {
                Some(icon) => view.set_favicon(Some(icon)),
                None => view.load_favicon(self.wanted, self.others.clone()),
            }
        }
    }
}

fn texture(image: &Image) -> Option<gdk::Texture> {
    let (mut width, mut height) = (0, 0);
    let png = image.as_png(1.0, 1, Some(&mut width), Some(&mut height))?;
    let mut data = vec![0; png.size()];
    png.data(Some(&mut data), 0);
    gdk::Texture::from_bytes(&glib::Bytes::from_owned(data)).ok()
}

/// A cursor the page draws itself.
fn custom_cursor(info: &CursorInfo) -> Option<gdk::Cursor> {
    let (width, height) = (info.size.width, info.size.height);
    if info.buffer.is_null() || width <= 0 || height <= 0 {
        return None;
    }
    // SAFETY: CEF passes a BGRA buffer of the given size.
    let pixels = unsafe {
        std::slice::from_raw_parts(info.buffer as *const u8, width as usize * height as usize * 4)
    };
    let texture = gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &glib::Bytes::from(pixels),
        width as usize * 4,
    );
    let scale = info.image_scale_factor.max(1.0);
    Some(gdk::Cursor::from_texture(
        &texture,
        (info.hotspot.x as f32 / scale) as i32,
        (info.hotspot.y as f32 / scale) as i32,
        gdk::Cursor::from_name("default", None).as_ref(),
    ))
}

wrap_load_handler! {
    struct Load {
        id: u32,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            let Some(view) = view(self.id) else { return };
            {
                let mut state = view.state.borrow_mut();
                state.loading = is_loading != 0;
                state.back = can_go_back != 0;
                state.forward = can_go_forward != 0;
            }
            view.emit(Event::Changed);
        }

        fn on_load_start(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            let Some(view) = view(self.id) else { return };
            let Some(frame) = frame.filter(|f| f.is_main() == 1) else { return };
            let uri = string(&frame.url());
            {
                let mut state = view.state.borrow_mut();
                // Pages of a site mostly share their icon: it stays until
                // the page has told its own, so it doesn't flicker.
                let host = host_of(&uri);
                if state.favicon_host != host {
                    state.favicon = None;
                    state.favicon_host = host;
                }
                state.favicon_for += 1;
                state.uri = uri.clone();
                state.audible = false;
            }
            view.fail_calls("The page changed");
            // Chromium keeps zoom levels by site; the tab's goes with it.
            if let Some(host) = view.host() {
                let level = zoom_level(view.zoom.get());
                if (host.zoom_level() - level).abs() > 1e-6 {
                    host.set_zoom_level(level);
                }
            }
            if let Some(tab) = view.tab.upgrade() {
                tab.committed(&view.tab_view());
            }
            view.emit(Event::Committed(uri));
            view.emit(Event::Audio);
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status_code: ::std::os::raw::c_int,
        ) {
            let Some(view) = view(self.id) else { return };
            if is_main(frame) {
                view.emit(Event::Finished);
                view.check_opener();
                if let Some(engine) = super::started() {
                    engine.cookies.soon();
                }
            }
        }
    }
}

wrap_life_span_handler! {
    struct LifeSpan {
        id: u32,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let Some(view) = view(self.id) else { return 1 };
            let (Some(ctx), Some(_)) = (view.ctx.upgrade(), view.tab.upgrade()) else {
                return 1;
            };
            let url = opt_string(target_url);
            use sys::cef_window_open_disposition_t as D;
            // Ctrl- and middle-clicks: tabs the page needn't talk to.
            if *target_disposition.as_ref() == D::CEF_WOD_NEW_BACKGROUND_TAB {
                view.emit_later(Event::OpenUri(url, false));
                return 1;
            }
            // Links to new tabs, but also what a page opens to talk to, as
            // when logging in with another site: nothing tells them apart,
            // so both keep to this engine, unless the site has the other
            // one. `on_load_end` finds out which it was.
            if user_gesture != 0 && ctx.chosen(&url).is_some_and(|e| e != Engine::Chromium) {
                view.emit_later(Event::OpenUri(url, true));
                return 1;
            }
            let mut made = None;
            let opened = Tab::opened(&ctx, |weak| {
                let popup = View::make(&ctx, weak.clone());
                made = Some(popup.clone());
                tab::View::Chromium(popup)
            });
            let Some(popup) = made else { return 1 };
            if let Some(info) = window_info {
                *info = WindowInfo::default().set_as_windowless(0);
            }
            if let Some(client) = client {
                *client = Some(popup.client());
            }
            if let Some(settings) = settings {
                *settings = browser_settings();
            }
            if let Some(extra) = extra_info {
                *extra = super::renderer::extra_info(&ctx.config);
            }
            popup.pending.replace(Some(url));
            view.popups.borrow_mut().insert(popup_id, Rc::downgrade(&popup));
            view.emit_later(Event::Open(opened, true));
            0
        }

        fn on_before_popup_aborted(&self, _browser: Option<&mut Browser>, popup_id: ::std::os::raw::c_int) {
            let Some(view) = view(self.id) else { return };
            let popup = view.popups.borrow_mut().remove(&popup_id).and_then(|p| p.upgrade());
            if let Some(popup) = popup {
                popup.emit_later(Event::Close);
            }
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let (Some(view), Some(browser)) = (view(self.id), browser) {
                // Not what was waiting to load: the popup loads its own.
                if view.tab.upgrade().is_some() && view.browser.borrow().is_none() {
                    view.pending.take();
                }
                view.attach(browser.clone());
            }
        }

        fn do_close(&self, _browser: Option<&mut Browser>) -> ::std::os::raw::c_int {
            let Some(view) = view(self.id) else { return 0 };
            if view.closing.get() || view.tab.upgrade().is_none() {
                return 0;
            }
            // The page called window.close(): its tab closes, which closes
            // the browser.
            view.emit_later(Event::Close);
            1
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            if let Some(view) = view(self.id) {
                view.closed();
            }
        }
    }
}

wrap_request_handler! {
    struct Requests {
        id: u32,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(request)) = (view(self.id), request) else {
                return 0;
            };
            if !is_main(frame) {
                return 0;
            }
            let Some(tab) = view.tab.upgrade() else { return 0 };
            let transition = transition(request);
            let core = transition & 0xff;
            const LINK: u32 = 0;
            const RELOAD: u32 = 8;
            const FORWARD_BACK: u32 = 0x0100_0000;
            let how = Navigation {
                by_user: user_gesture != 0 && core == LINK,
                redirect: is_redirect != 0,
                get: string(&request.method()).eq_ignore_ascii_case("GET"),
                history: transition & FORWARD_BACK != 0 || core == RELOAD,
            };
            let url = string(&request.url());
            tab.navigating(&view.tab_view(), &url, how) as _
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _is_navigation: ::std::os::raw::c_int,
            is_download: ::std::os::raw::c_int,
            request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            super::net::blocker(request, is_download != 0, request_initiator)
        }

        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(view) = view(self.id) else { return 0 };
            if view.tab.upgrade().is_none() {
                return 0;
            }
            let foreground = *target_disposition.as_ref()
                == sys::cef_window_open_disposition_t::CEF_WOD_NEW_FOREGROUND_TAB;
            view.emit_later(Event::OpenUri(opt_string(target_url), foreground));
            1
        }

        fn auth_credentials(
            &self,
            _browser: Option<&mut Browser>,
            _origin_url: Option<&CefString>,
            is_proxy: ::std::os::raw::c_int,
            host: Option<&CefString>,
            _port: ::std::os::raw::c_int,
            realm: Option<&CefString>,
            _scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            view.ask_login(is_proxy != 0, opt_string(host), opt_string(realm), callback.clone());
            1
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            _error_code: ::std::os::raw::c_int,
            error_string: Option<&CefString>,
        ) {
            let Some(view) = view(self.id) else { return };
            view.state.borrow_mut().loading = false;
            view.fail_calls("The page crashed");
            toasts::say(
                Some(&view.widget()),
                &format!("The page crashed ({}); reload to try again", opt_string(error_string)),
            );
            view.emit(Event::Changed);
        }
    }
}

wrap_context_menu_handler! {
    struct ContextMenu {
        id: u32,
    }

    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            let (Some(params), Some(model)) = (params, model) else { return };
            if !string(&params.link_url()).is_empty() {
                model.insert_item_at(0, OPEN_LINK, Some(&CefString::from("Open Link in New Tab")));
                model.insert_item_at(1, COPY_LINK, Some(&CefString::from("Copy Link")));
                if model.count() > 2 {
                    model.insert_separator_at(2);
                }
            }
        }

        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(params), Some(model), Some(callback)) =
                (view(self.id), params, model, callback)
            else {
                return 0;
            };
            view.show_menu(model, params.xcoord(), params.ycoord(), callback.clone());
            1
        }

        fn on_context_menu_command(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            command_id: ::std::os::raw::c_int,
            _event_flags: EventFlags,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(params)) = (view(self.id), params) else {
                return 0;
            };
            let link = string(&params.link_url());
            match command_id {
                OPEN_LINK => view.emit_later(Event::OpenUri(link, false)),
                COPY_LINK => view.surface.clipboard().set_text(&link),
                _ => return 0,
            }
            1
        }
    }
}

/// Context menus: Chromium's menu model, shown as a GTK popover.
impl View {
    fn show_menu(&self, model: &MenuModel, x: i32, y: i32, callback: RunContextMenuCallback) {
        let actions = gio::SimpleActionGroup::new();
        let chosen = Rc::new(Cell::new(false));
        let menu = menu_from(model, &actions, &chosen, &callback);
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.insert_action_group("cef", Some(&actions));
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
        popover.set_parent(&self.surface);
        popover.connect_closed(move |popover| {
            let popover = popover.clone();
            let chosen = chosen.clone();
            let callback = callback.clone();
            // After an item's action, which runs once the menu closes.
            glib::idle_add_local_once(move || {
                if !chosen.get() {
                    callback.cancel();
                }
                popover.unparent();
            });
        });
        popover.popup();
    }
}

fn menu_from(
    model: &MenuModel,
    actions: &gio::SimpleActionGroup,
    chosen: &Rc<Cell<bool>>,
    callback: &RunContextMenuCallback,
) -> gio::Menu {
    let menu = gio::Menu::new();
    let mut section = gio::Menu::new();
    for i in 0..model.count() {
        if model.is_visible_at(i) == 0 {
            continue;
        }
        let id = model.command_id_at(i);
        let label = mnemonic(&string(&model.label_at(i)));
        use sys::cef_menu_item_type_t as T;
        match *model.type_at(i).as_ref() {
            T::MENUITEMTYPE_SEPARATOR => {
                if section.n_items() > 0 {
                    menu.append_section(None, &section);
                    section = gio::Menu::new();
                }
            }
            T::MENUITEMTYPE_SUBMENU => {
                if let Some(sub) = model.sub_menu_at(i) {
                    section.append_submenu(Some(&label), &menu_from(&sub, actions, chosen, callback));
                }
            }
            kind => {
                let name = format!("c{}", id.max(0));
                let action = match kind {
                    T::MENUITEMTYPE_CHECK | T::MENUITEMTYPE_RADIO => gio::SimpleAction::new_stateful(
                        &name,
                        None,
                        &(model.is_checked_at(i) == 1).to_variant(),
                    ),
                    _ => gio::SimpleAction::new(&name, None),
                };
                action.set_enabled(model.is_enabled_at(i) == 1);
                let chosen = chosen.clone();
                let callback = callback.clone();
                action.connect_activate(move |_, _| {
                    if !chosen.replace(true) {
                        callback.cont(id, EventFlags::default());
                    }
                });
                actions.add_action(&action);
                section.append(Some(&label), Some(&format!("cef.{name}")));
            }
        }
    }
    if section.n_items() > 0 {
        menu.append_section(None, &section);
    }
    menu
}

/// A Chromium menu label (`&` before the mnemonic, `&&` for `&`) as GTK
/// writes it (`_` before it, `__` for `_`).
fn mnemonic(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                out.push('&');
            }
            '&' => out.push('_'),
            '_' => out.push_str("__"),
            c => out.push(c),
        }
    }
    out
}

wrap_jsdialog_handler! {
    struct JsDialogs {
        id: u32,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message_text: Option<&CefString>,
            default_prompt_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            _suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            use sys::cef_jsdialog_type_t as T;
            let kind = *dialog_type.as_ref();
            let host = host_of(&opt_string(origin_url));
            let heading = if host.is_empty() { "This page says".to_owned() } else { format!("{host} says") };
            let prompt = (kind == T::JSDIALOGTYPE_PROMPT).then(|| opt_string(default_prompt_text));
            let cancel = kind != T::JSDIALOGTYPE_ALERT;
            view.js_dialog(&heading, &opt_string(message_text), prompt, cancel, ("OK", false), callback.clone());
            1
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _message_text: Option<&CefString>,
            is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            let (heading, answer) = if is_reload != 0 {
                ("Reload the page?", "Reload")
            } else {
                ("Leave the page?", "Leave")
            };
            view.js_dialog(heading, "Changes you made may not be saved.", None, true, (answer, true), callback.clone());
            1
        }

        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            if let Some(view) = view(self.id) && let Some(dialog) = view.dialog.take() {
                dialog.force_close();
            }
        }
    }
}

/// Dialogs the page asks for.
impl View {
    fn js_dialog(
        &self,
        heading: &str,
        body: &str,
        prompt: Option<String>,
        cancel: bool,
        (ok, destructive): (&str, bool),
        callback: JsdialogCallback,
    ) {
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .close_response(if cancel { "cancel" } else { "ok" })
            .default_response("ok")
            .build();
        if cancel {
            dialog.add_response("cancel", "Cancel");
        }
        dialog.add_response("ok", ok);
        dialog.set_response_appearance(
            "ok",
            if destructive {
                adw::ResponseAppearance::Destructive
            } else {
                adw::ResponseAppearance::Suggested
            },
        );
        let entry = prompt.map(|text| {
            let entry = gtk::Entry::builder().text(text).activates_default(true).build();
            dialog.set_extra_child(Some(&entry));
            entry
        });
        let me = self.me.clone();
        dialog.connect_response(None, move |dialog, response| {
            let ok = response == "ok";
            let text = entry.as_ref().map(|e| e.text().to_string()).unwrap_or_default();
            callback.cont(ok as _, Some(&CefString::from(text.as_str())));
            if let Some(me) = me.upgrade()
                && me.dialog.borrow().as_ref() == Some(dialog)
            {
                me.dialog.take();
            }
        });
        self.dialog.replace(Some(dialog.clone()));
        dialog.present(Some(&self.surface));
    }

    fn ask_login(&self, proxy: bool, host: String, realm: String, callback: AuthCallback) {
        let dialog = adw::AlertDialog::builder()
            .heading(if proxy { format!("Log in to the proxy {host}") } else { format!("Log in to {host}") })
            .body(realm)
            .close_response("cancel")
            .default_response("login")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("login", "Log In")]);
        dialog.set_response_appearance("login", adw::ResponseAppearance::Suggested);
        let fields = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let user = gtk::Entry::builder().placeholder_text("Username").activates_default(true).build();
        let password = gtk::PasswordEntry::builder()
            .placeholder_text("Password")
            .show_peek_icon(true)
            .activates_default(true)
            .build();
        fields.append(&user);
        fields.append(&password);
        dialog.set_extra_child(Some(&fields));
        dialog.connect_response(None, move |_, response| {
            if response == "login" {
                callback.cont(
                    Some(&CefString::from(user.text().as_str())),
                    Some(&CefString::from(password.text().as_str())),
                );
            } else {
                callback.cancel();
            }
        });
        dialog.present(Some(&self.surface));
    }
}

wrap_dialog_handler! {
    struct FileDialogs {
        id: u32,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            mode: FileDialogMode,
            title: Option<&CefString>,
            default_file_path: Option<&CefString>,
            accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            if let Some(frame) = view.folder.take() {
                let callback = callback.clone();
                glib::spawn_future_local(async move { view.choose_folder(frame, callback).await });
                return 1;
            }
            let filters = strings(accept_filters);
            view.choose_files(*mode.as_ref(), opt_string(title), opt_string(default_file_path), filters, callback.clone());
            1
        }
    }
}

impl View {
    /// Asks for a folder and gives `frame` its files.
    async fn choose_folder(&self, frame: Frame, callback: FileDialogCallback) {
        let Some(tree) = files::ask_folder(&self.widget()).await else {
            callback.cancel();
            return;
        };
        if let Some(mut message) =
            process_message_create(Some(&CefString::from(super::renderer::FOLDER_FILES)))
        {
            let id = self.next_call.replace(self.next_call.get() + 1);
            let (named, complete) = oneshot();
            if let (Some(args), Some(mut paths)) = (message.argument_list(), list_value_create()) {
                for (i, path) in tree.files.iter().enumerate() {
                    paths.set_string(i, Some(&CefString::from(path.as_str())));
                }
                args.set_int(0, id);
                args.set_list(1, Some(&mut paths));
            }
            self.calls.borrow_mut().insert(id, complete);
            frame.send_process_message(
                ProcessId::from(sys::cef_process_id_t::PID_RENDERER),
                Some(&mut message),
            );
            // Answered once the page has them, before it gets the files.
            let _ = named.await;
        }
        let mut list = CefStringList::new();
        for path in &tree.paths {
            list.append(path);
        }
        callback.cont(Some(&mut list));
    }

    fn choose_files(
        &self,
        mode: sys::cef_file_dialog_mode_t,
        title: String,
        default: String,
        filters: Vec<String>,
        callback: FileDialogCallback,
    ) {
        use sys::cef_file_dialog_mode_t as M;
        let dialog = gtk::FileDialog::new();
        if !title.is_empty() {
            dialog.set_title(&title);
        }
        if !filters.is_empty() {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some(&filters.join(", ")));
            for f in &filters {
                if let Some(suffix) = f.strip_prefix('.') {
                    filter.add_suffix(suffix);
                } else if f.contains('/') {
                    filter.add_mime_type(f);
                }
            }
            let list = gio::ListStore::new::<gtk::FileFilter>();
            list.append(&filter);
            let all = gtk::FileFilter::new();
            all.set_name(Some("All Files"));
            all.add_pattern("*");
            list.append(&all);
            dialog.set_filters(Some(&list));
        }
        let window = self.surface.root().and_downcast::<gtk::Window>();
        let reply = move |paths: Result<Vec<std::path::PathBuf>, glib::Error>| match paths {
            Ok(paths) if !paths.is_empty() => {
                let mut list = CefStringList::new();
                for p in &paths {
                    list.append(&p.to_string_lossy());
                }
                callback.cont(Some(&mut list));
            }
            _ => callback.cancel(),
        };
        let path_of = |f: gio::File| f.path();
        let none = None::<&gio::Cancellable>;
        match mode {
            M::FILE_DIALOG_OPEN_MULTIPLE => dialog.open_multiple(window.as_ref(), none, move |r| {
                reply(r.map(|files| {
                    files.iter::<gio::File>().flatten().filter_map(path_of).collect()
                }))
            }),
            M::FILE_DIALOG_OPEN_FOLDER => dialog.select_folder(window.as_ref(), none, move |r| {
                reply(r.map(|f| f.path().into_iter().collect()))
            }),
            M::FILE_DIALOG_SAVE => {
                let default = std::path::Path::new(&default);
                if let Some(name) = default.file_name() {
                    dialog.set_initial_name(Some(&name.to_string_lossy()));
                }
                dialog.save(window.as_ref(), none, move |r| {
                    reply(r.map(|f| f.path().into_iter().collect()))
                })
            }
            _ => dialog.open(window.as_ref(), none, move |r| {
                reply(r.map(|f| f.path().into_iter().collect()))
            }),
        }
    }
}

wrap_download_handler! {
    struct Downloads {
        id: u32,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            1
        }

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            _download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else { return 0 };
            let view = view(self.id);
            let near = view.as_ref().map(|v| v.widget());
            let Some(ctx) = view.and_then(|v| v.ctx.upgrade()) else { return 0 };
            let folder = &ctx.config.downloads;
            if let Err(e) = std::fs::create_dir_all(folder) {
                toasts::say(near.as_ref(), &format!("Can't create {}: {e}", folder.display()));
                return 0;
            }
            let path = web::unique_path(folder, &opt_string(suggested_name));
            // Reserved, so another download at once picks another name.
            let _ = std::fs::File::create_new(&path);
            callback.cont(Some(&CefString::from(path.to_string_lossy().as_ref())), 0);
            toasts::say(near.as_ref(), &format!("Downloading {}", web::file_name(&path)));
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            item: Option<&mut DownloadItem>,
            _callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = item else { return };
            let (complete, failed) = (item.is_complete() == 1, item.is_canceled() == 1 || item.is_interrupted() == 1);
            if !complete && !failed || !DOWNLOADS_TOLD.with(|t| t.borrow_mut().insert(item.id())) {
                return;
            }
            let near = view(self.id).map(|v| v.widget());
            let path = std::path::PathBuf::from(string(&item.full_path()));
            if complete {
                web::downloaded(near.as_ref(), path);
            } else {
                if item.is_interrupted() == 1 {
                    toasts::say(near.as_ref(), &format!("Download of {} failed", web::file_name(&path)));
                }
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

wrap_permission_handler! {
    struct Permissions {
        id: u32,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            requesting_origin: Option<&CefString>,
            requested: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            let Some(ctx) = view.ctx.upgrade() else { return 0 };
            // Audio and video capture, then the desktop's.
            const AUDIO: u32 = 1;
            const VIDEO: u32 = 2;
            const DESKTOP: u32 = 4 | 8;
            let mut wanted = Vec::new();
            if requested & DESKTOP != 0 {
                wanted.push(Permission::Screen);
            }
            if requested & VIDEO != 0 {
                wanted.push(Permission::Camera);
            }
            if requested & AUDIO != 0 {
                wanted.push(Permission::Microphone);
            }
            let callback = callback.clone();
            web::decide_permission(&ctx, &view.widget(), host_of(&opt_string(requesting_origin)), wanted, move |allow| {
                callback.cont(if allow { requested } else { 0 });
            });
            1
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(view), Some(callback)) = (view(self.id), callback) else {
                return 0;
            };
            let Some(ctx) = view.ctx.upgrade() else { return 0 };
            const CAMERA: u32 = 4;
            const LOCATION: u32 = 256;
            const MICROPHONE: u32 = 4096;
            const NOTIFICATIONS: u32 = 32768;
            let known = [
                (CAMERA, Permission::Camera),
                (MICROPHONE, Permission::Microphone),
                (LOCATION, Permission::Location),
                (NOTIFICATIONS, Permission::Notifications),
            ];
            let wanted: Vec<_> = known.iter().filter(|(bit, _)| requested & bit != 0).map(|(_, p)| *p).collect();
            // Others (storage access, MIDI, …) get Chromium's answer.
            if wanted.is_empty() || known.iter().fold(requested, |r, (bit, _)| r & !bit) != 0 {
                return 0;
            }
            let callback = callback.clone();
            web::decide_permission(&ctx, &view.widget(), host_of(&opt_string(requesting_origin)), wanted, move |allow| {
                use sys::cef_permission_request_result_t as R;
                let result = if allow { R::CEF_PERMISSION_RESULT_ACCEPT } else { R::CEF_PERMISSION_RESULT_DENY };
                callback.cont(PermissionRequestResult::from(result));
            });
            1
        }
    }
}

wrap_pdf_print_callback! {
    struct PrintedPdf {
        id: u32,
    }

    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, path: Option<&CefString>, ok: ::std::os::raw::c_int) {
            let path = std::path::PathBuf::from(opt_string(path));
            let Some(view) = view(self.id).filter(|_| ok == 1) else {
                toasts::say(None, "Can't print the page");
                let _ = std::fs::remove_file(&path);
                return;
            };
            view.print_pdf(path);
        }
    }
}
