//! Ad and tracker blocking with adblock-rust, the engine Brave uses, and
//! filter lists in uBlock Origin / Adblock Plus syntax.
//!
//! The work is split between two parts of WebKit:
//!
//! - WebKit's content blocker hides elements with plain CSS selectors. The
//!   rules are converted from the lists, compiled by WebKit once, and applied
//!   natively.
//! - The web process extension (the `webext` crate), which WebKit loads into
//!   every page's process, runs the full engine. It decides every request
//!   (block, redirect to a harmless stand-in, strip tracking parameters),
//!   injects uBO's scriptlets, and runs procedural filters like
//!   `:has-text(...)`. The engine is built here, saved to the cache with
//!   uBO's resources, and reloaded by the extension when they change.
//!
//! The content blocker sees requests before the extension, so it only does
//! the blocking itself when the extension can't be found.
//!
//! Lists from the web are cached in `~/.cache/uberweb/adblock/lists` and
//! downloaded again once they are `update-days` old; so is uBO's latest
//! release, for its resources. Compiled rules are cached too, so blocking
//! starts without waiting for downloads or compiling.
//!
//! WebKit takes at most [`convert::MAX_RULES`] rules per filter, so larger
//! rule sets are split into several filters. An exception (`@@...`, or an
//! allowed site) only works on rules in its own filter, so every part gets
//! all of them.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use webkit6::{glib, prelude::*, soup};

use crate::config::{self, Adblock, FilterList};

mod convert;
mod resources;

/// The compiled rules' names in the filter store: this and a part number.
const FILTER_ID: &str = "adblock";
/// Changed whenever the same lists convert to different rules, so rules
/// compiled by an older uberweb are made again.
const RULES_VERSION: u32 = 2;
/// How often to check for lists that are due for an update, and for changed
/// local lists.
const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The web process extension's file name.
const EXTENSION: &str = "libuberweb_webext.so";
/// Tells the extension to reload the engine and resources.
const RELOAD_MESSAGE: &str = "adblock-reload";
/// Where uBO's latest release is announced, and its source downloaded.
const UBO_RELEASE: &str = "https://api.github.com/repos/gorhill/uBlock/releases/latest";
const UBO_SOURCE: &str = "https://codeload.github.com/gorhill/uBlock/tar.gz/refs/tags/";

struct Blocker {
    settings: Adblock,
    content: webkit6::UserContentManager,
    toasts: adw::ToastOverlay,
    store: webkit6::UserContentFilterStore,
    http: soup::Session,
    /// The context the extension was set up in, if it was found.
    extension: Option<webkit6::WebContext>,
    /// The rules in `content`.
    filters: RefCell<Vec<webkit6::UserContentFilter>>,
    /// [`Stamp::rules`] of the rules in `content`.
    loaded: Cell<Option<u64>>,
    /// Whether an update is running.
    updating: Cell<bool>,
    /// Problems the last update reported, so they aren't repeated each hour.
    reported: RefCell<Vec<String>>,
}

