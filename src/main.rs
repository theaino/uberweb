//! uberweb: a minimal browser, with WebKit and Chromium, driven by one
//! declarative config.

mod adblock;
mod address;
mod bitwarden;
mod browser;
mod chromium;
mod completion;
mod config;
mod files;
mod history;
mod storage;
mod tab;
mod toasts;
mod web;
mod webkit;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use webkit6::{gio, glib, prelude::*};

use browser::Shared;

const USAGE: &str = "usage: uberweb [--config <path>] [<url>...]";

fn main() -> glib::ExitCode {
    // Chromium's page, GPU and other processes are this program too.
    if let Some(code) = chromium::subprocess() {
        return glib::ExitCode::from(code.clamp(0, 255) as u8);
    }

    // Checked here too, so --help and usage errors are answered without
    // reaching a running uberweb.
    let config_given = match parse_args(std::env::args().skip(1)) {
        Ok((config_path, _)) => config_path.is_some(),
        Err(message) => {
            eprintln!("uberweb: {message}\n{USAGE}");
            return glib::ExitCode::FAILURE;
        }
    };

    // One process runs all windows, so they share the session, history and
    // Bitwarden vault. A later launch hands its arguments to it and exits:
    // without URLs it opens a new window, with URLs new tabs in the window
    // used last.
    let app = adw::Application::builder()
        .application_id("dev.uberweb.Uberweb")
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    if let Err(e) = app.register(None::<&gio::Cancellable>) {
        eprintln!("uberweb: {e}");
        return glib::ExitCode::FAILURE;
    }
    if app.is_remote() && config_given {
        eprintln!("uberweb: already running, with the config it started with; --config is ignored");
    }
    if !app.is_remote() {
        quit_on_signals();
    }

    // Set up by the first launch, from its config. Only the first launch
    // gets here in its own process, so it can print its errors itself.
    let shared: RefCell<Option<Rc<Shared>>> = RefCell::default();
    app.connect_command_line(move |app, command_line| {
        let args = command_line
            .arguments()
            .into_iter()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned());
        let (config_path, inputs) = match parse_args(args) {
            Ok(args) => args,
            // Checked by the launch that got them.
            Err(_) => return glib::ExitCode::FAILURE,
        };

        let mut shared = shared.borrow_mut();
        let shared = match &*shared {
            Some(shared) => shared.clone(),
            None => match config::load(config_path.as_deref()) {
                Ok(config) => shared.insert(Shared::new(Rc::new(config))).clone(),
                Err(message) => {
                    eprintln!("uberweb: {message}");
                    return glib::ExitCode::FAILURE;
                }
            },
        };

        if inputs.is_empty() {
            browser::open(app, &shared, &[shared.config().homepage.clone()]);
        } else {
            // Relative paths are the launching shell's, not this process's.
            let cwd = command_line.cwd();
            let inputs: Vec<String> = inputs
                .into_iter()
                .map(|input| from_dir(cwd.as_deref(), input))
                .collect();
            shared.open_tabs(app, &inputs);
        }
        glib::ExitCode::SUCCESS
    });

    let code = app.run();
    chromium::shutdown();
    code
}

/// Quits on SIGTERM, SIGINT and SIGHUP as if the last window closed, so
/// Chromium shuts down: its last cookies are copied to WebKit, and an
/// ephemeral profile is removed.
fn quit_on_signals() {
    // In GLib itself; its binding is a crate of its own (glib-unix).
    unsafe extern "C" {
        fn g_unix_signal_add_full(
            priority: std::ffi::c_int,
            signum: std::ffi::c_int,
            handler: glib::ffi::GSourceFunc,
            user_data: glib::ffi::gpointer,
            notify: glib::ffi::GDestroyNotify,
        ) -> std::ffi::c_uint;
    }
    unsafe extern "C" fn quit(_: glib::ffi::gpointer) -> glib::ffi::gboolean {
        if let Some(app) = gio::Application::default() {
            app.quit();
        }
        glib::ffi::GTRUE
    }
    // The same numbers on every Linux.
    for signal in [15, 2, 1] {
        // SAFETY: GLib runs `quit` on the main loop, with no data to free.
        unsafe {
            g_unix_signal_add_full(
                glib::ffi::G_PRIORITY_DEFAULT,
                signal,
                Some(quit),
                std::ptr::null_mut(),
                None,
            );
        }
    }
}

/// `input` as an absolute path when it names a file in `dir`.
fn from_dir(dir: Option<&Path>, input: String) -> String {
    match dir.map(|d| d.join(&input)) {
        Some(path) if Path::new(&input).is_relative() && path.exists() => {
            path.to_string_lossy().into_owned()
        }
        _ => input,
    }
}

/// Returns the `--config` path and the URLs to open.
fn parse_args(
    mut args: impl Iterator<Item = String>,
) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut config = None;
    let mut inputs = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}\n\nconfig: {}", config::default_path().display());
                std::process::exit(0);
            }
            "--config" => {
                config = Some(args.next().ok_or("--config needs a path")?.into());
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option `{arg}`")),
            _ => inputs.push(arg),
        }
    }
    Ok((config, inputs))
}
