//! Keeps both engines' cookies the same, so a site is logged in to in
//! both.
//!
//! When Chromium starts, its cookies are replaced with WebKit's, the
//! cookies uberweb keeps. From then on each sync compares both engines'
//! cookies with the ones they had in common at the last sync: a cookie
//! that changed in one engine only is copied to the other; one that
//! changed in both is copied from the one that changed it last. Syncs run
//! shortly after WebKit's cookies change or a Chromium page loads, every
//! few seconds while Chromium has pages, before a tab changes engines, and
//! at shutdown.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cef::*;
use webkit6::{gio, glib, soup};

use super::{Complete, oneshot};

/// Which cookie: domain (with a leading dot for a domain cookie), path
/// and name.
type Key = (String, String, String);

/// What both engines can keep of a cookie.
#[derive(Clone, Debug, PartialEq)]
struct Value {
    value: String,
    /// Seconds since 1970; `None` for a session cookie.
    expires: Option<i64>,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SameSite {
    None,
    Lax,
    Strict,
}

/// Seconds between 1601, where CEF's times start, and 1970.
const EPOCH_1601: i64 = 11_644_473_600;

/// How often to sync while Chromium has pages.
const EVERY: Duration = Duration::from_secs(3);
/// How long after a change to sync.
const SOON: Duration = Duration::from_millis(300);

pub struct Sync {
    webkit: Option<webkit6::CookieManager>,
    /// The cookies both engines had at the last sync.
    known: RefCell<HashMap<Key, Value>>,
    /// When the last sync read the cookies, in CEF's time.
    last: Cell<i64>,
    running: Cell<bool>,
    waiting: RefCell<Vec<Complete<()>>>,
    soon: RefCell<Option<glib::SourceId>>,
    timer: RefCell<Option<glib::SourceId>>,
}

impl Sync {
    pub fn new(session: &webkit6::NetworkSession) -> Self {
        let webkit = session.cookie_manager();
        if let Some(manager) = &webkit {
            manager.connect_changed(|_| {
                if let Some(engine) = super::started() {
                    engine.cookies.soon();
                }
            });
        }
        Self {
            webkit,
            known: RefCell::default(),
            last: Cell::new(0),
            running: Cell::new(false),
            waiting: RefCell::default(),
            soon: RefCell::default(),
            timer: RefCell::default(),
        }
    }

    /// Replaces Chromium's cookies with WebKit's, as Chromium starts.
    pub async fn import(&self) {
        let Some(cef) = cookie_manager_get_global_manager(None) else {
            return;
        };
        // A moment at most for each step: the pages waiting for it load
        // once it's done.
        let limit = Duration::from_secs(2);
        let (done, deleted) = Countdown::new(1);
        let mut callback = Deleted::new(done.clone());
        if cef.delete_cookies(None, None, Some(&mut callback)) == 1 {
            drop((callback, done));
            let _ = glib::future_with_timeout(limit, deleted).await;
        }
        let webkit = self.webkit_cookies().await;
        let (done, set) = Countdown::new(webkit.len());
        for (key, (value, _)) in &webkit {
            set_cef(&cef, key, value, Some(&done));
        }
        drop(done);
        let _ = glib::future_with_timeout(limit, set).await;
        self.known.replace(webkit.into_iter().map(|(k, (v, _))| (k, v)).collect());
        self.last.set(cef_now());
        self.start_timer();
    }

    /// Syncs soon, once: after a change.
    pub fn soon(&self) {
        if self.soon.borrow().is_some() {
            return;
        }
        let id = glib::timeout_add_local_once(SOON, || {
            if let Some(engine) = super::started() {
                engine.cookies.soon.take();
                glib::spawn_future_local(async move { engine.cookies.sync().await });
            }
        });
        self.soon.replace(Some(id));
    }

    fn start_timer(&self) {
        if self.timer.borrow().is_some() {
            return;
        }
        let id = glib::timeout_add_local(EVERY, || {
            if let Some(engine) = super::started()
                && super::view::count() > 0
            {
                glib::spawn_future_local(async move { engine.cookies.sync().await });
            }
            glib::ControlFlow::Continue
        });
        self.timer.replace(Some(id));
    }

    /// Makes both engines' cookies the same; see the module.
    pub async fn sync(&self) {
        // One at a time; a sync asked for during one runs after it, to see
        // what changed since.
        while self.running.get() {
            let (done, complete) = oneshot();
            self.waiting.borrow_mut().push(complete);
            done.await;
        }
        self.running.set(true);
        self.run().await;
        self.running.set(false);
        for waiting in self.waiting.take() {
            waiting.complete(());
        }
    }

