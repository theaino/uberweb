//! Fills logins and 2FA codes from Bitwarden, through bw, the official
//! Bitwarden CLI.
//!
//! The vault is unlocked on the first fill. uberweb runs `bw serve` on a
//! socket only the user can reach, asks for the master password and has the
//! server unlock the vault, which then stays unlocked until uberweb quits,
//! when the server stops. If bw isn't logged in, `bw login` is run first,
//! asking for the email too, and for codes when Bitwarden wants them. A
//! session key in `BW_SESSION`, as `bw unlock` prints it for shells, unlocks
//! the server when it is valid.
//!
//! Once unlocked, the logins' names, usernames and URIs (no passwords) are
//! kept in memory, so hints and matching ask bw nothing; passwords and codes
//! are asked from the server for each fill, which takes milliseconds rather
//! than the second a bw process takes to start.
//!
//! A login is offered on a page when one of its URIs has the page's scheme
//! and host, or a parent domain of it: `https://example.com` is offered on
//! `https://login.example.com`, not on `http://example.com`. URIs without a
//! scheme are taken as https. When no login is offered, filling asks for
//! any login and adds the page's site to that entry's URIs in Bitwarden.
//! Logins are filled into the top frame only.

use std::cell::{Cell, RefCell};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::rc::Rc;

use adw::prelude::*;
use serde::Deserialize;
use serde::de::IgnoredAny;
use webkit6::prelude::WebViewExt;
use webkit6::{gio, glib, gtk};

use crate::config::Config;
use crate::toasts;

const FILL_JS: &str = include_str!("fill.js");
/// The script world fill.js runs in, apart from the page's scripts.
const WORLD: &str = "uberweb-bitwarden";
/// The environment variable the master password is handed to bw in, so it
/// isn't in bw's arguments, which other processes can read.
const PASSWORD_ENV: &str = "UBERWEB_BW_PASSWORD";

/// What to fill.
#[derive(Clone, Copy, PartialEq)]
pub enum Fill {
    /// Username and password.
    Login,
    /// The current 2FA code.
    Totp,
}

/// What uberweb keeps of a login: no secrets.
#[derive(Clone, Debug, PartialEq)]
struct Login {
    id: String,
    name: String,
    user: Option<String>,
    uris: Vec<String>,
    /// Whether it has a 2FA secret.
    totp: bool,
}

/// An item of `bw list items`. Only logins (`type` 1) have `login`.
#[derive(Deserialize)]
struct Item {
    id: String,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: u8,
    login: Option<ItemLogin>,
}

/// Leaves the password out, and reads only whether there is a 2FA secret.
#[derive(Deserialize)]
struct ItemLogin {
    username: Option<String>,
    totp: Option<IgnoredAny>,
    uris: Option<Vec<ItemUri>>,
}

#[derive(Deserialize)]
struct ItemUri {
    uri: Option<String>,
}

/// The prompt `bw login` asks for two-step login codes at.
const CODE_PROMPT: &str = "Two-step login code:";
/// The prompt `bw login` asks for the code emailed to confirm a new device
/// at. There's no option to give it: it can only be answered.
const DEVICE_PROMPT: &str = "New device verification required";
/// The prompt `bw login` asks which two-step login method to use at, when
/// the account has several. A list, answered by `--method` instead.
const METHOD_PROMPT: &str = "Two-step login method:";

/// How a `bw login` ended.
enum LoginEnd {
    /// Logged in, with this session key.
    Session(String),
    /// A question was cancelled.
    Cancelled,
    /// It needs `--method`.
    Method,
    /// Failed, with bw's message.
    Failed(String),
}

/// The Bitwarden vault, shared by all windows. Its toasts are shown in the
/// window of the tab they're about, or else the one used last.
pub struct Vault {
    enabled: bool,
    hint: bool,
    command: String,
    /// The account to log in to; asked when `None`.
    email: Option<String>,
    /// The server to log in to; bw's when `None`.
    server: Option<String>,
    /// The `fill-login` and `fill-totp` keys, as hints name them.
    login_keys: Option<String>,
    totp_keys: Option<String>,
    /// The running `bw serve`.
    bw_server: RefCell<Option<Server>>,
    /// Servers started, to give each its own socket.
    servers_started: Cell<u32>,
    /// The vault's logins, while it is unlocked.
    logins: RefCell<Option<Vec<Login>>>,
    /// Whether a fill is running, so the keys don't start a second.
    busy: Cell<bool>,
    /// Whether a sync is running.
    syncing: Cell<bool>,
    /// The picker's "add the site" switch starts on.
    add_site: bool,
    /// The hint on screen, replaced by the next one.
    hint_toast: RefCell<Option<adw::Toast>>,
}

