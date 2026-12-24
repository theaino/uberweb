//! The single source of user settings: `$XDG_CONFIG_HOME/uberweb/config.kdl`.
//!
//! Every setting has a built-in default, so the file only needs the settings
//! it changes. A file that exists but is invalid is a hard error.
//! `config.example.kdl` in the repository lists every setting.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use kdl::{KdlDocument, KdlNode, KdlValue};

use crate::address::{DEFAULT_HTTP_HOSTS, HostPattern};
use webkit6::{CookieAcceptPolicy, glib, gtk};

/// Window actions that keys and mouse buttons can be bound to, with their
/// default bindings. The names are used in the config's `keys` block and as
/// `win.<name>` actions. A binding is a GTK accelerator, or `Button<n>` with
/// optional modifiers (`<Control>Button2`) for mouse button `n`.
pub const ACTIONS: &[(&str, &[&str])] = &[
    ("back", &["<Alt>Left", "Button8"]),
    ("forward", &["<Alt>Right", "Button9"]),
    ("reload", &["F5", "<Control>r"]),
    ("hard-reload", &["<Shift>F5", "<Control><Shift>r"]),
    ("new-window", &["<Control>n"]),
    ("new-tab", &["<Control>t"]),
    ("close-tab", &["<Control>w"]),
    ("focus-address", &["<Control>l", "F6"]),
    ("next-tab", &["<Control>Tab", "<Control>Page_Down"]),
    ("previous-tab", &["<Control><Shift>Tab", "<Control>Page_Up"]),
    ("tab-1", &["<Alt>1"]),
    ("tab-2", &["<Alt>2"]),
    ("tab-3", &["<Alt>3"]),
    ("tab-4", &["<Alt>4"]),
    ("tab-5", &["<Alt>5"]),
    ("tab-6", &["<Alt>6"]),
    ("tab-7", &["<Alt>7"]),
    ("tab-8", &["<Alt>8"]),
    ("last-tab", &["<Alt>9"]),
    ("move-tab-left", &["<Control><Shift>Page_Up"]),
    ("move-tab-right", &["<Control><Shift>Page_Down"]),
    ("stop", &[]),
    ("print", &["<Control>p"]),
    ("find", &["<Control>f"]),
    ("find-next", &["<Control>g"]),
    ("find-previous", &["<Control><Shift>g"]),
    ("zoom-in", &["<Control>plus", "<Control>equal"]),
    ("zoom-out", &["<Control>minus"]),
    ("zoom-reset", &["<Control>0"]),
    ("mute", &["<Control>m"]),
    ("fill-login", &["<Control><Shift>l"]),
    ("fill-totp", &["<Control><Shift>o"]),
    ("bitwarden-sync", &["<Control><Shift>y"]),
    ("devtools", &["F12", "<Control><Shift>i"]),
    ("switch-engine", &["<Control><Shift>e"]),
    ("storage", &["<Control><Shift>Delete"]),
];

/// What the header bar can have buttons for: actions, and the menu, as
/// `(name, icon, label)`. The names are used in the config's `buttons` block.
pub const HEADER_BUTTONS: &[(&str, &str, &str)] = &[
    ("menu", "open-menu-symbolic", "Menu"),
    ("back", "go-previous-symbolic", "Back"),
    ("forward", "go-next-symbolic", "Forward"),
    ("reload", "view-refresh-symbolic", "Reload"),
    ("new-window", "window-new-symbolic", "New Window"),
    ("new-tab", "tab-new-symbolic", "New Tab"),
    ("focus-address", "document-edit-symbolic", "Open Address"),
    ("find", "edit-find-symbolic", "Find in Page"),
    ("print", "printer-symbolic", "Print"),
    ("zoom-in", "zoom-in-symbolic", "Zoom In"),
    ("zoom-out", "zoom-out-symbolic", "Zoom Out"),
    ("mute", "audio-volume-muted-symbolic", "Mute or Unmute Tab"),
    ("switch-engine", "web-browser-symbolic", "Switch Engine"),
    ("fill-login", "dialog-password-symbolic", "Fill Login"),
    ("fill-totp", "security-high-symbolic", "Fill 2FA Code"),
    ("bitwarden-sync", "mail-send-receive-symbolic", "Sync Bitwarden"),
    ("devtools", "utilities-terminal-symbolic", "Web Inspector"),
    ("storage", "drive-harddisk-symbolic", "Storage"),
];

/// The header bar's buttons on each side of the tabs, from left to right,
/// as names in [`HEADER_BUTTONS`]: the config's `buttons` block.
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderButtons {
    pub start: Vec<&'static str>,
    pub end: Vec<&'static str>,
}

impl Default for HeaderButtons {
    fn default() -> Self {
        Self {
            start: vec!["back", "forward", "reload"],
            end: vec!["new-tab", "fill-login", "menu"],
        }
    }
}

/// A mouse button, with the modifiers held while clicking it, bound to an action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonBinding {
    pub modifiers: gtk::gdk::ModifierType,
    /// GDK button number: 1 is the primary button, 8 and 9 the usual side buttons.
    pub button: u32,
    pub action: &'static str,
}

/// Background and text colors of a highlight, as CSS colors.
#[derive(Clone, Debug, PartialEq)]
pub struct Colors {
    pub background: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FindColors {
    /// Every match.
    pub matches: Colors,
    /// The match that Next and Previous are at.
    pub current: Colors,
}

impl Default for FindColors {
    fn default() -> Self {
        let colors = |background: &str, text: &str| Colors {
            background: background.to_owned(),
            text: text.to_owned(),
        };
        Self {
            matches: colors("#ffe14d", "#000000"),
            current: colors("#c2410c", "#ffffff"),
        }
    }
}

/// Things a site can ask for, as named in the config's `permissions` block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Permission {
    Camera,
    Microphone,
    Screen,
    Location,
    Notifications,
}

impl Permission {
    pub const ALL: [(Self, &str); 5] = [
        (Self::Camera, "camera"),
        (Self::Microphone, "microphone"),
        (Self::Screen, "screen"),
        (Self::Location, "location"),
        (Self::Notifications, "notifications"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(p, _)| *p == self).unwrap().1
    }
}

const COOKIE_POLICIES: [(CookieAcceptPolicy, &str); 3] = [
    (CookieAcceptPolicy::Always, "always"),
    (CookieAcceptPolicy::NoThirdParty, "no-third-party"),
    (CookieAcceptPolicy::Never, "never"),
];

/// The color schemes, as named in the config and as the menu shows them.
pub const COLOR_SCHEMES: [(adw::ColorScheme, &str, &str); 3] = [
    (adw::ColorScheme::Default, "system", "System"),
    (adw::ColorScheme::ForceLight, "light", "Light"),
    (adw::ColorScheme::ForceDark, "dark", "Dark"),
];

