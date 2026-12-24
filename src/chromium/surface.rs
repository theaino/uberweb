//! The widget a Chromium page is shown in: it draws the frames Chromium
//! paints off-screen, and tells when its size or scale changes.

use std::cell::{Cell, RefCell};

use webkit6::{gdk, glib, gtk, gtk::graphene, prelude::*};
use gtk::subclass::prelude::*;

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
        /// The scale the size was last told at.
        pub scale: Cell<i32>,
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
            obj.connect_scale_factor_notify(|s| s.imp().tell_resized());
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
            self.tell_resized();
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
        fn tell_resized(&self) {
            self.scale.set(self.obj().scale_factor());
            if let Some(resized) = &*self.resized.borrow() {
                resized();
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

    /// The size in view (logical) pixels: at least 1 by 1, which Chromium
    /// needs.
    pub fn view_size(&self) -> (i32, i32) {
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