impl Vault {
    pub fn new(config: &Config) -> Rc<Self> {
        let keys = |action: &str| {
            config
                .keys
                .iter()
                .find(|(name, _)| *name == action)
                .and_then(|(_, accels)| accels.first())
                .and_then(gtk::accelerator_parse)
                .map(|(key, mods)| gtk::accelerator_get_label(key, mods).to_string())
        };
        let vault = Rc::new(Self {
            enabled: config.bitwarden.enabled,
            hint: config.bitwarden.hint,
            command: config.bitwarden.command.clone(),
            email: config.bitwarden.email.clone(),
            server: config.bitwarden.server.clone(),
            login_keys: keys("fill-login"),
            totp_keys: keys("fill-totp"),
            bw_server: RefCell::new(None),
            servers_started: Cell::new(0),
            logins: RefCell::new(None),
            busy: Cell::new(false),
            syncing: Cell::new(false),
            add_site: config.bitwarden.add_site,
            hint_toast: RefCell::new(None),
        });
        if vault.enabled && config.bitwarden.sync_minutes > 0 {
            let weak = Rc::downgrade(&vault);
            glib::timeout_add_seconds_local(config.bitwarden.sync_minutes * 60, move || {
                let Some(vault) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                // Only while unlocked: never asks for the master password.
                if vault.logins.borrow().is_some() {
                    vault.spawn_sync(None);
                }
                glib::ControlFlow::Continue
            });
        }
        // With a session from the environment, hints work from the start.
        if vault.enabled && std::env::var_os("BW_SESSION").is_some_and(|s| !s.is_empty()) {
            let vault = vault.clone();
            glib::spawn_future_local(async move {
                let unlocked = async {
                    vault.start_server(None)?;
                    vault.ready().await?;
                    if vault.status().await? == "unlocked" {
                        vault.start_session().await?;
                    }
                    Ok::<_, String>(())
                };
                if let Err(e) = unlocked.await {
                    vault.toast(None::<&gtk::Widget>, &format!("Bitwarden: {e}"));
                }
            });
        }
        vault
    }

    /// Fills `what` into `view`'s page from the login for its site, asking
    /// which when there are several, or none. Problems are told in a toast.
    pub fn fill(self: &Rc<Self>, view: &webkit6::WebView, what: Fill) {
        if self.busy.replace(true) {
            return;
        }
        let vault = self.clone();
        let view = view.clone();
        glib::spawn_future_local(async move {
            let result = vault.run_fill(&view, what).await;
            vault.busy.set(false);
            if let Err(e) = result {
                vault.toast(Some(&view), &format!("Bitwarden: {e}"));
            }
        });
    }

    /// Syncs the vault with the server, unlocking it first, and tells when
    /// it's done.
    pub fn sync(self: &Rc<Self>, parent: &impl IsA<gtk::Widget>) {
        if !self.enabled || self.busy.get() || self.syncing.get() {
            return;
        }
        let vault = self.clone();
        let parent = parent.clone().upcast::<gtk::Widget>();
        glib::spawn_future_local(async move {
            vault.busy.set(true);
            let unlocked = vault.unlock(&parent).await;
            vault.busy.set(false);
            match unlocked {
                Ok(true) => vault.spawn_sync(Some(parent)),
                Ok(false) => {}
                Err(e) => vault.toast(Some(&parent), &format!("Bitwarden: {e}")),
            }
        });
    }

    /// Syncs the vault in the background. With `tell`, says so in its
    /// window when done. Failures are always told.
    fn spawn_sync(self: &Rc<Self>, tell: Option<gtk::Widget>) {
        if self.syncing.replace(true) {
            return;
        }
        let vault = self.clone();
        glib::spawn_future_local(async move {
            let synced = match vault.request("POST", "/sync", None).await {
                Ok(_) => vault.load().await,
                Err(e) => Err(e),
            };
            vault.syncing.set(false);
            match synced {
                Ok(()) => {
                    if let Some(near) = &tell {
                        vault.toast(Some(near), "Bitwarden is synced");
                    }
                }
                Err(e) => vault.toast(tell.as_ref(), &format!("Bitwarden: can't sync: {e}")),
            }
        });
    }

    /// Tells, in a toast, that `view`'s page has a login form or a 2FA
    /// code field Bitwarden can fill. Says nothing while the vault is
    /// locked, so loading a page never asks for the master password.
    pub fn hint(self: &Rc<Self>, view: &webkit6::WebView) {
        if !self.enabled || !self.hint {
            return;
        }
        let Some(page) = page_uri(view) else {
            return;
        };
        let (logins, codes) = match self.logins.borrow().as_ref() {
            Some(logins) => {
                let offers = || logins.iter().filter(|l| offered(l, &page));
                (offers().count(), offers().filter(|l| l.totp).count())
            }
            None => return,
        };
        if logins == 0 {
            return;
        }
        let vault = self.clone();
        let view = view.clone();
        glib::spawn_future_local(async move {
            let args = glib::VariantDict::new(None);
            args.insert("op", "probe");
            let found = view
                .call_async_javascript_function_future(
                    FILL_JS,
                    Some(&args.end()),
                    Some(WORLD),
                    None,
                )
                .await
                .map(|found| found.to_str())
                .unwrap_or_default();
            if !page_uri(&view).is_some_and(|now| same_site(&now, &page)) {
                return;
            }
            match found.as_str() {
                "password" => vault.show_hint(&view, &page, Fill::Login, logins),
                "code" if codes > 0 => vault.show_hint(&view, &page, Fill::Totp, codes),
                _ => {}
            }
        });
    }