/// Which text fields select all their text when focused.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct SelectOnFocus {
    pub address: bool,
    pub find: bool,
}

/// Ad and tracker blocking: the config's `adblock` block.
#[derive(Clone, Debug, PartialEq, Hash)]
pub struct Adblock {
    /// Whether to block at all. Off keeps the other settings, so turning
    /// blocking back on is one word.
    pub enabled: bool,
    /// Filter lists in uBlock Origin / Adblock Plus or hosts-file syntax.
    pub lists: Vec<FilterList>,
    /// Hosts whose pages, and their subdomains' pages, aren't blocked in.
    /// Lowercase ASCII (punycode).
    pub allow: Vec<String>,
    /// Days after which a list from the web is downloaded again.
    pub update_days: u32,
}

/// Where a filter list comes from.
#[derive(Clone, Debug, PartialEq, Hash)]
pub enum FilterList {
    Url(String),
    File(PathBuf),
}

/// The lists uBlock Origin enables by default, minus its malware lists.
const DEFAULT_FILTER_LISTS: &[&str] = &[
    "https://ublockorigin.github.io/uAssets/filters/filters.txt",
    "https://ublockorigin.github.io/uAssets/filters/privacy.txt",
    "https://ublockorigin.github.io/uAssets/filters/unbreak.txt",
    "https://ublockorigin.github.io/uAssets/filters/quick-fixes.txt",
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
    "https://pgl.yoyo.org/adservers/serverlist.php?hostformat=adblockplus&showintro=1&mimetype=plaintext",
];

impl Default for Adblock {
    fn default() -> Self {
        Self {
            enabled: true,
            lists: DEFAULT_FILTER_LISTS
                .iter()
                .map(|url| FilterList::Url((*url).to_owned()))
                .collect(),
            allow: Vec::new(),
            update_days: 4,
        }
    }
}

/// Filling logins from Bitwarden: the config's `bitwarden` block.
#[derive(Clone, Debug, PartialEq)]
pub struct Bitwarden {
    /// Off by default: the fill actions do nothing until it is turned on.
    pub enabled: bool,
    /// The bw executable: a name looked up in `PATH`, or a path.
    pub command: String,
    /// Tells in a toast when a page's login form has a login in the vault.
    pub hint: bool,
    /// The account to log in to; asked when `None`.
    pub email: Option<String>,
    /// The server to log in to, for others than bitwarden.com; bw's
    /// setting when `None`.
    pub server: Option<String>,
    /// Whether the login picker's switch to add the site to the picked
    /// login starts on.
    pub add_site: bool,
    /// Minutes between background syncs while unlocked; 0 for none.
    pub sync_minutes: u32,
}

impl Default for Bitwarden {
    fn default() -> Self {
        Self {
            enabled: false,
            command: "bw".to_owned(),
            hint: true,
            email: None,
            server: None,
            add_site: true,
            sync_minutes: 0,
        }
    }
}

/// The engines a tab can show its page with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Engine {
    WebKit,
    Chromium,
}

impl Engine {
    pub const ALL: [(Self, &str); 2] = [(Self::WebKit, "webkit"), (Self::Chromium, "chromium")];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(e, _)| *e == self).unwrap().1
    }

    pub fn other(self) -> Self {
        match self {
            Self::WebKit => Self::Chromium,
            Self::Chromium => Self::WebKit,
        }
    }

    /// The name shown to people.
    pub fn title(self) -> &'static str {
        match self {
            Self::WebKit => "WebKit",
            Self::Chromium => "Chromium",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(e, _)| *e)
    }
}

/// Which engine shows which site: the config's `engine` block.
#[derive(Clone, Debug, PartialEq)]
pub struct Engines {
    /// For sites nothing else picks an engine for.
    pub default: Engine,
    /// Whether a WebKit tab switches to Chromium when its page wants to
    /// play DRM video, and the site is remembered for Chromium.
    pub drm_switch: bool,
    /// Sites, subdomains included, that always open with an engine.
    /// Lowercase ASCII (punycode).
    pub sites: Vec<(String, Engine)>,
    /// The Widevine CDM folder in Chrome's layout (with manifest.json and
    /// `_platform_specific/`), which Chromium plays DRM video with. `None`
    /// without one.
    pub widevine: Option<PathBuf>,
}

impl Default for Engines {
    fn default() -> Self {
        Self {
            default: Engine::WebKit,
            drm_switch: true,
            sites: Vec::new(),
            // Where the build found it: the Nix package's.
            widevine: option_env!("UBERWEB_WIDEVINE").map(PathBuf::from),
        }
    }
}

impl Engines {
    /// The engine `sites` gives `host`: the one of its longest matching
    /// site, so a subdomain can differ from its domain.
    pub fn pinned(&self, host: &str) -> Option<Engine> {
        self.sites
            .iter()
            .filter(|(site, _)| host_matches(host, site))
            .max_by_key(|(site, _)| site.len())
            .map(|(_, engine)| *engine)
    }
}

