//! The storage window: what uberweb keeps, to look through and delete. It
//! has a page each for the history, the permissions given to sites, the
//! sites' own data and the cache.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::rc::Rc;

use adw::prelude::*;
use webkit6::{WebsiteData, WebsiteDataTypes, gio, glib, gtk};

use crate::chromium::oneshot;
use crate::config::{Permission, host_matches};
use crate::history::{History, Page};
use crate::tab::Context;
use crate::toasts;

/// Most pages listed at once; searching finds the others.
const LISTED: usize = 200;

/// The window. `open` opens an address in a tab.
pub fn window(
    ctx: Rc<Context>,
    history: Rc<RefCell<History>>,
    open: impl Fn(&str) + 'static,
) -> adw::Window {
    let stack = adw::ViewStack::new();
    let sites = Sites::new(ctx.clone(), history.clone());
    let cache = Cache::new(ctx.clone());
    let pages: [(&str, &str, &str, gtk::Widget); 4] = [
        (
            "history",
            "History",
            "document-open-recent-symbolic",
            history_page(ctx.clone(), history, open),
        ),
        (
            "permissions",
            "Permissions",
            "security-high-symbolic",
            permissions_page(ctx),
        ),
        (
            "sites",
            "Site Data",
            "web-browser-symbolic",
            sites.page.root.clone().upcast(),
        ),
        (
            "cache",
            "Cache",
            "drive-harddisk-symbolic",
            cache.root.clone().upcast(),
        ),
    ];
    for (name, title, icon, page) in pages {
        stack.add_titled_with_icon(&page, Some(name), title, icon);
    }
    // Asked of the engines, so once they are looked at.
    stack.connect_visible_child_name_notify(move |stack| {
        match stack.visible_child_name().as_deref() {
            Some("sites") => sites.load(),
            Some("cache") => cache.load(),
            _ => {}
        }
    });

    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::builder().title_widget(&switcher).build());
    toolbar.set_content(Some(&toasts));
    let window = adw::Window::builder()
        .title("Storage")
        .default_width(720)
        .default_height(600)
        .content(&toolbar)
        .build();

    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(|keys, key, _, _| {
        if key != gtk::gdk::Key::Escape {
            return glib::Propagation::Proceed;
        }
        if let Some(window) = keys.widget().and_downcast::<gtk::Window>() {
            window.close();
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    window
}

/// A page with a search entry, a button to clear everything, and a list.
#[derive(Clone)]
struct ListPage {
    root: gtk::Box,
    search: gtk::SearchEntry,
    clear: gtk::Button,
    list: gtk::ListBox,
    /// Shown instead of an empty list.
    empty: gtk::Label,
    /// Below the list: that there is more of it.
    note: gtk::Label,
}

impl ListPage {
    fn new(search: &str, empty: &str) -> Self {
        let search = gtk::SearchEntry::builder()
            .placeholder_text(search)
            .hexpand(true)
            .build();
        let clear = gtk::Button::builder()
            .label("Clear All…")
            .css_classes(["destructive-action"])
            .build();
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        bar.append(&search);
        bar.append(&clear);

        let (list, empty) = group_list(empty);
        let note = gtk::Label::builder()
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.append(&list);
        content.append(&empty);
        content.append(&note);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let top = clamp(&bar);
        top.set_margin_bottom(6);
        root.append(&top);
        let content = clamp(&content);
        content.set_margin_top(6);
        root.append(&scrolled(&content));
        Self {
            root,
            search,
            clear,
            list,
            empty,
            note,
        }
    }
}

fn clamp(child: &impl IsA<gtk::Widget>) -> adw::Clamp {
    adw::Clamp::builder()
        .child(child)
        .maximum_size(700)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build()
}

fn scrolled(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .child(child)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build()
}

fn row(title: &str, subtitle: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title_lines(1)
        .subtitle_lines(1)
        .build();
    // Before the texts, which would be parsed.
    row.set_use_markup(false);
    row.set_title(title);
    row.set_subtitle(subtitle);
    row
}

/// A row's button that deletes what it is about.
fn delete_button(tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build()
}

/// Says in `near`'s window that something couldn't be deleted.
fn report<E: std::fmt::Display>(near: &impl IsA<gtk::Widget>, result: Result<(), E>) -> bool {
    if let Err(e) = &result {
        toasts::say(Some(near.upcast_ref()), &format!("Can't delete it: {e}"));
    }
    result.is_ok()
}

/// Asks before running `then`, which deletes everything of a kind.
fn confirm(near: &gtk::Button, heading: &str, body: &str, then: impl Fn() + 'static) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .close_response("cancel")
        .default_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "Cancel"), ("clear", "Clear All")]);
    dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
    dialog.connect_response(Some("clear"), move |_, _| then());
    dialog.present(Some(near));
}