    async fn run(&self) {
        let Some(cef) = cookie_manager_get_global_manager(None) else {
            return;
        };
        let since = self.last.get();
        let now = cef_now();
        let webkit = self.webkit_cookies().await;
        let chromium = cef_cookies(&cef).await;
        self.last.set(now);

        let mut known = self.known.borrow_mut();
        let keys: Vec<Key> = webkit
            .keys()
            .chain(chromium.keys())
            .chain(known.keys())
            .cloned()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        for key in keys {
            let w = webkit.get(&key).map(|(v, _)| v);
            let c = chromium.get(&key).map(|(v, _)| v);
            let k = known.get(&key);
            let result = if w == c {
                w.cloned()
            } else if c == k {
                // Changed in WebKit.
                apply_cef(&cef, &key, w);
                w.cloned()
            } else if w == k {
                // Changed in Chromium.
                self.apply_webkit(&key, c, webkit.get(&key).map(|(_, cookie)| cookie));
                c.cloned()
            } else {
                // Changed in both: Chromium's wins if it set it since the
                // last sync.
                let chromium_newer = chromium.get(&key).is_some_and(|(_, created)| *created > since);
                if chromium_newer {
                    self.apply_webkit(&key, c, webkit.get(&key).map(|(_, cookie)| cookie));
                    c.cloned()
                } else {
                    apply_cef(&cef, &key, w);
                    w.cloned()
                }
            };
            match result {
                Some(value) => known.insert(key, value),
                None => known.remove(&key),
            };
        }
    }

    async fn webkit_cookies(&self) -> HashMap<Key, (Value, soup::Cookie)> {
        let Some(manager) = &self.webkit else {
            return HashMap::new();
        };
        let cookies = manager.all_cookies_future().await.unwrap_or_default();
        cookies
            .into_iter()
            .filter_map(|mut cookie| {
                let key = (
                    cookie.domain()?.to_string(),
                    cookie.path().map_or_else(|| "/".to_owned(), |p| p.to_string()),
                    cookie.name()?.to_string(),
                );
                let same_site = match cookie.same_site_policy() {
                    soup::SameSitePolicy::Strict => SameSite::Strict,
                    soup::SameSitePolicy::None => SameSite::None,
                    _ => SameSite::Lax,
                };
                let value = Value {
                    value: cookie.value().map(|v| v.to_string()).unwrap_or_default(),
                    expires: cookie.expires().map(|e| e.to_unix()),
                    secure: cookie.is_secure(),
                    http_only: cookie.is_http_only(),
                    same_site,
                };
                Some((key, (value, cookie)))
            })
            .collect()
    }