    fn show_hint(&self, view: &webkit6::WebView, page: &glib::Uri, what: Fill, count: usize) {
        let host = page.host().unwrap_or_default();
        let (thing, keys, action) = match what {
            Fill::Login => ("login", &self.login_keys, "win.fill-login"),
            Fill::Totp => ("2FA code", &self.totp_keys, "win.fill-totp"),
        };
        let has = if count == 1 {
            format!("Bitwarden has a {thing} for {host}")
        } else {
            format!("Bitwarden has {count} {thing}s for {host}")
        };
        let title = match keys {
            Some(keys) => format!("{has}: {keys} fills it"),
            None => has,
        };
        let toast = adw::Toast::builder()
            .title(title)
            .use_markup(false)
            .button_label("Fill")
            .action_name(action)
            .build();
        if let Some(old) = self.hint_toast.replace(Some(toast.clone())) {
            old.dismiss();
        }
        toasts::show(Some(view.upcast_ref()), toast);
    }

    fn toast(&self, near: Option<&impl IsA<gtk::Widget>>, message: &str) {
        toasts::say(near.map(|w| w.upcast_ref()), message);
    }

    async fn run_fill(self: &Rc<Self>, view: &webkit6::WebView, what: Fill) -> Result<(), String> {
        let page = page_uri(view).ok_or("this page has no site to fill a login for")?;
        if !self.unlock(view).await? {
            return Ok(());
        }
        let usable = |l: &Login| what == Fill::Login || l.totp;
        let logins: Vec<Login> = self
            .logins
            .borrow()
            .iter()
            .flatten()
            .filter(|l| usable(l))
            .cloned()
            .collect();
        let mut offers: Vec<Login> = logins
            .iter()
            .filter(|l| offered(l, &page))
            .cloned()
            .collect();
        let host = page.host().unwrap_or_default();
        let (login, assign) = match offers.len() {
            0 if logins.is_empty() => {
                return Err(match what {
                    Fill::Login => "the vault has no logins".to_owned(),
                    Fill::Totp => "no login in the vault has a 2FA code".to_owned(),
                });
            }
            0 => {
                let body = format!("Bitwarden has no login for {host}.");
                let add_site = (site(&page), self.add_site);
                match choose(
                    view,
                    "Fill Which Login?",
                    Some(&body),
                    logins,
                    Some(add_site),
                )
                .await
                {
                    Some(picked) => picked,
                    None => return Ok(()),
                }
            }
            1 => (offers.remove(0), false),
            _ => match choose(view, "Fill Which Login?", None, offers, None).await {
                Some(picked) => picked,
                None => return Ok(()),
            },
        };

        let args = glib::VariantDict::new(None);
        let mut item = None;
        let mut code = String::new();
        match what {
            Fill::Login => {
                let value = self.get_item(&login.id).await?;
                let field =
                    |name: &str| value["login"][name].as_str().unwrap_or_default().to_owned();
                args.insert("op", "login");
                args.insert("username", field("username"));
                args.insert("password", field("password"));
                item = Some(value);
            }
            Fill::Totp => {
                let totp = self
                    .request("GET", &format!("/object/totp/{}", login.id), None)
                    .await?;
                code = totp["data"].as_str().unwrap_or_default().trim().to_owned();
                args.insert("op", "totp");
                args.insert("code", &code);
            }
        }

        // The dialogs may have taken a while: fill only if the tab is still
        // on the same site.
        if !page_uri(view).is_some_and(|now| same_site(&now, &page)) {
            return Err("the page changed before the login could be filled".to_owned());
        }
        let filled = view
            .call_async_javascript_function_future(FILL_JS, Some(&args.end()), Some(WORLD), None)
            .await
            .map_err(|e| format!("can't fill the page: {e}"))?
            .to_str();
        let no_field = filled.is_empty();
        if no_field && what == Fill::Totp {
            // For code fields the page doesn't let fill.js find, like ones
            // in frames.
            view.clipboard().set_text(&code);
            self.toast(Some(view), "No field for the 2FA code; copied it");
        }

        if assign {
            let item = match item {
                Some(item) => item,
                None => self.get_item(&login.id).await?,
            };
            let site = site(&page);
            self.assign(&login.id, item, &site).await?;
            self.toast(
                Some(view),
                &format!("Added {site} to “{}” in Bitwarden", login.name),
            );
        }
        if no_field && what == Fill::Login {
            return Err("no login form on this page".to_owned());
        }
        Ok(())
    }

    /// Unlocks the vault if it is locked, asking for the master password,
    /// and logs in first if bw isn't. False if that was cancelled.
    async fn unlock(self: &Rc<Self>, parent: &impl IsA<gtk::Widget>) -> Result<bool, String> {
        if self.logins.borrow().is_some() {
            return Ok(true);
        }
        if self.bw_server.borrow().is_none() {
            self.start_server(None)?;
        }
        self.ready().await?;
        match self.status().await?.as_str() {
            "unlocked" => {
                self.start_session().await?;
                return Ok(true);
            }
            "unauthenticated" => return self.login(parent).await,
            _ => {}
        }
        let mut problem = None;
        loop {
            let body = problem.as_deref().unwrap_or("Enter your master password.");
            let password_field = Field::secret("Master Password");
            let Some([password]) =
                ask(parent, "Unlock Bitwarden", body, "Unlock", [password_field]).await
            else {
                return Ok(false);
            };
            let body = serde_json::json!({ "password": password });
            match self.request("POST", "/unlock", Some(&body)).await {
                Ok(_) => break,
                Err(e) => problem = Some(e),
            }
        }
        self.start_session().await?;
        Ok(true)
    }

