// Shows a WebKit page files dragged over it, and dropped on it: WebKitGTK
// keeps those from pages (https://webkit.org/b/271957), so src/files.rs
// takes them and runs this in the page's own world, as a function body.
//
// `phase` is "over", "leave" or "drop", and `x`, `y` where, in CSS pixels.
// `types` are the dragged files' types, as JSON. For a drop, `tree` is
// what was dropped, as JSON: `top` the names of the dropped files and
// folders, `folders` the paths of all folders, and `files` those of all
// files, from there. Returns what became of the drop: "taken", "refused", or
// "open" if the page doesn't take files there.
//
// Pages in frames get them too, but for frames of other sites.
const KEY = Symbol.for("uberweb.drop");
if (!window[KEY]) Object.defineProperty(window, KEY, { value: { target: null, kept: null } });
const state = window[KEY];

// The element at a point, inside frames and shadow roots, and the point in
// its own document.
const find = () => {
    let root = document;
    let [left, top] = [x, y];
    for (;;) {
        const element = root.elementFromPoint(left, top);
        if (!element) {
            const document = root.ownerDocument || root;
            return { element: root.host || document.documentElement, left, top };
        }
        const inner = element.shadowRoot && element.shadowRoot.elementFromPoint(left, top);
        if (inner && inner !== element && element.shadowRoot.contains(inner)) {
            root = element.shadowRoot;
            continue;
        }
        // `null` for other sites' frames.
        const framed = /^I?FRAME$/.test(element.tagName) && element.contentDocument;
        if (!framed) return { element, left, top };
        const box = element.getBoundingClientRect();
        left -= box.left + element.clientLeft;
        top -= box.top + element.clientTop;
        root = framed;
    }
};

const transfer = (files) => {
    const data = new DataTransfer();
    for (const file of files) data.items.add(file);
    // WebKit's own only change during its own drags.
    for (const [name, value] of [["dropEffect", "copy"], ["effectAllowed", "all"]]) {
        Object.defineProperty(data, name, { value, writable: true, configurable: true });
    }
    return data;
};

// Sends a drag event. Returns whether the page handled it.
const send = (type, { element, left, top }, dataTransfer) => {
    const view = element.ownerDocument.defaultView;
    if (!view) return false;
    return !element.dispatchEvent(
        new view.DragEvent(type, {
            bubbles: true,
            cancelable: type !== "dragleave",
            composed: true,
            view,
            clientX: left,
            clientY: top,
            dataTransfer,
        }),
    );
};

// Before the drop, pages may know how many files there are and their types.
const placeholders = () => {
    const data = transfer(JSON.parse(types).map((type) => new File([], "", { type })));
    Object.defineProperty(data, "files", { value: new DataTransfer().files });
    return data;
};

const leave = () => {
    const target = state.target;
    state.target = null;
    if (target && target.element.isConnected) send("dragleave", target, placeholders());
};

if (phase === "leave") {
    leave();
    return "";
}

const at = find();
if (!state.target || state.target.element !== at.element) {
    send("dragenter", at, placeholders());
    leave();
}
state.target = at;
const over = placeholders();
const handled = send("dragover", at, over);
if (phase === "over") return "";

const input = at.element.closest("input[type=file]:enabled");
if (handled ? over.dropEffect === "none" : !input) {
    leave();
    return handled ? "refused" : "open";
}
state.target = null;

const { top, folders, files: paths } = JSON.parse(tree);
// uberweb answers this file chooser with the dropped files.
const files = await new Promise((resolve, reject) => {
    if (!paths.length) return resolve([]);
    const chooser = document.createElement("input");
    chooser.type = "file";
    chooser.multiple = true;
    chooser.onchange = () => resolve([...chooser.files]);
    chooser.oncancel = () => reject(new Error("The files couldn't be read"));
    setTimeout(chooser.oncancel, 10000);
    chooser.click();
});

// Inputs for folders take them in webext/src/folder.js, from the event.
if (!handled && !input.webkitdirectory) {
    const chosen = files.filter((_, i) => !paths[i].includes("/"));
    if (!chosen.length) return "refused";
    input.files = transfer(input.multiple ? chosen : chosen.slice(0, 1)).files;
    input.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
    return "taken";
}

// The dropped files and folders as `webkitGetAsEntry` has them.
const filesystem = { name: "dropped" };
const entry = (path, parent) => {
    const common = {
        name: path.slice(path.lastIndexOf("/") + 1),
        fullPath: path && `/${path}`,
        filesystem,
        getParent: (done) => done && setTimeout(done, 0, parent || common),
    };
    const file = paths.indexOf(path);
    if (file >= 0) {
        return Object.assign(common, {
            isFile: true,
            isDirectory: false,
            file: (done) => setTimeout(done, 0, files[file]),
        });
    }
    const get = (known) => (name, _options, done, failed) => {
        const full = name.startsWith("/") ? name.slice(1) : `${path}/${name}`;
        if (known.includes(full)) {
            if (done) setTimeout(done, 0, entry(full, common));
        } else if (failed) {
            setTimeout(failed, 0, new DOMException("Not found", "NotFoundError"));
        }
    };
    return Object.assign(common, {
        isFile: false,
        isDirectory: true,
        getFile: get(paths),
        getDirectory: get(folders),
        createReader: () => {
            let read = false;
            return {
                readEntries: (done) => {
                    const within = read ? [] : children(path);
                    read = true;
                    setTimeout(done, 0, within.map((child) => entry(child, common)));
                },
            };
        },
    });
};
let byParent;
const children = (path) => {
    if (!byParent) {
        byParent = new Map();
        for (const child of [...folders, ...paths]) {
            const parent = child.slice(0, Math.max(child.lastIndexOf("/"), 0));
            if (!byParent.has(parent)) byParent.set(parent, []);
            byParent.get(parent).push(child);
        }
    }
    return byParent.get(path) || [];
};

const data = transfer(
    top.map((name) => {
        const file = paths.indexOf(name);
        return file >= 0 ? files[file] : new File([], name);
    }),
);
const items = [...data.items];
items.forEach((item, i) => {
    Object.defineProperty(item, "webkitGetAsEntry", {
        value: () => entry(top[i], null),
        configurable: true,
    });
});
// WebKit would make new ones without that.
state.kept = items;
send("drop", at, data);
return "taken";
