//! Files for pages: folders chosen for them, and files dropped on WebKit's,
//! which WebKitGTK keeps from them. Chromium takes drops itself.
//!
//! Pages' processes can't read the disk, so uberweb lists folders, and hands
//! files over as answers to file choosers, which lets the page read just
//! those.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use webkit6::{gdk, gio, glib, gtk, prelude::*};

use crate::toasts;

/// Shows the page the dragged files; see the file.
const DROP_JS: &str = include_str!("drop.js");
/// Sent by the web process extension as a page opens a file chooser.
const CHOOSE_FILES: &str = "choose-files";
const CHOOSE_FOLDER: &str = "choose-folder";
/// Sent to it with the paths of the chosen folder's files, from the folder.
const FOLDER_FILES: &str = "folder-files";

/// What was dropped or chosen, with all that is in the folders.
#[derive(Default)]
pub struct Tree {
    top: Vec<String>,
    /// The paths of folders and files, from where the drop or folder is.
    folders: Vec<String>,
    pub files: Vec<String>,
    /// Where the files are.
    pub paths: Vec<String>,
}

impl Tree {
    /// Reads `roots` from the disk. Leaves out hidden files in folders, as
    /// WebKit does, and names that aren't Unicode, which it can't be given.
    fn read(roots: &[PathBuf]) -> Self {
        let mut tree = Self::default();
        for root in roots {
            if let Some(name) = root.file_name().and_then(|n| n.to_str())
                && tree.add(root, name.to_owned(), root.is_dir())
            {
                tree.top.push(name.to_owned());
            }
        }
        tree
    }

    fn add(&mut self, path: &Path, name: String, folder: bool) -> bool {
        if !folder {
            let Some(path) = path.to_str().filter(|_| path.is_file()) else {
                return false;
            };
            self.files.push(name);
            self.paths.push(path.to_owned());
            return true;
        }
        let mut entries: Vec<_> = std::fs::read_dir(path).into_iter().flatten().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        self.folders.push(name.clone());
        for entry in entries {
            let Ok(child) = entry.file_name().into_string() else {
                continue;
            };
            if !child.starts_with('.') {
                // Links to folders aren't followed: they may go in circles.
                let folder = entry.file_type().is_ok_and(|t| t.is_dir());
                self.add(&entry.path(), format!("{name}/{child}"), folder);
            }
        }
        true
    }

    /// Reads `roots` without holding up the browser.
    async fn read_later(roots: Vec<PathBuf>) -> Self {
        gio::spawn_blocking(move || Self::read(&roots))
            .await
            .unwrap_or_default()
    }

    fn select(&self, request: &webkit6::FileChooserRequest) {
        let paths: Vec<_> = self.paths.iter().map(String::as_str).collect();
        request.select_files(&paths);
    }
}

/// A view's files.
struct Files {
    view: glib::WeakRef<webkit6::WebView>,
    target: gtk::DropTarget,
    /// The page's next file chooser is for a folder.
    folder: Cell<bool>,
    /// The files dropped, for the file chooser `drop.js` opens.
    answer: RefCell<Option<Tree>>,
    /// Where the pointer is.
    pointer: Cell<(f64, f64)>,
    /// The page was told of the drag.
    over: Cell<bool>,
    /// The page is being told where the drag is, and whether it moved since.
    telling: Cell<bool>,
    moved: Cell<bool>,
}

/// Lets files be dropped on `view`, and folders chosen in it.
pub fn connect(view: &webkit6::WebView) {
    let files = Rc::new(Files {
        view: view.downgrade(),
        target: gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY),
        folder: Cell::new(false),
        answer: RefCell::default(),
        pointer: Cell::new((0.0, 0.0)),
        over: Cell::new(false),
        telling: Cell::new(false),
        moved: Cell::new(false),
    });
    view.connect_user_message_received({
        let files = files.clone();
        move |_, message| {
            match message.name().as_deref() {
                Some(CHOOSE_FILES) => files.folder.set(false),
                Some(CHOOSE_FOLDER) => files.folder.set(true),
                _ => return false,
            }
            true
        }
    });
    view.connect_run_file_chooser({
        let files = files.clone();
        move |view, request| {
            let folder = files.folder.take();
            if let Some(dropped) = files.answer.take() {
                dropped.select(request);
            } else if folder {
                glib::spawn_future_local(choose_folder(view.clone(), request.clone()));
            } else {
                return false;
            }
            true
        }
    });
    files.take_drops();
}

/// Asks for a folder for the page in `near`, and lists it. `None` if there
/// is nothing to give the page.
pub async fn ask_folder(near: &gtk::Widget) -> Option<Tree> {
    let window = near.root().and_downcast::<gtk::Window>();
    let chosen = gtk::FileDialog::new()
        .select_folder_future(window.as_ref())
        .await;
    let tree = Tree::read_later(vec![chosen.ok()?.path()?]).await;
    if tree.paths.is_empty() {
        toasts::say(Some(near), "The folder has no files");
        return None;
    }
    Some(tree)
}

/// Asks for a folder and gives the page its files.
async fn choose_folder(view: webkit6::WebView, request: webkit6::FileChooserRequest) {
    let Some(tree) = ask_folder(view.upcast_ref()).await else {
        request.cancel();
        return;
    };
    let names = webkit6::UserMessage::new(FOLDER_FILES, Some(&tree.files.to_variant()));
    // Answered once the page's process has them, before it gets the files.
    if let Err(e) = view.send_message_to_page_future(&names).await {
        eprintln!("uberweb: can't tell the page its files' folders: {e}");
    }
    tree.select(&request);
}