/// Whether `host` is `site` or one of its subdomains. Both lowercase.
pub fn host_matches(host: &str, site: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == site
        || host
            .strip_suffix(site)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// The text fields `select-on-focus` names.
#[derive(Clone, Copy)]
enum Field {
    Address,
    Find,
}

const FIELDS: [(Field, &str); 2] = [(Field::Address, "address"), (Field::Find, "find")];

#[derive(Debug)]
pub struct Config {
    /// Opened at startup when no URL is given, and in new tabs.
    pub homepage: String,
    /// Search URL; `{}` is replaced with the escaped search terms.
    pub search: String,
    /// Default page zoom; 1.0 is 100%.
    pub zoom: f64,
    /// Light or dark, for the browser and the pages. The menu changes it
    /// until uberweb quits.
    pub color_scheme: adw::ColorScheme,
    /// Keep cookies, site storage, cache and history only until the browser
    /// closes.
    pub ephemeral: bool,
    /// Most pages kept in the history; 0 keeps none.
    pub history_limit: usize,
    /// Completes the address being typed with the best matching page.
    pub autofill: bool,
    /// Hosts that typed addresses open with `http://` rather than
    /// `https://`; empty for none.
    pub http_hosts: Vec<HostPattern>,
    pub cookies: CookieAcceptPolicy,
    /// Folder that downloads are saved to.
    pub downloads: PathBuf,
    /// Host -> answers to permission requests from that host. Requests
    /// without an answer here are asked each time.
    pub permissions: HashMap<String, HashMap<Permission, bool>>,
    /// Modifiers that make scrolling zoom; `None` turns it off.
    pub scroll_zoom: Option<gtk::gdk::ModifierType>,
    /// Modifiers that make clicking the reload button reload past the
    /// cache; `None` turns it off.
    pub hard_reload_click: Option<gtk::gdk::ModifierType>,
    /// Find-in-page highlight colors.
    pub find: FindColors,
    pub adblock: Adblock,
    pub bitwarden: Bitwarden,
    pub engine: Engines,
    pub header: HeaderButtons,
    /// Text fields that select all their text when focused.
    pub select_on_focus: SelectOnFocus,
    /// `(action, accelerators)`, one entry per action in [`ACTIONS`].
    pub keys: Vec<(&'static str, Vec<String>)>,
    /// Mouse buttons bound in the `keys` block.
    pub buttons: Vec<ButtonBinding>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            homepage: "https://example.com".to_owned(),
            search: "https://duckduckgo.com/?q={}".to_owned(),
            zoom: 1.0,
            color_scheme: adw::ColorScheme::Default,
            ephemeral: false,
            history_limit: 10_000,
            autofill: true,
            http_hosts: DEFAULT_HTTP_HOSTS
                .iter()
                .map(|p| HostPattern::parse(p).expect("default http host"))
                .collect(),
            cookies: CookieAcceptPolicy::NoThirdParty,
            downloads: glib::user_special_dir(glib::UserDirectory::Downloads)
                .unwrap_or_else(|| glib::home_dir().join("Downloads")),
            permissions: HashMap::new(),
            scroll_zoom: Some(gtk::gdk::ModifierType::CONTROL_MASK),
            hard_reload_click: Some(gtk::gdk::ModifierType::SHIFT_MASK),
            find: FindColors::default(),
            adblock: Adblock::default(),
            bitwarden: Bitwarden::default(),
            engine: Engines::default(),
            header: HeaderButtons::default(),
            select_on_focus: SelectOnFocus {
                address: true,
                find: true,
            },
            keys: ACTIONS
                .iter()
                .map(|(name, accels)| {
                    let accels = accels.iter().filter(|a| parse_button(0, a).is_none());
                    (*name, accels.map(|a| a.to_string()).collect())
                })
                .collect(),
            buttons: ACTIONS
                .iter()
                .flat_map(|(name, bindings)| {
                    bindings.iter().filter_map(|b| {
                        let (modifiers, button) = parse_button(0, b)?.ok()?;
                        Some(ButtonBinding {
                            modifiers,
                            button,
                            action: name,
                        })
                    })
                })
                .collect(),
        }
    }
}

/// The config path used when `--config` isn't given.
pub fn default_path() -> PathBuf {
    glib::user_config_dir().join("uberweb").join("config.kdl")
}

/// Where cookies, site storage and history are kept.
pub fn data_dir() -> PathBuf {
    glib::user_data_dir().join("uberweb")
}

/// Where the web cache is kept.
pub fn cache_dir() -> PathBuf {
    glib::user_cache_dir().join("uberweb")
}

/// Loads the config from `path`, or from [`default_path`] if it is `None`.
/// Only a missing default file falls back to the defaults.
/// GTK must be initialized, because key bindings are validated with it.
pub fn load(path: Option<&Path>) -> Result<Config, String> {
    let explicit = path.is_some();
    let path = path.map_or_else(default_path, Path::to_path_buf);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
            return Ok(Config::default());
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    parse(&text).map_err(|e| {
        let (line, column) = line_column(&text, e.offset);
        format!("{}:{line}:{column}: {}", path.display(), e.message)
    })
}

struct Error {
    offset: usize,
    message: String,
}

fn error(offset: usize, message: impl Into<String>) -> Error {
    Error {
        offset,
        message: message.into(),
    }
}

fn parse(text: &str) -> Result<Config, Error> {
    let document = KdlDocument::parse(text).map_err(|e| match e.diagnostics.first() {
        Some(d) => {
            let mut message = d
                .message
                .clone()
                .or_else(|| d.label.clone())
                .unwrap_or_else(|| "invalid KDL".to_owned());
            if let Some(help) = &d.help {
                message = format!("{message} ({help})");
            }
            error(d.span.offset(), message)
        }
        None => error(0, "invalid KDL"),
    })?;

    let mut config = Config::default();
    let mut seen = HashSet::new();
    for node in document.nodes() {
        let name = node.name().value();
        if !seen.insert(name) {
            return Err(error(
                node.span().offset(),
                format!("`{name}` is set twice"),
            ));
        }
        match name {
            "homepage" => config.homepage = single_string(node)?,
            "search" => {
                config.search = single_string(node)?;
                if !config.search.contains("{}") {
                    return Err(error(
                        node.span().offset(),
                        "`search` must contain `{}` where the search terms go",
                    ));
                }
            }
            "zoom" => {
                config.zoom = single_value(node, "a number", |v| {
                    v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
                })?;
                if !(config.zoom > 0.0 && config.zoom <= 10.0) {
                    return Err(error(
                        node.span().offset(),
                        "`zoom` must be between 0 and 10",
                    ));
                }
            }
            "color-scheme" => {
                let value = single_string(node)?;
                let names = COLOR_SCHEMES.map(|(scheme, name, _)| (scheme, name));
                config.color_scheme = one_of(node.span().offset(), &value, &names)?;
            }
            "ephemeral" => {
                config.ephemeral = single_value(node, "#true or #false", KdlValue::as_bool)?
            }
            "history-limit" => {
                config.history_limit = single_value(node, "a whole number of pages", |v| {
                    v.as_integer().and_then(|i| usize::try_from(i).ok())
                })?
            }
            "autofill" => {
                config.autofill = single_value(node, "#true or #false", KdlValue::as_bool)?
            }
            "http-hosts" => {
                config.http_hosts = strings(node)?
                    .iter()
                    .map(|p| HostPattern::parse(p))
                    .collect::<Result<_, _>>()
                    .map_err(|e| error(node.span().offset(), format!("`http-hosts`: {e}")))?;
            }
            "cookies" => {
                let value = single_string(node)?;
                config.cookies = one_of(node.span().offset(), &value, &COOKIE_POLICIES)?;
            }
            "downloads" => {
                let value = single_string(node)?;
                config.downloads = match value.strip_prefix("~/") {
                    Some(rest) => glib::home_dir().join(rest),
                    None => value.into(),
                };
                if !config.downloads.is_absolute() {
                    return Err(error(
                        node.span().offset(),
                        "`downloads` must be an absolute path or start with ~/",
                    ));
                }
            }
            "permissions" => config.permissions = parse_permissions(node)?,
            "scroll-zoom" => config.scroll_zoom = optional_modifiers(node)?,
            "hard-reload-click" => config.hard_reload_click = optional_modifiers(node)?,
            "find" => parse_find(node, &mut config.find)?,
            "adblock" => parse_adblock(node, &mut config.adblock)?,
            "bitwarden" => parse_bitwarden(node, &mut config.bitwarden)?,
            "engine" => parse_engine(node, &mut config.engine)?,
            "buttons" => parse_buttons(node, &mut config.header)?,
            "select-on-focus" => {
                let mut fields = SelectOnFocus::default();
                for name in strings(node)? {
                    match one_of(node.span().offset(), &name, &FIELDS)? {
                        Field::Address => fields.address = true,
                        Field::Find => fields.find = true,
                    }
                }
                config.select_on_focus = fields;
            }
            "keys" => parse_keys(node, &mut config.keys, &mut config.buttons)?,
            _ => {
                return Err(error(
                    node.span().offset(),
                    format!("unknown setting `{name}`"),
                ));
            }
        }
    }
    Ok(config)
}

