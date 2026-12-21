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
                let Some(path) = download.destination().map(PathBuf::from) else {
                    return;
                };
                let toast = adw::Toast::builder()
                    .title(format!("Downloaded {}", file_name(&path)))
                    .use_markup(false)
                    .button_label("Open")
                    .build();
                let window = near
                    .as_ref()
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
                toasts::show(near.as_ref(), toast);
            }
        });
        download.connect_failed(move |_, error| {
            if !error.matches(webkit6::DownloadError::CancelledByUser) {
                toasts::say(near.as_ref(), &format!("Download failed: {error}"));
            }
        });
    });
}

/// `folder/name`, or `folder/name (2).ext` and so on if that exists.
fn unique_path(folder: &Path, suggested: &str) -> PathBuf {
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

fn file_name(path: &Path) -> String {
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

    /// Remembers an answer, and saves it unless kept in memory.
    fn set(&self, host: &str, permission: Permission, allow: bool) -> std::io::Result<()> {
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

/// Answers a permission request from the config, then from earlier answers,
/// or asks if neither says. Returns whether the request was handled;
/// unhandled kinds of requests get WebKit's default answer.
pub fn decide_permission(
    config: &Config,
    answers: &Rc<Answers>,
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
    let decided: Vec<_> = wanted
        .iter()
        .map(|p| {
            config
                .permissions
                .get(&host)
                .and_then(|site| site.get(p))
                .copied()
                .or_else(|| answers.get(&host, *p))
        })
        .collect();

    if decided.contains(&Some(false)) {
        request.deny();
    } else if decided.iter().all(|a| *a == Some(true)) {
        request.allow();
    } else {
        let unanswered = wanted
            .iter()
            .zip(&decided)
            .filter(|(_, a)| a.is_none())
            .map(|(p, _)| *p)
            .collect();
        ask(answers, view, host, &wanted, unanswered, request);
    }
    true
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
    view: &webkit6::WebView,
    host: String,
    wanted: &[Permission],
    unanswered: Vec<Permission>,
    request: &webkit6::PermissionRequest,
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
    let request = request.clone();
    let answers = answers.clone();
    let near = view.clone().upcast::<gtk::Widget>();
    dialog.connect_response(None, move |_, response| {
        let allow = response == "allow";
        if allow {
            request.allow();
        } else {
            request.deny();
        }
        if host.is_empty() {
            return;
        }
        for permission in &unanswered {
            if let Err(e) = answers.set(&host, *permission, allow) {
                toasts::say(
                    Some(&near),
                    &format!("Can't save the answer, so it lasts until uberweb closes: {e}"),
                );
                break;
            }
        }
    });
    dialog.present(Some(view));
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
