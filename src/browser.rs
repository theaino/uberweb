//! The browser windows: each has a header bar with navigation controls and
//! the tabs, an address entry that pops up over the page when needed, and a
//! find bar. Each tab shows its page with WebKit or Chromium; see
//! [`crate::tab`]. They share the engines' sessions, history and the
//! Bitwarden vault.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use webkit6::{gdk, gio, glib, gtk, prelude::*};

use crate::bitwarden::{Fill, Vault};
use crate::completion::Completion;
use crate::config::{self, Config};
use crate::history::History;
use crate::tab::{Context, Event, Script, Tab};
use crate::{address, chromium, storage, toasts, web};

/// What a window action does when triggered.
type Activate = fn(&Rc<Browser>);

/// The data type of a tab being dragged.
const TAB_MIME: &str = "application/x-uberweb-tab";

/// Zoom steps for zoom-in and zoom-out.
const ZOOM_LEVELS: &[f64] = &[
    0.3, 0.5, 0.67, 0.8, 0.9, 1.0, 1.1, 1.2, 1.33, 1.5, 1.7, 2.0, 2.4, 3.0, 4.0, 5.0,
];

/// Find in page. Run apart from the page's scripts where the engine can.
const FIND_JS: &str = include_str!("find.js");

/// What all windows share: the engines, with cookies and site data and
/// the ad blocking rules, history, and the Bitwarden vault, which stays
/// unlocked across windows.
pub struct Shared {
    config: Rc<Config>,
    ctx: Rc<Context>,
    history: Rc<RefCell<History>>,
    vault: Rc<Vault>,
    /// The open windows.
    windows: RefCell<Vec<Weak<Browser>>>,
    /// The storage window, if it is open.
    storage: glib::WeakRef<adw::Window>,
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
    /// Where in the tab it was grabbed, and its size then.
    grab: (f64, f64),
    size: (i32, i32),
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

    /// Leaves the tab's place empty in the tab bars in `root` while `gap`:
    /// over a tab bar a copy of it under the pointer shows it instead.
    fn show_gap(&self, root: &gtk::Widget, gap: bool) {
        for tab in tab_widgets(root) {
            let mine = tab.property::<Option<adw::TabPage>>("page").as_ref() == Some(&self.page);
            if gap && mine {
                tab.add_css_class("tab-gap");
            } else {
                tab.remove_css_class("tab-gap");
            }
        }
    }
}

