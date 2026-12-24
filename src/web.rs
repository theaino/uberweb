//! Website data, downloads and permission requests: the parts of browsing
//! that aren't about one tab's page.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use webkit6::{CookiePersistentStorage, gio, glib, gtk, prelude::*};

use crate::config::{self, Config, Permission};
use crate::tab::Context;
use crate::toasts;

/// The session that every tab shares: cookies, site storage and cache.
pub fn session(config: &Config) -> webkit6::NetworkSession {
    let session = if config.ephemeral {
        webkit6::NetworkSession::new_ephemeral()
    } else {
        let data = config::data_dir();
        let cache = config::cache_dir();
        webkit6::NetworkSession::new(data.to_str(), cache.to_str())
    };
    if let Some(data) = session.website_data_manager() {
        // Off by default in WebKitGTK.
        data.set_favicons_enabled(true);
    }
    if let Some(cookies) = session.cookie_manager() {
        cookies.set_accept_policy(config.cookies);
        if !config.ephemeral {
            let path = config::data_dir().join("cookies.sqlite");
            cookies
                .set_persistent_storage(&path.to_string_lossy(), CookiePersistentStorage::Sqlite);
        }
    }
    session
}

/// WebKit settings shared by every tab.
pub fn settings() -> webkit6::Settings {
    let settings = webkit6::Settings::new();
    // Off by default in WebKitGTK; needed for video calls.
    settings.set_enable_media_stream(true);
    settings.set_enable_webrtc(true);
    // The Web Inspector: the `devtools` action, and Inspect Element in the
    // context menu.
    settings.set_enable_developer_extras(true);
    settings
}

/// Saves downloads to the configured folder and reports them in toasts, in
/// the window of the tab that started them.
pub fn handle_downloads(session: &webkit6::NetworkSession, folder: PathBuf) {
    session.connect_download_started(move |_, download| {
        // Downloads started by the session itself have no view.
        let near = download.web_view().map(|v| v.upcast::<gtk::Widget>());
        download.connect_decide_destination({
            let folder = folder.clone();
            let near = near.clone();
            move |download, suggested| {
                if let Err(e) = std::fs::create_dir_all(&folder) {
                    toasts::say(
                        near.as_ref(),
                        &format!("Can't create {}: {e}", folder.display()),
                    );
                    download.cancel();
                    return true;
                }
                let path = unique_path(&folder, suggested);
                download.set_destination(&path.to_string_lossy());
                toasts::say(near.as_ref(), &format!("Downloading {}", file_name(&path)));
                true
            }
        });
        download.connect_finished({
            let near = near.clone();
            move |download| {
                if let Some(path) = download.destination().map(PathBuf::from) {
                    downloaded(near.as_ref(), path);
                }
            }
        });
        download.connect_failed(move |_, error| {
            if !error.matches(webkit6::DownloadError::CancelledByUser) {
                toasts::say(near.as_ref(), &format!("Download failed: {error}"));
            }
        });
    });
}

/// Tells that `path` was downloaded, with a button that opens it, in the
/// window of `near`.
pub fn downloaded(near: Option<&gtk::Widget>, path: PathBuf) {
    let toast = adw::Toast::builder()
        .title(format!("Downloaded {}", file_name(&path)))
        .use_markup(false)
        .button_label("Open")
        .build();
    let window = near
        .and_then(|w| w.root())
        .and_downcast::<gtk::Window>()
        .or_else(toasts::active_window);
    toast.connect_button_clicked(move |_| {
        gtk::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
            window.as_ref(),
            None::<&gio::Cancellable>,
            |_| {},
        );
    });
    toasts::show(near, toast);
}

