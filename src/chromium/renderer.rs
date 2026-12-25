//! What runs in Chromium's page processes: uBO's scriptlets and the
//! cosmetic filters, telling when a page plays audio, and running
//! uberweb's scripts ([`crate::tab::Tab::call`]).
//!
//! The processes are sandboxed and can't read uberweb's files, so the ad
//! blocking engine comes with each browser that is made, as its extra
//! information; a process loads it once.
//!
//! Chromium has no script worlds apart from the page's that CEF can run
//! scripts in: these run in the page's, inside functions of their own,
//! with what they report through native functions only they hold.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use cef::*;

use super::string;
use crate::config::Config;

/// Browser to page process: run a script. Arguments: id, code, parameter
/// names, values.
pub const CALL: &str = "uberweb-call";
/// Page process to browser: a script's result. Arguments: id, whether it
/// succeeded, the result or error.
pub const REPLY: &str = "uberweb-reply";
/// Page process to browser: whether the page plays audio now.
pub const AUDIO: &str = "uberweb-audio";

/// Page process to browser: the page opens a file chooser. Argument: whether
/// for a folder.
pub const CHOOSE: &str = "uberweb-choose";
/// Browser to page process: the paths of the files in the folder chosen for
/// a frame. Arguments: the id to reply with, paths.
pub const FOLDER_FILES: &str = "uberweb-folder-files";

/// Lets pages take folders, as in WebKit's extension.
const FOLDER_JS: &str = include_str!("../../webext/src/folder.js");
/// Runs procedural filters and hides elements, as in WebKit's extension.
const COSMETIC_JS: &str = include_str!("../../webext/src/cosmetic.js");

/// Calls `f(...args)`, the async function uberweb's script is the body of,
/// and reports how it ends.
const RUNNER_JS: &str = r#"(function (f, reply, args) {
    Promise.resolve()
        .then(() => f(...args))
        .then(
            (v) => reply(true, String(v)),
            (e) => reply(false, String((e && e.message) || e)),
        );
})"#;

/// Tells when the page starts or stops playing audible media.
const AUDIO_JS: &str = r#"(function (report) {
    let last = false;
    const all = Document.prototype.querySelectorAll.bind(document);
    const check = () => {
        const on = Array.from(all("video, audio")).some(
            (m) => !m.paused && !m.ended && !m.muted && m.volume > 0,
        );
        if (on !== last) {
            last = on;
            report(on);
        }
    };
    for (const type of ["play", "playing", "pause", "ended", "volumechange", "emptied"]) {
        window.addEventListener(type, check, true);
    }
})"#;

/// Hides elements by the generic filters for their classes and ids, which
/// `lookup` finds, as they appear.
const GENERIC_JS: &str = r#"(function (lookup) {
    const seenClasses = new Set();
    const seenIds = new Set();
    let fresh = { classes: [], ids: [] };
    let queued = false;
    let sheet = null;
    const later = window.setTimeout.bind(window);
    const note = (el) => {
        if (el.id && !seenIds.has(el.id)) {
            seenIds.add(el.id);
            fresh.ids.push(el.id);
        }
        if (el.classList) {
            for (const c of el.classList) {
                if (!seenClasses.has(c)) {
                    seenClasses.add(c);
                    fresh.classes.push(c);
                }
            }
        }
    };
    const scan = (root) => {
        if (root.nodeType !== 1) return;
        note(root);
        for (const el of root.querySelectorAll("[id], [class]")) note(el);
    };
    const flush = () => {
        queued = false;
        if (!fresh.classes.length && !fresh.ids.length) return;
        const { classes, ids } = fresh;
        fresh = { classes: [], ids: [] };
        const found = lookup(classes, ids);
        if (!found.length) return;
        if (!sheet) {
            sheet = new CSSStyleSheet();
            document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
        }
        // One at a time: one the engine accepts but Chromium doesn't would
        // drop a whole rule.
        for (const s of found) {
            try {
                sheet.insertRule(`${s} { display: none !important; }`, sheet.cssRules.length);
            } catch (e) {}
        }
    };
    const queue = () => {
        if (!queued) {
            queued = true;
            later(flush, 30);
        }
    };
    new MutationObserver((records) => {
        for (const r of records) {
            if (r.type === "attributes") note(r.target);
            else for (const n of r.addedNodes) scan(n);
        }
        queue();
    }).observe(document, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["class", "id"],
    });
})"#;

// The browser's side: what new browsers take to their page processes.

