//! Fills logins and 2FA codes from Bitwarden, through rbw, the unofficial
//! Bitwarden CLI. rbw's agent keeps the vault unlocked and asks for the
//! master password with its pinentry; uberweb only runs `rbw list`, `rbw get`
//! and `rbw code`, and keeps nothing.
//!
//! A login is offered on a page when one of its URIs has the page's scheme
//! and host, or a parent domain of it: `https://example.com` is offered on
//! `https://login.example.com`, not on `http://example.com`. URIs without a
//! scheme are taken as https. Logins are filled into the top frame only.

use adw::prelude::*;
use serde::Deserialize;
use webkit6::prelude::WebViewExt;
use webkit6::{gio, glib, gtk};

use crate::config::Bitwarden;

const FILL_JS: &str = include_str!("fill.js");
/// The script world fill.js runs in, apart from the page's scripts.
const WORLD: &str = "uberweb-bitwarden";

/// What to fill.
#[derive(Clone, Copy, PartialEq)]
pub enum Fill {
    /// Username and password.
    Login,
    /// The current 2FA code.
    Totp,
}

/// An entry of `rbw list --raw`. Only logins have `uris`.
#[derive(Deserialize, Debug)]
struct Entry {
    id: String,
    name: Option<String>,
    user: Option<String>,
    uris: Option<Vec<String>>,
}

/// The parts of `rbw get --raw` that fill a login.
#[derive(Deserialize)]
struct Cipher {
    data: LoginData,
}

#[derive(Deserialize)]
struct LoginData {
    username: Option<String>,
    password: Option<String>,
}

/// Fills `what` into `view`'s page from the login for its site, asking which
/// when there are several. Problems are told in a toast.
pub fn fill(config: &Bitwarden, view: &webkit6::WebView, toasts: &adw::ToastOverlay, what: Fill) {
    let command = config.command.clone();
    let view = view.clone();
    let toasts = toasts.clone();
    glib::spawn_future_local(async move {
        if let Err(e) = run(&command, &view, &toasts, what).await {
            toasts.add_toast(adw::Toast::new(&format!("Bitwarden: {e}")));
        }
    });
}

async fn run(
    command: &str,
    view: &webkit6::WebView,
    toasts: &adw::ToastOverlay,
    what: Fill,
) -> Result<(), String> {
    let page = page_uri(view).ok_or("this page has no site to fill a login for")?;
    let entries: Vec<Entry> = serde_json::from_str(&rbw(command, &["list", "--raw"]).await?)
        .map_err(|e| format!("can't read `rbw list`: {e}"))?;
    let mut logins: Vec<Entry> = entries.into_iter().filter(|e| offered(e, &page)).collect();
    let login = match logins.len() {
        0 => {
            let host = page.host().unwrap_or_default();
            return Err(format!("no login for {host}"));
        }
        1 => logins.remove(0),
        _ => match choose(view, &mut logins).await {
            Some(login) => login,
            None => return Ok(()),
        },
    };

    let args = glib::VariantDict::new(None);
    match what {
        Fill::Login => {
            let json = rbw(command, &["get", "--raw", &login.id]).await?;
            let cipher: Cipher =
                serde_json::from_str(&json).map_err(|e| format!("can't read `rbw get`: {e}"))?;
            args.insert("op", "login");
            args.insert("username", cipher.data.username.unwrap_or_default());
            args.insert("password", cipher.data.password.unwrap_or_default());
        }
        Fill::Totp => {
            let code = rbw(command, &["code", &login.id]).await?;
            args.insert("op", "totp");
            args.insert("code", code.trim());
        }
    }

    // rbw may have taken a while, for the master password: fill only if the
    // tab is still on a site the login is for.
    if !page_uri(view).is_some_and(|page| offered(&login, &page)) {
        return Err("the page changed before the login could be filled".to_owned());
    }
    let filled = view
        .call_async_javascript_function_future(FILL_JS, Some(&args.end()), Some(WORLD), None)
        .await
        .map_err(|e| format!("can't fill the page: {e}"))?
        .to_str();
    if filled.is_empty() {
        match what {
            Fill::Login => return Err("no login form on this page".to_owned()),
            Fill::Totp => {
                // For code fields the page doesn't let fill.js find, like
                // ones in frames.
                let code = args
                    .lookup::<String>("code")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                view.clipboard().set_text(&code);
                toasts.add_toast(adw::Toast::new("No field for the 2FA code; copied it"));
            }
        }
    }
    Ok(())
}

/// The view's address, if it has a host logins can be for.
fn page_uri(view: &webkit6::WebView) -> Option<glib::Uri> {
    let uri = glib::Uri::parse(&view.uri()?, glib::UriFlags::NONE).ok()?;
    uri.host().filter(|h| !h.is_empty())?;
    Some(uri)
}

/// Whether `entry` is a login for `page`'s site; see the module docs.
fn offered(entry: &Entry, page: &glib::Uri) -> bool {
    entry
        .uris
        .iter()
        .flatten()
        .any(|uri| uri_matches(uri, page))
}