/// `folder/name`, or `folder/name (2).ext` and so on if that exists.
pub fn unique_path(folder: &Path, suggested: &str) -> PathBuf {
    // Only the last component, so a suggested name can't leave the folder.
    let name = Path::new(suggested)
        .file_name()
        .map_or("download".into(), |n| n.to_string_lossy().into_owned());
    let path = folder.join(&name);
    if !path.exists() {
        return path;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name.as_str(), String::new()),
    };
    (2..)
        .map(|n| folder.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Answers given to permission requests that the config doesn't answer,
/// kept so they are asked once. Stored as a tab-separated text file, one
/// answer per line: `<host>\t<permission>\tallow|deny`. Answers are
/// appended; a later line for the same host and permission wins.
pub struct Answers {
    answers: RefCell<HashMap<(String, Permission), bool>>,
    /// `None` keeps the answers in memory only.
    path: Option<PathBuf>,
}

impl Answers {
    /// Loads the answers at `path`; `None` keeps them in memory. A broken
    /// file is reported and skipped, since it shouldn't stop the browser.
    pub fn open(path: Option<PathBuf>) -> Answers {
        let mut answers = HashMap::new();
        if let Some(path) = &path {
            match std::fs::read_to_string(path) {
                Ok(text) => answers.extend(text.lines().filter_map(parse_answer)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("uberweb: {}: {e}", path.display()),
            }
        }
        Answers {
            answers: RefCell::new(answers),
            path,
        }
    }

    fn get(&self, host: &str, permission: Permission) -> Option<bool> {
        self.answers
            .borrow()
            .get(&(host.to_owned(), permission))
            .copied()
    }

    /// Every answer, by host.
    pub fn list(&self) -> Vec<(String, Permission, bool)> {
        let mut answers: Vec<_> = self
            .answers
            .borrow()
            .iter()
            .map(|((host, permission), allow)| (host.clone(), *permission, *allow))
            .collect();
        answers.sort_by(|a, b| (&a.0, a.1.name()).cmp(&(&b.0, b.1.name())));
        answers
    }

    /// Forgets an answer, so the site asks again.
    pub fn remove(&self, host: &str, permission: Permission) -> std::io::Result<()> {
        self.answers
            .borrow_mut()
            .remove(&(host.to_owned(), permission));
        let Some(path) = &self.path else {
            return Ok(());
        };
        let lines = self.list().into_iter();
        let text: String = lines.map(|(h, p, allow)| format_answer(&h, p, allow)).collect();
        replace_file(path, &text)
    }

    /// Remembers an answer, and saves it unless kept in memory.
    pub fn set(&self, host: &str, permission: Permission, allow: bool) -> std::io::Result<()> {
        self.answers
            .borrow_mut()
            .insert((host.to_owned(), permission), allow);
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(format_answer(host, permission, allow).as_bytes())
    }
}

/// Replaces the file at `path`, whole or not at all.
pub fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path)
}

fn format_answer(host: &str, permission: Permission, allow: bool) -> String {
    let answer = if allow { "allow" } else { "deny" };
    format!("{host}\t{}\t{answer}\n", permission.name())
}

fn parse_answer(line: &str) -> Option<((String, Permission), bool)> {
    let mut fields = line.split('\t');
    let host = fields.next()?;
    let name = fields.next()?;
    let permission = Permission::ALL.iter().find(|(_, n)| *n == name)?.0;
    let allow = match fields.next()? {
        "allow" => true,
        "deny" => false,
        _ => return None,
    };
    (!host.is_empty() && fields.next().is_none()).then(|| ((host.to_owned(), permission), allow))
}

/// Answers a WebKit permission request; see [`decide_permission`]. Returns
/// whether the request was handled; unhandled kinds of requests get
/// WebKit's default answer.
pub fn decide_webkit_permission(
    ctx: &Context,
    view: &webkit6::WebView,
    request: &webkit6::PermissionRequest,
) -> bool {
    let wanted = permissions_for(request);
    if wanted.is_empty() {
        return false;
    }
    let host = view
        .uri()
        .and_then(|uri| glib::Uri::parse(&uri, glib::UriFlags::NONE).ok())
        .and_then(|uri| uri.host())
        .map_or_else(String::new, |h| h.to_string());
    let request = request.clone();
    decide_permission(ctx, view.upcast_ref(), host, wanted, move |allow| {
        if allow {
            request.allow();
        } else {
            request.deny();
        }
    });
    true
}

/// Answers a request of the page at `host`, shown in `near`, for the
/// `wanted` permissions, with `reply(allowed)`: from the config, then from
/// earlier answers, or by asking if neither says.
pub fn decide_permission(
    ctx: &Context,
    near: &gtk::Widget,
    host: String,
    wanted: Vec<Permission>,
    reply: impl FnOnce(bool) + 'static,
) {
    let decided: Vec<_> = wanted
        .iter()
        .map(|p| {
            ctx.config
                .permissions
                .get(&host)
                .and_then(|site| site.get(p))
                .copied()
                .or_else(|| ctx.answers.get(&host, *p))
        })
        .collect();

    if decided.contains(&Some(false)) {
        reply(false);
    } else if decided.iter().all(|a| *a == Some(true)) {
        reply(true);
    } else {
        let unanswered = wanted
            .iter()
            .zip(&decided)
            .filter(|(_, a)| a.is_none())
            .map(|(p, _)| *p)
            .collect();
        ask(&ctx.answers, near, host, &wanted, unanswered, reply);
    }
}