/// Blocks content in every page that uses `content`, as `settings` says.
/// Must run before the first web view is made, as it sets up the web
/// process extension. Problems with the lists are shown as toasts.
pub fn attach(
    settings: &Adblock,
    content: &webkit6::UserContentManager,
    toasts: &adw::ToastOverlay,
) {
    if !settings.enabled || settings.lists.is_empty() {
        return;
    }
    let extension = extension_dir().and_then(|extension_dir| {
        // Also starts WebKit, which must happen before the updates run
        // uBO's scriptlets in a JavaScriptCore context of their own: started
        // the other way round, WebKit aborts.
        let context = webkit6::WebContext::default()?;
        context.set_web_process_extensions_directory(&extension_dir.to_string_lossy());
        // Page processes run in a sandbox that only sees what it is given.
        std::fs::create_dir_all(dir()).ok()?;
        context.add_path_to_sandbox(dir(), true);
        let paths = (
            engine_path().to_string_lossy().into_owned(),
            resources_path().to_string_lossy().into_owned(),
            settings.allow.clone(),
        );
        context.set_web_process_extensions_initialization_user_data(&paths.to_variant());
        Some(context)
    });
    if extension.is_none() {
        eprintln!(
            "uberweb: adblock: {EXTENSION} not found, so only the content blocker \
             blocks: no scriptlets, redirects or procedural filters"
        );
    }

    let http = soup::Session::new();
    http.set_user_agent("uberweb");
    let blocker = Rc::new(Blocker {
        settings: settings.clone(),
        content: content.clone(),
        toasts: toasts.clone(),
        store: webkit6::UserContentFilterStore::new(&dir().join("compiled").to_string_lossy()),
        http,
        extension,
        filters: RefCell::default(),
        loaded: Cell::default(),
        updating: Cell::default(),
        reported: RefCell::default(),
    });

    glib::spawn_future_local({
        let blocker = blocker.clone();
        async move {
            blocker.load_compiled().await;
            blocker.update().await;
        }
    });
    let weak = Rc::downgrade(&blocker);
    glib::timeout_add_seconds_local(CHECK_INTERVAL.as_secs() as u32, move || {
        let Some(blocker) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        glib::spawn_future_local(async move { blocker.update().await });
        glib::ControlFlow::Continue
    });
}

/// The folder with the web process extension: `../lib/uberweb` from the
/// executable when installed, or the executable's own folder in a Cargo
/// build.
fn extension_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    [bin.join("../lib/uberweb"), bin.to_path_buf()]
        .into_iter()
        .find(|dir| dir.join(EXTENSION).is_file())
}

/// Where lists, uBO's resources and compiled rules are cached.
fn dir() -> PathBuf {
    config::cache_dir().join("adblock")
}

fn engine_path() -> PathBuf {
    dir().join("engine.dat")
}

fn resources_path() -> PathBuf {
    dir().join("resources.json")
}

/// The unpacked uBO release, and the file with its version.
fn ubo_dir() -> PathBuf {
    dir().join("ubo")
}

fn ubo_version_path() -> PathBuf {
    dir().join("ubo.version")
}

/// What the compiled rules in the store were made from.
#[derive(Debug, PartialEq)]
struct Stamp {
    /// [`Blocker::settings_hash`].
    settings: u64,
    /// Hash of the settings, the lists' text and the resources.
    rules: u64,
    /// How many filters the rules are split into.
    parts: usize,
}

fn filter_id(part: usize) -> String {
    format!("{FILTER_ID}-{part}")
}

impl Stamp {
    fn path() -> PathBuf {
        dir().join("compiled").join("stamp")
    }

    fn read() -> Option<Self> {
        let text = std::fs::read_to_string(Self::path()).ok()?;
        let mut numbers = text.split_whitespace();
        let mut next = || numbers.next()?.parse().ok();
        Some(Self {
            settings: next()?,
            rules: next()?,
            parts: usize::try_from(next()?).ok()?,
        })
    }

    fn write(&self) -> std::io::Result<()> {
        std::fs::write(
            Self::path(),
            format!("{} {} {}\n", self.settings, self.rules, self.parts),
        )
    }
}

fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Writes `contents` to `path` whole, then moves it into place, so readers
/// never see half a file.
fn write_whole(path: &Path, contents: &[u8]) -> Result<(), String> {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let partial = path.with_extension("part");
    std::fs::write(&partial, contents)
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|e| format!("can't save {}: {e}", path.display()))
}

/// What an update's worker thread makes.
struct Compiled {
    rules: u64,
    /// Content-blocker JSON, in parts.
    parts: Vec<String>,
}

impl Blocker {
    /// Hash of the settings the rules are made from.
    fn settings_hash(&self) -> u64 {
        hash((
            RULES_VERSION,
            &self.settings.lists,
            &self.settings.allow,
            self.extension.is_some(),
        ))
    }