impl Shared {
    /// Sets up what windows share. Before the first window is opened.
    pub fn new(config: Rc<Config>) -> Rc<Self> {
        let answers = Rc::new(web::Answers::open(
            (!config.ephemeral).then(|| config::data_dir().join("permissions.tsv")),
        ));
        let ctx = Context::new(config.clone(), answers);
        let history = Rc::new(RefCell::new(History::open(
            (!config.ephemeral).then(|| config::data_dir().join("history.tsv")),
            config.history_limit,
        )));

        // Without a font resolution from the desktop, WebKit's zoom isn't a
        // number for all tabs but the first, and their pages stay blank.
        // GTK's own default then is 96 dpi, given in 1024ths.
        if let Some(settings) = gtk::Settings::default()
            && settings.gtk_xft_dpi() <= 0
        {
            settings.set_gtk_xft_dpi(96 * 1024);
        }

        let style = adw::StyleManager::default();
        style.set_color_scheme(config.color_scheme);
        // WebKit's pages follow GTK by themselves.
        style.connect_dark_notify(|_| chromium::set_color_scheme());

        if let Some(display) = gdk::Display::default() {
            let css = gtk::CssProvider::new();
            css.load_from_string(
                // A compact header bar, holding the tab bar.
                "headerbar { min-height: 0; }
                 headerbar > windowhandle > box { padding: 3px 4px; }
                 headerbar button { min-height: 22px; min-width: 22px; padding: 3px; }
                 headerbar .menu-row button { min-height: 24px; padding: 5px 10px; font-weight: normal; }
                 headerbar tabbar .box { background: none; box-shadow: none; padding: 0; }
                 headerbar tabbar tabbox { min-height: 0; padding: 0; }
                 headerbar tabbar tab { min-height: 20px; padding: 1px 4px; }
                 headerbar tabbar tab button.image-button { min-height: 20px; min-width: 20px; padding: 0; }
                 headerbar tabbar tab indicator { transform: translateY(2px); }
                 headerbar tabbar .start-action, headerbar tabbar .end-action { padding: 0; }
                 .zoom-pill { border-radius: 999px; padding: 0 8px; }
                 .address-popup entry {
                     min-height: 40px;
                     font-size: 1.1em;
                     background-color: var(--popover-bg-color);
                     box-shadow: 0 1px 3px rgba(0, 0, 0, 0.25), 0 4px 16px rgba(0, 0, 0, 0.2);
                 }
                 tabbar tab.tab-gap { opacity: 0; }
                 .tab-drag-icon { border-radius: 8px; padding: 8px 16px; }
                 .tab-drag-icon.hidden { background: none; color: transparent; box-shadow: none; }
                 .tab-float {
                     margin: 12px;
                     padding: 1px 4px;
                     border-radius: 9px;
                     background-color: var(--headerbar-bg-color);
                     background-image: image(color-mix(in srgb, currentColor 10%, transparent));
                     color: var(--headerbar-fg-color);
                     box-shadow: 0 0 0 1px RGB(0 0 0/3%), 0 1px 3px 1px RGB(0 0 0/7%),
                         0 2px 6px 2px RGB(0 0 0/3%);
                 }
                 .tab-float .close { min-width: 20px; min-height: 20px; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        Rc::new(Self {
            vault: Vault::new(&config),
            ctx,
            history,
            windows: RefCell::default(),
            storage: glib::WeakRef::new(),
            dragged_tab: RefCell::default(),
            config,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Shows `dragged` in every tab bar again, as its drag ends.
    fn close_gaps(&self, dragged: &DraggedTab) {
        for browser in self.windows.borrow().iter().filter_map(Weak::upgrade) {
            browser.float_tab(dragged, None);
        }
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

    /// Shows the storage window, over `browser`'s: there is one at most.
    fn open_storage(self: &Rc<Self>, browser: &Browser) {
        if let Some(window) = self.storage.upgrade() {
            window.close();
        }
        let shared = Rc::downgrade(self);
        let open = move |uri: &str| {
            if let Some(shared) = shared.upgrade()
                && let Some(browser) = shared.last_window()
            {
                browser.open_tab(uri, None, true);
                browser.window.present();
            }
        };
        let window = storage::window(self.ctx.clone(), self.history.clone(), open);
        window.set_transient_for(Some(&browser.window));
        window.set_destroy_with_parent(true);
        self.storage.set(Some(&window));
        window.present();
    }

    /// The browser window used last.
    fn last_window(&self) -> Option<Rc<Browser>> {
        // The storage window can be the active one, over its browser's.
        let active = toasts::active_window()?;
        let over = active.transient_for();
        let windows = self.windows.borrow();
        let open = || windows.iter().filter_map(Weak::upgrade);
        [Some(active), over]
            .into_iter()
            .flatten()
            .find_map(|w| open().find(|b| b.window.upcast_ref::<gtk::Window>() == &w))
            .or_else(|| open().next_back())
    }

    /// Opens `uris` in new tabs of the window used last, the first of them
    /// selected, or in a new window when none is open.
    pub fn open_tabs(self: &Rc<Self>, app: &adw::Application, uris: &[String]) {
        match self.last_window() {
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
    window: adw::ApplicationWindow,
    vault: Rc<Vault>,
    toolbar: adw::ToolbarView,
    tabs: adw::TabView,
    address: gtk::Entry,
    completion: Rc<Completion>,
    /// The header bar's buttons, by the name of their action.
    buttons: Vec<(&'static str, gtk::Button)>,
    menu: Menu,
    back: gio::SimpleAction,
    forward: gio::SimpleAction,
    find_bar: gtk::SearchBar,
    find_entry: gtk::SearchEntry,
    find_status: gtk::Label,
    /// The tab the find bar is searching, so its highlights can be cleared
    /// after switching tabs.
    find_tab: RefCell<Option<Rc<Tab>>>,
    /// Counts find requests, so late results of old ones are ignored.
    find_generation: Cell<u64>,
    /// Colors the matches.
    find_css: String,
    /// Holds the address entry over the page; shown only while it is used.
    address_popup: adw::Clamp,
    /// Shows the current tab's zoom while it isn't the configured one;
    /// clicking it resets the zoom.
    zoom_button: gtk::Button,
    /// Set while the window closes, as it closes its tabs.
    closing: Cell<bool>,
    /// Set while one of the window's tabs is being dragged. If its last
    /// tab goes to another window, the window closes when the drag ends:
    /// the drag needs it until then.
    dragging_tab: Cell<bool>,
    /// Holds the copy of a tab dragged over the tab bar, under the pointer.
    tab_float: gtk::Fixed,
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
        .input_purpose(gtk::InputPurpose::Url)
        .placeholder_text("Search or enter address")
        .build();

    // Floats at the top of the page, over it.
    let address_popup = adw::Clamp::builder()
        .child(&address)
        .maximum_size(640)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["address-popup"])
        .visible(false)
        .build();

    let zoom_button = gtk::Button::builder()
        .action_name("win.zoom-reset")
        .tooltip_text("Reset Zoom")
        .css_classes(["zoom-pill"])
        .focus_on_click(false)
        .build();

    // The tabs fill the header row. Shown with a single tab too, so that
    // tab can be dragged.
    let tab_bar = adw::TabBar::builder()
        .view(&tabs)
        .autohide(false)
        .hexpand(true)
        .build();

    let header = adw::HeaderBar::builder().title_widget(&tab_bar).build();
    let menu = Menu::new(&config);
    let mut buttons = Vec::new();
    let mut add = |name: &'static str| -> gtk::Widget {
        if name == "menu" {
            return menu.button.clone().upcast();
        }
        let button = header_button(name);
        if name == "reload" {
            hard_reload_on_click(&button, config.hard_reload_click);
        }
        buttons.push((name, button.clone()));
        button.upcast()
    };
    let usable = |name: &&&'static str| config.bitwarden.enabled || !is_bitwarden(name);
    for name in config.header.start.iter().filter(usable) {
        header.pack_start(&add(name));
    }
    // pack_end() fills from the right.
    for name in config.header.end.iter().rev().filter(usable) {
        header.pack_end(&add(name));
    }
    header.pack_end(&zoom_button);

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

    let page_overlay = gtk::Overlay::builder().child(&tabs).build();
    page_overlay.add_overlay(&address_popup);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&page_overlay));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.add_bottom_bar(&find_bar);
    toolbar.set_content(Some(&toasts));
    let tab_float = gtk::Fixed::builder().can_target(false).build();
    let window_overlay = gtk::Overlay::builder().child(&toolbar).build();
    window_overlay.add_overlay(&tab_float);

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("uberweb")
        .default_width(1280)
        .default_height(800)
        .content(&window_overlay)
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
        window: window.clone(),
        vault: shared.vault.clone(),
        toolbar,
        tabs: tabs.clone(),
        address: address.clone(),
        buttons,
        menu,
        back: gio::SimpleAction::new("back", None),
        forward: gio::SimpleAction::new("forward", None),
        find_bar: find_bar.clone(),
        find_entry: find_entry.clone(),
        find_status,
        find_tab: RefCell::default(),
        find_generation: Cell::default(),
        find_css: web::find_css(&config.find),
        address_popup,
        zoom_button,
        closing: Cell::new(false),
        dragging_tab: Cell::new(false),
        tab_float,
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
    // hides it. Escape also returns to the page.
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
                browser.hide_address();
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
            browser.hide_address();
            browser.focus_page();
            glib::Propagation::Stop
        }
    });
    address.add_controller(keys);
    // Focus going to the menu doesn't hide the address entry: the window is
    // inactive then too.
    browser.menu.button.connect_active_notify({
        let browser = Rc::downgrade(&browser);
        move |button| {
            if let Some(browser) = browser.upgrade()
                && button.is_active()
                && browser.address_popup.is_visible()
            {
                browser.hide_address();
            }
        }
    });
    // Closing the menu returns to the page, unless the item chosen focused
    // something else, like the find entry.
    if let Some(popover) = browser.menu.button.popover() {
        popover.connect_closed({
            let browser = Rc::downgrade(&browser);
            move |_| {
                let browser = browser.clone();
                // After the item's action, and GTK's own moving of the focus.
                glib::idle_add_local_once(move || {
                    if let Some(browser) = browser.upgrade()
                        && gtk::prelude::GtkWindowExt::focus(&browser.window)
                            .is_none_or(|f| f.is_ancestor(&browser.menu.button))
                    {
                        browser.focus_page();
                    }
                });
            }
        });
    }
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
            // The address entry was opened for the previous tab: closing
            // that tab or switching away closes it too. A new tab opens it
            // again once selected.
            if browser.address_popup.is_visible() {
                browser.hide_address();
                browser.focus_page();
            }
        }
    });
    // The audio indicator of a tab mutes and unmutes it.
    tabs.connect_indicator_activated(|_, page| {
        if let Some(tab) = Tab::of(&page.child())
            && (tab.is_muted() || tab.is_playing_audio())
        {
            tab.set_muted(!tab.is_muted());
        }
    });
    // A closing tab lets go of its views; moving to another window isn't
    // closing.
    tabs.connect_close_page(|tabs, page| {
        if let Some(tab) = Tab::of(&page.child()) {
            tab.close();
        }
        tabs.close_page_finish(page, true);
        glib::Propagation::Stop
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
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let browser = browser.clone();
        move |_, key, _, state| {
            let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
            if !enter || !state.contains(gdk::ModifierType::SHIFT_MASK) {
                return glib::Propagation::Proceed;
            }
            browser.find_step(false);
            glib::Propagation::Stop
        }
    });
    find_entry.add_controller(keys);
    find_bar.connect_search_mode_enabled_notify({
        let browser = browser.clone();
        move |bar| {
            if !bar.is_search_mode() {
                browser.stop_finding();
                browser.focus_page();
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

/// The menu with the actions that have no button of their own. Its items
/// show their keys.
struct Menu {
    button: gtk::MenuButton,
    /// Shows the current tab's zoom, between the buttons that change it.
    zoom: gtk::Button,
    /// The section that starts with the item to switch engines.
    page: gio::Menu,
}

impl Menu {
    fn new(config: &Config) -> Self {
        let section = |names: &[&str]| {
            let section = gio::Menu::new();
            for name in names {
                let (_, label) = header_look(name);
                section.append(Some(label), Some(&format!("win.{name}")));
            }
            section
        };
        // Not menu items, as those close the menu.
        let zoom_item = gio::MenuItem::new(None, None);
        zoom_item.set_attribute_value("custom", Some(&"zoom".to_variant()));
        let scheme_item = gio::MenuItem::new(None, None);
        scheme_item.set_attribute_value("custom", Some(&"color-scheme".to_variant()));
        let zoom_section = gio::Menu::new();
        zoom_section.append_item(&zoom_item);
        zoom_section.append_item(&scheme_item);

        let page = section(&["switch-engine", "devtools", "storage"]);
        let model = gio::Menu::new();
        model.append_section(None, &zoom_section);
        model.append_section(
            None,
            &section(&["new-window", "focus-address", "find", "print"]),
        );
        model.append_section(None, &page);
        if config.bitwarden.enabled {
            model.append_section(
                None,
                &section(&["fill-login", "fill-totp", "bitwarden-sync"]),
            );
        }

        let zoom = gtk::Button::builder()
            .action_name("win.zoom-reset")
            .tooltip_text("Reset Zoom")
            .width_request(64)
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.add_css_class("menu-row");
        row.set_margin_start(12);
        row.append(
            &gtk::Label::builder()
                .label("Zoom")
                .xalign(0.0)
                .hexpand(true)
                .build(),
        );
        let (zoom_out, zoom_in) = (header_button("zoom-out"), header_button("zoom-in"));
        for button in [&zoom_out, &zoom, &zoom_in] {
            button.add_css_class("flat");
            row.append(button);
        }
        let popover = gtk::PopoverMenu::from_model(Some(&model));
        popover.add_child(&row, "zoom");
        popover.add_child(&color_scheme_row(), "color-scheme");

        let (icon, label) = header_look("menu");
        let button = gtk::MenuButton::builder()
            .icon_name(icon)
            .tooltip_text(label)
            .popover(&popover)
            .build();
        Self { button, zoom, page }
    }

    /// Names the engine that switching goes to.
    fn set_switch_label(&self, label: &str) {
        let shown = self
            .page
            .item_attribute_value(0, "label", Some(glib::VariantTy::STRING));
        if shown.as_ref().and_then(|l| l.str()) != Some(label) {
            self.page.remove(0);
            self.page.insert(0, Some(label), Some("win.switch-engine"));
        }
    }
}

/// The menu's row that picks light or dark, for all windows until uberweb
/// quits: the config sets what it starts with.
fn color_scheme_row() -> gtk::Box {
    let style = adw::StyleManager::default();
    let row = gtk::Box::builder()
        .homogeneous(true)
        .css_classes(["linked", "menu-row"])
        .tooltip_text("Theme, until uberweb quits")
        .margin_start(6)
        .margin_end(6)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    let mut first: Option<gtk::ToggleButton> = None;
    for (scheme, _, label) in config::COLOR_SCHEMES {
        let choice = gtk::ToggleButton::builder()
            .label(label)
            .active(style.color_scheme() == scheme)
            .build();
        choice.set_group(first.as_ref());
        choice.connect_toggled(move |choice| {
            if choice.is_active() {
                adw::StyleManager::default().set_color_scheme(scheme);
            }
        });
        // Picked in another window.
        style.connect_color_scheme_notify(glib::clone!(
            #[weak]
            choice,
            move |style| {
                if style.color_scheme() == scheme {
                    choice.set_active(true);
                }
            }
        ));
        row.append(&choice);
        first.get_or_insert(choice);
    }
    row
}

/// The icon and label of the header bar button `name`.
fn header_look(name: &str) -> (&'static str, &'static str) {
    config::HEADER_BUTTONS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, icon, label)| (*icon, *label))
        .expect("a header bar button")
}

fn header_button(name: &str) -> gtk::Button {
    let (icon, label) = header_look(name);
    button(icon, &format!("win.{name}"), label)
}

/// Whether the action `name` does nothing without Bitwarden.
fn is_bitwarden(name: &str) -> bool {
    name.starts_with("fill-") || name.starts_with("bitwarden-")
}

/// Makes clicking the reload button with `modifiers` reload past the cache.
/// Capture phase, so the button's own click, which would also reload, never
/// starts.
fn hard_reload_on_click(reload: &gtk::Button, modifiers: Option<gdk::ModifierType>) {
    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_PRIMARY)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    click.connect_pressed(move |click, _, _, _| {
        let held = click.current_event_state() & gtk::accelerator_get_default_mod_mask();
        let Some(button) = click.widget() else {
            return;
        };
        let reloading = button
            .downcast_ref::<gtk::Button>()
            .and_then(|b| b.action_name())
            .as_deref()
            == Some("win.reload");
        if modifiers != Some(held) || !reloading {
            click.set_state(gtk::EventSequenceState::Denied);
            return;
        }
        click.set_state(gtk::EventSequenceState::Claimed);
        let _ = button.activate_action("win.hard-reload", None);
    });
    reload.add_controller(click);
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
            let uri = address::resolve(uri, &self.config.search, &self.config.http_hosts);
            self.open_tab(&uri, None, i == 0);
        }
    }