    /// Logs bw in, asking for the email and master password, and the codes
    /// Bitwarden wants. False if that was cancelled.
    async fn login(self: &Rc<Self>, parent: &impl IsA<gtk::Widget>) -> Result<bool, String> {
        // bw only takes a server while logged out.
        if let Some(server) = &self.server {
            self.bw(&["config", "server", server]).await?;
        }
        let mut email = self.email.clone().unwrap_or_default();
        let mut method = None;
        let mut problem = None;
        loop {
            let body = problem.as_deref().unwrap_or(match &self.server {
                Some(_) => "Log in to your Bitwarden server.",
                None => "Log in to your Bitwarden account.",
            });
            let password = if self.email.is_some() {
                let label = format!("Master Password for {email}");
                let fields = [Field::secret(&label)];
                let Some([password]) =
                    ask(parent, "Log In to Bitwarden", body, "Log In", fields).await
                else {
                    return Ok(false);
                };
                password
            } else {
                let fields = [
                    Field::text("Email", &email),
                    Field::secret("Master Password"),
                ];
                let Some([entered, password]) =
                    ask(parent, "Log In to Bitwarden", body, "Log In", fields).await
                else {
                    return Ok(false);
                };
                email = entered.trim().to_owned();
                password
            };
            loop {
                match self.login_once(parent, &email, &password, method).await? {
                    LoginEnd::Session(session) => {
                        // The server can't see the login: start one that
                        // is unlocked with its session.
                        self.start_server(Some(&session))?;
                        self.ready().await?;
                        self.start_session().await?;
                        return Ok(true);
                    }
                    LoginEnd::Cancelled => return Ok(false),
                    LoginEnd::Method => match ask_method(parent).await {
                        Some(chosen) => method = Some(chosen),
                        None => return Ok(false),
                    },
                    LoginEnd::Failed(message) => {
                        problem = Some(message);
                        break;
                    }
                }
            }
        }
    }

    /// Runs `bw login` once, answering its questions for codes with
    /// dialogs. `method` is the two-step login method's number.
    async fn login_once(
        &self,
        parent: &impl IsA<gtk::Widget>,
        email: &str,
        password: &str,
        method: Option<&str>,
    ) -> Result<LoginEnd, String> {
        let command = &self.command;
        let mut args = vec![
            command.as_str(),
            "login",
            email,
            "--passwordenv",
            PASSWORD_ENV,
            "--raw",
        ];
        if let Some(method) = method {
            args.extend(["--method", method]);
        }
        let argv: Vec<&std::ffi::OsStr> = args.into_iter().map(std::ffi::OsStr::new).collect();
        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDIN_PIPE
                | gio::SubprocessFlags::STDOUT_PIPE
                | gio::SubprocessFlags::STDERR_PIPE,
        );
        // Interactive, so bw asks for the codes on stderr, read from stdin.
        launcher.unsetenv("BW_NOINTERACTION");
        launcher.unsetenv("BW_SESSION");
        launcher.setenv(PASSWORD_ENV, password, true);
        let process = launcher
            .spawn(&argv)
            .map_err(|e| format!("can't run {command}: {e}"))?;
        let failed = |e: glib::Error| format!("{command} failed: {e}");
        let (Some(stdin), Some(stdout), Some(stderr)) = (
            process.stdin_pipe(),
            process.stdout_pipe(),
            process.stderr_pipe(),
        ) else {
            return Err(format!("{command} has no pipes"));
        };

        let mut said = String::new();
        let mut answered = Vec::new();
        loop {
            let bytes = stderr
                .read_bytes_future(4096, glib::Priority::DEFAULT)
                .await
                .map_err(failed)?;
            if bytes.is_empty() {
                break;
            }
            said.push_str(&String::from_utf8_lossy(&bytes));
            // Each prompt comes once; it is drawn again as the answer is
            // typed in.
            let Some(prompt) = [METHOD_PROMPT, CODE_PROMPT, DEVICE_PROMPT]
                .into_iter()
                .find(|p| !answered.contains(p) && said.contains(p))
            else {
                continue;
            };
            answered.push(prompt);
            let (heading, body) = match prompt {
                METHOD_PROMPT => {
                    process.force_exit();
                    return Ok(LoginEnd::Method);
                }
                CODE_PROMPT => (
                    "Two-Step Login",
                    "Enter the code from your two-step login method.".to_owned(),
                ),
                _ => (
                    "Verify New Device",
                    format!("Bitwarden emailed a code to {email} to confirm this device."),
                ),
            };
            let Some([code]) = ask(
                parent,
                heading,
                &body,
                "Continue",
                [Field::text("Code", "")],
            )
            .await
            else {
                process.force_exit();
                return Ok(LoginEnd::Cancelled);
            };
            stdin
                .write_all_future(
                    format!("{}\n", code.trim()).into_bytes(),
                    glib::Priority::DEFAULT,
                )
                .await
                .map_err(|(_, e)| failed(e))?;
        }