/// The engine and the resources, serialized.
type Extra = Rc<(Vec<u8>, Vec<u8>)>;

thread_local! {
    /// The engine and resources as last read, for new browsers, with
    /// their generation.
    static EXTRA: RefCell<Option<(i32, Extra)>> = const { RefCell::new(None) };
    static GENERATION: Cell<i32> = const { Cell::new(1) };
}

/// The engine changed: new browsers take the new one.
pub fn reload() {
    GENERATION.with(|g| g.set(g.get() + 1));
}

/// What a new browser's page processes need: see the module.
pub fn extra_info(config: &Config) -> Option<DictionaryValue> {
    let dict = dictionary_value_create()?;
    let key = |k: &str| CefString::from(k);
    let block = crate::adblock::enabled(&config.adblock);
    let generation = GENERATION.with(Cell::get);
    dict.set_int(Some(&key("generation")), generation);
    let files = block.then(|| {
        EXTRA.with(|extra| {
            let mut extra = extra.borrow_mut();
            match &*extra {
                Some((g, files)) if *g == generation => Some(files.clone()),
                _ => {
                    let engine = std::fs::read(crate::adblock::engine_path()).ok()?;
                    let resources = std::fs::read(crate::adblock::resources_path()).unwrap_or_default();
                    let files = Rc::new((engine, resources));
                    *extra = Some((generation, files.clone()));
                    Some(files)
                }
            }
        })
    });
    if let Some(files) = files.flatten() {
        dict.set_bool(Some(&key("block")), 1);
        let mut engine = binary_value_create(Some(&files.0))?;
        let mut resources = binary_value_create(Some(&files.1))?;
        dict.set_binary(Some(&key("engine")), Some(&mut engine));
        dict.set_binary(Some(&key("resources")), Some(&mut resources));
        let mut allow = list_value_create()?;
        for (i, host) in config.adblock.allow.iter().enumerate() {
            allow.set_string(i, Some(&CefString::from(host.as_str())));
        }
        dict.set_list(Some(&key("allow")), Some(&mut allow));
    }
    Some(dict)
}

// The page process's side.

#[derive(Default)]
struct State {
    generation: i32,
    engine: Option<adblock::Engine>,
    allow: Vec<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
    /// What takes the paths of the files of the folder a frame last asked
    /// for, by the frame's identifier.
    static FOLDERS: RefCell<HashMap<String, (V8Context, V8Value)>> = RefCell::default();
}

impl State {
    fn allows(&self, url: &str) -> bool {
        let Some(host) = glib_free_host(url) else { return false };
        self.allow.iter().any(|a| {
            host == *a || host.strip_suffix(a.as_str()).is_some_and(|rest| rest.ends_with('.'))
        })
    }
}

/// The host of `url`; the page process has no GLib to parse it.
fn glib_free_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    Some(host.split(':').next()?.to_ascii_lowercase())
}

fn binary(dict: &DictionaryValue, key: &str) -> Option<Vec<u8>> {
    let value = dict.binary(Some(&CefString::from(key)))?;
    let size = value.size();
    let data = value.raw_data() as *const u8;
    if data.is_null() {
        return Some(Vec::new());
    }
    // SAFETY: CEF's binary value holds `size` bytes at `data`.
    Some(unsafe { std::slice::from_raw_parts(data, size) }.to_vec())
}

/// Takes what a new browser brought: the engine, unless this process has
/// it already.
fn browser_created(extra: &DictionaryValue) {
    let key = |k: &str| CefString::from(k);
    let generation = extra.int(Some(&key("generation")));
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        if state.generation == generation {
            return;
        }
        state.generation = generation;
        state.engine = None;
        state.allow.clear();
        if extra.bool(Some(&key("block"))) != 1 {
            return;
        }
        let Some(bytes) = binary(extra, "engine") else { return };
        let mut engine = adblock::Engine::default();
        if engine.deserialize(&bytes).is_err() {
            return;
        }
        if let Some(resources) = binary(extra, "resources")
            && let Ok(resources) = serde_json::from_slice::<Vec<adblock::resources::Resource>>(&resources)
        {
            engine.use_resources(resources);
        }
        state.engine = Some(engine);
        if let Some(allow) = extra.list(Some(&key("allow"))) {
            state.allow = (0..allow.size()).map(|i| string(&allow.string(i))).collect();
        }
    });
}

pub fn handler() -> RenderProcessHandler {
    Renderer::new()
}

