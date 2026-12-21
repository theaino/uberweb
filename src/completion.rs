//! Address bar suggestions from history, shown in a popover under the entry.
//! Up and Down select a suggestion, Enter or a click opens it, Escape hides
//! the list.
//!
//! With autofill, typing at the end of the entry completes it with the rest of
//! the best suggestion's address, selected so typing on replaces it and
//! Backspace drops it. While the entry shows it, Enter opens that page.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use webkit6::{gdk, glib, gtk, gtk::pango, prelude::*};

use crate::history::{self, History};

const LIMIT: usize = 8;

pub struct Completion {
    entry: gtk::Entry,
    popover: gtk::Popover,
    list: gtk::ListBox,
    /// The URIs of the rows in `list`, in order.
    uris: RefCell<Vec<String>>,
    /// The entry's text as last typed, without autofill.
    typed: RefCell<String>,
    /// Whether the entry shows the first suggestion autofilled.
    filled: Cell<bool>,
    /// Set while the entry's text is changed here, not by typing.
    editing: Cell<bool>,
}

impl Completion {
    /// Attaches suggestions to `entry`, autofilling it if `autofill`. `open`
    /// is called with the URI of a clicked suggestion.
    pub fn attach(
        entry: &gtk::Entry,
        history: Rc<RefCell<History>>,
        autofill: bool,
        open: impl Fn(&str) + 'static,
    ) -> Rc<Completion> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .can_focus(false)
            .build();
        let popover = gtk::Popover::builder()
            // No scrolled window: there are at most LIMIT rows, and the
            // popover then shrinks with the list.
            .child(&list)
            // Not modal, so typing goes on in the entry while it is shown.
            .autohide(false)
            .has_arrow(false)
            .can_focus(false)
            .position(gtk::PositionType::Bottom)
            .halign(gtk::Align::Start)
            .build();
        // Sidebar style highlights the selected row.
        list.add_css_class("navigation-sidebar");
        popover.set_parent(entry);

        let completion = Rc::new(Completion {
            entry: entry.clone(),
            popover,
            list,
            uris: RefCell::default(),
            typed: RefCell::default(),
            filled: Cell::default(),
            editing: Cell::default(),
        });

        entry.connect_changed({
            let completion = completion.clone();
            move |entry| {
                // Text set by the browser while the entry isn't focused (the
                // current page's address) isn't a query.
                if completion.editing.get() {
                    return;
                }
                let text = entry.text();
                // Deleting from the end, which includes Backspace on the
                // autofilled part, shouldn't complete it again.
                let deleted = completion.typed.borrow().starts_with(text.as_str());
                *completion.typed.borrow_mut() = text.to_string();
                if !entry.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN) {
                    return;
                }
                completion.update(&history.borrow(), &text);
                if autofill && !deleted {
                    // When idle, so the cursor has moved past the new text.
                    let completion = Rc::downgrade(&completion);
                    glib::idle_add_local_once(move || {
                        if let Some(completion) = completion.upgrade() {
                            completion.autofill(&text);
                        }
                    });
                }
            }
        });

        let keys = gtk::EventControllerKey::new();
        // Before the entry's own key handling, which would move the cursor.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed({
            let completion = completion.clone();
            move |_, key, _, _| {
                if !completion.popover.is_visible() {
                    return glib::Propagation::Proceed;
                }
                match key {
                    gdk::Key::Down => completion.move_selection(1),
                    gdk::Key::Up => completion.move_selection(-1),
                    gdk::Key::Escape => {
                        completion.unfill();
                        completion.hide();
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        });
        entry.add_controller(keys);

        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave({
            let completion = completion.clone();
            move |_| completion.hide()
        });
        entry.add_controller(focus);

        completion.list.connect_row_activated({
            let completion = completion.clone();
            move |_, row| {
                let uri = completion.uris.borrow()[row.index() as usize].clone();
                completion.hide();
                open(&uri);
            }
        });

        completion
    }

    /// The URI of the selected suggestion, if any.
    pub fn selected(&self) -> Option<String> {
        let row = self
            .list
            .selected_row()
            .filter(|_| self.popover.is_visible())?;
        self.uris.borrow().get(row.index() as usize).cloned()
    }

    pub fn hide(&self) {
        self.popover.popdown();
        self.list.unselect_all();
        self.filled.set(false);
    }

    /// Completes `typed` with the rest of the first suggestion's address and
    /// selects that suggestion, if the entry still holds `typed` with the
    /// cursor at its end.
    fn autofill(&self, typed: &str) {
        let entry = &self.entry;
        let end = typed.chars().count() as i32;
        if !self.popover.is_visible()
            || entry.text() != typed
            || entry.position() != end
            || entry.selection_bounds().is_some()
        {
            return;
        }
        let uris = self.uris.borrow();
        let Some(rest) = uris.first().and_then(|uri| history::autofill(uri, typed)) else {
            return;
        };
        self.editing.set(true);
        entry.insert_text(rest, &mut end.clone());
        entry.select_region(end, -1);
        self.editing.set(false);
        self.list.select_row(self.list.row_at_index(0).as_ref());
        self.filled.set(true);
    }

    /// Takes the autofilled part out of the entry again.
    fn unfill(&self) {
        if self.filled.replace(false) {
            self.editing.set(true);
            self.entry.set_text(&self.typed.borrow());
            self.entry.set_position(-1);
            self.editing.set(false);
        }
    }

    fn update(&self, history: &History, query: &str) {
        self.filled.set(false);
        let matches = history.search(query, LIMIT);
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        if matches.is_empty() {
            self.uris.borrow_mut().clear();
            self.popover.popdown();
            return;
        }
        for m in &matches {
            let title = if m.title.is_empty() { &m.uri } else { &m.title };
            let rows = gtk::Box::new(gtk::Orientation::Vertical, 2);
            rows.append(&label(title, pango::EllipsizeMode::End));
            let uri = label(&m.uri, pango::EllipsizeMode::Middle);
            uri.add_css_class("dim-label");
            uri.add_css_class("caption");
            rows.append(&uri);
            self.list.append(
                &gtk::ListBoxRow::builder()
                    .child(&rows)
                    .focusable(false)
                    .build(),
            );
        }
        *self.uris.borrow_mut() = matches.into_iter().map(|m| m.uri).collect();
        self.popover.set_size_request(self.entry.width(), -1);
        self.popover.popup();
        // Re-measure, so the popover shrinks when there are fewer rows.
        self.popover.present();
    }

    fn move_selection(&self, by: i32) {
        let count = self.uris.borrow().len() as i32;
        let index = match self.list.selected_row() {
            Some(row) => row.index() + by,
            None if by > 0 => 0,
            None => count - 1,
        };
        match self.list.row_at_index(index) {
            Some(row) if (0..count).contains(&index) => self.list.select_row(Some(&row)),
            _ => self.list.unselect_all(),
        }
    }
}

fn label(text: &str, ellipsize: pango::EllipsizeMode) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(ellipsize)
        .max_width_chars(1)
        .hexpand(true)
        .build()
}