        let mut session = Vec::new();
        loop {
            let bytes = stdout
                .read_bytes_future(4096, glib::Priority::DEFAULT)
                .await
                .map_err(failed)?;
            if bytes.is_empty() {
                break;
            }
            session.extend_from_slice(&bytes);
        }
        process.wait_future().await.map_err(failed)?;
        let session = String::from_utf8_lossy(&session).trim().to_owned();
        if process.is_successful() && !session.is_empty() {
            return Ok(LoginEnd::Session(session));
        }
        let message = last_line(&said).unwrap_or_else(|| "login failed".to_owned());
        Ok(LoginEnd::Failed(message))
    }

    /// Starts `bw serve`, replacing the running one, with `session` or else
    /// the `BW_SESSION` uberweb has. See [`ready`](Self::ready).
    fn start_server(&self, session: Option<&str>) -> Result<(), String> {
        self.bw_server.replace(None);
        self.logins.replace(None);
        let dir = glib::user_runtime_dir().join("uberweb");
        // Only the user may reach the socket.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .and_then(|()| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)))
            .map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        let number = self.servers_started.get() + 1;
        self.servers_started.set(number);
        let socket = dir.join(format!("bw-{}-{number}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);

        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDIN_PIPE
                | gio::SubprocessFlags::STDOUT_SILENCE
                | gio::SubprocessFlags::STDERR_SILENCE,
        );
        if let Some(session) = session {
            launcher.setenv("BW_SESSION", session, true);
        }
        let socket_uri = format!("unix://{}", socket.display());
        let argv = ["sh", "-c", SERVE_SH, &self.command, &socket_uri];
        let argv: Vec<&std::ffi::OsStr> = argv.into_iter().map(std::ffi::OsStr::new).collect();
        let process = launcher
            .spawn(&argv)
            .map_err(|e| format!("can't run {}: {e}", self.command))?;
        *self.bw_server.borrow_mut() = Some(Server { process, socket });
        Ok(())
    }

    /// Waits for the server to take requests.
    async fn ready(&self) -> Result<(), String> {
        for _ in 0..400 {
            let socket = match self.bw_server.borrow().as_ref() {
                Some(server) => server.socket.clone(),
                None => return Err("bw serve isn't running".to_owned()),
            };
            if socket.exists() {
                return Ok(());
            }
            glib::timeout_future(std::time::Duration::from_millis(25)).await;
        }
        Err(format!("`{} serve` didn't start", self.command))
    }

    /// Loads the logins, then syncs the vault in the background and loads
    /// them again.
    async fn start_session(self: &Rc<Self>) -> Result<(), String> {
        self.load().await?;
        self.spawn_sync(None);
        Ok(())
    }

    async fn load(&self) -> Result<(), String> {
        let list = self.request("GET", "/list/object/items", None).await?;
        *self.logins.borrow_mut() = Some(parse_logins(list["data"].clone())?);
        Ok(())
    }

    /// The vault's state: "unauthenticated", "locked" or "unlocked".
    async fn status(&self) -> Result<String, String> {
        let status = self.request("GET", "/status", None).await?;
        status["template"]["status"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "can't read bw's status".to_owned())
    }

    async fn get_item(&self, id: &str) -> Result<serde_json::Value, String> {
        self.request("GET", &format!("/object/item/{id}"), None)
            .await
    }

    /// Adds `site` to the URIs of `item`, the login `id`, in Bitwarden.
    async fn assign(
        &self,
        id: &str,
        mut item: serde_json::Value,
        site: &str,
    ) -> Result<(), String> {
        add_uri(&mut item, site)?;
        self.request("PUT", &format!("/object/item/{id}"), Some(&item))
            .await?;
        if let Some(login) = self
            .logins
            .borrow_mut()
            .iter_mut()
            .flatten()
            .find(|l| l.id == id)
        {
            login.uris.push(site.to_owned());
        }
        Ok(())
    }

    /// Asks the server `method path` with `body`; the `data` of its answer,
    /// or its message if it fails.
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let socket = match self.bw_server.borrow().as_ref() {
            Some(server) => server.socket.clone(),
            None => return Err("bw serve isn't running".to_owned()),
        };
        let answer = match http(&socket, method, path, body).await {
            Ok(answer) => answer,
            Err(e) => {
                // Gone: start again next time.
                self.bw_server.replace(None);
                self.logins.replace(None);
                return Err(format!("can't reach bw serve: {e}"));
            }
        };
        let mut answer: serde_json::Value =
            serde_json::from_slice(&answer).map_err(|e| format!("can't read bw's answer: {e}"))?;
        if answer["success"].as_bool() == Some(true) {
            return Ok(answer["data"].take());
        }
        let message = answer["message"].as_str().unwrap_or("failed").to_owned();
        // Locked elsewhere, as by `bw lock`: unlock again next time.
        if message.contains("locked") {
            self.logins.replace(None);
        }
        Err(message)
    }

    /// Runs bw with `args` and returns what it printed. Its error message,
    /// if it fails.
    async fn bw(&self, args: &[&str]) -> Result<String, String> {
        let command = &self.command;
        let argv: Vec<&std::ffi::OsStr> = std::iter::once(command.as_str())
            .chain(args.iter().copied())
            .map(std::ffi::OsStr::new)
            .collect();
        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
        );
        launcher.setenv("BW_NOINTERACTION", "true", true);
        let process = launcher
            .spawn(&argv)
            .map_err(|e| format!("can't run {command}: {e}"))?;
        let (stdout, stderr) = process
            .communicate_utf8_future(None)
            .await
            .map_err(|e| format!("{command} failed: {e}"))?;
        let stdout = stdout.map(String::from).unwrap_or_default();
        if process.is_successful() {
            return Ok(stdout);
        }
        let stderr = stderr.map(String::from).unwrap_or_default();
        Err(last_line(&format!("{stdout}\n{stderr}")).unwrap_or_else(|| "failed".to_owned()))
    }
}