/// `<name> "<modifiers>"`, or `<name>` alone for none.
fn optional_modifiers(node: &KdlNode) -> Result<Option<gtk::gdk::ModifierType>, Error> {
    match strings(node)?.as_slice() {
        [] => Ok(None),
        [modifiers] => Ok(Some(parse_modifiers(node.span().offset(), modifiers)?)),
        _ => Err(error(
            node.span().offset(),
            &format!(
                "`{}` takes one string of modifiers, like \"<Control>\"",
                node.name().value()
            ),
        )),
    }
}

/// `keys { <action> "<accelerator>"|"<modifiers>Button<n>"... }`. Actions
/// that aren't listed keep their default keys and buttons; an action listed
/// without bindings is left unbound.
fn parse_keys(
    node: &KdlNode,
    keys: &mut [(&'static str, Vec<String>)],
    buttons: &mut Vec<ButtonBinding>,
) -> Result<(), Error> {
    let children = block(node)?;
    let mut seen = HashSet::new();
    for binding in children.nodes() {
        let action = binding.name().value();
        let offset = binding.span().offset();
        let Some((name, accels)) = keys.iter_mut().find(|(name, _)| *name == action) else {
            let known: Vec<_> = ACTIONS.iter().map(|(name, _)| *name).collect();
            return Err(error(
                offset,
                format!(
                    "unknown action `{action}`; known actions: {}",
                    known.join(", ")
                ),
            ));
        };
        if !seen.insert(action) {
            return Err(error(offset, format!("`{action}` is bound twice")));
        }
        let name: &'static str = name;
        accels.clear();
        buttons.retain(|b| b.action != name);
        for text in strings(binding)? {
            if let Some(parsed) = parse_button(offset, &text) {
                let (modifiers, button) = parsed?;
                buttons.push(ButtonBinding {
                    modifiers,
                    button,
                    action: name,
                });
            } else if gtk::accelerator_parse(&text).is_none() {
                return Err(error(
                    offset,
                    format!(
                        "invalid key `{text}`; use GTK syntax like \"<Control><Shift>t\", \
                         or \"Button8\" for a mouse button"
                    ),
                ));
            } else {
                accels.push(text);
            }
        }
    }
    Ok(())
}

/// `permissions { "<host>" <permission>=allow|deny... }`.
fn parse_permissions(node: &KdlNode) -> Result<HashMap<String, HashMap<Permission, bool>>, Error> {
    let children = block(node)?;
    let mut sites = HashMap::new();
    for site in children.nodes() {
        let offset = site.span().offset();
        let host = site.name().value();
        if site.children().is_some() {
            return Err(error(offset, format!("`{host}` doesn't take a block")));
        }
        let mut answers = HashMap::new();
        for entry in site.entries() {
            let offset = entry.span().offset();
            let Some(name) = entry.name() else {
                return Err(error(
                    offset,
                    format!("expected <permission>=\"allow\" or \"deny\" after `{host}`"),
                ));
            };
            let permission = one_of(offset, name.value(), &Permission::ALL)?;
            let answer = entry.value().as_string().unwrap_or_default();
            let allow = one_of(offset, answer, &[(true, "allow"), (false, "deny")])?;
            if answers.insert(permission, allow).is_some() {
                return Err(error(
                    offset,
                    format!("`{}` is set twice for `{host}`", name.value()),
                ));
            }
        }
        if sites.insert(host.to_owned(), answers).is_some() {
            return Err(error(offset, format!("`{host}` is listed twice")));
        }
    }
    Ok(sites)
}

/// Modifiers alone in GTK syntax, like `<Control><Shift>`.
/// A mouse-button binding, `<modifiers>Button<n>`, as modifiers and button
/// number. `None` if `text` doesn't name a button, so it is a key.
fn parse_button(offset: usize, text: &str) -> Option<Result<(gtk::gdk::ModifierType, u32), Error>> {
    let split = text.rfind('>').map_or(0, |i| i + 1);
    let (modifiers, key) = text.split_at(split);
    let number = key
        .get(..6)
        .filter(|k| k.eq_ignore_ascii_case("button"))
        .map(|_| &key[6..])?;
    Some((|| {
        let button = number
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| {
                error(
                    offset,
                    format!("invalid mouse button `{text}`; use a button number like \"Button8\""),
                )
            })?;
        let modifiers = if modifiers.is_empty() {
            gtk::gdk::ModifierType::empty()
        } else {
            parse_modifiers(offset, modifiers)?
        };
        Ok((modifiers, button))
    })())
}

fn parse_modifiers(offset: usize, text: &str) -> Result<gtk::gdk::ModifierType, Error> {
    use gtk::gdk::ModifierType as M;
    let bad = || {
        error(
            offset,
            format!(
                "invalid modifiers `{text}`; use GTK syntax like \"<Control>\" or \"<Control><Shift>\""
            ),
        )
    };
    let inner = text
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .ok_or_else(bad)?;
    let mut modifiers = M::empty();
    for name in inner.split("><") {
        modifiers |= match name.to_lowercase().as_str() {
            "control" | "ctrl" | "primary" => M::CONTROL_MASK,
            "shift" => M::SHIFT_MASK,
            "alt" => M::ALT_MASK,
            "super" => M::SUPER_MASK,
            "meta" => M::META_MASK,
            _ => return Err(bad()),
        };
    }
    Ok(modifiers)
}

/// `find { match background="<color>" text="<color>"; current ... }`.
fn parse_find(node: &KdlNode, find: &mut FindColors) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for child in block(node)?.nodes() {
        let offset = child.span().offset();
        let name = child.name().value();
        let colors = match name {
            "match" => &mut find.matches,
            "current" => &mut find.current,
            _ => {
                return Err(error(
                    offset,
                    format!("unknown `find` setting `{name}`; known: match, current"),
                ));
            }
        };
        if !seen.insert(name) {
            return Err(error(offset, format!("`{name}` is set twice")));
        }
        if child.children().is_some() {
            return Err(error(offset, format!("`{name}` doesn't take a block")));
        }
        for entry in child.entries() {
            let offset = entry.span().offset();
            let field = match entry.name().map(|n| n.value()) {
                Some("background") => &mut colors.background,
                Some("text") => &mut colors.text,
                _ => {
                    return Err(error(
                        offset,
                        format!("`{name}` takes background=\"<color>\" and text=\"<color>\""),
                    ));
                }
            };
            let value = entry.value().as_string().unwrap_or_default();
            // Re-serialized, so only a valid color ends up in the style sheet.
            let rgba = gtk::gdk::RGBA::parse(value).map_err(|_| {
                error(
                    offset,
                    format!("invalid color `{value}`; use CSS syntax like \"#ffe14d\""),
                )
            })?;
            *field = rgba.to_str().to_string();
        }
    }
    Ok(())
}

