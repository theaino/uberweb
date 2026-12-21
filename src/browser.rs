//! The browser windows: each has a header bar with navigation controls and
//! an address entry, a tab bar, one WebKit view per tab, and a find bar.
//! They share one network session, history and Bitwarden vault.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use webkit6::{
    LoadEvent, NavigationPolicyDecision, NavigationType, PolicyDecisionType,
    ResponsePolicyDecision, gdk, gio, glib, gtk, prelude::*,
};

use crate::bitwarden::{Fill, Vault};
use crate::completion::Completion;
use crate::config::{self, Config};
use crate::history::History;
use crate::{adblock, address, web};

/// What a window action does when triggered.
type Activate = fn(&Rc<Browser>);

/// How long libadwaita animates moving a tab (its REORDER_ANIMATION_DURATION).
const REORDER_TIME: std::time::Duration = std::time::Duration::from_millis(250);

/// The data type of a tab being dragged.
const TAB_MIME: &str = "application/x-uberweb-tab";

/// Zoom steps for zoom-in and zoom-out.
const ZOOM_LEVELS: &[f64] = &[
    0.3, 0.5, 0.67, 0.8, 0.9, 1.0, 1.1, 1.2, 1.33, 1.5, 1.7, 2.0, 2.4, 3.0, 4.0, 5.0,
];

/// Find in page. Run in its own script world, so pages can't interfere.
const FIND_JS: &str = include_str!("find.js");
const FIND_WORLD: &str = "uberweb";
/// find.js stops counting matches here (its `MAX`).
const FIND_MAX: u32 = 1000;

/// What all windows share: cookies and site data, history, the ad
/// blocking rules and the Bitwarden vault, which stays unlocked across
/// windows.
pub struct Shared {
    config: Rc<Config>,
    session: webkit6::NetworkSession,
    settings: webkit6::Settings,
    /// Holds the find highlight colors and the ad blocking rules.
    content: webkit6::UserContentManager,
    history: Rc<RefCell<History>>,
    /// Answers to permission requests that the config doesn't answer.
    answers: Rc<web::Answers>,
    vault: Rc<Vault>,
    /// The open windows.
    windows: RefCell<Vec<Weak<Browser>>>,
    /// Windows opened so far, to give each its own CSS class.
    windows_opened: Cell<u32>,
    /// The tab being dragged.
    dragged_tab: RefCell<Option<DraggedTab>>,
}

/// A tab being dragged. It moves into tab bars it is dragged over.
#[derive(Clone)]
struct DraggedTab {
    page: adw::TabPage,
    /// Where it was when the drag began, to go back to if it is called off.
    origin: glib::WeakRef<adw::TabView>,
    index: i32,
    /// What the drag icon shows: the tab's title.
    label: gtk::Label,
}

impl DraggedTab {
    /// Shows the drag icon, or hides it while the tab shows in the tab bar
    /// under the pointer, by making it clear. Not with its opacity, or by
    /// another child or none: GTK doesn't redraw it for those on Wayland.
    fn show_icon(&self, show: bool) {
        if show {
            self.label.remove_css_class("hidden");
        } else {
            self.label.add_css_class("hidden");
        }
    }
}

