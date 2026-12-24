//! Clearing what Chromium keeps in its profile. While Chromium runs, it is
//! asked to; while it doesn't, its files are deleted.
//!
//! Cookies aren't cleared here: they are the same in both engines (see
//! [`super::cookies`]), so clearing WebKit's and syncing does it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cef::*;
use webkit6::{gio, glib};

use super::{Complete, Lazy, oneshot, started, when_ready};
use crate::config;
use crate::tab::Context;

/// Where sites' data is in the profile.
const SITE_DATA: &[&str] = &[
    "Local Storage",
    "Session Storage",
    "IndexedDB",
    "Service Worker",
    "WebStorage",
    "File System",
    "blob_storage",
    "shared_proto_db",
    "CdmStorage.db",
    "CdmStorage.db-journal",
    "Cookies",
    "Cookies-journal",
];
const CACHE: &[&str] = &["Cache", "Code Cache"];
/// Chromium's own notes of the pages visited. uberweb has its own history
/// and turns Chromium's off, but it was on once.
const HISTORY: &[&str] = &[
    "History",
    "History-journal",
    "Favicons",
    "Favicons-journal",
    "Top Sites",
    "Top Sites-journal",
    "Visited Links",
    "Network Action Predictor",
    "Network Action Predictor-journal",
];

/// How long Chromium may take to clear something.
const LIMIT: Duration = Duration::from_secs(10);

thread_local! {
    /// How many of this module's browsers are open.
    static OPEN: Cell<usize> = const { Cell::new(0) };
    /// The calls waiting for their result, by message id.
    static CALLS: RefCell<HashMap<i32, Complete<Result<(), String>>>> = RefCell::default();
    static NEXT_CALL: Cell<i32> = const { Cell::new(1) };
}

/// Browsers to wait for at shutdown.
pub fn open_browsers() -> usize {
    OPEN.with(Cell::get)
}

/// The profile's folder, unless uberweb keeps nothing: Chromium's is in
/// memory then.
fn profile(ephemeral: bool) -> Option<PathBuf> {
    (!ephemeral).then(|| config::data_dir().join("chromium/Default"))
}

fn delete(profile: &Path, names: &[&str]) -> Result<(), String> {
    for name in names {
        let path = profile.join(name);
        let deleted = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = deleted
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("can't delete {}: {e}", path.display()));
        }
    }
    Ok(())
}

/// Deletes the profile's notes of visited pages. Not while Chromium runs.
pub fn forget_history(profile: &Path) {
    if let Err(e) = delete(profile, HISTORY) {
        eprintln!("uberweb: Chromium's history: {e}");
    }
}

/// Bytes in the folder or file `path`.
fn size(path: &Path) -> u64 {
    let Ok(info) = path.symlink_metadata() else { return 0 };
    if !info.is_dir() {
        return info.len();
    }
    std::fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| size(&e.path())).sum())
        .unwrap_or(0)
}

impl Lazy {
    /// Bytes in Chromium's cache.
    pub async fn cache_size(&self) -> u64 {
        let Some(profile) = profile(self.config.ephemeral) else {
            return 0;
        };
        gio::spawn_blocking(move || CACHE.iter().map(|name| size(&profile.join(name))).sum())
            .await
            .unwrap_or(0)
    }

    pub async fn clear_cache(&self) -> Result<(), String> {
        if started().is_some() {
            ready().await;
            return browse(vec![("Network.clearBrowserCache", None)]).await;
        }
        self.delete(CACHE).await
    }

    /// Deletes Chromium's notes of visited pages, if it isn't running: as
    /// it runs it has none.
    pub fn clear_history(&self) {
        if started().is_none()
            && let Some(profile) = profile(self.config.ephemeral)
        {
            forget_history(&profile);
        }
    }

    /// Makes both engines' cookies the same, if both run.
    pub async fn sync_all_cookies(&self) {
        if started().is_some() {
            ready().await;
            self.sync_cookies(config::Engine::WebKit).await;
        }
    }

    /// Clears all sites' data. As it runs, Chromium only clears sites given
    /// by their origin: the ones found in the profile, and `known`.
    pub async fn clear_sites(&self, known: Vec<String>) -> Result<(), String> {
        if started().is_some() {
            ready().await;
            let mut origins = self.origins().await;
            origins.extend(known);
            return browse(clear_calls(origins)).await;
        }
        self.delete(SITE_DATA).await
    }

    /// Clears the data of `site` and its subdomains: of its origins found in
    /// the profile, and `known`. Starts Chromium if it has data to clear.
    pub async fn clear_site(
        &self,
        ctx: &Context,
        site: &str,
        known: Vec<String>,
    ) -> Result<(), String> {
        let mut origins = self.origins().await;
        origins.retain(|o| config::host_matches(origin_host(o), site));
        if started().is_none() && (origins.is_empty() || !self.start(ctx)) {
            return Ok(());
        }
        ready().await;
        origins.extend(known);
        browse(clear_calls(origins)).await
    }

    /// The origins that have, or had, data in the profile.
    async fn origins(&self) -> BTreeSet<String> {
        let Some(profile) = profile(self.config.ephemeral) else {
            return BTreeSet::new();
        };
        gio::spawn_blocking(move || {
            let mut found = BTreeSet::new();
            // Databases, which have the addresses in their keys.
            for dir in ["Local Storage/leveldb", "Service Worker/Database", "WebStorage"] {
                for file in files(&profile.join(dir)) {
                    if let Ok(bytes) = std::fs::read(file) {
                        found.extend(find_origins(&bytes));
                    }
                }
            }
            // Folders like https_a.test_0.indexeddb.leveldb.
            for entry in std::fs::read_dir(profile.join("IndexedDB")).into_iter().flatten().flatten() {
                found.extend(entry.file_name().to_str().and_then(folder_origin));
            }
            found
        })
        .await
        .unwrap_or_default()
    }