/// Runs `bw serve` (`$0`) on the socket `$1` until its stdin closes, as when
/// uberweb quits, however it does.
const SERVE_SH: &str = r#""$0" serve --hostname "$1" </dev/null & read -r _; kill "$!""#;

/// A running `bw serve`.
struct Server {
    /// The shell running it; see [`SERVE_SH`].
    process: gio::Subprocess,
    socket: std::path::PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        // Closing the shell's stdin stops the server.
        if let Some(stdin) = self.process.stdin_pipe() {
            let _ = stdin.close(gio::Cancellable::NONE);
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Makes an HTTP request to the server on `socket`; the body of its answer.
async fn http(
    socket: &std::path::Path,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<Vec<u8>, String> {
    let address = gio::UnixSocketAddress::new(socket);
    let connection = gio::SocketClient::new()
        .connect_future(&address)
        .await
        .map_err(|e| e.to_string())?;
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    // The server takes only its own host.
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:8087\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    connection
        .output_stream()
        .write_all_future(request.into_bytes(), glib::Priority::DEFAULT)
        .await
        .map_err(|(_, e)| e.to_string())?;
    let input = connection.input_stream();
    let mut answer = Vec::new();
    loop {
        let bytes = input
            .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
            .await
            .map_err(|e| e.to_string())?;
        if bytes.is_empty() {
            break;
        }
        answer.extend_from_slice(&bytes);
    }
    http_body(&answer)
}

/// The body of an HTTP answer.
fn http_body(answer: &[u8]) -> Result<Vec<u8>, String> {
    let end = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("incomplete answer")?;
    let head = String::from_utf8_lossy(&answer[..end]).to_ascii_lowercase();
    let mut body = &answer[end + 4..];
    let chunked = head
        .lines()
        .any(|l| l.starts_with("transfer-encoding:") && l.contains("chunked"));
    if !chunked {
        return Ok(body.to_vec());
    }
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunk")?;
        let size = String::from_utf8_lossy(&body[..line_end]);
        let size = size.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| "bad chunk size")?;
        if size == 0 {
            return Ok(out);
        }
        let start = line_end + 2;
        let chunk = body.get(start..start + size).ok_or("short chunk")?;
        out.extend_from_slice(chunk);
        body = body.get(start + size + 2..).ok_or("short chunk")?;
    }
}

/// The logins in a list of items, as bw gives it.
fn parse_logins(items: serde_json::Value) -> Result<Vec<Login>, String> {
    let items: Vec<Item> =
        serde_json::from_value(items).map_err(|e| format!("can't read bw's items: {e}"))?;
    Ok(items
        .into_iter()
        .filter(|item| item.kind == 1)
        .filter_map(|item| {
            let login = item.login?;
            Some(Login {
                id: item.id,
                name: item.name.unwrap_or_default(),
                user: login.username.filter(|u| !u.is_empty()),
                uris: login
                    .uris
                    .into_iter()
                    .flatten()
                    .filter_map(|u| u.uri)
                    .collect(),
                totp: login.totp.is_some(),
            })
        })
        .collect())
}

/// Adds `site` to the URIs of `item`, a `bw get item` login.
fn add_uri(item: &mut serde_json::Value, site: &str) -> Result<(), String> {
    let login = item
        .get_mut("login")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("the entry isn't a login")?;
    let uris = login.entry("uris").or_insert(serde_json::Value::Null);
    if uris.is_null() {
        *uris = serde_json::Value::Array(Vec::new());
    }
    uris.as_array_mut()
        .ok_or("the entry's URIs aren't a list")?
        .push(serde_json::json!({ "match": null, "uri": site }));
    Ok(())
}

/// The view's address, if it has a host logins can be for.
fn page_uri(view: &webkit6::WebView) -> Option<glib::Uri> {
    let uri = glib::Uri::parse(&view.uri()?, glib::UriFlags::NONE).ok()?;
    uri.host().filter(|h| !h.is_empty())?;
    Some(uri)
}

/// `page`'s scheme, host and port, as a login URI: `https://example.com`.
fn site(page: &glib::Uri) -> String {
    let host = page.host().unwrap_or_default().to_lowercase();
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = match page.port() {
        -1 => String::new(),
        port => format!(":{port}"),
    };
    format!("{}://{host}{port}", page.scheme().to_lowercase())
}

/// Whether two pages are on the same site: scheme, host and port.
fn same_site(a: &glib::Uri, b: &glib::Uri) -> bool {
    site(a) == site(b)
}

/// Whether `login` is for `page`'s site; see the module docs.
fn offered(login: &Login, page: &glib::Uri) -> bool {
    login.uris.iter().any(|uri| uri_matches(uri, page))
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

/// Asks which of `logins` to fill; `None` if none was picked. Long lists
/// get a search field. With `add_site`, a switch, on or off at first, asks
/// whether to add the site to the picked login; it's returned with the
/// login.
async fn choose(
    view: &webkit6::WebView,
    heading: &str,
    body: Option<&str>,
    mut logins: Vec<Login>,
    add_site: Option<(String, bool)>,
) -> Option<(Login, bool)> {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    for login in &logins {
        let row = adw::ActionRow::builder()
            .title(login.user.as_deref().unwrap_or("No username"))
            .subtitle(&login.name)
            .title_selectable(false)
            .use_markup(false)
            .activatable(true)
            .build();
        list.append(&row);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(360)
        .child(&list)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search logins")
        .visible(logins.len() > 5)
        .build();
    content.append(&search);
    content.append(&scroll);
    let switch = add_site.map(|(site, on)| {
        let switch = adw::SwitchRow::builder()
            .title(format!("Add {site} to the login"))
            .subtitle("Saved in Bitwarden, so it's offered here next time")
            .use_markup(false)
            .active(on)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        list.append(&switch);
        content.append(&list);
        switch
    });

    let haystacks: Vec<String> = logins
        .iter()
        .map(|l| {
            let user = l.user.as_deref().unwrap_or_default();
            format!("{user}\n{}\n{}", l.name, l.uris.join("\n")).to_lowercase()
        })
        .collect();
    list.set_filter_func({
        let search = search.clone();
        move |row| {
            let query = search.text().to_lowercase();
            let index = usize::try_from(row.index()).unwrap_or_default();
            query
                .split_whitespace()
                .all(|word| haystacks[index].contains(word))
        }
    });
    search.connect_search_changed({
        let list = list.clone();
        move |_| list.invalidate_filter()
    });

    let mut dialog = adw::AlertDialog::builder()
        .heading(heading)
        .extra_child(&content)
        .close_response("cancel");
    if let Some(body) = body {
        dialog = dialog.body(body);
    }
    if search.is_visible() {
        dialog = dialog.focus_widget(&search);
    }
    let dialog = dialog.build();
    dialog.add_response("cancel", "Cancel");
    let picked = Rc::new(Cell::new(None));
    let pick = {
        let picked = picked.clone();
        let dialog = dialog.clone();
        move |row: &gtk::ListBoxRow| {
            picked.set(usize::try_from(row.index()).ok());
            dialog.close();
        }
    };
    list.connect_row_activated({
        let pick = pick.clone();
        move |_, row| pick(row)
    });
    // Enter in the search field picks the first login shown.
    search.connect_activate({
        let list = list.clone();
        move |_| {
            let first = (0..)
                .map_while(|i| list.row_at_index(i))
                .find(|row| row.is_child_visible());
            if let Some(row) = first {
                pick(&row);
            }
        }
    });
    dialog.choose_future(Some(view)).await;
    let add = switch.is_some_and(|s| s.is_active());
    Some((logins.remove(picked.get()?), add))
}

/// The last line of what bw wrote, without its terminal escapes.
fn last_line(text: &str) -> Option<String> {
    let escapes = regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid regex");
    let text = escapes.replace_all(text, "");
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_owned)
}

/// A text field of a dialog [`ask`] shows.
struct Field<'a> {
    label: &'a str,
    text: &'a str,
    secret: bool,
}

impl<'a> Field<'a> {
    fn text(label: &'a str, text: &'a str) -> Self {
        Self {
            label,
            text,
            secret: false,
        }
    }

