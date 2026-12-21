//! uberweb: a minimal WebKitGTK browser driven by one declarative config.

mod adblock;
mod address;
mod bitwarden;
mod browser;
mod completion;
mod config;
mod history;
mod web;

use std::path::PathBuf;
use std::rc::Rc;

use webkit6::{gio, glib, prelude::*};

const USAGE: &str = "usage: uberweb [--config <path>] [<url>...]";

fn main() -> glib::ExitCode {
    let (config_path, inputs) = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("uberweb: {message}\n{USAGE}");
            return glib::ExitCode::FAILURE;
        }
    };

    // Needed before loading the config, which validates key bindings with GTK.
    if let Err(e) = adw::init() {
        eprintln!("uberweb: {e}");
        return glib::ExitCode::FAILURE;
    }
    let config = match config::load(config_path.as_deref()) {
        Ok(config) => Rc::new(config),
        Err(message) => {
            eprintln!("uberweb: {message}");
            return glib::ExitCode::FAILURE;
        }
    };
    let inputs = if inputs.is_empty() {
        vec![config.homepage.clone()]
    } else {
        inputs
    };

    // NON_UNIQUE: every launch opens its own window instead of handing its
    // URLs to an already running instance.
    let app = adw::Application::builder()
        .application_id("dev.uberweb.Uberweb")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| browser::open(app, config.clone(), &inputs));

    // The arguments are handled above; don't let GApplication parse them.
    app.run_with_args::<&str>(&[])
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