    async fn delete(&self, names: &'static [&'static str]) -> Result<(), String> {
        let Some(profile) = profile(self.config.ephemeral) else {
            return Ok(());
        };
        gio::spawn_blocking(move || delete(&profile, names))
            .await
            .unwrap_or_else(|_| Err("it was interrupted".to_owned()))
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| p.is_file()).collect()
}

/// The http(s) origins in `bytes`.
fn find_origins(bytes: &[u8]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for scheme in ["https://", "http://"] {
        for start in memchr_all(bytes, scheme.as_bytes()) {
            let rest = &bytes[start + scheme.len()..];
            let end = rest
                .iter()
                .position(|b| !(b.is_ascii_alphanumeric() || b".-:".contains(b)))
                .unwrap_or(rest.len());
            if let Ok(host) = std::str::from_utf8(&rest[..end])
                && !host.is_empty()
            {
                found.insert(format!("{scheme}{host}"));
            }
        }
    }
    found
}

fn memchr_all<'a>(bytes: &'a [u8], text: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    bytes
        .windows(text.len())
        .enumerate()
        .filter(move |(_, w)| *w == text)
        .map(|(i, _)| i)
}

/// The origin an IndexedDB folder is for: `https_a.test_0.indexeddb.leveldb`
/// is for `https://a.test`.
fn folder_origin(name: &str) -> Option<String> {
    let (scheme, rest) = name.split_once('_')?;
    let (host, rest) = rest.split_once('_')?;
    let port = rest.split_once('.')?.0;
    matches!(scheme, "http" | "https").then(|| match port {
        "0" => format!("{scheme}://{host}"),
        port => format!("{scheme}://{host}:{port}"),
    })
}

/// The host of an origin like `https://a.test:8000`.
fn origin_host(origin: &str) -> &str {
    let host = origin.split_once("://").map_or(origin, |(_, host)| host);
    host.split_once(':').map_or(host, |(host, _)| host)
}

/// A developer tools method, with its string parameters.
type Call = (&'static str, Option<Vec<(&'static str, String)>>);

fn clear_calls(origins: BTreeSet<String>) -> Vec<Call> {
    origins
        .into_iter()
        .map(|origin| {
            let params = vec![("origin", origin), ("storageTypes", "all".to_owned())];
            ("Storage.clearDataForOrigin", Some(params))
        })
        .collect()
}

/// Waits until Chromium, once started, can make browsers.
async fn ready() {
    let (ready, complete) = oneshot();
    when_ready(move || complete.complete(()));
    let _ = glib::future_with_timeout(LIMIT, ready).await;
}

/// Makes `calls` in a browser of their own, that isn't shown.
async fn browse(calls: Vec<Call>) -> Result<(), String> {
    let window = WindowInfo::default().set_as_windowless(0);
    let browser = browser_host_create_browser_sync(
        Some(&window),
        Some(&mut Hidden::new()),
        Some(&CefString::from("about:blank")),
        Some(&BrowserSettings::default()),
        None,
        None,
    )
    .ok_or("Chromium couldn't do it")?;
    let host = browser.host().ok_or("Chromium couldn't do it")?;
    // Told as long as this is kept.
    let _observer = host.add_dev_tools_message_observer(Some(&mut Results::new()));
    let mut result = Ok(());
    for (method, params) in calls {
        let id = NEXT_CALL.with(|n| n.replace(n.get() + 1));
        let (done, complete) = oneshot();
        CALLS.with(|c| c.borrow_mut().insert(id, complete));
        let mut dictionary = params.and_then(|params| {
            let dictionary = dictionary_value_create()?;
            for (key, value) in params {
                dictionary.set_string(
                    Some(&CefString::from(key)),
                    Some(&CefString::from(value.as_str())),
                );
            }
            Some(dictionary)
        });
        host.execute_dev_tools_method(id, Some(&CefString::from(method)), dictionary.as_mut());
        let done = glib::future_with_timeout(LIMIT, done)
            .await
            .unwrap_or_else(|_| Err("Chromium didn't answer".to_owned()));
        CALLS.with(|c| c.borrow_mut().remove(&id));
        result = result.and(done);
    }
    host.close_browser(1);
    result
}

wrap_client! {
    struct Hidden;

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(HiddenRender::new())
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(HiddenLifeSpan::new())
        }
    }
}

wrap_render_handler! {
    struct HiddenRender;

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect { x: 0, y: 0, width: 1, height: 1 };
            }
        }
    }
}

wrap_life_span_handler! {
    struct HiddenLifeSpan;

    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            OPEN.with(|o| o.set(o.get() + 1));
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            OPEN.with(|o| o.set(o.get() - 1));
        }
    }
}

wrap_dev_tools_message_observer! {
    struct Results;

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            if let Some(call) = CALLS.with(|c| c.borrow_mut().remove(&message_id)) {
                call.complete(if success == 1 {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(result.unwrap_or_default()).into_owned())
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_origins() {
        let bytes = b"\x01META:https://a.test\x05_http://b.test:8000\0\x01key https://";
        let found: Vec<_> = find_origins(bytes).into_iter().collect();
        assert_eq!(found, ["http://b.test:8000", "https://a.test"]);
        assert_eq!(origin_host(&found[0]), "b.test");
    }

    #[test]
    fn reads_folders() {
        let origin = |name| folder_origin(name);
        assert_eq!(origin("https_a.test_0.indexeddb.leveldb").as_deref(), Some("https://a.test"));
        assert_eq!(origin("http_a.test_8000.indexeddb.blob").as_deref(), Some("http://a.test:8000"));
        assert_eq!(origin("LOCK"), None);
    }
}