    fn secret(label: &'a str) -> Self {
        Self {
            label,
            text: "",
            secret: true,
        }
    }
}

/// Asks for `fields` in a dialog; their texts, or `None` if cancelled.
/// Enter goes to the next field, and in the last one, answers.
async fn ask<const N: usize>(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    body: &str,
    answer: &str,
    fields: [Field<'_>; N],
) -> Option<[String; N]> {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let rows: Vec<adw::EntryRow> = fields
        .iter()
        .map(|field| {
            let row: adw::EntryRow = if field.secret {
                adw::PasswordEntryRow::new().upcast()
            } else {
                adw::EntryRow::new()
            };
            row.set_title(field.label);
            row.set_text(field.text);
            list.append(&row);
            row
        })
        .collect();
    // The first field still to fill.
    let first = rows
        .iter()
        .find(|r| r.text().is_empty())
        .unwrap_or(&rows[0]);
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .extra_child(&list)
        .focus_widget(first)
        .close_response("cancel")
        .default_response("answer")
        .build();
    dialog.add_responses(&[("cancel", "Cancel"), ("answer", answer)]);
    dialog.set_response_appearance("answer", adw::ResponseAppearance::Suggested);
    let entered = Rc::new(Cell::new(false));
    for (i, row) in rows.iter().enumerate() {
        let next = rows.get(i + 1).cloned();
        let entered = entered.clone();
        let dialog = dialog.clone();
        row.connect_entry_activated(move |_| match &next {
            Some(next) => {
                next.grab_focus();
            }
            None => {
                entered.set(true);
                dialog.close();
            }
        });
    }
    let response = dialog.choose_future(Some(parent)).await;
    let texts: Vec<String> = rows.iter().map(|r| r.text().to_string()).collect();
    for row in &rows {
        row.set_text("");
    }
    (response == "answer" || entered.get()).then(|| texts.try_into().ok())?
}

/// Asks which two-step login method to use; its `bw login --method`
/// number, or `None` if cancelled.
async fn ask_method(parent: &impl IsA<gtk::Widget>) -> Option<&'static str> {
    let dialog = adw::AlertDialog::builder()
        .heading("Two-Step Login")
        .body("Which two-step login method should be used?")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[
        ("cancel", "Cancel"),
        ("0", "Authenticator App"),
        ("1", "Email"),
        ("3", "YubiKey OTP"),
    ]);
    match dialog.choose_future(Some(parent)).await.as_str() {
        "0" => Some("0"),
        "1" => Some("1"),
        "3" => Some("3"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(text: &str) -> glib::Uri {
        glib::Uri::parse(text, glib::UriFlags::NONE).unwrap()
    }

    fn matches(entry: &str, page: &str) -> bool {
        uri_matches(entry, &uri(page))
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
    fn site_is_scheme_host_and_port() {
        assert_eq!(
            site(&uri("https://Login.Example.com/a?b#c")),
            "https://login.example.com"
        );
        assert_eq!(
            site(&uri("http://localhost:8080/x")),
            "http://localhost:8080"
        );
        assert_eq!(site(&uri("http://[::1]:3000/")), "http://[::1]:3000");
        assert!(matches(
            &site(&uri("http://localhost:8080/x")),
            "http://localhost:8080/y"
        ));
        assert!(same_site(
            &uri("https://a.test/x"),
            &uri("https://A.test/y")
        ));
        assert!(!same_site(&uri("https://a.test/"), &uri("http://a.test/")));
        assert!(!same_site(
            &uri("https://a.test/"),
            &uri("https://b.a.test/")
        ));
    }

    #[test]
    fn reads_bw_items() {
        let logins = parse_logins(serde_json::from_str(
            r#"[{"object":"item","id":"1","name":"Site","type":1,"login":{"username":"me",
                 "password":"pw","totp":"otpauth://x","uris":[{"match":null,"uri":"https://site.test"},
                 {"match":null,"uri":null}]}},
                {"object":"item","id":"2","name":"Card","type":3,"login":null,"card":{}},
                {"object":"item","id":"3","name":null,"type":1,"login":{"username":"",
                 "password":null,"totp":null,"uris":null}}]"#,
        )
        .unwrap())
        .unwrap();
        assert_eq!(
            logins,
            [
                Login {
                    id: "1".to_owned(),
                    name: "Site".to_owned(),
                    user: Some("me".to_owned()),
                    uris: vec!["https://site.test".to_owned()],
                    totp: true,
                },
                Login {
                    id: "3".to_owned(),
                    name: String::new(),
                    user: None,
                    uris: Vec::new(),
                    totp: false,
                },
            ]
        );
        assert!(offered(&logins[0], &uri("https://site.test/")));
        assert!(!offered(&logins[1], &uri("https://site.test/")));
    }