/// Runs `work` with `button` disabled.
fn busy(button: &gtk::Button, work: impl Future<Output = ()> + 'static) {
    let button = button.clone();
    button.set_sensitive(false);
    glib::spawn_future_local(async move {
        work.await;
        button.set_sensitive(true);
    });
}

fn history_page(
    ctx: Rc<Context>,
    history: Rc<RefCell<History>>,
    open: impl Fn(&str) + 'static,
) -> gtk::Widget {
    let page = ListPage::new("Search history", "No pages");
    let open = Rc::new(open);
    // Weakly, as the widgets hold this in their handlers.
    let show = glib::clone!(
        #[weak(rename_to = list)]
        page.list,
        #[weak(rename_to = note)]
        page.note,
        #[weak(rename_to = search)]
        page.search,
        #[weak(rename_to = clear)]
        page.clear,
        #[strong]
        history,
        move || {
            list.remove_all();
            let query = search.text();
            let found = history.borrow().recent(&query);
            for page in found.iter().take(LISTED) {
                list.append(&history_row(page, &history, open.clone()));
            }
            note.set_visible(found.len() > LISTED);
            note.set_label(&format!(
                "The last {LISTED} of {} pages. Search to find others.",
                found.len()
            ));
            clear.set_sensitive(!(found.is_empty() && query.is_empty()));
        }
    );
    show();
    let show = Rc::new(show);
    page.search.connect_search_changed({
        let show = show.clone();
        move |_| show()
    });
    page.clear.connect_clicked(move |button| {
        let (ctx, history, show) = (ctx.clone(), history.clone(), show.clone());
        let near = button.clone();
        confirm(
            button,
            "Clear the Whole History?",
            "The address bar won't suggest these pages any more.",
            move || {
                let cleared = history.borrow_mut().clear();
                report(&near, cleared);
                ctx.chromium.clear_history();
                show();
            },
        );
    });
    page.root.upcast()
}

fn history_row(
    page: &Page,
    history: &Rc<RefCell<History>>,
    open: Rc<impl Fn(&str) + 'static>,
) -> adw::ActionRow {
    let title = if page.title.is_empty() { &page.uri } else { &page.title };
    let row = row(title, &page.uri);
    row.add_suffix(
        &gtk::Label::builder()
            .label(when(page.last))
            .css_classes(["dim-label", "numeric"])
            .build(),
    );
    let delete = delete_button("Forget This Page");
    row.add_suffix(&delete);
    row.set_activatable(true);
    let uri = page.uri.clone();
    row.connect_activated(move |_| open(&uri));
    let (history, uri) = (history.clone(), page.uri.clone());
    delete.connect_clicked(glib::clone!(
        #[weak]
        row,
        move |button| {
            let removed = history.borrow_mut().remove(&uri);
            if report(button, removed) {
                remove_row(&row);
            }
        }
    ));
    row
}

/// Takes `row` out of its list.
fn remove_row(row: &adw::ActionRow) {
    if let Some(list) = row.parent().and_downcast::<gtk::ListBox>() {
        list.remove(row);
    }
}

/// `time`, in seconds since 1970, for people: the time today, or the date.
fn when(time: u64) -> String {
    let (Ok(then), Ok(now)) = (
        glib::DateTime::from_unix_local(time as i64),
        glib::DateTime::now_local(),
    ) else {
        return String::new();
    };
    let format = if then.ymd() == now.ymd() { "%H:%M" } else { "%-d %b %Y" };
    then.format(format).map(String::from).unwrap_or_default()
}

fn permission_title(permission: Permission) -> &'static str {
    match permission {
        Permission::Camera => "Camera",
        Permission::Microphone => "Microphone",
        Permission::Screen => "Screen sharing",
        Permission::Location => "Location",
        Permission::Notifications => "Notifications",
    }
}

