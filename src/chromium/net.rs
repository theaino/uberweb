//! Ad blocking of Chromium's requests, with the engine uberweb builds from
//! the filter lists: as the WebKit extension blocks WebKit's. Requests are
//! checked on CEF's IO thread, which loads the engine for itself.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use cef::*;

use super::string;
use crate::config::Adblock;

/// Bumped when uberweb rebuilds the engine, which the IO thread then loads
/// again.
static GENERATION: AtomicU64 = AtomicU64::new(1);
static BLOCK: AtomicBool = AtomicBool::new(false);
/// Hosts whose pages, and their subdomains', are left alone.
static ALLOW: OnceLock<Vec<String>> = OnceLock::new();

thread_local! {
    static ENGINE: RefCell<(u64, Option<adblock::Engine>)> = const { RefCell::new((0, None)) };
}

/// Sets up blocking for `settings`, as Chromium starts.
pub fn configure(settings: &Adblock) {
    BLOCK.store(crate::adblock::enabled(settings), Ordering::Relaxed);
    let _ = ALLOW.set(settings.allow.clone());
    crate::adblock::connect_reload(|| {
        GENERATION.fetch_add(1, Ordering::Relaxed);
        super::renderer::reload();
    });
}

/// For requests of no tab, like service workers'; tabs' own go through
/// [`blocker`], which their request handler calls.
pub fn handler() -> RequestContextHandler {
    Requests::new()
}

/// What blocks or changes `request`, if anything does.
pub fn blocker(
    request: Option<&mut Request>,
    is_download: bool,
    initiator: Option<&CefString>,
) -> Option<ResourceRequestHandler> {
    if is_download {
        return None;
    }
    let action = check(request?, &super::opt_string(initiator))?;
    Some(Blocker::new(Arc::new(action)))
}

fn allowed(url: &str) -> bool {
    let Some(host) = url::host(url) else { return false };
    ALLOW.get().is_some_and(|allow| {
        allow.iter().any(|a| {
            host == *a || host.strip_suffix(a.as_str()).is_some_and(|rest| rest.ends_with('.'))
        })
    })
}

/// What to do with a request.
enum Action {
    Block,
    /// Load this address instead: with tracking parameters removed.
    Rewrite(String),
    /// Answer with one of uBO's harmless stand-ins.
    Serve { mime: String, data: Vec<u8> },
}

fn check(request: &Request, initiator: &str) -> Option<Action> {
    if !BLOCK.load(Ordering::Relaxed) {
        return None;
    }
    let url = string(&request.url());
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    use sys::cef_resource_type_t as R;
    let kind = match *request.resource_type().as_ref() {
        R::RT_MAIN_FRAME => "document",
        R::RT_SUB_FRAME => "sub_frame",
        R::RT_STYLESHEET => "stylesheet",
        R::RT_SCRIPT | R::RT_WORKER | R::RT_SHARED_WORKER | R::RT_SERVICE_WORKER => "script",
        R::RT_IMAGE | R::RT_FAVICON => "image",
        R::RT_FONT_RESOURCE => "font",
        R::RT_OBJECT | R::RT_PLUGIN_RESOURCE => "object",
        R::RT_MEDIA => "media",
        R::RT_XHR => "xmlhttprequest",
        R::RT_PING => "ping",
        R::RT_CSP_REPORT => "csp_report",
        _ => "other",
    };
    // A page's own load comes from where it is going.
    let source = if kind == "document" || initiator.is_empty() || initiator == "null" {
        url.clone()
    } else {
        initiator.to_owned()
    };
    if allowed(&source) {
        return None;
    }
    let method = string(&request.method()).to_lowercase();
    let adblock_request = adblock::request::Request::new(&url, &source, kind, &method).ok()?;
    let generation = GENERATION.load(Ordering::Relaxed);
    ENGINE.with(|engine| {
        let mut engine = engine.borrow_mut();
        if engine.0 != generation {
            *engine = (generation, load_engine());
        }
        let result = engine.1.as_ref()?.check_network_request(&adblock_request);
        if result.should_block() {
            Some(match result.redirect.as_deref().and_then(stand_in) {
                Some((mime, data)) => Action::Serve { mime, data },
                None => Action::Block,
            })
        } else {
            result.rewritten_url.map(Action::Rewrite)
        }
    })
}