    #[test]
    fn reads_http_bodies() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(http_body(plain).unwrap(), b"{}");
        let chunked = b"HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\n\r\n\
                        4\r\n{\"a\"\r\n3;x=y\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(http_body(chunked).unwrap(), b"{\"a\":1}");
        assert!(http_body(b"HTTP/1.1 200 OK\r\n").is_err());
        assert!(
            http_body(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nab").is_err()
        );
    }

    #[test]
    fn reads_bw_errors() {
        assert_eq!(
            last_line(
                "? Email address: a\x1b[27D\x1b[27C\x1b[2K\x1b[G? Email address: ab\nEmail address is invalid.\n"
            ),
            Some("Email address is invalid.".to_owned())
        );
        assert_eq!(last_line("\x1b[2K\n \n"), None);
    }

    #[test]
    fn adds_uris() {
        let mut item: serde_json::Value = serde_json::from_str(
            r#"{"id":"1","type":1,"login":{"username":"me","password":"pw",
                "uris":[{"match":null,"uri":"https://old.test"}]}}"#,
        )
        .unwrap();
        add_uri(&mut item, "https://new.test").unwrap();
        assert_eq!(item["login"]["password"], "pw");
        assert_eq!(item["login"]["uris"][0]["uri"], "https://old.test");
        assert_eq!(item["login"]["uris"][1]["uri"], "https://new.test");
        assert!(item["login"]["uris"][1]["match"].is_null());

        let mut item = serde_json::json!({ "login": { "uris": null } });
        add_uri(&mut item, "https://new.test").unwrap();
        assert_eq!(item["login"]["uris"][0]["uri"], "https://new.test");
        let mut item = serde_json::json!({ "login": {} });
        add_uri(&mut item, "https://new.test").unwrap();
        assert_eq!(item["login"]["uris"][0]["uri"], "https://new.test");
        assert!(add_uri(&mut serde_json::json!({ "card": {} }), "https://x.test").is_err());
    }
}