fn permissions_page(ctx: Rc<Context>) -> gtk::Widget {
    let page = adw::PreferencesPage::new();

    let answers = adw::PreferencesGroup::builder()
        .title("Permissions")
        .description("Your answers to sites' requests. Without an answer, a site asks again.")
        .build();
    let (list, empty) = group_list("No answers saved");
    for (host, permission, allow) in ctx.answers.list() {
        let row = row(&host, permission_title(permission));
        let choice = gtk::DropDown::from_strings(&["Allow", "Deny"]);
        choice.set_selected(if allow { 0 } else { 1 });
        choice.set_valign(gtk::Align::Center);
        choice.connect_selected_notify({
            let (ctx, host) = (ctx.clone(), host.clone());
            move |choice| {
                if let Err(e) = ctx.answers.set(&host, permission, choice.selected() == 0) {
                    toasts::say(Some(choice.upcast_ref()), &format!("Can't save it: {e}"));
                }
            }
        });
        row.add_suffix(&choice);
        add_delete(&row, "Forget This Answer", {
            let ctx = ctx.clone();
            move || ctx.answers.remove(&host, permission)
        });
        list.append(&row);
    }
    answers.add(&list);
    answers.add(&empty);
    page.add(&answers);

    let mut fixed: Vec<_> = ctx
        .config
        .permissions
        .iter()
        .flat_map(|(host, answers)| answers.iter().map(move |(p, allow)| (host, *p, *allow)))
        .collect();
    if !fixed.is_empty() {
        fixed.sort_by_key(|(host, p, _)| (*host, p.name()));
        let group = adw::PreferencesGroup::builder()
            .title("From the Config")
            .description("These win over saved answers. Change them in the config file.")
            .build();
        for (host, permission, allow) in fixed {
            let row = row(host, permission_title(permission));
            row.add_suffix(&gtk::Label::new(Some(if allow { "Allow" } else { "Deny" })));
            group.add(&row);
        }
        page.add(&group);
    }

    let engines = adw::PreferencesGroup::builder()
        .title("Engines")
        .description("Sites remembered for an engine, as they played DRM video.")
        .build();
    let (list, empty) = group_list("No sites remembered");
    for (site, engine) in ctx.choices.list() {
        let row = row(&site, engine.title());
        add_delete(&row, "Forget This Site's Engine", {
            let ctx = ctx.clone();
            move || ctx.choices.remove(&site)
        });
        list.append(&row);
    }
    engines.add(&list);
    engines.add(&empty);
    page.add(&engines);
    page.upcast()
}

/// A list, and the label with `empty` shown in its place while it has no
/// visible rows.
fn group_list(empty: &str) -> (gtk::ListBox, gtk::Label) {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    let label = gtk::Label::builder()
        .label(empty)
        .margin_top(12)
        .margin_bottom(12)
        .css_classes(["dim-label"])
        .build();
    let rows = list.observe_children();
    rows.connect_items_changed(glib::clone!(
        #[weak]
        list,
        #[weak]
        label,
        move |_, _, _, _| show_empty(&list, &label)
    ));
    // Tells as long as it is kept.
    // SAFETY: only set, for the list to hold it.
    unsafe { list.set_data("rows", rows) };
    (list, label)
}

fn show_empty(list: &gtk::ListBox, label: &gtk::Label) {
    let mut row = list.first_child();
    while let Some(r) = &row
        && !r.get_visible()
    {
        row = r.next_sibling();
    }
    list.set_visible(row.is_some());
    label.set_visible(row.is_none());
}

/// Gives `row` a button that deletes what it is about, and the row.
fn add_delete(
    row: &adw::ActionRow,
    tooltip: &str,
    delete: impl Fn() -> std::io::Result<()> + 'static,
) {
    let button = delete_button(tooltip);
    row.add_suffix(&button);
    button.connect_clicked(glib::clone!(
        #[weak]
        row,
        move |button| {
            if report(button, delete()) {
                remove_row(&row);
            }
        }
    ));
}

/// What of WebKit's is a site's data, rather than its cache.
fn site_types() -> WebsiteDataTypes {
    WebsiteDataTypes::COOKIES
        | WebsiteDataTypes::LOCAL_STORAGE
        | WebsiteDataTypes::SESSION_STORAGE
        | WebsiteDataTypes::INDEXEDDB_DATABASES
        | WebsiteDataTypes::SERVICE_WORKER_REGISTRATIONS
        | WebsiteDataTypes::DOM_CACHE
        | WebsiteDataTypes::DEVICE_ID_HASH_SALT
}