impl Shared {
    /// Sets up what windows share. Before the first window is opened.
    pub fn new(config: Rc<Config>) -> Rc<Self> {
        let session = web::session(&config);
        web::handle_downloads(&session, config.downloads.clone());
        let history = Rc::new(RefCell::new(History::open(
            (!config.ephemeral).then(|| config::data_dir().join("history.tsv")),
            config.history_limit,
        )));

        let content = webkit6::UserContentManager::new();
        content.add_style_sheet(&webkit6::UserStyleSheet::new(
            &find_css(&config.find),
            webkit6::UserContentInjectedFrames::AllFrames,
            // At user level WebKit ignores the text `color` of highlights.
            webkit6::UserStyleLevel::Author,
            &[],
            &[],
        ));
        // WebKit drops a script world that nothing refers to, and find.js
        // keeps its state in its world between calls. A script for the
        // world keeps it alive.
        content.add_script(&webkit6::UserScript::for_world(
            "",
            webkit6::UserContentInjectedFrames::TopFrame,
            webkit6::UserScriptInjectionTime::End,
            FIND_WORLD,
            &[],
            &[],
        ));
        adblock::attach(&config.adblock, &content);

        if let Some(display) = gdk::Display::default() {
            let css = gtk::CssProvider::new();
            css.load_from_data(
                ".address-button { min-height: 24px; min-width: 24px; padding: 0 4px; }
                 .zoom-pill { border-radius: 999px; padding: 0 8px; }
                 .tab-drag-icon { border-radius: 8px; padding: 8px 16px; }
                 .tab-drag-icon.hidden { background: none; color: transparent; box-shadow: none; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        Rc::new(Self {
            vault: Vault::new(&config),
            session,
            settings: web::settings(),
            content,
            history,
            answers: Rc::new(web::Answers::open(
                (!config.ephemeral).then(|| config::data_dir().join("permissions.tsv")),
            )),
            windows: RefCell::default(),
            windows_opened: Cell::new(0),
            dragged_tab: RefCell::default(),
            config,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Puts a dragged tab back where it was when the drag began.
    fn put_back(&self, dragged: &DraggedTab) {
        let (Some(origin), Some(owner)) = (
            dragged.origin.upgrade(),
            self.browser_of(&dragged.page.child()),
        ) else {
            return;
        };
        if owner.tabs == origin {
            origin.reorder_page(&dragged.page, dragged.index.min(origin.n_pages() - 1));
        } else {
            owner
                .tabs
                .transfer_page(&dragged.page, &origin, dragged.index.min(origin.n_pages()));
        }
    }

    /// The window `widget` is in. Tabs move between windows, so handlers
    /// on a tab's view look up its window each time.
    fn browser_of(&self, widget: &impl IsA<gtk::Widget>) -> Option<Rc<Browser>> {
        let root = widget.root()?;
        self.windows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|b| b.window.upcast_ref::<gtk::Root>() == &root)
    }

    /// Opens `uris` in new tabs of the window used last, the first of them
    /// selected, or in a new window when none is open.
    pub fn open_tabs(self: &Rc<Self>, app: &adw::Application, uris: &[String]) {
        let last = app.active_window();
        let browser = self
            .windows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|b| Some(b.window.upcast_ref::<gtk::Window>()) == last.as_ref());
        match browser {
            Some(browser) => {
                browser.open_uris(uris);
                browser.window.present();
            }
            None => open(app, self, uris),
        }
    }
}

struct Browser {
    shared: Rc<Shared>,
    config: Rc<Config>,
    session: webkit6::NetworkSession,
    settings: webkit6::Settings,
    content: webkit6::UserContentManager,
    window: adw::ApplicationWindow,
    vault: Rc<Vault>,
    toolbar: adw::ToolbarView,
    tabs: adw::TabView,
    address: gtk::Entry,
    completion: Rc<Completion>,
    reload: gtk::Button,
    back: gio::SimpleAction,
    forward: gio::SimpleAction,
    find_bar: gtk::SearchBar,
    find_entry: gtk::SearchEntry,
    find_status: gtk::Label,
    /// The view the find bar is searching, so its highlights can be cleared
    /// after switching tabs.
    find_view: RefCell<Option<webkit6::WebView>>,
    /// Counts find requests, so late results of old ones are ignored.
    find_generation: Cell<u64>,
    /// Shows the current tab's zoom while it isn't the configured one;
    /// clicking it resets the zoom.
    zoom_button: gtk::Button,
    /// Mutes the current tab; shown while it plays audio or is muted.
    audio_button: gtk::Button,
    address_buttons: gtk::Box,
    /// Pads the address text so it stops before the buttons.
    address_css: gtk::CssProvider,
    /// The padding `address_css` has, to reload it only when it changes.
    address_padding: Cell<i32>,
    /// The CSS class `address_css` styles: this window's address entry.
    address_class: String,
    /// Set while the window closes, as it closes its tabs.
    closing: Cell<bool>,
    /// Set while one of the window's tabs is being dragged. If its last
    /// tab goes to another window, the window closes when the drag ends:
    /// the drag needs it until then.
    dragging_tab: Cell<bool>,
    /// Set while a move of a dragged tab within the tab bar is animated.
    reorder_waiting: Cell<bool>,
    /// Where a dragged tab was last over this window's tab bar, to look
    /// again once that is done.
    last_hover: RefCell<Option<(glib::WeakRef<adw::TabBar>, f64, f64)>>,
}

/// Opens a browser window with one tab per URI.
pub fn open(app: &adw::Application, shared: &Rc<Shared>, uris: &[String]) {
    new_window(app, shared, uris);
}

/// Opens a browser window with one tab per URI, or none for a tab to be
/// moved into.
fn new_window(app: &adw::Application, shared: &Rc<Shared>, uris: &[String]) -> Rc<Browser> {
    let config = shared.config.clone();
    let tabs = adw::TabView::new();
    // Its built-in tab shortcuts would bypass the config: the `keys` block
    // binds the same ones by default.
    tabs.set_shortcuts(adw::TabViewShortcuts::empty());
    let address = gtk::Entry::builder()
        .hexpand(true)
        .input_purpose(gtk::InputPurpose::Url)
        .placeholder_text("Search or enter address")
        .build();

    let reload = button("view-refresh-symbolic", "win.reload", "Reload");
    address.add_css_class("address");
    shared.windows_opened.set(shared.windows_opened.get() + 1);
    let address_class = format!("address-{}", shared.windows_opened.get());
    address.add_css_class(&address_class);

    // The zoom and mute buttons sit inside the address entry, so it keeps
    // its place and size when they appear.
    let audio_button = button("audio-volume-high-symbolic", "win.mute", "Mute Tab");
    audio_button.add_css_class("address-button");
    let zoom_button = gtk::Button::builder()
        .action_name("win.zoom-reset")
        .tooltip_text("Reset Zoom")
        .css_classes(["address-button", "zoom-pill"])
        .build();
    let address_buttons = gtk::Box::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .margin_end(4)
        .spacing(2)
        .build();
    for b in [&zoom_button, &audio_button] {
        b.set_focus_on_click(false);
        b.set_focusable(false);
    }
    address_buttons.append(&zoom_button);
    address_buttons.append(&audio_button);
    let address_box = gtk::Overlay::builder()
        .child(&address)
        .hexpand(true)
        .build();
    address_box.add_overlay(&address_buttons);

    let header = adw::HeaderBar::builder().title_widget(&address_box).build();
    header.pack_start(&button("go-previous-symbolic", "win.back", "Back"));
    header.pack_start(&button("go-next-symbolic", "win.forward", "Forward"));
    header.pack_start(&reload);
    header.pack_end(&button("tab-new-symbolic", "win.new-tab", "New Tab"));
    if config.bitwarden.enabled {
        header.pack_end(&button(
            "dialog-password-symbolic",
            "win.bitwarden-sync",
            "Sync Bitwarden",
        ));
    }

    let find_entry = gtk::SearchEntry::builder()
        .placeholder_text("Find in page")
        .build();
    let find_status = gtk::Label::new(None);
    find_status.add_css_class("dim-label");
    // A fixed width, so the find entry doesn't move as the count changes.
    find_status.set_width_chars(12);
    find_status.set_xalign(0.0);
    let find_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    find_box.append(&find_entry);
    find_box.append(&button(
        "go-up-symbolic",
        "win.find-previous",
        "Previous Match",
    ));
    find_box.append(&button("go-down-symbolic", "win.find-next", "Next Match"));
    find_box.append(&find_status);
    let find_bar = gtk::SearchBar::builder()
        .child(&find_box)
        .show_close_button(true)
        .build();
    find_bar.connect_entry(&find_entry);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&tabs));
    let address_css = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(
        &WidgetExt::display(&toasts),
        &address_css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    // Shown with a single tab too, so that tab can be dragged.
    let tab_bar = adw::TabBar::builder().view(&tabs).autohide(false).build();
    toolbar.add_top_bar(&tab_bar);
    toolbar.add_bottom_bar(&find_bar);
    toolbar.set_content(Some(&toasts));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("uberweb")
        .default_width(1280)
        .default_height(800)
        .content(&toolbar)
        .build();

    let browser = Rc::new_cyclic(|weak: &std::rc::Weak<Browser>| Browser {
        completion: Completion::attach(&address, shared.history.clone(), config.autofill, {
            let weak = weak.clone();
            move |uri| {
                if let Some(browser) = weak.upgrade() {
                    browser.load(uri);
                }
            }
        }),
        shared: shared.clone(),
        config: config.clone(),
        session: shared.session.clone(),
        settings: shared.settings.clone(),
        content: shared.content.clone(),
        window: window.clone(),
        vault: shared.vault.clone(),
        toolbar,
        tabs: tabs.clone(),
        address: address.clone(),
        reload,
        back: gio::SimpleAction::new("back", None),
        forward: gio::SimpleAction::new("forward", None),
        find_bar: find_bar.clone(),
        find_entry: find_entry.clone(),
        find_status,
        find_view: RefCell::default(),
        find_generation: Cell::default(),
        zoom_button,
        audio_button,
        address_buttons,
        address_css,
        address_padding: Cell::new(-1),
        address_class,
        closing: Cell::new(false),
        dragging_tab: Cell::new(false),
        reorder_waiting: Cell::new(false),
        last_hover: RefCell::default(),
    });
    browser.install_actions(app);
    shared.windows.borrow_mut().push(Rc::downgrade(&browser));

    address.connect_activate({
        let browser = browser.clone();
        move |entry| {
            let input = browser
                .completion
                .selected()
                .unwrap_or_else(|| entry.text().into());
            browser.completion.hide();
            browser.load(&input);
        }
    });
    // Leaving the address entry, or Escape in it, drops what was typed and
    // shows the page's address again. Escape also returns to the page.
    // Switching to another window keeps what was typed: GTK sends the leave
    // then too, with the window already inactive.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave({
        let browser = browser.clone();
        move |controller| {
            let window_active = controller
                .widget()
                .and_then(|w| w.root())
                .and_downcast::<gtk::Window>()
                .is_some_and(|w| w.is_active());
            if window_active {
                browser.show_address();
            }
        }
    });
    address.add_controller(focus);
    select_on_focus(&address, config.select_on_focus.address);
    select_on_focus(&find_entry, config.select_on_focus.find);
    let keys = gtk::EventControllerKey::new();
    // After the suggestions' handler, which takes the first Escape to hide them.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let browser = browser.clone();
        move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            browser.show_address();
            browser.with_view(|v| {
                v.grab_focus();
            });
            glib::Propagation::Stop
        }
    });
    address.add_controller(keys);
    tabs.connect_selected_page_notify({
        let browser = browser.clone();
        move |tabs| {
            // libadwaita switches to a tab a drag rests on: not while
            // dragging a tab, which stays the one shown.
            let dragged = browser
                .shared
                .dragged_tab
                .borrow()
                .as_ref()
                .map(|d| d.page.clone());
            if let Some(page) = dragged
                && tabs.selected_page().as_ref() != Some(&page)
                && browser
                    .shared
                    .browser_of(&page.child())
                    .is_some_and(|b| Rc::ptr_eq(&b, &browser))
            {
                let tabs = tabs.clone();
                // By then the tab may have moved on to another window.
                glib::idle_add_local_once(move || {
                    if (0..tabs.n_pages()).any(|i| tabs.nth_page(i) == page) {
                        tabs.set_selected_page(&page);
                    }
                });
            }
            browser.find_bar.set_search_mode(false);
            browser.sync();
            // sync() leaves a focused address entry alone, but what was typed
            // there belonged to the previous tab.
            let address = &browser.address;
            if browser.address_focused() {
                browser.show_address();
                // After show_address(): text changes in the focused entry
                // open the suggestions.
                browser.completion.hide();
                if browser.config.select_on_focus.address {
                    address.select_region(0, -1);
                } else {
                    address.set_position(-1);
                }
            }
        }
    });
    // The audio indicator of a tab mutes and unmutes it.
    tabs.connect_indicator_activated(|_, page| {
        if let Ok(view) = page.child().downcast::<webkit6::WebView>() {
            view.set_is_muted(!view.is_muted());
        }
    });
    tabs.connect_n_pages_notify({
        let browser = browser.clone();
        move |tabs| {
            if tabs.n_pages() == 0 && !browser.closing.get() && !browser.dragging_tab.get() {
                browser.window.close();
            }
        }
    });
    browser.drag_tabs(&tab_bar);
    browser.drop_tabs(&tab_bar);
    window.connect_close_request({
        let browser = browser.clone();
        move |_| {
            browser.close();
            glib::Propagation::Proceed
        }
    });

    find_entry.connect_search_changed({
        let browser = browser.clone();
        move |_| browser.find()
    });
    find_entry.connect_activate({
        let browser = browser.clone();
        move |_| browser.find_step(true)
    });
    find_bar.connect_search_mode_enabled_notify({
        let browser = browser.clone();
        move |bar| {
            if !bar.is_search_mode() {
                browser.stop_finding();
                browser.with_view(|v| {
                    v.grab_focus();
                });
            }
        }
    });

    // A tab dragged out of the window opens in a new one. Dragged onto
    // another window's tab bar, libadwaita moves it there by itself.
    tabs.connect_create_window({
        let browser = browser.clone();
        move |_| {
            let app = browser
                .window
                .application()
                .and_downcast::<adw::Application>()?;
            Some(new_window(&app, &browser.shared, &[]).tabs.clone())
        }
    });

    browser.open_uris(uris);
    window.present();
    browser
}