    /// Opens `uri` in a new tab, with its engine: after `parent`'s tab, or
    /// else at the end.
    fn open_tab(self: &Rc<Self>, uri: &str, parent: Option<&adw::TabPage>, select: bool) {
        let tab = Tab::new(&self.shared.ctx, self.shared.ctx.engine_for(uri));
        self.add_tab(&tab, parent, select);
        tab.load(uri);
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
        // Where the button went down on a tab, in tab bar coordinates, and
        // where in the tab.
        type Pressed = ((f64, f64), (f64, f64));
        let pressed: Rc<Cell<Option<Pressed>>> = Rc::default();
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
                        pressed.set(point.and_then(|(x, y)| {
                            let tab = tab_widget_at(&bar, x, y)?.compute_bounds(&bar)?;
                            Some(((x, y), (x - f64::from(tab.x()), y - f64::from(tab.y()))))
                        }));
                    }
                    gdk::EventType::ButtonRelease => {
                        pressed.set(None);
                        dragging.set(false);
                    }
                    gdk::EventType::MotionNotify if dragging.get() => {
                        return glib::Propagation::Stop;
                    }
                    gdk::EventType::MotionNotify => {
                        let (Some((start, grab)), Some(point)) =
                            (pressed.get(), bar_point(&bar, event))
                        else {
                            return glib::Propagation::Proceed;
                        };
                        if !outside(&bar, point) {
                            return glib::Propagation::Proceed;
                        }
                        pressed.set(None);
                        if browser.begin_tab_drag(&bar, event, start, grab, point) {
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
    /// started and is now, in `bar` coordinates, and `grab` where in the
    /// tab it started.
    fn begin_tab_drag(
        self: &Rc<Self>,
        bar: &adw::TabBar,
        event: &gdk::Event,
        start: (f64, f64),
        grab: (f64, f64),
        point: (f64, f64),
    ) -> bool {
        let (Some(page), Some(device), Some(surface)) = (
            self.tabs.selected_page(),
            event.device(),
            bar.native().and_then(|n| n.surface()),
        ) else {
            return false;
        };
        let Some(bounds) = tab_widgets(bar.upcast_ref())
            .into_iter()
            .find(|tab| tab.property::<Option<adw::TabPage>>("page").as_ref() == Some(&page))
            .and_then(|tab| tab.compute_bounds(bar))
        else {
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
            grab,
            size: (bounds.width() as i32, bounds.height() as i32),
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
            self.shared.close_gaps(&dragged);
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
                    browser.hover_tab(&bar, x, y);
                }
                gdk::DragAction::MOVE
            }
        };
        target.connect_drag_enter(hover());
        target.connect_drag_motion(hover());
        // Off the bar, the tab shows in it again.
        target.connect_drag_leave({
            let browser = self.clone();
            move |_, _| {
                if let Some(dragged) = &*browser.shared.dragged_tab.borrow() {
                    browser.float_tab(dragged, None);
                }
            }
        });
        target.connect_drop({
            let browser = self.clone();
            let bar = tab_bar.downgrade();
            move |_, drop, x, y| {
                if let Some(bar) = bar.upgrade() {
                    browser.hover_tab(&bar, x, y);
                }
                let dragged = browser.shared.dragged_tab.take();
                let (Some(dragged), Some(bar)) = (dragged, bar.upgrade()) else {
                    return false;
                };
                browser.shared.close_gaps(&dragged);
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

    /// Shows `dragged` over this window's tab bar where the pointer is, at
    /// `at`: the bar, and the pointer's x in it. Its place in the bar is
    /// left empty. Or with `None`, shows it in its place again, and the
    /// drag icon instead. The window draws the copy, and not the drag icon:
    /// that doesn't show on every compositor, and would move off the bar.
    fn float_tab(&self, dragged: &DraggedTab, at: Option<(&adw::TabBar, f64)>) {
        dragged.show_icon(at.is_none());
        dragged.show_gap(self.window.upcast_ref(), at.is_some());
        let Some((bar, x)) = at else {
            while let Some(child) = self.tab_float.first_child() {
                self.tab_float.remove(&child);
            }
            return;
        };
        let tab = self.tab_float.first_child().unwrap_or_else(|| {
            let tab = tab_icon(&dragged.page, dragged.size.0, dragged.size.1);
            self.tab_float.put(&tab, 0.0, 0.0);
            tab
        });
        let left = float_left(bar, dragged, x);
        let top = f64::from(bar.height() - dragged.size.1) / 2.0;
        let margin = f64::from(TAB_ICON_MARGIN);
        if let Some(p) = bar.compute_point(
            &self.tab_float,
            &gtk::graphene::Point::new(left as f32, top as f32),
        ) {
            self.tab_float
                .move_(&tab, f64::from(p.x()) - margin, f64::from(p.y()) - margin);
        }
    }

    /// Moves the dragged tab to where the pointer is over this window's tab
    /// bar, at `x`, `y` in the toolbar, like libadwaita reorders tabs: a
    /// copy of it follows the pointer, and its place moves to where the
    /// copy is.
    fn hover_tab(self: &Rc<Self>, bar: &adw::TabBar, x: f64, y: f64) {
        let Some(dragged) = self.shared.dragged_tab.borrow().clone() else {
            return;
        };
        let Some((x, _)) = self.bar_point(bar, x, y) else {
            self.float_tab(&dragged, None);
            return;
        };
        let left = float_left(bar, &dragged, x);
        let middle = left + f64::from(dragged.size.0) / 2.0;
        let page = &dragged.page;
        let Some(owner) = self.shared.browser_of(&page.child()) else {
            return;
        };
        // After the other tabs whose middle is left of the copy's: also
        // between tabs or past either end, as it comes into the bar from a
        // side. Not by the tab under the pointer: a tab coming in grows
        // from nothing, and the one under the pointer is its neighbour.
        let index = tab_widgets(bar.upcast_ref())
            .iter()
            .filter(|tab| {
                tab.property::<Option<adw::TabPage>>("page").as_ref() != Some(page)
                    && tab
                        .compute_bounds(bar)
                        .is_some_and(|b| f64::from(b.x() + b.width() / 2.0) < middle)
            })
            .count();
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        if owner.tabs == self.tabs {
            let index = reorder_index(bar, &self.tabs, &dragged, left);
            if self.tabs.page_position(page) != index {
                self.tabs.reorder_page(page, index);
            }
        } else {
            owner
                .tabs
                .transfer_page(page, &self.tabs, index.min(self.tabs.n_pages()));
        }
        self.tabs.set_selected_page(page);
        self.float_tab(&dragged, Some((bar, x)));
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
            ("reload", |b| b.with_tab(|t| t.reload())),
            ("hard-reload", |b| b.with_tab(|t| t.hard_reload())),
            ("stop", |b| b.with_tab(|t| t.stop())),
            ("switch-engine", |b| b.with_tab(|t| t.switch_engine())),
            ("new-tab", |b| {
                let uri = address::resolve(&b.config.homepage, &b.config.search, &b.config.http_hosts);
                b.open_tab(&uri, None, true);
                b.open_address();
            }),
            ("close-tab", |b| {
                if let Some(page) = b.tabs.selected_page() {
                    b.tabs.close_page(&page);
                }
            }),
            ("focus-address", |b| b.open_address()),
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
            ("print", |b| b.with_tab(|t| t.print(b.window.upcast_ref()))),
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
            ("mute", |b| b.with_tab(|t| t.set_muted(!t.is_muted()))),
            ("zoom-reset", |b| {
                let zoom = b.config.zoom;
                b.zoom(|_| Some(zoom))
            }),
            ("fill-login", |b| b.fill(Fill::Login)),
            ("fill-totp", |b| b.fill(Fill::Totp)),
            ("bitwarden-sync", |b| match b.current_tab() {
                Some(tab) => b.vault.sync(&tab.widget()),
                None => b.vault.sync(&b.window),
            }),
            ("storage", |b| b.shared.open_storage(b)),
            ("devtools", |b| b.with_tab(|t| t.toggle_devtools())),
        ];
        for &(name, activate) in custom {
            let action = gio::SimpleAction::new(name, None);
            let browser = self.clone();
            action.connect_activate(move |_, _| activate(&browser));
            // Disabled, the keys go to the page as if unbound.
            if is_bitwarden(name) {
                action.set_enabled(self.config.bitwarden.enabled);
            }
            self.window.add_action(&action);
        }

        let browser = self.clone();
        self.back
            .connect_activate(move |_, _| browser.with_tab(|t| t.go_back()));
        let browser = self.clone();
        self.forward
            .connect_activate(move |_, _| browser.with_tab(|t| t.go_forward()));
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
        if let Some(tab) = self.current_tab() {
            self.vault.fill(&tab, what);
        }
    }

    /// Loads `input`, resolved like typed text, in the current tab.
    fn load(&self, input: &str) {
        self.with_tab(|tab| {
            tab.load(&address::resolve(
                input,
                &self.config.search,
                &self.config.http_hosts,
            ));
        });
        self.focus_page();
    }

    /// Puts `tab` in a new tab, after `parent`'s tab or else at the end,
    /// and keeps the tab and the header bar in step with it.
    fn add_tab(self: &Rc<Self>, tab: &Rc<Tab>, parent: Option<&adw::TabPage>, select: bool) {
        let widget = tab.widget();
        let page = match parent {
            Some(parent) => self.tabs.add_page(&widget, Some(parent)),
            None => self.tabs.append(&widget),
        };
        page.set_title("New Tab");
        sync_page(&page, tab, self.config.engine.default);
        if select {
            self.tabs.set_selected_page(&page);
        }

        // The handler refers to its page weakly: the page holds the tab,
        // and a cycle would keep a closed tab (and its audio) alive. The
        // page stays the same as the tab moves between windows, but the
        // window doesn't: it is looked up with `browser_of` each time.
        let weak_page = page.downgrade();
        let shared = self.shared.clone();
        tab.connect(move |tab, event| {
            if let Some(page) = weak_page.upgrade() {
                shared.tab_event(&page, tab, event);
            }
        });

        // Scrolling with the `scroll-zoom` modifiers zooms. Capture phase,
        // so the page doesn't scroll too.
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
                // Reaches the actions of the window the tab is in.
                if let Some(widget) = scroll.widget() {
                    let _ = WidgetExt::activate_action(&widget, action, None);
                }
                glib::Propagation::Stop
            }
        });
        widget.add_controller(scroll);
    }