fn uri_matches(entry_uri: &str, page: &glib::Uri) -> bool {
    let entry_uri = if entry_uri.contains("://") {
        entry_uri.to_owned()
    } else {
        format!("https://{entry_uri}")
    };
    let Ok(entry) = glib::Uri::parse(&entry_uri, glib::UriFlags::NONE) else {
        return false;
    };
    let ascii =
        |host: Option<glib::GString>| glib::hostname_to_ascii(&host?).map(|h| h.to_lowercase());
    let (Some(entry_host), Some(page_host)) = (ascii(entry.host()), ascii(page.host())) else {
        return false;
    };
    let entry_host = entry_host.strip_prefix("www.").unwrap_or(&entry_host);
    !entry_host.is_empty()
        && entry.scheme().eq_ignore_ascii_case(&page.scheme())
        && (entry.port() == -1 || entry.port() == page.port())
        && (page_host == entry_host
            || page_host
                .strip_suffix(entry_host)
                .is_some_and(|rest| rest.ends_with('.')))
}

/// Asks which of several logins to fill; `None` if none was picked.
async fn choose(view: &webkit6::WebView, logins: &mut Vec<Entry>) -> Option<Entry> {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    for login in logins.iter() {
        let row = adw::ActionRow::builder()
            .title(login.user.as_deref().unwrap_or("No username"))
            .subtitle(login.name.as_deref().unwrap_or_default())
            .title_selectable(false)
            .use_markup(false)
            .activatable(true)
            .build();
        list.append(&row);
    }
    let dialog = adw::AlertDialog::builder()
        .heading("Fill Which Login?")
        .extra_child(&list)
        .close_response("cancel")
        .build();
    dialog.add_response("cancel", "Cancel");
    let picked = std::rc::Rc::new(std::cell::Cell::new(None));
    list.connect_row_activated({
        let picked = picked.clone();
        let dialog = dialog.clone();
        move |_, row| {
            picked.set(usize::try_from(row.index()).ok());
            dialog.close();
        }
    });
    dialog.choose_future(Some(view)).await;
    Some(logins.remove(picked.get()?))
}

/// Runs rbw with `args` and returns what it printed. Its error message, if
/// it fails.
async fn rbw(command: &str, args: &[&str]) -> Result<String, String> {
    let argv: Vec<&std::ffi::OsStr> = std::iter::once(command)
        .chain(args.iter().copied())
        .map(std::ffi::OsStr::new)
        .collect();
    let process = gio::Subprocess::newv(
        &argv,
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    )
    .map_err(|e| format!("can't run {command}: {e}"))?;
    let (stdout, stderr) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|e| format!("{command} failed: {e}"))?;
    if process.is_successful() {
        Ok(stdout.map(String::from).unwrap_or_default())
    } else {
        let stderr = stderr.unwrap_or_default();
        let message = stderr.trim().lines().last().unwrap_or("failed");
        Err(message.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(entry: &str, page: &str) -> bool {
        uri_matches(
            entry,
            &glib::Uri::parse(page, glib::UriFlags::NONE).unwrap(),
        )
    }

    #[test]
    fn matches_site_and_subdomains() {
        assert!(matches("https://example.com", "https://example.com/login"));
        assert!(matches("https://example.com/x", "https://a.b.example.com/"));
        assert!(matches("https://www.example.com", "https://example.com/"));
        assert!(matches("https://Example.COM", "https://example.com/"));
        assert!(matches("example.com", "https://example.com/"));
        assert!(matches("http://localhost:8080", "http://localhost:8080/"));
        assert!(!matches("https://example.com", "https://badexample.com/"));
        assert!(!matches(
            "https://example.com",
            "https://example.com.evil.test/"
        ));
        assert!(!matches(
            "https://login.example.com",
            "https://example.com/"
        ));
        assert!(!matches("https://example.com", "http://example.com/"));
        assert!(!matches("example.com", "http://example.com/"));
        assert!(!matches("http://localhost:8080", "http://localhost:9090/"));
        assert!(!matches("androidapp://com.example", "https://example.com/"));
        assert!(!matches("", "https://example.com/"));
    }

    #[test]
    fn reads_rbw_output() {
        let entries: Vec<Entry> = serde_json::from_str(
            r#"[{"id":"1","name":"Site","user":"me","folder":null,
                 "uris":["https://site.test"],"type":"Login"},
                {"id":"2","name":"Card","user":null,"folder":null,"uris":null,"type":"Card"}]"#,
        )
        .unwrap();
        let page = glib::Uri::parse("https://site.test/", glib::UriFlags::NONE).unwrap();
        assert!(offered(&entries[0], &page));
        assert!(!offered(&entries[1], &page));
        let cipher: Cipher = serde_json::from_str(
            r#"{"id":"1","folder":null,"name":"Site","data":{"username":"me","password":"pw",
                "totp":null,"uris":[{"uri":"https://site.test","match_type":null}]},
                "fields":[],"notes":null,"history":[]}"#,
        )
        .unwrap();
        assert_eq!(cipher.data.username.as_deref(), Some("me"));
        assert_eq!(cipher.data.password.as_deref(), Some("pw"));
    }
}