fn button(icon: &str, action: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .action_name(action)
        .tooltip_text(tooltip)
        .build()
}

impl Browser {
    /// Opens `uris` in new tabs at the end, and selects the first.
    fn open_uris(self: &Rc<Self>, uris: &[String]) {
        for (i, uri) in uris.iter().enumerate() {
            let view = self.new_view();
            self.add_view(&view, None, i == 0);
            view.load_uri(&address::resolve(
                uri,
                &self.config.search,
                &self.config.http_hosts,
            ));
        }
    }

    /// Lets tabs be dragged to other windows, or out of theirs into a new
    /// one. Not with libadwaita's tab dragging: it takes the tab out of its
    /// window as the drag starts and puts it back as the drag ends, and
    /// while a tab is out no page in any window takes clicks. Some drags
    /// never end (on Hyprland, dropped on an XWayland window), which lost
    /// the tab and left every page dead. This drag moves the tab only once
    /// it is dropped. It starts as the pointer leaves the tab bar, before
    /// libadwaita would start its own, which then doesn't: libadwaita
    /// keeps reordering tabs within the bar.
    fn drag_tabs(self: &Rc<Self>, tab_bar: &adw::TabBar) {
        // Where the button went down on a tab, in tab bar coordinates.
        let pressed: Rc<Cell<Option<(f64, f64)>>> = Rc::default();
        let dragging = Rc::new(Cell::new(false));
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        events.connect_event({
            let browser = self.clone();
            let bar = tab_bar.downgrade();
            move |_, event| {
                let Some(bar) = bar.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match event.event_type() {
                    gdk::EventType::ButtonPress => {
                        dragging.set(false);
                        let primary = event
                            .downcast_ref::<gdk::ButtonEvent>()
                            .is_some_and(|b| b.button() == gdk::BUTTON_PRIMARY);
                        let point = bar_point(&bar, event).filter(|_| primary);
                        pressed.set(point.filter(|&(x, y)| on_tab(&bar, x, y)));
                    }
                    gdk::EventType::ButtonRelease => {
                        pressed.set(None);
                        dragging.set(false);
                    }
                    gdk::EventType::MotionNotify if dragging.get() => {
                        return glib::Propagation::Stop;
                    }
                    gdk::EventType::MotionNotify => {
                        let (Some(start), Some(point)) = (pressed.get(), bar_point(&bar, event))
                        else {
                            return glib::Propagation::Proceed;
                        };
                        if !outside(&bar, point) {
                            return glib::Propagation::Proceed;
                        }
                        pressed.set(None);
                        if browser.begin_tab_drag(&bar, event, start, point) {
                            // Kept from libadwaita, so it doesn't start its own.
                            dragging.set(true);
                            return glib::Propagation::Stop;
                        }
                    }
                    _ => {}
                }
                glib::Propagation::Proceed
            }
        });
        tab_bar.add_controller(events);
    }

