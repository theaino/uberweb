// Lets pages take folders (`<input type="file" webkitdirectory>`), in the
// page's own world before its scripts run, with either engine: WebKitGTK
// only chooses files, and Chromium asks for a confirmation of its own that
// it can't show off-screen, and so never gives the page a folder's files.
//
// Such an input opens a file chooser for many files instead, which uberweb,
// told that it is for a folder, answers with all the files in one. They are
// given their paths here.
//
// Evaluates to a function, called with `ask`, a native function to tell
// uberweb of a file chooser about to open: with `null` for one of files, or
// for one of a folder a function that takes the paths of the chosen files,
// from the folder, before the page gets them.
(ask) => {
    const property = Object.defineProperty;
    // The paths of files; and the files of inputs, which would lose their
    // paths if the engine let go of them and made them anew.
    const paths = new WeakMap();
    const kept = new WeakMap();
    const name = (input, names) => {
        const files = [...input.files];
        files.forEach((file, i) => {
            if (!names[i]) return;
            paths.set(file, names[i]);
            property(file, "webkitRelativePath", { value: names[i], configurable: true });
        });
        kept.set(input, files);
    };

    const isFileInput = (element) =>
        element instanceof HTMLInputElement && element.type === "file" && !element.disabled;
    // Tells uberweb that `input` opens a file chooser. Returns what makes
    // it an input for a folder again, once it has.
    const open = (input) => {
        if (!input.webkitdirectory) {
            ask(null);
            return () => {};
        }
        ask((names) => {
            const chosen = (event) => {
                if (event.composedPath()[0] !== input) return;
                window.removeEventListener("input", chosen, true);
                input.removeEventListener("input", chosen, true);
                name(input, names);
            };
            // The window doesn't get the events of inputs outside the document.
            window.addEventListener("input", chosen, true);
            input.addEventListener("input", chosen, true);
        });
        const { multiple } = input;
        const value = input.getAttribute("webkitdirectory");
        input.removeAttribute("webkitdirectory");
        input.multiple = true;
        return () => {
            input.setAttribute("webkitdirectory", value ?? "");
            input.multiple = multiple;
        };
    };
    // Set while a click made by a script is handled below.
    let clicking = null;
    const later = window.setTimeout.bind(window);
    window.addEventListener(
        "click",
        (event) => {
            const input = event.composedPath()[0];
            if (isFileInput(input) && input !== clicking) later(open(input));
        },
        true,
    );
    const wrap = (prototype, method, call) => {
        const original = prototype[method];
        if (!original) return;
        const value = {
            [method](...args) {
                return call.call(this, original, args);
            },
        }[method];
        property(prototype, method, { value, configurable: true, enumerable: true, writable: true });
    };
    const opening = function (original, args) {
        if (!isFileInput(this) || this === clicking) return original.apply(this, args);
        const close = open(this);
        const before = clicking;
        clicking = this;
        try {
            return original.apply(this, args);
        } finally {
            clicking = before;
            close();
        }
    };
    wrap(HTMLElement.prototype, "click", opening);
    wrap(HTMLInputElement.prototype, "showPicker", opening);

    // Forms send files from folders by their paths.
    const adding = function (original, args) {
        const path = args.length === 2 && args[1] instanceof File && paths.get(args[1]);
        return original.apply(this, path ? [...args, path] : args);
    };
    wrap(FormData.prototype, "append", adding);
    wrap(FormData.prototype, "set", adding);
    window.addEventListener(
        "formdata",
        ({ formData }) => {
            const entries = [...formData];
            if (!entries.some(([, value]) => value instanceof File && paths.has(value))) return;
            for (const [key] of entries) formData.delete(key);
            for (const [key, value] of entries) formData.append(key, value);
        },
        true,
    );

    // Folders dropped on such inputs, which neither engine takes either.
    const read = async (entry, path, found) => {
        if (entry.isFile) {
            found.push([await new Promise((done, failed) => entry.file(done, failed)), path]);
            return;
        }
        const reader = entry.createReader();
        for (;;) {
            // Some at a time, until there are no more.
            const some = await new Promise((done, failed) => reader.readEntries(done, failed));
            if (!some.length) return;
            for (const child of some) {
                if (!child.name.startsWith(".")) await read(child, `${path}/${child.name}`, found);
            }
        }
    };
    window.addEventListener("drop", async (event) => {
        const input = event.composedPath()[0];
        if (event.defaultPrevented || !isFileInput(input) || !input.webkitdirectory) return;
        const entries = [...event.dataTransfer.items].map((item) => item.webkitGetAsEntry());
        const folders = entries.filter((entry) => entry && entry.isDirectory);
        if (!folders.length) return;
        event.preventDefault();
        const found = [];
        for (const folder of folders) await read(folder, folder.name, found);
        const data = new DataTransfer();
        for (const [file] of found) data.items.add(file);
        input.files = data.files;
        name(input, found.map(([, path]) => path));
        input.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
        input.dispatchEvent(new Event("change", { bubbles: true }));
    });
}