wrap_render_process_handler! {
    struct Renderer;

    impl RenderProcessHandler {
        fn on_browser_created(
            &self,
            _browser: Option<&mut Browser>,
            extra_info: Option<&mut DictionaryValue>,
        ) {
            if let Some(extra) = extra_info {
                browser_created(extra);
            }
        }

        fn on_context_created(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            if let (Some(frame), Some(context)) = (frame, context) {
                let page = browser
                    .and_then(|b| b.main_frame())
                    .map(|f| string(&f.url()))
                    .unwrap_or_default();
                context.enter();
                context_created(frame, context, &page);
                context.exit();
            }
        }

        fn on_context_released(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _context: Option<&mut V8Context>,
        ) {
            if let Some(frame) = frame {
                FOLDERS.with(|f| f.borrow_mut().remove(&string(&frame.identifier())));
            }
        }

        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let (Some(frame), Some(message)) = (frame, message) else { return 0 };
            match string(&message.name()).as_str() {
                CALL => call(frame, message),
                FOLDER_FILES => folder_files(frame, message),
                _ => return 0,
            }
            1
        }
    }
}

fn eval(context: &V8Context, code: &str) -> Option<V8Value> {
    let mut value = None;
    let mut exception = None;
    let ok = context.eval(
        Some(&CefString::from(code)),
        Some(&CefString::from("uberweb")),
        1,
        Some(&mut value),
        Some(&mut exception),
    );
    if ok != 1 {
        if let Some(e) = exception {
            eprintln!("uberweb: script failed: {}", string(&e.message()));
        }
        return None;
    }
    value
}

/// Calls the function `code` evaluates to with `args`.
fn apply(context: &V8Context, code: &str, args: &[Option<V8Value>]) {
    if let Some(f) = eval(context, code) {
        f.execute_function(None, Some(args));
    }
}

fn native(name: &str, mut handler: V8Handler) -> Option<V8Value> {
    v8_value_create_function(Some(&CefString::from(name)), Some(&mut handler))
}

fn v8_string(s: &str) -> Option<V8Value> {
    v8_value_create_string(Some(&CefString::from(s)))
}

/// Sets up a new document's context, before the page's scripts run.
fn context_created(frame: &Frame, context: &V8Context, page: &str) {
    let url = string(&frame.url());
    if frame.is_main() == 1 {
        apply(context, AUDIO_JS, &[native("report", Report::new(frame.clone()))]);
    }
    let ask = native("ask", Ask::new(frame.clone()));
    apply(context, &format!("({FOLDER_JS})"), &[ask]);
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return;
    }
    let resources = STATE.with(|state| {
        let state = state.borrow();
        if state.allows(&url) || state.allows(page) {
            return None;
        }
        Some(state.engine.as_ref()?.url_cosmetic_resources(&url))
    });
    let Some(resources) = resources else { return };
    if !resources.injected_script.is_empty() {
        // In a function of its own, so the page can't see or replace the
        // scriptlets' helpers. uBO's scriptlets expect `scriptletGlobals`.
        eval(
            context,
            &format!(
                "(function () {{ const scriptletGlobals = {{}};\n{}\n}})();",
                resources.injected_script
            ),
        );
    }
    if !resources.hide_selectors.is_empty() || !resources.procedural_actions.is_empty() {
        let hide: Vec<&String> = resources.hide_selectors.iter().collect();
        let procedural: Vec<serde_json::Value> = resources
            .procedural_actions
            .iter()
            .filter_map(|json| serde_json::from_str(json).ok())
            .collect();
        let arguments = serde_json::to_string(&(hide, procedural)).expect("serializes");
        eval(context, &format!("({COSMETIC_JS})(...{arguments});"));
    }
    if !resources.generichide {
        let lookup = Lookup::new(Arc::new(resources.exceptions));
        apply(context, GENERIC_JS, &[native("lookup", lookup)]);
    }
}

/// Gives the page the paths of the files it is about to get.
fn folder_files(frame: &Frame, message: &ProcessMessage) {
    let Some(args) = message.argument_list() else { return };
    let take = FOLDERS.with(|f| f.borrow_mut().remove(&string(&frame.identifier())));
    if let (Some((context, take)), Some(paths)) = (take, args.list(1)) {
        context.enter();
        let list = v8_value_create_array(paths.size() as i32);
        if let Some(list) = &list {
            for i in 0..paths.size() {
                list.set_value_byindex(i as i32, v8_string(&string(&paths.string(i))).as_mut());
            }
        }
        take.execute_function(None, Some(&[list]));
        context.exit();
    }
    send_reply(frame, args.int(0), true, "");
}