fn cache_types() -> WebsiteDataTypes {
    WebsiteDataTypes::MEMORY_CACHE | WebsiteDataTypes::DISK_CACHE
}

async fn fetch(ctx: &Context, types: WebsiteDataTypes) -> Vec<WebsiteData> {
    match ctx.webkit.session.website_data_manager() {
        Some(manager) => manager.fetch_future(types).await.unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Deletes `types` of `data` in WebKit, or of every site without `data`.
async fn delete_webkit(
    ctx: &Context,
    types: WebsiteDataTypes,
    data: Option<&WebsiteData>,
) -> Result<(), String> {
    let Some(manager) = ctx.webkit.session.website_data_manager() else {
        return Ok(());
    };
    let (done, complete) = oneshot();
    let reply = move |result| complete.complete(result);
    match data {
        Some(data) => manager.remove(types, &[data], gio::Cancellable::NONE, reply),
        // For all of the time.
        None => manager.clear(types, glib::TimeSpan(0), gio::Cancellable::NONE, reply),
    }
    done.await.map_err(|e| e.to_string())
}

/// The page with the sites' data, listed by WebKit. Chromium has the same
/// cookies, so nearly all of its sites are there too.
#[derive(Clone)]
struct Sites {
    ctx: Rc<Context>,
    history: Rc<RefCell<History>>,
    page: ListPage,
}

impl Sites {
    fn new(ctx: Rc<Context>, history: Rc<RefCell<History>>) -> Self {
        let page = ListPage::new("Search sites", "No site data");
        let sites = Self { ctx, history, page };
        sites.page.search.connect_search_changed(glib::clone!(
            #[weak(rename_to = list)]
            sites.page.list,
            #[weak(rename_to = empty)]
            sites.page.empty,
            move |search| {
                let query = search.text().to_lowercase();
                let mut child = list.first_child();
                while let Some(row) = child {
                    child = row.next_sibling();
                    if let Some(row) = row.downcast_ref::<adw::ActionRow>() {
                        row.set_visible(row.title().to_lowercase().contains(query.trim()));
                    }
                }
                show_empty(&list, &empty);
            }
        ));
        let (ctx, weak) = (sites.ctx.clone(), sites.page.list.downgrade());
        let history = sites.history.clone();
        sites.page.clear.connect_clicked(move |button| {
            let (ctx, weak, near) = (ctx.clone(), weak.clone(), button.clone());
            let history = history.clone();
            confirm(
                button,
                "Clear All Site Data?",
                "This signs you out of every site, in both engines, and deletes what sites \
                 saved here. Reload open pages afterwards.",
                move || {
                    let (ctx, weak, button) = (ctx.clone(), weak.clone(), near.clone());
                    let history = history.clone();
                    busy(&near, async move {
                        ctx.chromium.sync_all_cookies().await;
                        let sites = fetch(&ctx, site_types()).await;
                        let sites: Vec<_> =
                            sites.iter().filter_map(|s| Some(s.name()?.to_string())).collect();
                        let known = origins(&history.borrow(), &sites, |_| true);
                        let webkit = delete_webkit(&ctx, site_types(), None).await;
                        let chromium = ctx.chromium.clear_sites(known).await;
                        ctx.chromium.sync_all_cookies().await;
                        if report(&button, webkit.and(chromium))
                            && let Some(list) = weak.upgrade()
                        {
                            list.remove_all();
                        }
                    });
                },
            );
        });
        sites
    }

    /// Lists the sites again.
    fn load(&self) {
        let sites = self.clone();
        glib::spawn_future_local(async move {
            sites.ctx.chromium.sync_all_cookies().await;
            // By name: WebKit lists a site more than once at times.
            let mut found: BTreeMap<String, WebsiteData> = BTreeMap::new();
            for data in fetch(&sites.ctx, site_types()).await {
                if let Some(name) = data.name() {
                    found.insert(name.to_string(), data);
                }
            }
            sites.page.list.remove_all();
            for (name, data) in found {
                sites.page.list.append(&sites.row(name, data));
            }
            sites.page.search.set_text("");
        });
    }

    fn row(&self, name: String, data: WebsiteData) -> adw::ActionRow {
        let row = row(&name, &describe(&data));
        let delete = delete_button("Delete This Site's Data");
        row.add_suffix(&delete);
        let (ctx, history) = (self.ctx.clone(), self.history.clone());
        delete.connect_clicked(glib::clone!(
            #[weak]
            row,
            move |button| {
                let (ctx, near) = (ctx.clone(), button.clone());
                let (name, data) = (name.clone(), data.clone());
                let known = origins(&history.borrow(), std::slice::from_ref(&name), |host| {
                    host_matches(host, &name)
                });
                busy(button, async move {
                    // First, so a cookie Chromium just set isn't newer than
                    // its removal.
                    ctx.chromium.sync_all_cookies().await;
                    let webkit = delete_webkit(&ctx, site_types(), Some(&data)).await;
                    let chromium = ctx.chromium.clear_site(&ctx, &name, known).await;
                    ctx.chromium.sync_all_cookies().await;
                    if report(&near, webkit.and(chromium)) {
                        remove_row(&row);
                    }
                });
            }
        ));
        row
    }
}

/// The origins, like `https://www.a.test`, that `sites` may have data for:
/// their own, and the visited ones whose host is `wanted`.
fn origins(history: &History, sites: &[String], wanted: impl Fn(&str) -> bool) -> Vec<String> {
    let mut origins: Vec<_> = sites
        .iter()
        .flat_map(|site| [format!("https://{site}"), format!("https://www.{site}")])
        .collect();
    for page in history.recent("") {
        if let Ok(uri) = glib::Uri::parse(&page.uri, glib::UriFlags::NONE)
            && let Some(host) = uri.host().map(|h| h.to_lowercase())
            && matches!(uri.scheme().as_str(), "http" | "https")
            && wanted(&host)
        {
            let port = Some(uri.port()).filter(|port| *port > 0);
            let port = port.map_or_else(String::new, |port| format!(":{port}"));
            origins.push(format!("{}://{host}{port}", uri.scheme()));
        }
    }
    origins.sort();
    origins.dedup();
    origins
}

/// What a site has, and how much, where WebKit knows it.
fn describe(data: &WebsiteData) -> String {
    let types = data.types();
    let mut kinds = Vec::new();
    if types.contains(WebsiteDataTypes::COOKIES) {
        kinds.push("Cookies".to_owned());
    }
    let stored = site_types() - WebsiteDataTypes::COOKIES - WebsiteDataTypes::DEVICE_ID_HASH_SALT;
    if types.intersects(stored) {
        kinds.push("Stored data".to_owned());
    }
    let size = data.size(site_types());
    if size > 0 {
        kinds.push(glib::format_size(size).to_string());
    }
    if kinds.is_empty() {
        kinds.push("Device identifier".to_owned());
    }
    kinds.join(" · ")
}

/// The page with both engines' caches.
struct Cache {
    ctx: Rc<Context>,
    root: adw::PreferencesPage,
    webkit: adw::ActionRow,
    chromium: adw::ActionRow,
}

impl Cache {
    fn new(ctx: Rc<Context>) -> Rc<Self> {
        let group = adw::PreferencesGroup::builder()
            .title("Cache")
            .description("Copies of files, so pages load faster. Clearing it doesn't sign you out.")
            .build();
        let root = adw::PreferencesPage::new();
        root.add(&group);
        let cache = Rc::new(Self {
            ctx,
            root,
            webkit: row("WebKit", "…"),
            chromium: row("Chromium", "…"),
        });
        for (row, webkit) in [(&cache.webkit, true), (&cache.chromium, false)] {
            let clear = gtk::Button::builder()
                .label("Clear")
                .valign(gtk::Align::Center)
                .build();
            let weak = Rc::downgrade(&cache);
            clear.connect_clicked(move |button| {
                let Some(cache) = weak.upgrade() else { return };
                let near = button.clone();
                busy(button, async move {
                    let cleared = if webkit {
                        delete_webkit(&cache.ctx, cache_types(), None).await
                    } else {
                        cache.ctx.chromium.clear_cache().await
                    };
                    report(&near, cleared);
                    cache.show_sizes().await;
                });
            });
            row.add_suffix(&clear);
            group.add(row);
        }
        cache
    }

    fn load(self: &Rc<Self>) {
        let cache = self.clone();
        glib::spawn_future_local(async move { cache.show_sizes().await });
    }

    async fn show_sizes(&self) {
        let sites = fetch(&self.ctx, cache_types()).await;
        let size: u64 = sites.iter().map(|data| data.size(cache_types())).sum();
        self.webkit.set_subtitle(&glib::format_size(size));
        let size = self.ctx.chromium.cache_size().await;
        self.chromium.set_subtitle(&glib::format_size(size));
    }
}