fn permissions_for(request: &webkit6::PermissionRequest) -> Vec<Permission> {
    if let Some(media) = request.downcast_ref::<webkit6::UserMediaPermissionRequest>() {
        let mut wanted = Vec::new();
        if webkit6::functions::user_media_permission_is_for_display_device(media) {
            wanted.push(Permission::Screen);
        } else {
            if media.is_for_video_device() {
                wanted.push(Permission::Camera);
            }
            if media.is_for_audio_device() {
                wanted.push(Permission::Microphone);
            }
        }
        wanted
    } else if request.is::<webkit6::GeolocationPermissionRequest>() {
        vec![Permission::Location]
    } else if request.is::<webkit6::NotificationPermissionRequest>() {
        vec![Permission::Notifications]
    } else {
        Vec::new()
    }
}

/// Asks whether to allow `wanted`, and remembers the answer for the
/// `unanswered` ones.
fn ask(
    answers: &Rc<Answers>,
    near: &gtk::Widget,
    host: String,
    wanted: &[Permission],
    unanswered: Vec<Permission>,
    reply: impl FnOnce(bool) + 'static,
) {
    let what = match wanted {
        [Permission::Screen] => "share your screen".to_owned(),
        [Permission::Location] => "know your location".to_owned(),
        [Permission::Notifications] => "show notifications".to_owned(),
        _ => {
            let names: Vec<_> = wanted.iter().map(|p| p.name()).collect();
            format!("use your {}", names.join(" and "))
        }
    };
    let site = if host.is_empty() { "This page" } else { &host };
    let body = if host.is_empty() {
        "Pages without a host are asked each time."
    } else {
        "Your answer is remembered. The permissions block of the config overrides it."
    };
    let dialog = adw::AlertDialog::builder()
        .heading(format!("Allow {site} to {what}?"))
        .body(body)
        .close_response("deny")
        .default_response("deny")
        .build();
    dialog.add_responses(&[("deny", "Deny"), ("allow", "Allow")]);
    dialog.set_response_appearance("allow", adw::ResponseAppearance::Suggested);
    let answers = answers.clone();
    let reply = std::cell::Cell::new(Some(reply));
    let toast_near = near.clone();
    dialog.connect_response(None, move |_, response| {
        let allow = response == "allow";
        if let Some(reply) = reply.take() {
            reply(allow);
        }
        if host.is_empty() {
            return;
        }
        for permission in &unanswered {
            if let Err(e) = answers.set(&host, *permission, allow) {
                toasts::say(
                    Some(&toast_near),
                    &format!("Can't save the answer, so it lasts until uberweb closes: {e}"),
                );
                break;
            }
        }
    });
    dialog.present(Some(near));
}

/// The style sheet that colors find matches, which find.js adds to the page.
pub fn find_css(colors: &config::FindColors) -> String {
    let rule = |name: &str, c: &config::Colors| {
        format!(
            "::highlight({name}) {{ background-color: {}; color: {}; }}\n",
            c.background, c.text
        )
    };
    rule("uberweb-match", &colors.matches) + &rule("uberweb-current", &colors.current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_paths() {
        let dir = std::env::temp_dir().join(format!("uberweb-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(unique_path(&dir, "a.tar.gz"), dir.join("a.tar.gz"));
        std::fs::write(dir.join("a.tar.gz"), "").unwrap();
        assert_eq!(unique_path(&dir, "a.tar.gz"), dir.join("a.tar (2).gz"));
        std::fs::write(dir.join(".bashrc"), "").unwrap();
        assert_eq!(unique_path(&dir, ".bashrc"), dir.join(".bashrc (2)"));
        assert_eq!(unique_path(&dir, "../../etc/x"), dir.join("x"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn answers() {
        let line = format_answer("a.test", Permission::Camera, true);
        assert_eq!(line, "a.test\tcamera\tallow\n");
        assert_eq!(
            parse_answer(line.trim_end()),
            Some((("a.test".to_owned(), Permission::Camera), true))
        );
        assert_eq!(parse_answer("a.test\tteleport\tallow"), None);
        assert_eq!(parse_answer("a.test\tcamera\tmaybe"), None);
        assert_eq!(parse_answer("\tcamera\tallow"), None);

        // Later answers win, and survive reopening.
        let path = std::env::temp_dir().join(format!("uberweb-answers-{}", std::process::id()));
        let answers = Answers::open(Some(path.clone()));
        answers.set("a.test", Permission::Camera, true).unwrap();
        answers.set("a.test", Permission::Camera, false).unwrap();
        let reopened = Answers::open(Some(path.clone()));
        assert_eq!(reopened.get("a.test", Permission::Camera), Some(false));
        assert_eq!(reopened.get("a.test", Permission::Microphone), None);
        std::fs::remove_file(path).unwrap();
    }
}
