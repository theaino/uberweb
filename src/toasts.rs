//! Toasts for the parts that all windows share: they're shown in the window
//! they concern, or else the one used last.

use adw::prelude::*;
use webkit6::{gio, gtk};

/// Shows `toast` in the window holding `near`, or else in the most recently
/// active window. With no window open, prints its title instead.
pub fn show(near: Option<&gtk::Widget>, toast: adw::Toast) {
    let overlay = near
        .and_then(|w| w.ancestor(adw::ToastOverlay::static_type()))
        .or_else(|| find_overlay(&active_window()?.upcast()))
        .and_downcast::<adw::ToastOverlay>();
    match overlay {
        Some(overlay) => overlay.add_toast(toast),
        None => eprintln!("uberweb: {}", toast.title().unwrap_or_default()),
    }
}

/// Shows a toast with just `message`.
pub fn say(near: Option<&gtk::Widget>, message: &str) {
    show(
        near,
        adw::Toast::builder()
            .title(message)
            .use_markup(false)
            .build(),
    );
}

/// The most recently active window.
pub fn active_window() -> Option<gtk::Window> {
    gio::Application::default()?
        .downcast::<gtk::Application>()
        .ok()?
        .active_window()
}

fn find_overlay(widget: &gtk::Widget) -> Option<gtk::Widget> {
    if widget.is::<adw::ToastOverlay>() {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(found) = find_overlay(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}