    /// Shows or leaves fullscreen, for a page's video.
    fn fullscreen(&self, on: bool) {
        self.toolbar.set_reveal_top_bars(!on);
        self.toolbar.set_reveal_bottom_bars(!on);
        if on {
            self.window.fullscreen();
        } else {
            self.window.unfullscreen();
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
        let Some(tab) = self.current_tab() else {
            return;
        };
        let text = self.find_entry.text();
        let same = self
            .find_tab
            .borrow()
            .as_ref()
            .is_some_and(|t| Rc::ptr_eq(t, &tab));
        if text.is_empty() || !same {
            self.stop_finding();
        }
        if text.is_empty() {
            return;
        }
        self.find_tab.replace(Some(tab.clone()));

        // Results of superseded searches are dropped.
        let generation = self.find_generation.get() + 1;
        self.find_generation.set(generation);
        let script = self.call_find(&tab, op, &text);
        let browser = self.clone();
        glib::spawn_future_local(async move {
            let mut status = script.await;
            loop {
                if browser.find_generation.get() != generation {
                    return;
                }
                browser.show_found(status.as_deref().ok());
                // The page may change what there is to find.
                let watch = browser.call_find(&tab, "watch", "");
                status = watch.await;
                if status.is_err() {
                    // The page is gone; the next one is searched once loaded.
                    return;
                }
            }
        });
    }

    fn call_find(&self, tab: &Tab, op: &str, query: &str) -> Script {
        let mut css = self.find_css.clone();
        if tab.engine() == config::Engine::WebKit {
            // WebKit doesn't show highlights on text that can't be selected,
            // but on the text after it.
            css.push_str("* { -webkit-user-select: text !important; }");
        }
        tab.call(FIND_JS, &[("op", op), ("query", query), ("css", &css)])
    }

    /// Shows find.js's answer, "<current> <count>", in the find bar.
    fn show_found(&self, status: Option<&str>) {
        let counts = status.and_then(|s| {
            let (current, count) = s.split_once(' ')?;
            Some((current.parse::<u32>().ok()?, count.parse::<u32>().ok()?))
        });
        let label = match counts {
            Some((_, 0)) => "No matches".to_owned(),
            Some((current, count)) => format!("{current}/{count}"),
            None => "Can't search".to_owned(),
        };
        self.find_status.set_label(&label);
        if matches!(counts, Some((_, n)) if n > 0) {
            self.find_entry.remove_css_class("error");
        } else {
            self.find_entry.add_css_class("error");
        }
    }

    /// Searches the page `tab` just loaded, if it is being searched.
    fn find_again(self: &Rc<Self>, tab: &Rc<Tab>) {
        let searching = self
            .find_tab
            .borrow()
            .as_ref()
            .is_some_and(|t| Rc::ptr_eq(t, tab));
        if searching && self.find_bar.is_search_mode() {
            self.find();
        }
    }

    /// Removes the highlights of the last search.
    fn stop_finding(&self) {
        self.find_generation.set(self.find_generation.get() + 1);
        if let Some(tab) = self.find_tab.take() {
            let script = self.call_find(&tab, "clear", "");
            glib::spawn_future_local(async move {
                let _ = script.await;
            });
        }
        self.find_status.set_label("");
        self.find_entry.remove_css_class("error");
    }

    /// Sets the current tab's zoom to `next(current)`, if that is `Some`.
    fn zoom(&self, next: impl FnOnce(f64) -> Option<f64>) {
        let Some(tab) = self.current_tab() else {
            return;
        };
        if let Some(zoom) = next(tab.zoom()) {
            tab.set_zoom(zoom);
        }
    }

    /// Pops up the address entry, with the current page's address, and
    /// focuses it.
    fn open_address(&self) {
        if !self.address_popup.is_visible() {
            self.show_address();
            self.address_popup.set_visible(true);
        }
        self.address.grab_focus();
    }

    /// Hides the address entry, dropping what was typed.
    fn hide_address(&self) {
        self.completion.hide();
        self.address_popup.set_visible(false);
        self.show_address();
    }

    /// Puts the current page's address in the address entry.
    fn show_address(&self) {
        if let Some(tab) = self.current_tab() {
            self.address.set_text(&tab.uri().unwrap_or_default());
        }
    }

    /// Whether the address entry has the window's focus, also while the
    /// window is inactive and GTK has cleared its focus state.
    fn address_focused(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.window)
            .is_some_and(|w| w.is_ancestor(&self.address) || w == self.address)
    }