/// `adblock { enabled #true|#false; lists { "<url or path>"... }
/// allow { "<host>"... }; update-days <n> }`.
/// Settings that aren't given keep their defaults.
fn parse_adblock(node: &KdlNode, adblock: &mut Adblock) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for child in block(node)?.nodes() {
        let offset = child.span().offset();
        let name = child.name().value();
        if !seen.insert(name) {
            return Err(error(offset, format!("`{name}` is set twice")));
        }
        match name {
            "enabled" => {
                adblock.enabled = single_value(child, "#true or #false", KdlValue::as_bool)?;
            }
            "lists" => {
                adblock.lists = names(child)?
                    .into_iter()
                    .map(|(offset, list)| parse_filter_list(offset, list))
                    .collect::<Result<_, _>>()?;
            }
            "allow" => {
                adblock.allow = names(child)?
                    .into_iter()
                    .map(|(offset, host)| parse_host(offset, host))
                    .collect::<Result<_, _>>()?;
            }
            "update-days" => {
                adblock.update_days =
                    single_value(child, "a whole number of days, at least 1", |v| {
                        v.as_integer()
                            .and_then(|i| u32::try_from(i).ok())
                            .filter(|days| *days >= 1)
                    })?;
            }
            _ => {
                return Err(error(
                    offset,
                    format!(
                        "unknown `adblock` setting `{name}`; known: enabled, lists, allow, update-days"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `engine { default "webkit"|"chromium"; drm-switch #true|#false;
/// sites { "<host>" "<engine>"... }; widevine "<folder>" }`.
fn parse_engine(node: &KdlNode, engines: &mut Engines) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for child in block(node)?.nodes() {
        let offset = child.span().offset();
        let name = child.name().value();
        if !seen.insert(name) {
            return Err(error(offset, format!("`{name}` is set twice")));
        }
        match name {
            "default" => {
                engines.default = one_of(offset, &single_string(child)?, &Engine::ALL)?;
            }
            "drm-switch" => {
                engines.drm_switch = single_value(child, "#true or #false", KdlValue::as_bool)?;
            }
            "sites" => {
                let mut sites: Vec<(String, Engine)> = Vec::new();
                for site in block(child)?.nodes() {
                    let offset = site.span().offset();
                    let host = parse_host(offset, site.name().value())?;
                    let engine = match strings(site)?.as_slice() {
                        [engine] => one_of(offset, engine, &Engine::ALL)?,
                        _ => {
                            return Err(error(
                                offset,
                                format!("`{host}` takes one engine, like \"chromium\""),
                            ));
                        }
                    };
                    if sites.iter().any(|(h, _)| *h == host) {
                        return Err(error(offset, format!("`{host}` is listed twice")));
                    }
                    sites.push((host, engine));
                }
                engines.sites = sites;
            }
            "widevine" => {
                let value = single_string(child)?;
                let path: PathBuf = match value.strip_prefix("~/") {
                    Some(rest) => glib::home_dir().join(rest),
                    None => value.into(),
                };
                if !path.is_absolute() {
                    return Err(error(
                        offset,
                        "`widevine` must be an absolute path or start with ~/",
                    ));
                }
                engines.widevine = Some(path);
            }
            _ => {
                return Err(error(
                    offset,
                    format!(
                        "unknown `engine` setting `{name}`; known: default, drm-switch, sites, widevine"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `buttons { start "<name>"...; end "<name>"... }`.
/// A side that isn't given keeps its default.
fn parse_buttons(node: &KdlNode, header: &mut HeaderButtons) -> Result<(), Error> {
    let known: Vec<_> = HEADER_BUTTONS.iter().map(|(n, _, _)| (*n, *n)).collect();
    let mut seen = HashSet::new();
    for child in block(node)?.nodes() {
        let offset = child.span().offset();
        let name = child.name().value();
        let side = match name {
            "start" => &mut header.start,
            "end" => &mut header.end,
            _ => {
                return Err(error(
                    offset,
                    format!("unknown `buttons` setting `{name}`; known: start, end"),
                ));
            }
        };
        if !seen.insert(name) {
            return Err(error(offset, format!("`{name}` is set twice")));
        }
        *side = strings(child)?
            .iter()
            .map(|button| one_of(offset, button, &known))
            .collect::<Result<_, _>>()?;
    }
    let mut listed = HashSet::new();
    match header.start.iter().chain(&header.end).find(|b| !listed.insert(**b)) {
        Some(twice) => Err(error(
            node.span().offset(),
            format!(
                "the `{twice}` button is there twice; a side that isn't set has its default buttons"
            ),
        )),
        None => Ok(()),
    }
}

/// `bitwarden { enabled #true|#false; command "<bw>"; hint #true|#false;
/// email "<address>"; server "<url>"; add-site #true|#false;
/// sync-minutes <n> }`.
/// Settings that aren't given keep their defaults.
fn parse_bitwarden(node: &KdlNode, bitwarden: &mut Bitwarden) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for child in block(node)?.nodes() {
        let offset = child.span().offset();
        let name = child.name().value();
        if !seen.insert(name) {
            return Err(error(offset, format!("`{name}` is set twice")));
        }
        match name {
            "enabled" => {
                bitwarden.enabled = single_value(child, "#true or #false", KdlValue::as_bool)?;
            }
            "hint" => {
                bitwarden.hint = single_value(child, "#true or #false", KdlValue::as_bool)?;
            }
            "add-site" => {
                bitwarden.add_site = single_value(child, "#true or #false", KdlValue::as_bool)?;
            }
            "sync-minutes" => {
                // Capped so the seconds fit a u32.
                bitwarden.sync_minutes = single_value(child, "a whole number of minutes", |v| {
                    v.as_integer()
                        .and_then(|i| u32::try_from(i).ok())
                        .filter(|&m| m <= 1_000_000)
                })?;
            }
            "email" => {
                let email = single_string(child)?;
                if !email.contains('@') {
                    return Err(error(offset, "`email` must be an email address"));
                }
                bitwarden.email = Some(email);
            }
            "server" => {
                let server = single_string(child)?;
                if !server.starts_with("https://") && !server.starts_with("http://") {
                    return Err(error(offset, "`server` must be an http(s) URL"));
                }
                bitwarden.server = Some(server);
            }
            "command" => {
                let command = single_string(child)?;
                bitwarden.command = match command.strip_prefix("~/") {
                    Some(rest) => glib::home_dir().join(rest).to_string_lossy().into_owned(),
                    None => command,
                };
                if bitwarden.command.is_empty() {
                    return Err(error(offset, "`command` can't be empty"));
                }
            }
            _ => {
                return Err(error(
                    offset,
                    format!(
                        "unknown `bitwarden` setting `{name}`; known: enabled, command, hint, email, server, add-site, sync-minutes"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A filter list's URL, or its path: absolute or starting with `~/`.
fn parse_filter_list(offset: usize, text: &str) -> Result<FilterList, Error> {
    if text.starts_with("https://") || text.starts_with("http://") {
        return Ok(FilterList::Url(text.to_owned()));
    }
    let path = match text.strip_prefix("~/") {
        Some(rest) => glib::home_dir().join(rest),
        None => PathBuf::from(text),
    };
    if !path.is_absolute() {
        return Err(error(
            offset,
            format!(
                "filter list `{text}` must be an http(s) URL, an absolute path or a path starting with ~/"
            ),
        ));
    }
    Ok(FilterList::File(path))
}

/// A host name, like `example.com`, in the ASCII form WebKit wants.
fn parse_host(offset: usize, text: &str) -> Result<String, Error> {
    let bad = || {
        error(
            offset,
            format!(
                "`{text}` isn't a host name; give one like \"example.com\", without https:// or a path"
            ),
        )
    };
    let ascii = glib::hostname_to_ascii(text)
        .ok_or_else(bad)?
        .to_lowercase();
    let valid = !ascii.is_empty()
        && ascii.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if valid { Ok(ascii) } else { Err(bad()) }
}

/// The names of a node's children, with their offsets, for blocks that are
/// plain lists like `lists { "a"; "b" }`.
fn names(node: &KdlNode) -> Result<Vec<(usize, &str)>, Error> {
    block(node)?
        .nodes()
        .iter()
        .map(|child| {
            let offset = child.span().offset();
            if !child.entries().is_empty() || child.children().is_some() {
                let name = node.name().value();
                return Err(error(
                    offset,
                    format!(
                        "`{name}` takes one string per line, like \"{}\"",
                        child.name().value()
                    ),
                ));
            }
            Ok((offset, child.name().value()))
        })
        .collect()
}

/// The children of a node that must be a block without values.
fn block(node: &KdlNode) -> Result<&KdlDocument, Error> {
    let name = node.name().value();
    if !node.entries().is_empty() {
        return Err(error(
            node.span().offset(),
            format!("`{name}` takes a block, not values"),
        ));
    }
    node.children().ok_or_else(|| {
        error(
            node.span().offset(),
            format!("`{name}` needs a block: {name} {{ ... }}"),
        )
    })
}

/// Looks `value` up in a table of names; the error lists the valid ones.
fn one_of<T: Copy>(offset: usize, value: &str, table: &[(T, &str)]) -> Result<T, Error> {
    table
        .iter()
        .find(|(_, name)| *name == value)
        .map(|(t, _)| *t)
        .ok_or_else(|| {
            let names: Vec<_> = table.iter().map(|(_, n)| format!("\"{n}\"")).collect();
            error(
                offset,
                format!("`{value}` isn't one of {}", names.join(", ")),
            )
        })
}

/// Exactly one value of a kind other than string, like `zoom 1.25`.
fn single_value<T>(
    node: &KdlNode,
    kind: &str,
    get: impl Fn(&KdlValue) -> Option<T>,
) -> Result<T, Error> {
    let name = node.name().value();
    let bad = || error(node.span().offset(), format!("`{name}` takes {kind}"));
    if node.children().is_some() {
        return Err(bad());
    }
    match node.entries() {
        [entry] if entry.name().is_none() => get(entry.value()).ok_or_else(bad),
        _ => Err(bad()),
    }
}

/// Exactly one string value, like `homepage "https://example.com"`.
fn single_string(node: &KdlNode) -> Result<String, Error> {
    let mut values = strings(node)?;
    if values.len() != 1 {
        let name = node.name().value();
        return Err(error(
            node.span().offset(),
            format!("`{name}` takes exactly one string"),
        ));
    }
    Ok(values.remove(0))
}

/// Any number of string values and nothing else.
fn strings(node: &KdlNode) -> Result<Vec<String>, Error> {
    let name = node.name().value();
    if node.children().is_some() {
        return Err(error(
            node.span().offset(),
            format!("`{name}` doesn't take a block"),
        ));
    }
    node.entries()
        .iter()
        .map(|entry| {
            if entry.name().is_some() {
                return Err(error(
                    entry.span().offset(),
                    format!("`{name}` doesn't take properties"),
                ));
            }
            entry
                .value()
                .as_string()
                .map(str::to_owned)
                .ok_or_else(|| error(entry.span().offset(), format!("`{name}` takes strings")))
        })
        .collect()
}

/// 1-based line and column of a byte offset.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, column)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> String {
        parse(text).expect_err("should fail").message
    }

    #[test]
    fn empty_file_is_defaults() {
        let config = parse("").ok().unwrap();
        assert_eq!(config.homepage, Config::default().homepage);
    }

    #[test]
    fn reads_settings() {
        let config = parse("homepage \"a.test\"\nsearch \"https://s.test/?q={}\"")
            .ok()
            .unwrap();
        assert_eq!(config.homepage, "a.test");
        assert_eq!(config.search, "https://s.test/?q={}");
    }

    #[test]
    fn rejects_invalid_settings() {
        assert!(message("nope \"x\"").contains("unknown setting"));
        assert!(message("homepage \"a\"\nhomepage \"b\"").contains("twice"));
        assert!(message("homepage 1").contains("strings"));
        assert!(message("search \"https://s.test/\"").contains("{}"));
        assert!(message("keys { teleport \"F1\" }").contains("unknown action"));
        assert!(message("zoom 0").contains("between"));
        assert!(message("ephemeral \"yes\"").contains("#true"));
        assert!(message("http-hosts \"10.0.0.0/40\"").contains("prefix length"));
        assert!(message("history-limit -1").contains("whole number"));
        assert!(message("history-limit 1.5").contains("whole number"));
        assert!(message("color-scheme \"blue\"").contains("\"system\""));
        assert!(message("cookies \"some\"").contains("no-third-party"));
        assert!(message("downloads \"dl\"").contains("absolute"));
        assert!(message("permissions { \"a.test\" camera=\"maybe\" }").contains("allow"));
        assert!(message("permissions { \"a.test\" teleport=\"allow\" }").contains("camera"));
        assert!(message("permissions { \"a.test\" \"camera\" }").contains("expected"));
        assert!(message("scroll-zoom \"Control\"").contains("modifiers"));
        assert!(message("select-on-focus \"tabs\"").contains("\"address\""));
        assert!(message("scroll-zoom \"<Control>x\"").contains("modifiers"));
        assert!(message("find { match background=\"nope\" }").contains("color"));
        assert!(message("find { other text=\"red\" }").contains("unknown"));
        assert!(message("adblock { lists { \"lists/easylist.txt\" } }").contains("absolute"));
        assert!(message("adblock { allow { \"https://a.test/\" } }").contains("host name"));
        assert!(message("adblock { allow { \"a.test\" x=1 } }").contains("one string"));
        assert!(message("adblock { update-days 0 }").contains("at least 1"));
        assert!(message("adblock { enabled \"no\" }").contains("#true"));
        assert!(message("adblock { block }").contains("unknown"));
    }

    #[test]
    fn reads_web_settings() {
        let config = parse(
            "zoom 1.5\nephemeral #true\nhistory-limit 50\nautofill #false\nhttp-hosts \"dev.test\" \"10.0.0.0/8\"\ncookies \"never\"\ndownloads \"/tmp/dl\"\n\
             permissions {\n  \"a.test\" camera=\"allow\" location=\"deny\"\n}",
        )
        .ok()
        .unwrap();
        assert_eq!(config.zoom, 1.5);
        assert!(config.ephemeral);
        assert_eq!(config.history_limit, 50);
        assert!(!config.autofill);
        assert_eq!(
            config.http_hosts,
            [
                HostPattern::Name("dev.test".to_owned()),
                HostPattern::Network("10.0.0.0".parse().unwrap(), 8),
            ]
        );
        assert!(parse("http-hosts").ok().unwrap().http_hosts.is_empty());
        assert_eq!(Config::default().http_hosts.len(), DEFAULT_HTTP_HOSTS.len());
        assert_eq!(config.cookies, CookieAcceptPolicy::Never);
        assert_eq!(config.downloads, Path::new("/tmp/dl"));
        let site = &config.permissions["a.test"];
        assert!(site[&Permission::Camera]);
        assert!(!site[&Permission::Location]);
        assert_eq!(parse("zoom 2").ok().unwrap().zoom, 2.0);

        let config = parse("scroll-zoom \"<Shift><Control>\"\nfind { current background=\"red\" }")
            .ok()
            .unwrap();
        assert_eq!(
            config.scroll_zoom,
            Some(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK)
        );
        assert_eq!(config.find.current.background, "rgb(255,0,0)");
        assert_eq!(config.find.matches, FindColors::default().matches);
        assert!(parse("scroll-zoom").ok().unwrap().scroll_zoom.is_none());
        assert!(
            parse("hard-reload-click")
                .ok()
                .unwrap()
                .hard_reload_click
                .is_none()
        );
        assert_eq!(
            parse("hard-reload-click \"<Control>\"")
                .ok()
                .unwrap()
                .hard_reload_click,
            Some(gtk::gdk::ModifierType::CONTROL_MASK)
        );
        assert!(message("hard-reload-click \"a\" \"b\"").contains("hard-reload-click"));
        let config = parse("select-on-focus \"find\"").ok().unwrap();
        assert_eq!(
            config.select_on_focus,
            SelectOnFocus {
                address: false,
                find: true
            }
        );
        assert_eq!(
            parse("select-on-focus").ok().unwrap().select_on_focus,
            SelectOnFocus::default()
        );
    }

    #[test]
    fn example_engine_is_the_default() {
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let node = document.get("engine").unwrap();
        let mut engines = Engines {
            default: Engine::Chromium,
            drm_switch: false,
            ..Engines::default()
        };
        parse_engine(node, &mut engines).map_err(|e| e.message).unwrap();
        assert_eq!(engines, Engines::default());
    }

    #[test]
    fn example_adblock_is_the_default() {
        // Only this block: the `keys` block needs GTK.
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let node = document.get("adblock").unwrap();
        let mut adblock = Adblock::default();
        adblock.lists.clear();
        parse_adblock(node, &mut adblock)
            .map_err(|e| e.message)
            .unwrap();
        assert_eq!(adblock, Adblock::default());
    }

    #[test]
    fn example_http_hosts_are_the_default() {
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let node = document.get("http-hosts").unwrap();
        assert_eq!(strings(node).ok().unwrap(), DEFAULT_HTTP_HOSTS);
    }

    #[test]
    fn reads_adblock() {
        let config = parse(
            "adblock {\n  lists {\n    \"https://l.test/a.txt\"\n    \"/etc/hosts\"\n  }\n  \
             allow {\n    \"Good.Test\"\n    \"bücher.test\"\n  }\n  update-days 7\n}",
        )
        .ok()
        .unwrap();
        assert_eq!(
            config.adblock,
            Adblock {
                enabled: true,
                lists: vec![
                    FilterList::Url("https://l.test/a.txt".to_owned()),
                    FilterList::File("/etc/hosts".into()),
                ],
                allow: vec!["good.test".to_owned(), "xn--bcher-kva.test".to_owned()],
                update_days: 7,
            }
        );
        let config = parse("adblock { allow { \"a.test\" } }").ok().unwrap();
        assert_eq!(config.adblock.lists, Adblock::default().lists);
        assert!(
            parse("adblock { lists {} }")
                .ok()
                .unwrap()
                .adblock
                .lists
                .is_empty()
        );
        let config = parse("adblock { enabled #false }").ok().unwrap();
        assert!(!config.adblock.enabled);
        assert_eq!(config.adblock.lists, Adblock::default().lists);
    }

    #[test]
    fn reads_bitwarden() {
        assert_eq!(parse("").ok().unwrap().bitwarden, Bitwarden::default());
        assert!(!Bitwarden::default().enabled);
        let config = parse(
            "bitwarden { enabled #true; command \"/bin/bw\"; hint #false\n\
             email \"me@example.com\"; server \"https://vault.bitwarden.eu\"\n\
             add-site #false; sync-minutes 30 }",
        )
        .ok()
        .unwrap();
        assert_eq!(
            config.bitwarden,
            Bitwarden {
                enabled: true,
                command: "/bin/bw".to_owned(),
                hint: false,
                email: Some("me@example.com".to_owned()),
                server: Some("https://vault.bitwarden.eu".to_owned()),
                add_site: false,
                sync_minutes: 30,
            }
        );
        assert!(message("bitwarden { enabled \"yes\" }").contains("#true"));
        assert!(message("bitwarden { hint 1 }").contains("#true"));
        assert!(message("bitwarden { add-site 1 }").contains("#true"));
        assert!(message("bitwarden { sync-minutes -5 }").contains("minutes"));
        assert!(message("bitwarden { email \"me\" }").contains("email address"));
        assert!(message("bitwarden { server \"bitwarden.eu\" }").contains("URL"));
        assert!(message("bitwarden { command \"\" }").contains("empty"));
        assert!(message("bitwarden { user \"a@b\" }").contains("unknown"));
        assert!(message("bitwarden #true").contains("block"));
    }

    #[test]
    fn reads_engines() {
        assert_eq!(parse("").ok().unwrap().engine, Engines::default());
        let config = parse(
            "engine {\n  default \"chromium\"\n  drm-switch #false\n  sites {\n    \"Netflix.com\" \"chromium\"\n    \"help.netflix.com\" \"webkit\"\n  }\n  widevine \"/opt/WidevineCdm\"\n}",
        )
        .ok()
        .unwrap();
        let engines = config.engine;
        assert_eq!(engines.default, Engine::Chromium);
        assert!(!engines.drm_switch);
        assert_eq!(engines.widevine, Some(PathBuf::from("/opt/WidevineCdm")));
        assert_eq!(engines.pinned("www.netflix.com"), Some(Engine::Chromium));
        assert_eq!(engines.pinned("netflix.com"), Some(Engine::Chromium));
        assert_eq!(engines.pinned("help.netflix.com"), Some(Engine::WebKit));
        assert_eq!(engines.pinned("a.help.netflix.com"), Some(Engine::WebKit));
        assert_eq!(engines.pinned("notnetflix.com"), None);
        assert!(message("engine { default \"gecko\" }").contains("\"webkit\""));
        assert!(message("engine { sites { \"a.test\" } }").contains("one engine"));
        assert!(message("engine { sites { \"a.test\" \"servo\" } }").contains("\"chromium\""));
        assert!(message("engine { sites { \"a.test\" \"webkit\"; \"A.test\" \"chromium\" } }").contains("twice"));
        assert!(message("engine { sites { \"https://a.test\" \"webkit\" } }").contains("host name"));
        assert!(message("engine { widevine \"cdm\" }").contains("absolute"));
        assert!(message("engine { drm-switch 1 }").contains("#true"));
        assert!(message("engine { gecko #true }").contains("unknown"));
    }

    #[test]
    fn reads_color_scheme() {
        let scheme = |text| parse(text).ok().unwrap().color_scheme;
        assert_eq!(scheme(""), adw::ColorScheme::Default);
        assert_eq!(scheme("color-scheme \"system\""), adw::ColorScheme::Default);
        assert_eq!(scheme("color-scheme \"light\""), adw::ColorScheme::ForceLight);
        assert_eq!(scheme("color-scheme \"dark\""), adw::ColorScheme::ForceDark);
    }

    #[test]
    fn reads_buttons() {
        let config = parse("buttons { end \"switch-engine\" \"menu\" }").ok().unwrap();
        assert_eq!(config.header.start, HeaderButtons::default().start);
        assert_eq!(config.header.end, ["switch-engine", "menu"]);
        let config = parse("buttons { start; end }").ok().unwrap();
        assert!(config.header.start.is_empty() && config.header.end.is_empty());
        assert!(message("buttons { end \"tab-1\" }").contains("\"menu\""));
        assert!(message("buttons { end \"back\" }").contains("twice"));
        assert!(message("buttons { end; end }").contains("twice"));
        assert!(message("buttons { middle }").contains("unknown"));
        for (name, _, _) in HEADER_BUTTONS {
            assert!(*name == "menu" || ACTIONS.iter().any(|(a, _)| a == name));
        }
    }

    #[test]
    fn example_buttons_are_the_default() {
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let mut header = HeaderButtons {
            start: Vec::new(),
            end: Vec::new(),
        };
        parse_buttons(document.get("buttons").unwrap(), &mut header)
            .map_err(|e| e.message)
            .unwrap();
        assert_eq!(header, HeaderButtons::default());
    }

    #[test]
    fn example_bitwarden_is_the_default() {
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let mut bitwarden = Bitwarden::default();
        parse_bitwarden(document.get("bitwarden").unwrap(), &mut bitwarden)
            .map_err(|e| e.message)
            .unwrap();
        assert_eq!(bitwarden, Bitwarden::default());
    }

    #[test]
    #[ignore = "needs a display: key bindings are validated with GTK"]
    fn example_keys_are_the_defaults() {
        gtk::init().unwrap();
        let document: KdlDocument = include_str!("../config.example.kdl").parse().unwrap();
        let mut config = Config::default();
        parse_keys(
            document.get("keys").unwrap(),
            &mut config.keys,
            &mut config.buttons,
        )
        .map_err(|e| e.message)
        .unwrap();
        let defaults = Config::default();
        assert_eq!(config.keys, defaults.keys);
        assert_eq!(config.buttons, defaults.buttons);
    }

    #[test]
    fn reads_mouse_buttons() {
        use gtk::gdk::ModifierType as M;
        let defaults = Config::default();
        assert!(defaults.buttons.contains(&ButtonBinding {
            modifiers: M::empty(),
            button: 8,
            action: "back",
        }));
        let back = |c: &Config| c.keys.iter().find(|(n, _)| *n == "back").unwrap().1.clone();
        assert_eq!(back(&defaults), ["<Alt>Left"]);

        let config = parse("keys { back \"<Control>Button2\"\nclose-tab \"button10\" }")
            .ok()
            .unwrap();
        assert_eq!(back(&config), [] as [&str; 0]);
        let bound = |action| -> Vec<_> {
            config
                .buttons
                .iter()
                .filter(|b| b.action == action)
                .map(|b| (b.modifiers, b.button))
                .collect()
        };
        assert_eq!(bound("back"), [(M::CONTROL_MASK, 2)]);
        assert_eq!(bound("forward"), [(M::empty(), 9)]);
        assert_eq!(bound("close-tab"), [(M::empty(), 10)]);
        assert!(
            parse("keys { forward }")
                .ok()
                .unwrap()
                .buttons
                .iter()
                .all(|b| b.action != "forward")
        );

        assert!(message("keys { back \"Button\" }").contains("mouse button"));
        assert!(message("keys { back \"Button0\" }").contains("mouse button"));
        assert!(message("keys { back \"<Hyper>Button8\" }").contains("modifiers"));
    }

    #[test]
    fn reports_line_and_column() {
        assert_eq!(line_column("a\nbc", 3), (2, 2));
    }
}