/// The engine and uBO's resources, as uberweb saved them.
fn load_engine() -> Option<adblock::Engine> {
    let bytes = std::fs::read(crate::adblock::engine_path()).ok()?;
    let mut engine = adblock::Engine::default();
    engine.deserialize(&bytes).ok()?;
    if let Ok(resources) = std::fs::read(crate::adblock::resources_path())
        && let Ok(resources) = serde_json::from_slice::<Vec<adblock::resources::Resource>>(&resources)
    {
        engine.use_resources(resources);
    }
    Some(engine)
}

/// A stand-in's type and content, from the `data:` address the engine
/// redirects to.
fn stand_in(redirect: &str) -> Option<(String, Vec<u8>)> {
    let rest = redirect.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let (mime, base64) = match meta.strip_suffix(";base64") {
        Some(mime) => (mime, true),
        None => (meta, false),
    };
    let data = if base64 {
        base64::engine::general_purpose::STANDARD.decode(data).ok()?
    } else {
        data.as_bytes().to_vec()
    };
    Some((mime.to_owned(), data))
}

wrap_request_context_handler! {
    struct Requests;

    impl RequestContextHandler {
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
            blocker(request, is_download != 0, request_initiator)
        }
    }
}

wrap_resource_request_handler! {
    struct Blocker {
        action: Arc<Action>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            use sys::cef_return_value_t as V;
            match &*self.action {
                Action::Block => ReturnValue::from(V::RV_CANCEL),
                Action::Rewrite(url) => {
                    if let Some(request) = request {
                        request.set_url(Some(&CefString::from(url.as_str())));
                    }
                    ReturnValue::from(V::RV_CONTINUE)
                }
                Action::Serve { .. } => ReturnValue::from(V::RV_CONTINUE),
            }
        }

        fn resource_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            match &*self.action {
                Action::Serve { mime, data } => Some(StandIn::new(
                    Arc::new((mime.clone(), data.clone())),
                    Arc::new(Mutex::new(0)),
                )),
                _ => None,
            }
        }
    }
}

wrap_resource_handler! {
    struct StandIn {
        content: Arc<(String, Vec<u8>)>,
        offset: Arc<Mutex<usize>>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut Request>,
            handle_request: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            if let Some(handle) = handle_request {
                *handle = 1;
            }
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            let (mime, data) = &*self.content;
            if let Some(response) = response {
                response.set_status(200);
                response.set_status_text(Some(&CefString::from("OK")));
                response.set_mime_type(Some(&CefString::from(mime.as_str())));
                response.set_header_by_name(
                    Some(&CefString::from("Access-Control-Allow-Origin")),
                    Some(&CefString::from("*")),
                    1,
                );
            }
            if let Some(length) = response_length {
                *length = data.len() as i64;
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: ::std::os::raw::c_int,
            bytes_read: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> ::std::os::raw::c_int {
            let data = &self.content.1;
            let mut offset = self.offset.lock().unwrap();
            let n = (data.len() - *offset).min(bytes_to_read.max(0) as usize);
            if let Some(read) = bytes_read {
                *read = n as _;
            }
            if n == 0 {
                return 0;
            }
            // SAFETY: CEF gives a buffer of `bytes_to_read` bytes.
            unsafe { std::ptr::copy_nonoverlapping(data[*offset..].as_ptr(), data_out, n) };
            *offset += n;
            1
        }

        fn cancel(&self) {}
    }
}

mod url {
    /// The lowercase host of `url`, without parsing it in full: this runs
    /// for every request.
    pub fn host(url: &str) -> Option<String> {
        let rest = url.split_once("://")?.1;
        let authority = rest.split(['/', '?', '#']).next()?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = if host.starts_with('[') {
            host.split_inclusive(']').next()?
        } else {
            host.split(':').next()?
        };
        Some(host.to_ascii_lowercase()).filter(|h| !h.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_ins() {
        assert_eq!(
            stand_in("data:text/javascript;base64,KGZ1bmN0aW9uKCl7fSkoKQ=="),
            Some(("text/javascript".to_owned(), b"(function(){})()".to_vec()))
        );
        assert_eq!(stand_in("data:text/plain,"), Some(("text/plain".to_owned(), Vec::new())));
        assert_eq!(stand_in("https://example.com"), None);
    }

    #[test]
    fn hosts() {
        assert_eq!(url::host("https://User@WWW.Example.com:8080/a?b").as_deref(), Some("www.example.com"));
        assert_eq!(url::host("http://[::1]:80/").as_deref(), Some("[::1]"));
        assert_eq!(url::host("about:blank"), None);
    }
}