    /// Starts dragging the selected tab, which libadwaita selected as the
    /// pointer began to move it. `start` and `point` are where the drag
    /// started and is now, in `bar` coordinates.
    fn begin_tab_drag(
        self: &Rc<Self>,
        bar: &adw::TabBar,
        event: &gdk::Event,
        start: (f64, f64),
        point: (f64, f64),
    ) -> bool {
        let (Some(page), Some(device), Some(surface)) = (
            self.tabs.selected_page(),
            event.device(),
            bar.native().and_then(|n| n.surface()),
        ) else {
            return false;
        };
        let content = gdk::ContentProvider::for_bytes(TAB_MIME, &glib::Bytes::from_static(b""));
        // libadwaita is reordering the tab by now: it must stop before the
        // tab can leave, or it keeps referring to it.
        end_reordering(bar.upcast_ref());
        let Some(drag) = gdk::Drag::begin(
            &surface,
            &device,
            &content,
            gdk::DragAction::MOVE,
            start.0 - point.0,
            start.1 - point.1,
        ) else {
            return false;
        };
        self.dragging_tab.set(true);
        let label = gtk::Label::builder()
            .label(page.title().as_str())
            .max_width_chars(40)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["tab-drag-icon", "osd"])
            .build();
        gtk::DragIcon::for_drag(&drag).set_child(Some(&label));
        self.shared.dragged_tab.replace(Some(DraggedTab {
            index: self.tabs.page_position(&page),
            page,
            origin: self.tabs.downgrade(),
            label,
        }));