    /// Applies the rules compiled at an earlier start, if they were made
    /// from the same settings.
    async fn load_compiled(&self) {
        let Some(stamp) = Stamp::read() else { return };
        if stamp.settings != self.settings_hash() {
            return;
        }
        let mut filters = Vec::new();
        for part in 0..stamp.parts {
            match self.store.load_future(&filter_id(part)).await {
                Ok(filter) => filters.push(filter),
                Err(_) => return,
            }
        }
        self.apply(filters, stamp.rules);
    }

    fn apply(&self, filters: Vec<webkit6::UserContentFilter>, rules: u64) {
        for old in self.filters.replace(filters.clone()) {
            self.content.remove_filter(&old);
        }
        for filter in &filters {
            self.content.add_filter(filter);
        }
        self.loaded.set(Some(rules));
    }

    /// Compiles `parts` of JSON rules and stores them as filters.
    async fn compile(&self, parts: Vec<String>) -> Result<Vec<webkit6::UserContentFilter>, String> {
        let mut filters = Vec::new();
        for (part, json) in parts.into_iter().enumerate() {
            let bytes = glib::Bytes::from_owned(json.into_bytes());
            let filter = self
                .store
                .save_future(&filter_id(part), &bytes)
                .await
                .map_err(|e| format!("WebKit can't compile the filter lists: {e}"))?;
            filters.push(filter);
        }
        // Parts left from a larger rule set.
        for part in filters.len().. {
            if self.store.remove_future(&filter_id(part)).await.is_err() {
                break;
            }
        }
        Ok(filters)
    }

    /// Downloads lists and uBO's resources that are due, and rebuilds and
    /// applies the rules if anything changed.
    async fn update(&self) {
        if self.updating.replace(true) {
            return;
        }
        let mut problems = Vec::new();
        let mut files = Vec::new();
        for list in &self.settings.lists {
            match list {
                FilterList::File(path) => files.push((path.clone(), convert::trusted(None))),
                FilterList::Url(url) => {
                    let path = cache_path(url);
                    if is_due(&path, self.settings.update_days)
                        && let Err(e) = self.download(url, &path).await
                    {
                        // A list downloaded before is still used.
                        if path.exists() {
                            eprintln!("uberweb: adblock: can't update {url}: {e}");
                        } else {
                            problems.push(format!("Can't download {url}: {e}"));
                        }
                    }
                    files.push((path, convert::trusted(Some(url))));
                }
            }
        }
        let extension = self.extension.is_some();
        if extension && let Err(e) = self.update_ubo().await {
            if ubo_dir().exists() {
                eprintln!("uberweb: adblock: can't update uBlock Origin's resources: {e}");
            } else {
                problems.push(format!("Can't get uBlock Origin's scriptlets: {e}"));
            }
        }

        let settings = self.settings_hash();
        let allow = self.settings.allow.clone();
        let loaded = self.loaded.get();
        let (more_problems, compiled) =
            gio_blocking(move || compile_lists(&files, &allow, extension, settings, loaded)).await;
        problems.extend(more_problems);

        if let Some(Compiled { rules, parts }) = compiled {
            match self.compile(parts).await {
                Ok(filters) => {
                    let parts = filters.len();
                    self.apply(filters, rules);
                    if let Some(context) = &self.extension {
                        context.send_message_to_all_extensions(&webkit6::UserMessage::new(
                            RELOAD_MESSAGE,
                            None,
                        ));
                    }
                    let stamp = Stamp {
                        settings,
                        rules,
                        parts,
                    };
                    if let Err(e) = stamp.write() {
                        eprintln!(
                            "uberweb: adblock: can't save {}: {e}",
                            Stamp::path().display()
                        );
                    }
                }
                Err(e) => problems.push(e),
            }
        }

        if *self.reported.borrow() != problems {
            for problem in &problems {
                eprintln!("uberweb: adblock: {problem}");
                self.toasts
                    .add_toast(adw::Toast::new(&format!("Ad blocking: {problem}")));
            }
            self.reported.replace(problems);
        }
        self.updating.set(false);
    }