impl Files {
    fn take_drops(self: &Rc<Self>) {
        let Some(view) = self.view.upgrade() else { return };
        // Before WebKit's own, which would show the page a drag without files.
        self.target.set_propagation_phase(gtk::PropagationPhase::Capture);
        // The page is told the files' types before they are dropped.
        self.target.set_preload(true);
        // WebKit's still gets to know of the drag as it enters: not while it
        // is off, and it comes after this one, which turns it off.
        let webkits = view
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|c| c.downcast::<gtk::DropTargetAsync>().ok());
        if let Some(webkits) = &webkits {
            view.remove_controller(webkits);
            let webkits = webkits.clone();
            let phase = webkits.propagation_phase();
            self.target.connect_accept(move |target, drop| {
                let ours = drop.formats().contains_type(gdk::FileList::static_type())
                    && drop.actions().intersects(target.actions());
                webkits.set_propagation_phase(if ours {
                    gtk::PropagationPhase::None
                } else {
                    phase
                });
                ours
            });
        }
        let hover = || {
            let files = Rc::downgrade(self);
            move |_: &gtk::DropTarget, x, y| {
                if let Some(files) = files.upgrade() {
                    files.pointer.set((x, y));
                    files.hover();
                }
                // Files a page doesn't take are opened.
                gdk::DragAction::COPY
            }
        };
        self.target.connect_enter(hover());
        self.target.connect_motion(hover());
        self.target.connect_leave({
            let files = Rc::downgrade(self);
            move |_| {
                if let Some(files) = files.upgrade()
                    && files.over.take()
                {
                    glib::spawn_future_local(async move {
                        files.tell("leave", &[], None).await;
                    });
                }
            }
        });
        self.target.connect_drop({
            let files = Rc::downgrade(self);
            move |_, value, x, y| {
                let (Some(files), Ok(list)) = (files.upgrade(), value.get::<gdk::FileList>()) else {
                    return false;
                };
                let paths = paths(&list);
                if paths.is_empty() {
                    return false;
                }
                files.pointer.set((x, y));
                files.over.set(false);
                glib::spawn_future_local(async move { files.dropped(paths).await });
                true
            }
        });
        view.add_controller(self.target.clone());
        if let Some(webkits) = webkits {
            view.add_controller(webkits);
        }
    }

    /// Tells the page where the drag is: once it is done with the last time.
    fn hover(self: &Rc<Self>) {
        let Some(list) = self.target.value_as::<gdk::FileList>() else {
            return;
        };
        self.over.set(true);
        self.moved.set(true);
        if self.telling.replace(true) {
            return;
        }
        let files = self.clone();
        glib::spawn_future_local(async move {
            let paths = paths(&list);
            while files.over.get() && files.moved.take() {
                files.tell("over", &paths, None).await;
            }
            files.telling.set(false);
        });
    }

    async fn dropped(&self, paths: Vec<PathBuf>) {
        let Some(view) = self.view.upgrade() else { return };
        let tree = Tree::read_later(paths.clone()).await;
        let json = serde_json::json!({
            "top": tree.top,
            "folders": tree.folders,
            "files": tree.files,
        });
        view.grab_focus();
        self.answer.replace(Some(tree));
        let became = self.tell("drop", &paths, Some(json.to_string())).await;
        self.answer.take();
        if became.as_deref() == Some("open")
            && let Some(path) = paths.first()
        {
            view.load_uri(&gio::File::for_path(path).uri());
        }
    }

    /// Runs `drop.js`; see there.
    async fn tell(&self, phase: &str, paths: &[PathBuf], tree: Option<String>) -> Option<String> {
        let view = self.view.upgrade()?;
        let types: Vec<_> = paths.iter().map(|p| mime_type(p)).collect();
        let (x, y) = self.pointer.get();
        let args = glib::VariantDict::new(None);
        args.insert("phase", phase);
        args.insert("x", x / view.zoom_level());
        args.insert("y", y / view.zoom_level());
        args.insert("types", serde_json::json!(types).to_string());
        args.insert("tree", tree.unwrap_or_default());
        match view
            .call_async_javascript_function_future(DROP_JS, Some(&args.end()), None, None)
            .await
        {
            Ok(became) => Some(became.to_str().into()),
            Err(e) => {
                if phase == "drop" {
                    toasts::say(Some(view.upcast_ref()), &format!("Can't drop the files: {e}"));
                }
                None
            }
        }
    }
}

fn paths(list: &gdk::FileList) -> Vec<PathBuf> {
    list.files().iter().filter_map(|f| f.path()).collect()
}

/// The type a page is told a file has, by its name: empty if unknown, as
/// for folders.
fn mime_type(path: &Path) -> String {
    let (kind, uncertain) = gio::content_type_guess(Some(path), None::<&[u8]>);
    if uncertain {
        return String::new();
    }
    gio::content_type_get_mime_type(&kind).map_or_else(String::new, Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_folders() {
        let dir = std::env::temp_dir().join(format!("uberweb-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("album/sub")).unwrap();
        std::fs::create_dir_all(dir.join("album/empty")).unwrap();
        for file in ["a.txt", "album/1.txt", "album/.hidden", "album/sub/2.txt"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink(&dir, dir.join("album/loop")).unwrap();
        let tree = Tree::read(&[dir.join("a.txt"), dir.join("album"), dir.join("missing")]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(tree.top, ["a.txt", "album"]);
        assert_eq!(tree.folders, ["album", "album/empty", "album/sub"]);
        assert_eq!(tree.files, ["a.txt", "album/1.txt", "album/sub/2.txt"]);
        assert_eq!(tree.paths[1], dir.join("album/1.txt").to_str().unwrap());
    }
}