        // Dropped on an uberweb window, it has seen to the tab. Dropped
        // anywhere else, on the desktop or another app, the tab goes to a
        // new window: however the drag ended, unless it was called off.
        drag.connect_dnd_finished({
            let browser = self.clone();
            move |drag| browser.end_tab_drag(drag, false)
        });
        drag.connect_cancel({
            let browser = self.clone();
            move |drag, reason| {
                browser.end_tab_drag(drag, reason == gdk::DragCancelReason::UserCancelled)
            }
        });
        true
    }

    /// Ends dragging one of this window's tabs. Unless an uberweb window
    /// took the drop, the tab goes back where it was if `put_back`, or else
    /// to a new window.
    fn end_tab_drag(self: &Rc<Self>, drag: &gdk::Drag, put_back: bool) {
        drag.drop_done(true);
        if let Some(dragged) = self.shared.dragged_tab.take() {
            if put_back {
                self.shared.put_back(&dragged);
            } else if let Some(owner) = self.shared.browser_of(&dragged.page.child()) {
                owner.move_to_new_window(&dragged.page);
            }
        }
        self.dragging_tab.set(false);
        if self.tabs.n_pages() == 0 {
            // After GTK is done with the drag, which started here.
            let window = self.window.clone();
            glib::idle_add_local_once(move || window.close());
        }
    }

    /// Moves `page`, one of this window's tabs, to a new window. Not the
    /// window's only tab: it would only replace the window.
    fn move_to_new_window(self: &Rc<Self>, page: &adw::TabPage) {
        let mine = self
            .shared
            .browser_of(&page.child())
            .is_some_and(|b| Rc::ptr_eq(&b, self));
        if !mine || self.tabs.n_pages() < 2 {
            return;
        }
        if let Some(app) = self.window.application().and_downcast::<adw::Application>() {
            let window = new_window(&app, &self.shared, &[]);
            self.tabs.transfer_page(page, &window.tabs, 0);
        }
    }

    /// Moves the dragged tab `page`, in this window, to `index`. Unless
    /// `now`, not before the last move is done: libadwaita would cut its
    /// animation short, and the tabs would jump. Then it looks again where
    /// the pointer is, and moves there, past several tabs at once if need be.
    fn reorder_dragged(self: &Rc<Self>, page: &adw::TabPage, index: i32, now: bool) {
        if self.reorder_waiting.get() && !now {
            return;
        }
        self.tabs.reorder_page(page, index);
        self.reorder_waiting.set(true);
        let browser = self.clone();
        glib::timeout_add_local_once(REORDER_TIME, move || {
            browser.reorder_waiting.set(false);
            let last = browser.last_hover.borrow().clone();
            if let Some((bar, x, y)) = last
                && let Some(bar) = bar.upgrade()
            {
                browser.hover_tab(&bar, x, y, false);
            }
        });
    }

    /// Takes tabs dropped on this window's tab bar, where they move while
    /// dragged over it. A tab dropped anywhere
    /// else in the window goes to a new window, as outside any.
    fn drop_tabs(self: &Rc<Self>, tab_bar: &adw::TabBar) {
        let target = gtk::DropTargetAsync::new(
            Some(gdk::ContentFormats::new(&[TAB_MIME])),
            gdk::DragAction::MOVE,
        );
        // Before the page and the tab bar, which would take it for theirs.
        target.set_propagation_phase(gtk::PropagationPhase::Capture);
        // Only drags from this process: another uberweb's tab can't move here.
        target.connect_accept({
            let shared = self.shared.clone();
            move |_, _| shared.dragged_tab.borrow().is_some()
        });
        let hover = || {
            let browser = self.clone();
            let bar = tab_bar.downgrade();
            move |_: &gtk::DropTargetAsync, _: &gdk::Drop, x, y| {
                if let Some(bar) = bar.upgrade() {
                    browser.hover_tab(&bar, x, y, false);
                }
                gdk::DragAction::MOVE
            }
        };
        target.connect_drag_enter(hover());
        target.connect_drag_motion(hover());
        // Off the bar, the drag icon shows the tab again.
        target.connect_drag_leave({
            let browser = self.clone();
            move |_, _| {
                browser.last_hover.take();
                if let Some(dragged) = &*browser.shared.dragged_tab.borrow() {
                    dragged.show_icon(true);
                }
            }
        });
        target.connect_drop({
            let browser = self.clone();
            let bar = tab_bar.downgrade();
            move |_, drop, x, y| {
                if let Some(bar) = bar.upgrade() {
                    browser.hover_tab(&bar, x, y, true);
                }
                browser.last_hover.take();
                let dragged = browser.shared.dragged_tab.take();
                let (Some(dragged), Some(bar)) = (dragged, bar.upgrade()) else {
                    return false;
                };
                drop.finish(gdk::DragAction::MOVE);
                let Some(owner) = browser.shared.browser_of(&dragged.page.child()) else {
                    return true;
                };
                if browser.bar_point(&bar, x, y).is_none() {
                    owner.move_to_new_window(&dragged.page);
                    return true;
                }
                if !Rc::ptr_eq(&owner, &browser) {
                    // On the bar, hovering has put it in place, but for a
                    // drop without a hover first.
                    owner
                        .tabs
                        .transfer_page(&dragged.page, &browser.tabs, browser.tabs.n_pages());
                }
                browser.tabs.set_selected_page(&dragged.page);
                true
            }
        });
        self.toolbar.add_controller(target);
    }

    /// `x`, `y` in the window's toolbar as a point in `bar`, if it is in it.
    fn bar_point(&self, bar: &adw::TabBar, x: f64, y: f64) -> Option<(f64, f64)> {
        let p = self
            .toolbar
            .compute_point(bar, &gtk::graphene::Point::new(x as f32, y as f32))?;
        let (x, y) = (f64::from(p.x()), f64::from(p.y()));
        bar.contains(x, y).then_some((x, y))
    }

    /// Moves the dragged tab to where the pointer is over this window's tab
    /// bar, at `x`, `y` in the toolbar, like libadwaita reorders tabs.
    /// `now`, as it is dropped: without waiting for the last move to end.
    fn hover_tab(self: &Rc<Self>, bar: &adw::TabBar, x: f64, y: f64, now: bool) {
        let Some(dragged) = self.shared.dragged_tab.borrow().clone() else {
            return;
        };
        self.last_hover.replace(Some((bar.downgrade(), x, y)));
        let point = self.bar_point(bar, x, y);
        // The tab shows in the bar instead.
        dragged.show_icon(point.is_none());
        let Some((x, y)) = point else {
            return;
        };
        let page = &dragged.page;
        let Some(owner) = self.shared.browser_of(&page.child()) else {
            return;
        };
        let under = tab_widget_at(bar, x, y).and_then(|tab| {
            let page = tab.property::<Option<adw::TabPage>>("page")?;
            let bounds = tab.compute_bounds(bar)?;
            let after = x > f64::from(bounds.x() + bounds.width() / 2.0);
            Some((self.tabs.page_position(&page), page, after))
        });
        if owner.tabs == self.tabs {
            // Takes the place of the tab under the pointer. Between tabs,
            // it stays.
            if let Some((index, under, _)) = under
                && under != *page
            {
                self.reorder_dragged(page, index, now);
            }
        } else {
            // Before or after the tab under the pointer, by which half.
            let index = under.map_or(self.tabs.n_pages(), |(index, _, after)| {
                index + i32::from(after)
            });
            owner.tabs.transfer_page(page, &self.tabs, index);
        }
        self.tabs.set_selected_page(page);
    }

    /// Lets go of the window's tabs and what else would outlive it, as the
    /// window closes. The handlers this window's widgets have refer to the
    /// `Browser`, which refers to them, so it isn't freed: its tabs are,
    /// which stops their pages.
    fn close(&self) {
        self.closing.set(true);
        self.stop_finding();
        while self.tabs.n_pages() > 0 {
            self.tabs.close_page(&self.tabs.nth_page(0));
        }
        gtk::style_context_remove_provider_for_display(
            &WidgetExt::display(&self.window),
            &self.address_css,
        );
        self.shared
            .windows
            .borrow_mut()
            .retain(|b| b.upgrade().is_some_and(|b| !b.closing.get()));
    }

    /// Registers the `win.*` actions and binds their configured keys.
    fn install_actions(self: &Rc<Self>, app: &adw::Application) {
        let custom: &[(&str, Activate)] = &[
            ("new-window", |b| {
                if let Some(app) = b.window.application().and_downcast::<adw::Application>() {
                    open(&app, &b.shared, std::slice::from_ref(&b.config.homepage));
                }
            }),
            ("reload", |b| b.with_view(|v| v.reload())),
            ("stop", |b| b.with_view(|v| v.stop_loading())),
            ("new-tab", |b| {
                let view = b.new_view();
                b.add_view(&view, None, true);
                view.load_uri(&address::resolve(
                    &b.config.homepage,
                    &b.config.search,
                    &b.config.http_hosts,
                ));
                b.address.grab_focus();
            }),
            ("close-tab", |b| {
                if let Some(page) = b.tabs.selected_page() {
                    b.tabs.close_page(&page);
                }
            }),
            ("focus-address", |b| {
                b.address.grab_focus();
            }),
            ("next-tab", |b| b.select_tab(|i, n| (i + 1) % n)),
            ("previous-tab", |b| b.select_tab(|i, n| (i + n - 1) % n)),
            ("tab-1", |b| b.select_tab(|_, _| 0)),
            ("tab-2", |b| b.select_tab(|_, _| 1)),
            ("tab-3", |b| b.select_tab(|_, _| 2)),
            ("tab-4", |b| b.select_tab(|_, _| 3)),
            ("tab-5", |b| b.select_tab(|_, _| 4)),
            ("tab-6", |b| b.select_tab(|_, _| 5)),
            ("tab-7", |b| b.select_tab(|_, _| 6)),
            ("tab-8", |b| b.select_tab(|_, _| 7)),
            ("last-tab", |b| b.select_tab(|_, n| n - 1)),
            ("move-tab-left", |b| {
                if let Some(page) = b.tabs.selected_page() {
                    b.tabs.reorder_backward(&page);
                }
            }),
            ("move-tab-right", |b| {
                if let Some(page) = b.tabs.selected_page() {
                    b.tabs.reorder_forward(&page);
                }
            }),
            ("print", |b| {
                b.with_view(|v| {
                    webkit6::PrintOperation::new(v).run_dialog(Some(&b.window));
                })
            }),
            ("find", |b| {
                b.find_bar.set_search_mode(true);
                b.find_entry.grab_focus();
                b.find();
            }),
            ("find-next", |b| b.find_step(true)),
            ("find-previous", |b| b.find_step(false)),
            ("zoom-in", |b| {
                b.zoom(|z| ZOOM_LEVELS.iter().copied().find(|l| *l > z + 0.01))
            }),
            ("zoom-out", |b| {
                b.zoom(|z| ZOOM_LEVELS.iter().copied().rev().find(|l| *l < z - 0.01))
            }),
            ("mute", |b| b.with_view(|v| v.set_is_muted(!v.is_muted()))),
            ("zoom-reset", |b| {
                let zoom = b.config.zoom;
                b.zoom(|_| Some(zoom))
            }),
            ("fill-login", |b| b.fill(Fill::Login)),
            ("fill-totp", |b| b.fill(Fill::Totp)),
            ("bitwarden-sync", |b| match b.current_view() {
                Some(view) => b.vault.sync(&view),
                None => b.vault.sync(&b.window),
            }),
            ("devtools", |b| {
                b.with_view(|v| {
                    let Some(inspector) = v.inspector() else {
                        return;
                    };
                    // The inspector has its own web view only while it is open.
                    if inspector.web_view().is_some() {
                        inspector.close();
                    } else {
                        inspector.show();
                    }
                })
            }),
        ];
        for &(name, activate) in custom {
            let action = gio::SimpleAction::new(name, None);
            let browser = self.clone();
            action.connect_activate(move |_, _| activate(&browser));
            // Disabled, the keys go to the page as if unbound.
            if name.starts_with("fill-") || name.starts_with("bitwarden-") {
                action.set_enabled(self.config.bitwarden.enabled);
            }
            self.window.add_action(&action);
        }

        let browser = self.clone();
        self.back
            .connect_activate(move |_, _| browser.with_view(|v| v.go_back()));
        let browser = self.clone();
        self.forward
            .connect_activate(move |_, _| browser.with_view(|v| v.go_forward()));
        self.window.add_action(&self.back);
        self.window.add_action(&self.forward);

        for (name, accels) in &self.config.keys {
            let accels: Vec<&str> = accels.iter().map(String::as_str).collect();
            app.set_accels_for_action(&format!("win.{name}"), &accels);
        }

        // Bound mouse buttons, anywhere in the window. Capture phase, so a
        // bound click doesn't reach the page; other clicks pass through.
        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_pressed({
            let browser = self.clone();
            move |click, _, _, _| {
                let button = click.current_button();
                let held = click.current_event_state() & gtk::accelerator_get_default_mod_mask();
                let bound = browser
                    .config
                    .buttons
                    .iter()
                    .find(|b| b.button == button && b.modifiers == held);
                let Some(bound) = bound else {
                    click.set_state(gtk::EventSequenceState::Denied);
                    return;
                };
                click.set_state(gtk::EventSequenceState::Claimed);
                let action = format!("win.{}", bound.action);
                let _ = WidgetExt::activate_action(&browser.window, &action, None);
            }
        });
        self.window.add_controller(click);
    }

    /// Selects the tab at the position `pick` returns, given the selected
    /// tab's position and the number of tabs. Positions past the last tab
    /// do nothing.
    fn select_tab(&self, pick: impl FnOnce(i32, i32) -> i32) {
        let count = self.tabs.n_pages();
        let Some(selected) = self.tabs.selected_page() else {
            return;
        };
        let position = pick(self.tabs.page_position(&selected), count);
        if position < count {
            self.tabs.set_selected_page(&self.tabs.nth_page(position));
        }
    }

    /// Fills the current page from Bitwarden.
    fn fill(&self, what: Fill) {
        self.with_view(|view| self.vault.fill(view, what));
    }

    /// Loads `input`, resolved like typed text, in the current tab.
    fn load(&self, input: &str) {
        self.with_view(|view| {
            view.load_uri(&address::resolve(
                input,
                &self.config.search,
                &self.config.http_hosts,
            ));
            view.grab_focus();
        });
    }

    fn new_view(&self) -> webkit6::WebView {
        webkit6::WebView::builder()
            .network_session(&self.session)
            .settings(&self.settings)
            .user_content_manager(&self.content)
            .zoom_level(self.config.zoom)
            .build()
    }

    /// Puts `view` in a new tab, after `parent`'s tab or else at the end,
    /// and keeps the tab and the header bar in step with it.
    fn add_view(
        self: &Rc<Self>,
        view: &webkit6::WebView,
        parent: Option<&adw::TabPage>,
        select: bool,
    ) {
        let page = match parent {
            Some(parent) => self.tabs.add_page(view, Some(parent)),
            None => self.tabs.append(view),
        };
        page.set_title("New Tab");
        if select {
            self.tabs.set_selected_page(&page);
        }

        // Handlers on the view refer to its page weakly: the page holds the
        // view, and a cycle would keep a closed tab (and its audio) alive.
        // The page stays the same as the tab moves between windows, but
        // the window doesn't: they look it up with `browser_of`.
        let weak_page = page.downgrade();
        let shared = &self.shared;
        view.connect_title_notify({
            let shared = shared.clone();
            let page = weak_page.clone();
            move |view| {
                if let Some(page) = page.upgrade() {
                    page.set_title(&tab_title(view));
                }
                if let (Some(uri), Some(title)) = (view.uri(), view.title()) {
                    shared.history.borrow_mut().set_title(&uri, &title);
                }
                sync_if_current(&shared, view);
            }
        });
        view.connect_is_loading_notify({
            let shared = shared.clone();
            let page = weak_page.clone();
            move |view| {
                if let Some(page) = page.upgrade() {
                    page.set_loading(view.is_loading());
                }
                sync_if_current(&shared, view);
            }
        });
        for property in ["is-playing-audio", "is-muted"] {
            let shared = shared.clone();
            let page = weak_page.clone();
            view.connect_notify_local(Some(property), move |view, _| {
                if let Some(page) = page.upgrade() {
                    sync_audio(&page, view);
                }
                sync_if_current(&shared, view);
            });
        }
        view.connect_zoom_level_notify({
            let shared = shared.clone();
            move |view| sync_if_current(&shared, view)
        });
        view.connect_uri_notify({
            let shared = shared.clone();
            move |view| sync_if_current(&shared, view)
        });
        view.connect_estimated_load_progress_notify({
            let shared = shared.clone();
            move |view| sync_if_current(&shared, view)
        });
        view.connect_load_changed({
            let shared = shared.clone();
            move |view, event| {
                let current = shared
                    .browser_of(view)
                    .is_some_and(|b| b.current_view().as_ref() == Some(view));
                if event == LoadEvent::Finished && current {
                    shared.vault.hint(view);
                }
                let Some(uri) = view.uri().filter(|_| event == LoadEvent::Committed) else {
                    return;
                };
                if ["http:", "https:", "file:"]
                    .iter()
                    .any(|s| uri.starts_with(s))
                {
                    let title = view.title().unwrap_or_default();
                    shared.history.borrow_mut().visit(&uri, &title);
                }
            }
        });
        if let Some(history) = view.back_forward_list() {
            let shared = shared.clone();
            let view = view.downgrade();
            // Not wrapped by webkit6, so connected by name.
            history.connect_local("changed", false, move |_| {
                if let Some(view) = view.upgrade() {
                    sync_if_current(&shared, &view);
                }
                None
            });
        }

        // Links with target="_blank" and window.open() open in a new tab.
        view.connect_create({
            let shared = shared.clone();
            let page = weak_page.clone();
            move |view, _| {
                let page = page.upgrade()?;
                let browser = shared.browser_of(view)?;
                let new_view = webkit6::WebView::builder()
                    .related_view(view)
                    .settings(&browser.settings)
                    .user_content_manager(&browser.content)
                    .build();
                browser.add_view(&new_view, Some(&page), true);
                Some(new_view.upcast())
            }
        });
        // window.close() from the page closes its tab.
        view.connect_close({
            let shared = shared.clone();
            let page = weak_page.clone();
            move |view| {
                if let (Some(page), Some(browser)) = (page.upgrade(), shared.browser_of(view)) {
                    browser.tabs.close_page(&page);
                }
            }
        });
        view.connect_decide_policy({
            let shared = shared.clone();
            let page = weak_page.clone();
            let reloaded = Cell::new(false);
            move |view, decision, kind| {
                if kind == PolicyDecisionType::Response
                    && retry_lost_response(view, decision, &reloaded)
                {
                    return true;
                }
                let Some(page) = page.upgrade() else {
                    return false;
                };
                shared
                    .browser_of(view)
                    .is_some_and(|browser| browser.decide_policy(&page, decision, kind))
            }
        });
        view.connect_permission_request({
            let config = self.config.clone();
            let answers = self.shared.answers.clone();
            move |view, request| web::decide_permission(&config, &answers, view, request)
        });

        // Scrolling with the `scroll-zoom` modifiers zooms. Capture phase, so the page doesn't scroll too.
        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        scroll.connect_scroll({
            let config = self.config.clone();
            move |scroll, _, dy| {
                let held = scroll.current_event_state() & gtk::accelerator_get_default_mod_mask();
                if config.scroll_zoom != Some(held) || dy == 0.0 {
                    return glib::Propagation::Proceed;
                }
                let action = if dy < 0.0 {
                    "win.zoom-in"
                } else {
                    "win.zoom-out"
                };
                // Reaches the actions of the window the view is in.
                if let Some(view) = scroll.widget() {
                    let _ = WidgetExt::activate_action(&view, action, None);
                }
                glib::Propagation::Stop
            }
        });
        view.add_controller(scroll);

        // Fullscreen video hides the bars and fills the screen.
        view.connect_enter_fullscreen({
            let shared = shared.clone();
            move |view| {
                if let Some(browser) = shared.browser_of(view) {
                    browser.toolbar.set_reveal_top_bars(false);
                    browser.toolbar.set_reveal_bottom_bars(false);
                    browser.window.fullscreen();
                }
                false
            }
        });
        view.connect_leave_fullscreen({
            let shared = shared.clone();
            move |view| {
                if let Some(browser) = shared.browser_of(view) {
                    browser.toolbar.set_reveal_top_bars(true);
                    browser.toolbar.set_reveal_bottom_bars(true);
                    browser.window.unfullscreen();
                }
                false
            }
        });
    }

    /// Opens Ctrl- and middle-clicked links in a background tab, and
    /// downloads what can't be shown.
    fn decide_policy(
        self: &Rc<Self>,
        page: &adw::TabPage,
        decision: &webkit6::PolicyDecision,
        kind: PolicyDecisionType,
    ) -> bool {
        match kind {
            PolicyDecisionType::NavigationAction | PolicyDecisionType::NewWindowAction => {
                let Some(action) = decision
                    .downcast_ref::<NavigationPolicyDecision>()
                    .and_then(|d| d.navigation_action())
                else {
                    return false;
                };
                let modifiers = gdk::ModifierType::from_bits_truncate(action.modifiers());
                let new_tab = action.navigation_type() == NavigationType::LinkClicked
                    && (action.mouse_button() == 2
                        || modifiers.contains(gdk::ModifierType::CONTROL_MASK));
                let Some(uri) = action.request().and_then(|r| r.uri()).filter(|_| new_tab) else {
                    return false;
                };
                decision.ignore();
                let view = self.new_view();
                self.add_view(&view, Some(page), false);
                view.load_uri(&uri);
                true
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

    /// Searches the current tab for the find bar's text.
    fn find(self: &Rc<Self>) {
        self.run_find("find");
    }

    /// Goes to the next or previous match, or opens the find bar.
    fn find_step(self: &Rc<Self>, forward: bool) {
        if !self.find_bar.is_search_mode() {
            self.find_bar.set_search_mode(true);
            self.find_entry.grab_focus();
            self.run_find("find");
        } else {
            self.run_find(if forward { "next" } else { "previous" });
        }
    }

    /// Runs `op` of find.js for the find bar's text in the current tab and
    /// shows the result.
    fn run_find(self: &Rc<Self>, op: &str) {
        let Some(view) = self.current_view() else {
            return;
        };
        let text = self.find_entry.text();
        if text.is_empty() || self.find_view.borrow().as_ref() != Some(&view) {
            self.stop_finding();
        }
        if text.is_empty() {
            return;
        }
        self.find_view.replace(Some(view.clone()));

        // Results of superseded searches are dropped.
        let generation = self.find_generation.get() + 1;
        self.find_generation.set(generation);
        let args = glib::VariantDict::new(None);
        args.insert("op", op);
        args.insert("query", text.as_str());
        let browser = self.clone();
        view.call_async_javascript_function(
            FIND_JS,
            Some(&args.end()),
            Some(FIND_WORLD),
            None,
            None::<&gio::Cancellable>,
            move |result| {
                if browser.find_generation.get() != generation {
                    return;
                }
                let status = result.map(|value| value.to_str().to_string());
                let counts = status.as_deref().ok().and_then(|s| {
                    let (current, count) = s.split_once(' ')?;
                    Some((current.parse::<u32>().ok()?, count.parse::<u32>().ok()?))
                });
                let label = match counts {
                    Some((_, 0)) => "No matches".to_owned(),
                    Some((current, count)) if count >= FIND_MAX => format!("{current}/{count}+"),
                    Some((current, count)) => format!("{current}/{count}"),
                    None => "Can't search".to_owned(),
                };
                browser.find_status.set_label(&label);
                if matches!(counts, Some((_, n)) if n > 0) {
                    browser.find_entry.remove_css_class("error");
                } else {
                    browser.find_entry.add_css_class("error");
                }
            },
        );
    }

    /// Removes the highlights of the last search.
    fn stop_finding(&self) {
        self.find_generation.set(self.find_generation.get() + 1);
        if let Some(view) = self.find_view.take() {
            let args = glib::VariantDict::new(None);
            args.insert("op", "clear");
            args.insert("query", "");
            view.call_async_javascript_function(
                FIND_JS,
                Some(&args.end()),
                Some(FIND_WORLD),
                None,
                None::<&gio::Cancellable>,
                |_| {},
            );
        }
        self.find_status.set_label("");
        self.find_entry.remove_css_class("error");
    }

    /// Sets the current tab's zoom to `next(current)`, if that is `Some`.
    fn zoom(&self, next: impl FnOnce(f64) -> Option<f64>) {
        let Some(view) = self.current_view() else {
            return;
        };
        let Some(zoom) = next(view.zoom_level()) else {
            return;
        };
        view.set_zoom_level(zoom);
    }

    /// Puts the current page's address in the address entry.
    fn show_address(&self) {
        if let Some(view) = self.current_view() {
            self.address.set_text(&view.uri().unwrap_or_default());
        }
    }

    /// Whether the address entry has the window's focus, also while the
    /// window is inactive and GTK has cleared its focus state.
    fn address_focused(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.window)
            .is_some_and(|w| w.is_ancestor(&self.address) || w == self.address)
    }

    fn current_view(&self) -> Option<webkit6::WebView> {
        self.tabs.selected_page()?.child().downcast().ok()
    }

    fn with_view(&self, f: impl FnOnce(&webkit6::WebView)) {
        if let Some(view) = self.current_view() {
            f(&view);
        }
    }

    /// Updates the window title, address entry and navigation buttons from
    /// the selected tab.
    fn sync(&self) {
        let Some(view) = self.current_view() else {
            return;
        };
        self.window
            .set_title(Some(&format!("{} — uberweb", tab_title(&view))));
        self.back.set_enabled(view.can_go_back());
        self.forward.set_enabled(view.can_go_forward());

        let (icon, action, tooltip) = if view.is_loading() {
            ("process-stop-symbolic", "win.stop", "Stop")
        } else {
            ("view-refresh-symbolic", "win.reload", "Reload")
        };
        self.reload.set_icon_name(icon);
        self.reload.set_action_name(Some(action));
        self.reload.set_tooltip_text(Some(tooltip));

        let zoom = view.zoom_level();
        self.zoom_button.set_label(&format!("{:.0}%", zoom * 100.0));
        self.zoom_button
            .set_visible((zoom - self.config.zoom).abs() > 0.001);

        let muted = view.is_muted();
        self.audio_button
            .set_visible(muted || view.is_playing_audio());
        self.audio_button.set_icon_name(if muted {
            "audio-volume-muted-symbolic"
        } else {
            "audio-volume-high-symbolic"
        });
        self.audio_button
            .set_tooltip_text(Some(if muted { "Unmute Tab" } else { "Mute Tab" }));
        let padding = self
            .address_buttons
            .measure(gtk::Orientation::Horizontal, -1)
            .1
            + 8;
        if self.address_padding.replace(padding) != padding {
            self.address_css.load_from_data(&format!(
                "entry.{} {{ padding-right: {padding}px; }}",
                self.address_class
            ));
        }

        // Don't overwrite what the user is typing.
        if !self.address_focused() {
            self.show_address();
        }
        let progress = view.estimated_load_progress();
        self.address
            .set_progress_fraction(if view.is_loading() && progress < 1.0 {
                progress
            } else {
                0.0
            });
    }
}

/// Updates the header bar of `view`'s window if `view` is its current tab.
fn sync_if_current(shared: &Shared, view: &webkit6::WebView) {
    if let Some(browser) = shared.browser_of(view)
        && browser.current_view().as_ref() == Some(view)
    {
        browser.sync();
    }
}

/// Where `event` happened, in `bar` coordinates.
fn bar_point(bar: &adw::TabBar, event: &gdk::Event) -> Option<(f64, f64)> {
    let (x, y) = event.position()?;
    let native = bar.native()?;
    let (dx, dy) = native.surface_transform();
    let point = native.compute_point(
        bar,
        &gtk::graphene::Point::new((x - dx) as f32, (y - dy) as f32),
    )?;
    Some((point.x() as f64, point.y() as f64))
}

/// Ends the tab reordering libadwaita's tab bars do with a drag gesture
/// (AdwTabBox's only one) in `widget` and below.
fn end_reordering(widget: &gtk::Widget) {
    if widget.type_().name() == "AdwTabBox" {
        for controller in widget
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
        {
            if let Ok(gesture) = controller.downcast::<gtk::GestureDrag>() {
                gesture.reset();
            }
        }
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        end_reordering(&c);
        child = c.next_sibling();
    }
}

/// Whether `bar` shows a tab at `x`, `y`.
fn on_tab(bar: &adw::TabBar, x: f64, y: f64) -> bool {
    tab_widget_at(bar, x, y).is_some()
}

/// The tab (libadwaita's AdwTab widget) `bar` shows at `x`, `y`.
fn tab_widget_at(bar: &adw::TabBar, x: f64, y: f64) -> Option<gtk::Widget> {
    let tab = glib::Type::from_name("AdwTab")?;
    let picked = bar.pick(x, y, gtk::PickFlags::DEFAULT)?;
    if picked.type_() == tab {
        Some(picked)
    } else {
        picked.ancestor(tab)
    }
}

/// Whether `point` is far enough out of `bar` to drag a tab out of it:
/// twice the drag threshold, half of what libadwaita waits for.
fn outside(bar: &adw::TabBar, (x, y): (f64, f64)) -> bool {
    let margin = 2.0 * f64::from(bar.settings().gtk_dnd_drag_threshold());
    x < -margin
        || y < -margin
        || x > f64::from(bar.width()) + margin
        || y > f64::from(bar.height()) + margin
}

/// The user style sheet that colors find matches.
fn find_css(colors: &config::FindColors) -> String {
    let rule = |name: &str, c: &config::Colors| {
        format!(
            "::highlight({name}) {{ background-color: {}; color: {}; }}\n",
            c.background, c.text
        )
    };
    rule("uberweb-match", &colors.matches) + &rule("uberweb-current", &colors.current)
}

/// Makes `field` select all its text when it gets focus (`select`), or
/// never: GTK selects on keyboard focus but not on clicks.
fn select_on_focus(field: &(impl IsA<gtk::Widget> + IsA<gtk::Editable>), select: bool) {
    let focus = gtk::EventControllerFocus::new();
    // Weak, as the field owns the controller.
    let weak = field.downgrade();
    focus.connect_enter(move |_| {
        // Once GTK has handled the click or key that focused it, which
        // places the cursor.
        let weak = weak.clone();
        glib::idle_add_local_once(move || {
            let Some(field) = weak.upgrade() else {
                return;
            };
            if select {
                field.select_region(0, -1);
            } else if field.selection_bounds() == Some((0, field.text().chars().count() as i32)) {
                field.set_position(-1);
            }
        });
    });
    field.add_controller(focus);
}

/// Shows a speaker on tabs playing audio, and a crossed-out one on muted
/// tabs, so they can be unmuted.
fn sync_audio(page: &adw::TabPage, view: &webkit6::WebView) {
    let (icon, tooltip) = if view.is_muted() {
        (Some("audio-volume-muted-symbolic"), "Unmute Tab")
    } else if view.is_playing_audio() {
        (Some("audio-volume-high-symbolic"), "Mute Tab")
    } else {
        (None, "")
    };
    page.set_indicator_icon(icon.map(gio::ThemedIcon::new).as_ref());
    page.set_indicator_tooltip(tooltip);
    page.set_indicator_activatable(icon.is_some());
}

/// The page title, or its URI while it has none.
fn tab_title(view: &webkit6::WebView) -> String {
    view.title()
        .filter(|t| !t.is_empty())
        .or_else(|| view.uri())
        .map_or_else(|| "New Tab".to_owned(), |t| t.to_string())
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