    fn apply_webkit(&self, key: &Key, value: Option<&Value>, old: Option<&soup::Cookie>) {
        let Some(manager) = &self.webkit else { return };
        let (domain, path, name) = key;
        match value {
            Some(value) => {
                let mut cookie = soup::Cookie::new(name, &value.value, domain, path, -1);
                if let Some(expires) = value.expires
                    && let Ok(date) = glib::DateTime::from_unix_utc(expires)
                {
                    cookie.set_expires(&date);
                }
                cookie.set_secure(value.secure);
                cookie.set_http_only(value.http_only);
                cookie.set_same_site_policy(match value.same_site {
                    SameSite::None => soup::SameSitePolicy::None,
                    SameSite::Lax => soup::SameSitePolicy::Lax,
                    SameSite::Strict => soup::SameSitePolicy::Strict,
                });
                manager.add_cookie(&cookie, None::<&gio::Cancellable>, |_| {});
            }
            None => {
                if let Some(old) = old {
                    manager.delete_cookie(old, None::<&gio::Cancellable>, |_| {});
                }
            }
        }
    }
}

/// Now, in CEF's time: microseconds since 1601.
fn cef_now() -> i64 {
    basetime_now().val
}

/// The address a cookie can be set for.
fn cookie_url(domain: &str, path: &str) -> String {
    format!("https://{}{}", domain.trim_start_matches('.'), path)
}

fn apply_cef(cef: &CookieManager, key: &Key, value: Option<&Value>) {
    match value {
        Some(value) => set_cef(cef, key, value, None),
        None => {
            let (domain, path, name) = key;
            cef.delete_cookies(
                Some(&CefString::from(cookie_url(domain, path).as_str())),
                Some(&CefString::from(name.as_str())),
                None,
            );
        }
    }
}

fn set_cef(cef: &CookieManager, key: &Key, value: &Value, done: Option<&Arc<Countdown>>) {
    let (domain, path, name) = key;
    use sys::cef_cookie_same_site_t as S;
    let cookie = Cookie {
        name: CefString::from(name.as_str()),
        value: CefString::from(value.value.as_str()),
        // Empty for a cookie of its host only.
        domain: if domain.starts_with('.') {
            CefString::from(domain.as_str())
        } else {
            CefString::default()
        },
        path: CefString::from(path.as_str()),
        secure: value.secure as _,
        httponly: value.http_only as _,
        has_expires: value.expires.is_some() as _,
        expires: Basetime {
            val: value.expires.map_or(0, |e| (e + EPOCH_1601) * 1_000_000),
        },
        same_site: CookieSameSite::from(match value.same_site {
            SameSite::None => S::CEF_COOKIE_SAME_SITE_NO_RESTRICTION,
            SameSite::Lax => S::CEF_COOKIE_SAME_SITE_LAX_MODE,
            SameSite::Strict => S::CEF_COOKIE_SAME_SITE_STRICT_MODE,
        }),
        ..Default::default()
    };
    let url = CefString::from(cookie_url(domain, path).as_str());
    let mut callback = done.map(|d| CookieSet::new(d.clone()));
    if cef.set_cookie(Some(&url), Some(&cookie), callback.as_mut()) != 1
        && let Some(done) = done
    {
        done.tick();
    }
}

/// Chromium's cookies, with when each was made.
async fn cef_cookies(cef: &CookieManager) -> HashMap<Key, (Value, i64)> {
    let (collected, complete) = oneshot();
    let collector = Arc::new(Collector {
        cookies: Mutex::default(),
        complete: Mutex::new(Some(complete)),
    });
    let mut visitor = Visitor::new(collector);
    if cef.visit_all_cookies(Some(&mut visitor)) != 1 {
        return HashMap::new();
    }
    // Done once CEF lets go of the visitor, which then completes.
    drop(visitor);
    collected.await
}

/// Collects cookies, and completes when the last visitor holding it goes.
struct Collector {
    cookies: Mutex<Cookies>,
    complete: Mutex<Option<Complete<Cookies>>>,
}

/// CEF's cookies, with when each was created.
type Cookies = HashMap<Key, (Value, i64)>;

impl Drop for Collector {
    fn drop(&mut self) {
        let cookies = std::mem::take(&mut *self.cookies.lock().unwrap());
        if let Some(complete) = self.complete.lock().unwrap().take() {
            complete.complete(cookies);
        }
    }
}

wrap_cookie_visitor! {
    struct Visitor {
        collector: Arc<Collector>,
    }

    impl CookieVisitor {
        fn visit(
            &self,
            cookie: Option<&Cookie>,
            _count: ::std::os::raw::c_int,
            _total: ::std::os::raw::c_int,
            _delete_cookie: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let Some(c) = cookie else { return 1 };
            use sys::cef_cookie_same_site_t as S;
            let same_site = match *c.same_site.as_ref() {
                S::CEF_COOKIE_SAME_SITE_NO_RESTRICTION => SameSite::None,
                S::CEF_COOKIE_SAME_SITE_STRICT_MODE => SameSite::Strict,
                _ => SameSite::Lax,
            };
            let key = (c.domain.to_string(), c.path.to_string(), c.name.to_string());
            let value = Value {
                value: c.value.to_string(),
                expires: (c.has_expires == 1).then(|| c.expires.val / 1_000_000 - EPOCH_1601),
                secure: c.secure == 1,
                http_only: c.httponly == 1,
                same_site,
            };
            self.collector.cookies.lock().unwrap().insert(key, (value, c.creation.val));
            1
        }
    }
}

/// Completes once ticked as often as it was made for, or once nothing
/// holds it.
struct Countdown {
    left: Mutex<usize>,
    complete: Mutex<Option<Complete<()>>>,
}

impl Countdown {
    fn new(count: usize) -> (Arc<Self>, super::Oneshot<()>) {
        let (done, complete) = oneshot();
        let countdown = Arc::new(Self {
            left: Mutex::new(count),
            complete: Mutex::new(Some(complete)),
        });
        (countdown, done)
    }

    fn tick(&self) {
        let mut left = self.left.lock().unwrap();
        *left = left.saturating_sub(1);
        if *left == 0
            && let Some(complete) = self.complete.lock().unwrap().take()
        {
            complete.complete(());
        }
    }
}

impl Drop for Countdown {
    fn drop(&mut self) {
        if let Some(complete) = self.complete.lock().unwrap().take() {
            complete.complete(());
        }
    }
}

wrap_set_cookie_callback! {
    struct CookieSet {
        done: Arc<Countdown>,
    }

    impl SetCookieCallback {
        fn on_complete(&self, _success: ::std::os::raw::c_int) {
            self.done.tick();
        }
    }
}

wrap_delete_cookies_callback! {
    struct Deleted {
        done: Arc<Countdown>,
    }

    impl DeleteCookiesCallback {
        fn on_complete(&self, _num_deleted: ::std::os::raw::c_int) {
            self.done.tick();
        }
    }
}
