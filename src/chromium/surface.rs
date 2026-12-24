//! The widget a Chromium page is shown in: it draws the frames Chromium
//! paints off-screen, and tells when its size or scale changes.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use webkit6::{gdk, glib, gtk, gtk::graphene, prelude::*};
use gtk::subclass::prelude::*;

/// While the size keeps changing (a bar sliding in, the window's edge being
/// dragged), Chromium is told the new one once it has stayed for this long...
const SETTLED: Duration = Duration::from_millis(60);
/// ...or at the latest this long after the first change it wasn't told.
const LONGEST_UNTOLD: Duration = Duration::from_millis(300);
/// Told a new size, Chromium first paints the page as it was, scaled to fit,
/// and then laid out anew. What it paints for this long isn't shown; the
/// frame from before stays.
const RELAYOUT: Duration = Duration::from_millis(100);

/// x, y, width and height.
type Rect = (i32, i32, i32, i32);

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Surface {
        /// The page, in device pixels.
        pub frame: RefCell<Option<gdk::Texture>>,
        /// An open `<select>`'s list: its texture and where it goes, in
        /// view pixels.
        pub popup: RefCell<Option<(gdk::Texture, Rect)>>,
        /// Where the popup goes, while shown.
        pub popup_rect: Cell<Option<Rect>>,
        /// Called when the size or scale changes.
        pub resized: RefCell<Option<Box<dyn Fn()>>>,
        /// The size, in view pixels, and scale Chromium was last told.
        /// `None` before it was told any.
        pub told: Cell<Option<(i32, i32, i32)>>,
        /// When the size first differed from that.
        pub changing: Cell<Option<Instant>>,
        /// Tells a changed size once it has settled.
        pub telling: RefCell<Option<glib::SourceId>>,
        /// The last frame painted while Chromium lays the page out anew, and
        /// what shows it afterwards.
        pub held: RefCell<Option<gdk::Texture>>,
        pub holding: RefCell<Option<glib::SourceId>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Surface {
        const NAME: &'static str = "UberwebChromiumSurface";
        type Type = super::Surface;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Surface {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_hexpand(true);
            obj.set_vexpand(true);
            // The old frame may be larger than the view while resizing.
            obj.set_overflow(gtk::Overflow::Hidden);
            obj.connect_scale_factor_notify(|s| s.imp().size_changed());
        }

        fn dispose(&self) {
            for source in [&self.telling, &self.holding] {
                if let Some(source) = source.take() {
                    source.remove();
                }
            }
        }
    }

    impl WidgetImpl for Surface {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            // Child popovers (the context menu) are placed only when their
            // parent presents them, which a plain widget doesn't do.
            let mut child = self.obj().first_child();
            while let Some(widget) = child {
                if let Some(popover) = widget.downcast_ref::<gtk::Popover>() {
                    popover.present();
                }
                child = widget.next_sibling();
            }
            self.size_changed();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let scale = obj.scale_factor().max(1) as f32;
            if let Some(frame) = &*self.frame.borrow() {
                // At the frame's own size: while resizing, the old frame
                // isn't stretched.
                let rect = graphene::Rect::new(
                    0.0,
                    0.0,
                    frame.width() as f32 / scale,
                    frame.height() as f32 / scale,
                );
                snapshot.append_texture(frame, &rect);
            }
            if let (Some((popup, _)), Some((x, y, w, h))) =
                (&*self.popup.borrow(), self.popup_rect.get())
            {
                let rect = graphene::Rect::new(x as f32, y as f32, w as f32, h as f32);
                snapshot.append_texture(popup, &rect);
            }
        }
    }

    impl Surface {
        /// Tells Chromium the new size, if it is one, once it has settled.
        fn size_changed(&self) {
            if let Some(source) = self.telling.take() {
                source.remove();
            }
            let obj = self.obj();
            let (width, height) = obj.current_size();
            let size = (width, height, obj.scale());
            let told = self.told.get();
            if told == Some(size) {
                self.changing.set(None);
                return;
            }
            // At once if there's nothing to keep showing meanwhile, or the
            // scale changes, which the old frame would be shown wrongly at.
            if self.frame.borrow().is_none() || told.is_none_or(|(.., scale)| scale != size.2) {
                self.tell_size();
                return;
            }
            let since = self.changing.get().unwrap_or_else(Instant::now);
            self.changing.set(Some(since));
            let wait = SETTLED.min(LONGEST_UNTOLD.saturating_sub(since.elapsed()));
            let weak = obj.downgrade();
            self.telling.replace(Some(glib::timeout_add_local_once(wait, move || {
                if let Some(surface) = weak.upgrade() {
                    surface.imp().telling.take();
                    surface.imp().tell_size();
                }
            })));
        }

        fn tell_size(&self) {
            let obj = self.obj();
            let (width, height) = obj.current_size();
            self.told.set(Some((width, height, obj.scale())));
            self.changing.set(None);
            if self.frame.borrow().is_some() {
                self.hold();
            }
            if let Some(resized) = &*self.resized.borrow() {
                resized();
            }
        }

        /// Keeps the shown frame for `RELAYOUT`, then shows the last one
        /// painted meanwhile.
        fn hold(&self) {
            let weak = self.obj().downgrade();
            let source = glib::timeout_add_local_once(RELAYOUT, move || {
                let Some(surface) = weak.upgrade() else { return };
                let imp = surface.imp();
                imp.holding.take();
                if let Some(frame) = imp.held.take() {
                    imp.frame.replace(Some(frame));
                    surface.queue_draw();
                }
            });
            if let Some(old) = self.holding.replace(Some(source)) {
                old.remove();
            }
        }
    }
}

glib::wrapper! {
    pub struct Surface(ObjectSubclass<imp::Surface>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for Surface {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl Surface {
    pub fn connect_resized(&self, f: impl Fn() + 'static) {
        self.imp().resized.replace(Some(Box::new(f)));
    }

    /// The size in view (logical) pixels that Chromium is to paint: the
    /// widget's, except while that is changing.
    pub fn view_size(&self) -> (i32, i32) {
        self.imp()
            .told
            .get()
            .map_or_else(|| self.current_size(), |(width, height, _)| (width, height))
    }

    /// The widget's size: at least 1 by 1, which Chromium needs.
    fn current_size(&self) -> (i32, i32) {
        (self.width().max(1), self.height().max(1))
    }

    pub fn scale(&self) -> i32 {
        self.scale_factor().max(1)
    }

    /// Shows a frame Chromium painted: `width` by `height` BGRA pixels.
    pub fn paint(&self, popup: bool, buffer: &[u8], width: i32, height: i32) {
        let bytes = glib::Bytes::from(buffer);
        let texture = gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::B8g8r8a8Premultiplied,
            &bytes,
            width as usize * 4,
        )
        .upcast::<gdk::Texture>();
        if popup {
            let rect = self.imp().popup_rect.get().unwrap_or_default();
            self.imp().popup.replace(Some((texture, rect)));
        } else if self.imp().holding.borrow().is_some() {
            self.imp().held.replace(Some(texture));
            return;
        } else {
            self.imp().frame.replace(Some(texture));
        }
        self.queue_draw();
    }

    /// Shows the popup at `rect` (x, y, width, height), or hides it.
    pub fn set_popup(&self, rect: Option<(i32, i32, i32, i32)>) {
        self.imp().popup_rect.set(rect);
        if rect.is_none() {
            self.imp().popup.replace(None);
        }
        self.queue_draw();
    }

    pub fn popup_shown(&self) -> bool {
        self.imp().popup_rect.get().is_some()
    }
}