fn call(frame: &Frame, message: &ProcessMessage) {
    let Some(args) = message.argument_list() else { return };
    let id = args.int(0);
    let code = string(&args.string(1));
    let strings = |i| {
        args.list(i)
            .map(|l| (0..l.size()).map(|j| string(&l.string(j))).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let (names, values) = (strings(2), strings(3));
    let Some(context) = frame.v8_context() else {
        send_reply(frame, id, false, "The page has no scripts");
        return;
    };
    context.enter();
    let function = eval(&context, &format!("(async function ({}) {{\n{code}\n}})", names.join(", ")));
    match function {
        Some(function) => {
            let list = v8_value_create_array(values.len() as i32);
            if let Some(list) = &list {
                for (i, value) in values.iter().enumerate() {
                    list.set_value_byindex(i as i32, v8_string(value).as_mut());
                }
            }
            let reply = native("reply", Reply::new(id, frame.clone()));
            apply(&context, RUNNER_JS, &[Some(function), reply, list]);
        }
        None => send_reply(frame, id, false, "The script doesn't compile"),
    }
    context.exit();
}

fn send(frame: &Frame, name: &str, fill: impl FnOnce(&ListValue)) {
    let Some(mut message) = process_message_create(Some(&CefString::from(name))) else {
        return;
    };
    if let Some(list) = message.argument_list() {
        fill(&list);
    }
    frame.send_process_message(ProcessId::from(sys::cef_process_id_t::PID_BROWSER), Some(&mut message));
}

fn send_reply(frame: &Frame, id: i32, ok: bool, value: &str) {
    send(frame, REPLY, |list| {
        list.set_int(0, id);
        list.set_bool(1, ok as _);
        list.set_string(2, Some(&CefString::from(value)));
    });
}

fn arg(arguments: Option<&[Option<V8Value>]>, i: usize) -> Option<&V8Value> {
    arguments?.get(i)?.as_ref()
}

fn strings_of(array: Option<&V8Value>) -> Vec<String> {
    let Some(array) = array.filter(|a| a.is_array() == 1) else {
        return Vec::new();
    };
    (0..array.array_length())
        .filter_map(|i| array.value_byindex(i))
        .map(|v| string(&v.string_value()))
        .collect()
}

wrap_v8_handler! {
    struct Reply {
        id: i32,
        frame: Frame,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let ok = arg(arguments, 0).is_some_and(|v| v.bool_value() == 1);
            let value = arg(arguments, 1).map(|v| string(&v.string_value())).unwrap_or_default();
            send_reply(&self.frame, self.id, ok, &value);
            1
        }
    }
}

wrap_v8_handler! {
    struct Ask {
        frame: Frame,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let take = arg(arguments, 0).filter(|v| v.is_function() == 1).cloned();
            let folder = take.is_some();
            let id = string(&self.frame.identifier());
            FOLDERS.with(|f| match (v8_context_get_current_context(), take) {
                (Some(context), Some(take)) => f.borrow_mut().insert(id, (context, take)),
                _ => f.borrow_mut().remove(&id),
            });
            send(&self.frame, CHOOSE, |list| {
                list.set_bool(0, folder as _);
            });
            1
        }
    }
}

wrap_v8_handler! {
    struct Report {
        frame: Frame,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let audible = arg(arguments, 0).is_some_and(|v| v.bool_value() == 1);
            send(&self.frame, AUDIO, |list| {
                list.set_bool(0, audible as _);
            });
            1
        }
    }
}

wrap_v8_handler! {
    struct Lookup {
        exceptions: Arc<HashSet<String>>,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let classes = strings_of(arg(arguments, 0));
            let ids = strings_of(arg(arguments, 1));
            let selectors = STATE.with(|state| {
                state
                    .borrow()
                    .engine
                    .as_ref()
                    .map(|e| e.hidden_class_id_selectors(&classes, &ids, &self.exceptions))
                    .unwrap_or_default()
            });
            let array = v8_value_create_array(selectors.len() as i32);
            if let Some(array) = &array {
                for (i, s) in selectors.iter().enumerate() {
                    array.set_value_byindex(i as i32, v8_string(s).as_mut());
                }
            }
            if let Some(retval) = retval {
                *retval = array;
            }
            1
        }
    }
}