    fn current_tab(&self) -> Option<Rc<Tab>> {
        Tab::of(&self.tabs.selected_page()?.child())
    }

    fn with_tab(&self, f: impl FnOnce(&Rc<Tab>)) {
        if let Some(tab) = self.current_tab() {
            f(&tab);
        }
    }

    /// Gives the current page the keyboard focus.
    fn focus_page(&self) {
        if let Some(tab) = self.current_tab() {
            tab.view_widget().grab_focus();
        }
    }

    /// Updates the window title, address entry and navigation buttons from
    /// the selected tab.
    fn sync(&self) {
        let Some(tab) = self.current_tab() else {
            return;
        };
        self.window
            .set_title(Some(&format!("{} — uberweb", tab_title(&tab))));
        self.back.set_enabled(tab.can_go_back());
        self.forward.set_enabled(tab.can_go_forward());

        let loading = tab.is_loading();
        let (icon, action, tooltip) = if loading {
            ("process-stop-symbolic", "win.stop", "Stop")
        } else {
            ("view-refresh-symbolic", "win.reload", "Reload")
        };
        let switch = format!("Open with {}", tab.engine().other().title());
        for (name, button) in &self.buttons {
            match *name {
                "reload" => {
                    button.set_icon_name(icon);
                    button.set_action_name(Some(action));
                    button.set_tooltip_text(Some(tooltip));
                }
                "switch-engine" => button.set_tooltip_text(Some(&switch)),
                _ => {}
            }
        }
        self.menu.set_switch_label(&switch);

        let zoom = tab.zoom();
        let percent = format!("{:.0}%", zoom * 100.0);
        self.zoom_button.set_label(&percent);
        self.menu.zoom.set_label(&percent);
        self.zoom_button
            .set_visible((zoom - self.config.zoom).abs() > 0.001);

        // Don't overwrite what the user is typing.
        if !self.address_focused() {
            self.show_address();
        }
        let progress = tab.progress();
        self.address
            .set_progress_fraction(if loading && progress < 1.0 {
                progress
            } else {
                0.0
            });
    }
}