    /// Downloads and unpacks uBO's latest release if the one there is
    /// `update-days` old and a newer one is out.
    async fn update_ubo(&self) -> Result<(), String> {
        let version_path = ubo_version_path();
        if ubo_dir().exists() && !is_due(&version_path, self.settings.update_days) {
            return Ok(());
        }
        #[derive(serde::Deserialize)]
        struct Release {
            tag_name: String,
        }
        let release: Release = serde_json::from_slice(&self.fetch(UBO_RELEASE).await?)
            .map_err(|e| format!("unexpected answer from {UBO_RELEASE}: {e}"))?;
        let current = std::fs::read_to_string(&version_path).unwrap_or_default();
        if current.trim() != release.tag_name || !ubo_dir().exists() {
            let source = self
                .fetch(&format!("{UBO_SOURCE}{}", release.tag_name))
                .await?;
            gio_blocking(move || resources::unpack(&source, &ubo_dir())).await?;
        }
        // Written even when unchanged, to wait `update-days` again.
        write_whole(&version_path, release.tag_name.as_bytes())
    }

    async fn fetch(&self, url: &str) -> Result<glib::Bytes, String> {
        let message = soup::Message::new("GET", url).map_err(|e| e.to_string())?;
        let body = self
            .http
            .send_and_read_future(&message, glib::Priority::LOW)
            .await
            .map_err(|e| e.to_string())?;
        if message.status() != soup::Status::Ok {
            return Err(format!(
                "HTTP {} {}",
                message.status_code(),
                message.reason_phrase().unwrap_or_default()
            ));
        }
        Ok(body)
    }

    async fn download(&self, url: &str, path: &Path) -> Result<(), String> {
        let body = self.fetch(url).await?;
        write_whole(path, &body)
    }
}

/// Reads the lists in `files` and uBO's resources, and if they changed since
/// the `loaded` rules, makes the content-blocker rules and, with the
/// `extension`, saves the engine and resources for it. Returns problems to
/// report, and the rules if there are new ones.
fn compile_lists(
    files: &[(PathBuf, bool)],
    allow: &[String],
    extension: bool,
    settings: u64,
    loaded: Option<u64>,
) -> (Vec<String>, Option<Compiled>) {
    let mut problems = Vec::new();
    let lists: Vec<convert::List> = files
        .iter()
        .filter_map(|(path, trusted)| match std::fs::read_to_string(path) {
            Ok(text) => Some(convert::List {
                text,
                trusted: *trusted,
            }),
            // A download that failed; reported already.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && path.starts_with(dir()) => None,
            Err(e) => {
                problems.push(format!("Can't read {}: {e}", path.display()));
                None
            }
        })
        .collect();
    if lists.is_empty() {
        return (problems, None);
    }
    let resources = if extension && ubo_dir().exists() {
        resources::assemble(&ubo_dir()).unwrap_or_else(|e| {
            problems.push(e);
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let resources = serde_json::to_vec(&resources).expect("resources serialize");
    let texts: Vec<&str> = lists.iter().map(|l| l.text.as_str()).collect();
    let rules = hash((settings, &texts, &resources));
    if loaded == Some(rules) {
        return (problems, None);
    }

    if extension {
        let saved = write_whole(&engine_path(), &convert::engine(&lists))
            .and_then(|()| write_whole(&resources_path(), &resources));
        if let Err(e) = saved {
            problems.push(e);
        }
    }
    match convert::content_blocker(&lists, allow, !extension) {
        Ok(parts) => (problems, Some(Compiled { rules, parts })),
        Err(e) => {
            problems.push(e);
            (problems, None)
        }
    }
}

/// Runs `f` on a worker thread.
async fn gio_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    webkit6::gio::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

/// Where the list from `url` is cached.
fn cache_path(url: &str) -> PathBuf {
    dir().join("lists").join(format!("{:016x}.txt", hash(url)))
}

/// Whether the list cached at `path` is missing or `days` old.
fn is_due(path: &Path, days: u32) -> bool {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok());
    age.is_none_or(|age| age >= Duration::from_secs(u64::from(days) * 24 * 60 * 60))
}