impl Shared {
    /// Handles what a tab tells, `page` being its page.
    fn tab_event(self: &Rc<Self>, page: &adw::TabPage, tab: &Rc<Tab>, event: Event) {
        let browser = self.browser_of(&tab.widget());
        let current = browser
            .as_ref()
            .and_then(|b| b.current_tab())
            .is_some_and(|t| Rc::ptr_eq(&t, tab));
        match event {
            Event::Changed => sync_page(page, tab, self.config.engine.default),
            Event::Title => {
                if let (Some(uri), Some(title)) = (tab.uri(), tab.title()) {
                    self.history.borrow_mut().set_title(&uri, &title);
                }
                return;
            }
            Event::Audio => sync_indicator(page, tab, self.config.engine.default),
            Event::Committed(uri) => {
                if ["http:", "https:", "file:"]
                    .iter()
                    .any(|s| uri.starts_with(s))
                {
                    let title = tab.title().unwrap_or_default();
                    self.history.borrow_mut().visit(&uri, &title);
                }
                return;
            }
            Event::Finished => {
                if current {
                    if let Some(browser) = &browser {
                        browser.find_again(tab);
                    }
                    self.vault.hint(tab);
                }
                return;
            }
            Event::Open(opened, select) => {
                if let Some(browser) = &browser {
                    browser.add_tab(&opened, Some(page), select);
                }
                return;
            }
            Event::OpenUri(uri, select) => {
                if let Some(browser) = &browser {
                    browser.open_tab(&uri, Some(page), select);
                }
                return;
            }
            Event::Close => {
                if let Some(browser) = &browser {
                    browser.tabs.close_page(page);
                }
                return;
            }
            Event::Fullscreen(on) => {
                if let Some(browser) = &browser {
                    browser.fullscreen(on);
                }
                return;
            }
        }
        if current && let Some(browser) = browser {
            browser.sync();
        }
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

/// libadwaita's tab bar spacing between tabs (its SPACING).
const TAB_SPACING: f64 = 5.0;

/// Where `dragged`, one of the tabs of `tabs`, goes with its copy at `left`
/// in `bar`, as libadwaita reorders: in the place of the first tab whose
/// middle the copy covers. Of the tabs as they are laid out now, but for
/// animations: a tab moving there is where it will be.
fn reorder_index(bar: &adw::TabBar, tabs: &adw::TabView, dragged: &DraggedTab, left: f64) -> i32 {
    let widgets: Vec<(adw::TabPage, gtk::graphene::Rect)> = tab_widgets(bar.upcast_ref())
        .iter()
        .filter_map(|tab| Some((tab.property("page"), tab.compute_bounds(bar)?)))
        .filter_map(|(page, bounds): (Option<adw::TabPage>, _)| Some((page?, bounds)))
        .collect();
    let bounds = |page: &adw::TabPage| widgets.iter().find(|(p, _)| p == page).map(|(_, b)| *b);
    let pages: Vec<_> = (0..tabs.n_pages()).map(|i| tabs.nth_page(i)).collect();
    let mut x = pages
        .iter()
        .filter_map(|page| bounds(page).map(|b| f64::from(b.x())))
        .fold(f64::INFINITY, f64::min);
    let dragged_width = f64::from(dragged.size.0);
    for (i, page) in (0..).zip(&pages) {
        let width = if *page == dragged.page {
            dragged_width
        } else {
            bounds(page).map_or(0.0, |b| f64::from(b.width()))
        };
        let middle = x + width / 2.0;
        if left - TAB_SPACING < middle && middle < left + dragged_width + TAB_SPACING {
            return i;
        }
        x += width + TAB_SPACING;
    }
    tabs.n_pages() - 1
}

/// Where the copy of `dragged` starts in `bar`, with the pointer at `x`:
/// held where it was grabbed, but kept in the bar.
fn float_left(bar: &adw::TabBar, dragged: &DraggedTab, x: f64) -> f64 {
    let max = f64::from(bar.width() - dragged.size.0).max(0.0);
    (x - dragged.grab.0).clamp(0.0, max)
}

/// The margin around the copy of a dragged tab, for its shadow: as in its
/// style.
const TAB_ICON_MARGIN: i32 = 12;

/// A copy of the tab of `page` to drag, `width` by `height`.
fn tab_icon(page: &adw::TabPage, width: i32, height: i32) -> gtk::Widget {
    let icon = gtk::Box::builder()
        .spacing(4)
        // A size request takes in the margin.
        .width_request(width + 2 * TAB_ICON_MARGIN)
        .height_request(height + 2 * TAB_ICON_MARGIN)
        .css_classes(["tab-float"])
        .build();
    if let Some(gicon) = page.icon() {
        icon.append(&gtk::Image::from_gicon(&gicon));
    }
    // Takes the width the request leaves, not as wide as the title.
    icon.append(
        &gtk::Label::builder()
            .label(page.title().as_str())
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(1)
            .hexpand(true)
            .build(),
    );
    icon.append(
        &gtk::Image::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["close"])
            .build(),
    );
    icon.upcast()
}

/// The tab widgets in `root`, in no particular order.
fn tab_widgets(root: &gtk::Widget) -> Vec<gtk::Widget> {
    fn walk(widget: &gtk::Widget, tab: glib::Type, found: &mut Vec<gtk::Widget>) {
        let mut child = widget.first_child();
        while let Some(c) = child {
            if c.type_() == tab {
                found.push(c.clone());
            } else {
                walk(&c, tab, found);
            }
            child = c.next_sibling();
        }
    }
    let mut found = Vec::new();
    if let Some(tab) = glib::Type::from_name("AdwTab") {
        walk(root, tab, &mut found);
    }
    found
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
/// tabs, so they can be unmuted. Tabs with neither show the engine's icon
/// if their page is shown by the engine that isn't the `default`.
fn sync_indicator(page: &adw::TabPage, tab: &Tab, default: config::Engine) {
    let engine = tab.engine();
    let (icon, tooltip, click) = if tab.is_muted() {
        (Some("audio-volume-muted-symbolic"), "Unmute Tab".to_owned(), true)
    } else if tab.is_playing_audio() {
        (Some("audio-volume-high-symbolic"), "Mute Tab".to_owned(), true)
    } else if engine != default {
        (Some(ENGINE_ICON), format!("Shown with {}", engine.title()), false)
    } else {
        (None, String::new(), false)
    };
    page.set_indicator_icon(icon.map(gio::ThemedIcon::new).as_ref());
    page.set_indicator_tooltip(&tooltip);
    page.set_indicator_activatable(click);
}

/// Updates the tab of `tab`'s page: its title, icons and whether it is
/// loading.
fn sync_page(page: &adw::TabPage, tab: &Tab, default: config::Engine) {
    let title = tab_title(tab);
    page.set_title(&title);
    page.set_loading(tab.is_loading());
    page.set_icon(tab.favicon().as_ref());
    let engine = tab.engine();
    if engine == default {
        page.set_tooltip("");
    } else {
        page.set_tooltip(&format!(
            "{}\n<small>Shown with {}</small>",
            glib::markup_escape_text(&title),
            engine.title()
        ));
    }
    sync_indicator(page, tab, default);
}

/// Marks tabs whose page the other engine shows.
const ENGINE_ICON: &str = "web-browser-symbolic";

/// The page title, or its URI while it has none.
fn tab_title(tab: &Tab) -> String {
    tab.title()
        .or_else(|| tab.uri())
        .unwrap_or_else(|| "New Tab".to_owned())
}
