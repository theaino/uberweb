// Find in page, run in the "uberweb" script world where the engine has one,
// so pages can't see it. Called as a function body with `op`, `query` and
// `css`, the style sheet that colors `uberweb-match` and `uberweb-current`,
// which mark the matches with the CSS Highlight API. The ops:
// - "find" searches, keeping to the current match if it still is one
// - "next" and "previous" go on from there
// - "clear" ends the search
// - "watch" waits until the page changed what was found
// Returns "<current> <count>", 1-based, or "0 0".
//
// Like browsers' own search, it skips `inert` content and looks into text
// fields. Code viewers count on that: GitHub's puts a see-through text area
// with the whole file over the visible lines, which are inert.

if (!window.__uberwebFind) {
    // Of more matches than this only those near the screen are marked, and of
    // each text node these many at most.
    const MARKED = 500;
    // How long WebKit takes to paint marks grows with their number and with
    // how far into their text node they are: this many characters in all
    // take it a few tenths of a second. Texts of ours are split to help.
    const REACH = window.chrome ? Infinity : 1e6;
    const SPLIT = 2000;

    const FIELDS = new Set(["text", "search", "url", "email", "tel", "number"]);
    // Their content isn't shown, or not as text of the page.
    const SKIP = new Set([
        ..."script style noscript template title select datalist img video audio".split(" "),
        ..."canvas iframe object embed progress meter".split(" "),
    ]);

    let query = null;
    let sheet = null;
    // The searched text nodes and fields: { node, field, start, data, map }.
    // `start` is where its text starts in the joined text; `map` has the
    // offset in `data` of each of its characters, or is null if they are
    // the same. Fields with matches have `parts`: see `copyOf`.
    let pieces = [];
    // Of each match, its piece and offset there, for both ends.
    let matches = [];
    // The first match and the one after the last of each piece with matches.
    let groups = [];
    let current = -1;

    // Case and typographic quotes don't matter. Keeps the length.
    const fold = (s) => {
        let lower = s.toLowerCase();
        if (lower.length !== s.length)
            lower = s.replace(/[^]/gu, (c) => (c.toLowerCase().length === c.length ? c.toLowerCase() : c));
        return lower
            .replace(/ς/g, "σ")
            .replace(/[\u2018\u2019]/g, "'")
            .replace(/[\u201c\u201d]/g, '"')
            .replace(/[\t\u00a0\u202f]/g, " ");
    };

    // --- Text fields: a see-through copy of the field's text lies exactly
    // over it, as highlights can't reach into fields.

    const copies = new Map();
    const COPIED = [
        ..."direction font-family font-feature-settings font-kerning font-size font-stretch".split(" "),
        ..."font-style font-variant font-variation-settings font-weight letter-spacing line-height".split(" "),
        ..."overflow-wrap padding-bottom padding-left padding-right padding-top tab-size".split(" "),
        ..."text-align text-indent text-rendering text-transform white-space word-break".split(" "),
        ..."word-spacing z-index".split(" "),
    ];

    const scrollCopy = (field, copy) => {
        if (copy.scrollTop !== field.scrollTop) copy.scrollTop = field.scrollTop;
        if (copy.scrollLeft !== field.scrollLeft) copy.scrollLeft = field.scrollLeft;
    };

    const placeCopy = (field, copy) => {
        const from = getComputedStyle(field);
        const set = (name, value) => copy.style.setProperty(name, value, "important");
        set("all", "initial");
        for (const name of COPIED) set(name, from.getPropertyValue(name));
        set("display", "block");
        set("box-sizing", "border-box");
        set("position", from.position === "fixed" ? "fixed" : "absolute");
        set("overflow", "hidden");
        set("pointer-events", "none");
        set("color", "transparent");
        // Not `clientWidth` for inputs: Chromium leaves out their padding.
        const px = (...names) => names.reduce((sum, name) => sum + parseFloat(from.getPropertyValue(name)), 0);
        if (field.localName === "input") {
            const height = field.offsetHeight - px("border-top-width", "border-bottom-width");
            set("width", `${field.offsetWidth - px("border-left-width", "border-right-width")}px`);
            set("height", `${height}px`);
            // One line, in the middle.
            set("line-height", `${height - px("padding-top", "padding-bottom")}px`);
            set("white-space", "pre");
        } else {
            set("width", `${field.clientWidth}px`);
            set("height", `${field.clientHeight}px`);
        }
        set("left", "0px");
        set("top", "0px");
        const want = field.getBoundingClientRect();
        const is = copy.getBoundingClientRect();
        set("left", `${want.left + px("border-left-width") - is.left}px`);
        set("top", `${want.top + px("border-top-width") - is.top}px`);
        scrollCopy(field, copy);
    };

    // Splits a long text node, at line breaks, so nothing looks different.
    const split = (node) => {
        for (;;) {
            const end = node.data.indexOf("\n", SPLIT) + 1;
            if (!end || end === node.length) return;
            node = node.splitText(end);
        }
    };

    // The text nodes of the field's copy, and where in its text they start.
    const copyOf = (field) => {
        let copy = copies.get(field);
        if (!copy) {
            copy = document.createElement("div");
            copy.setAttribute("aria-hidden", "true");
            if (field.slot) copy.slot = field.slot;
            copies.set(field, copy);
        }
        if (copy.textContent !== field.value) {
            copy.textContent = field.value;
            split(copy.firstChild);
        }
        if (copy.parentNode !== field.parentNode) field.parentNode.append(copy);
        placeCopy(field, copy);
        sizes.observe(field);
        let length = 0;
        return [...copy.childNodes].map((node) => {
            const start = length;
            length += node.length;
            return { node, start };
        });
    };

    const dropCopies = (keep) => {
        for (const [field, copy] of copies) {
            if (keep.has(field)) continue;
            copy.remove();
            sizes.unobserve(field);
            copies.delete(field);
        }
    };

    // --- Searching

    // Whether only screen readers get to see it.
    const clipped = (element, style) =>
        (style.position === "absolute" || style.position === "fixed") &&
        style.overflowX !== "visible" &&
        (element.offsetWidth <= 1 || element.offsetHeight <= 1);

    // Joins the page's visible text, so matches can span elements like <b>,
    // but not blocks: those are set apart with a line break. White space
    // is collapsed as the page shows it.
    const read = () => {
        const found = [];
        const parts = [];
        let length = 0;
        let apart = false;
        let space = true;

        const block = () => {
            apart = true;
            space = true;
        };
        const add = (piece, text) => {
            if (!text) return;
            if (apart && length) {
                parts.push("\n");
                length += 1;
            }
            apart = false;
            piece.start = length;
            found.push(piece);
            parts.push(text);
            length += text.length;
        };
        const addText = (node, keepSpace) => {
            const data = node.data;
            const folded = fold(data);
            let map = null;
            let text = folded;
            if (/[\u00ad\u200b\u2060\ufeff]/.test(data) || (!keepSpace && (space || /[ \t\n\r\f]/.test(data)))) {
                map = [];
                text = "";
                for (let i = 0; i < data.length; i++) {
                    const c = data[i];
                    if (c === "\u00ad" || c === "\u200b" || c === "\u2060" || c === "\ufeff") continue;
                    if (!keepSpace && (c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f")) {
                        if (space) continue;
                        space = true;
                        text += " ";
                    } else {
                        space = false;
                        text += folded[i];
                    }
                    map.push(i);
                }
            } else if (data) {
                space = false;
            }
            add({ node, field: null, data, map }, text);
        };

        const own = new Set(copies.values());
        const visit = (element) => {
            if (own.has(element)) return;
            const name = element.localName;
            if (name === "br" || SKIP.has(name)) {
                if (name === "br" || getComputedStyle(element).display !== "none") block();
                return;
            }
            if (element.inert) return;
            const style = getComputedStyle(element);
            const display = style.display;
            if (display === "none" || style.contentVisibility === "hidden") return;
            const visible = style.visibility === "visible";
            if (name === "textarea" || (name === "input" && FIELDS.has(element.type))) {
                if (visible && element.value) {
                    block();
                    add({ node: null, field: element, data: element.value, map: null }, fold(element.value));
                }
                block();
                return;
            }
            if (clipped(element, style)) return;
            const inline = display.startsWith("inline") || display.startsWith("ruby") || display === "contents";
            if (!inline) block();
            const keepSpace = /pre(?!-line)|break-spaces/.test(style.whiteSpace);
            const children = (nodes) => {
                for (const child of nodes) {
                    if (child.nodeType === 3) {
                        if (visible) addText(child, keepSpace);
                    } else if (child.nodeType === 1) {
                        visit(child);
                    }
                }
            };
            if (element.shadowRoot) {
                watchRoot(element.shadowRoot);
                children(element.shadowRoot.childNodes);
            } else if (name === "slot" && element.assignedNodes().length) {
                children(element.assignedNodes());
            } else if (name === "details" && !element.open) {
                children([...element.children].filter((c) => c.localName === "summary").slice(0, 1));
            } else {
                children(element.childNodes);
            }
            if (!inline) block();
        };

        const root = document.body || document.documentElement;
        // A plain text file has no scripts that could mind.
        if (!/html|xml/.test(document.contentType))
            for (const pre of document.querySelectorAll("body > pre"))
                for (const node of [...pre.childNodes]) if (node.nodeType === 3) split(node);
        if (root) visit(root);
        return [found, parts.join("")];
    };

    // The last of `list` that `at` puts at or before `x`.
    const lastUpTo = (list, x, at) => {
        let lo = 0;
        let hi = list.length - 1;
        while (lo < hi) {
            const mid = (lo + hi + 1) >> 1;
            if (at(list[mid]) <= x) lo = mid;
            else hi = mid - 1;
        }
        return lo;
    };

    // Finds all matches of `q`, without choosing a current one.
    const collect = (q) => {
        query = q;
        pieces = [];
        matches = [];
        groups = [];
        const needle = fold(q);
        if (!needle) return dropCopies(new Set());
        const [found, text] = read();
        const locate = (index) => {
            const piece = lastUpTo(found, index, (p) => p.start);
            const offset = index - found[piece].start;
            return [piece, found[piece].map ? found[piece].map[offset] : offset];
        };
        pieces = found;
        for (let i = text.indexOf(needle); i !== -1; i = text.indexOf(needle, i + needle.length)) {
            const [from, start] = locate(i);
            const [to, last] = locate(i + needle.length - 1);
            if (matches.length && matches[matches.length - 1].from === from) groups[groups.length - 1][1] += 1;
            else groups.push([matches.length, matches.length + 1]);
            matches.push({ from, start, to, end: last + 1 });
        }
        const fields = new Set();
        for (const m of matches) {
            const piece = pieces[m.from];
            if (piece.field && !fields.has(piece.field)) {
                fields.add(piece.field);
                piece.parts = copyOf(piece.field);
                piece.node = piece.parts[0].node;
            }
        }
        dropCopies(fields);
    };

    const rangeOf = (m) => {
        const at = (piece, offset) => {
            if (!piece.parts) return [piece.node, offset];
            const { node, start } = piece.parts[lastUpTo(piece.parts, offset, (part) => part.start)];
            return [node, offset - start];
        };
        const range = document.createRange();
        range.setStart(...at(pieces[m.from], m.start));
        // From the last character, which may end its node.
        const [node, last] = at(pieces[m.to], m.end - 1);
        range.setEnd(node, last + 1);
        return range;
    };

    const rectOf = (m) => rangeOf(m).getBoundingClientRect();

    // The first of the matches [from, to) of one text that ends below `y`:
    // its lines go down, so there is no need to look at each match.
    const firstBelow = (from, to, y) => {
        while (from < to) {
            const mid = (from + to) >> 1;
            if (rectOf(matches[mid]).bottom > y) to = mid;
            else from = mid + 1;
        }
        return from;
    };

    // The first match on screen, or else the first one after it.
    const firstOnScreen = () => {
        let below = -1;
        for (const [from, to] of groups) {
            const last = rectOf(matches[to - 1]);
            if (last.bottom <= 0 || !last.height) continue;
            let first = firstBelow(from, to, 0);
            if (first < to - 1 && rectOf(matches[first]).top < 0) first += 1;
            if (rectOf(matches[first]).top < innerHeight) return first;
            if (below < 0) below = first;
        }
        return Math.max(below, 0);
    };

    // The matches to mark: all, or those up to a screen away.
    const toMark = () => {
        if (matches.length <= MARKED) return matches;
        const list = [];
        for (const [from, to] of groups) {
            if (rectOf(matches[from]).top > 2 * innerHeight || rectOf(matches[to - 1]).bottom < -innerHeight) continue;
            const visible = firstBelow(from, to, 0);
            const depth = pieces[matches[from].from].parts ? 0 : matches[Math.min(visible, to - 1)].start;
            const most = Math.max(20, Math.min(MARKED, Math.floor(REACH / (depth + 1))));
            const first = to - from <= most ? from : Math.max(visible - (most < MARKED ? 0 : MARKED / 5), from);
            for (let i = first; i < Math.min(to, first + most); i++) list.push(matches[i]);
        }
        return list;
    };

    // The match at or after where match `m` of the earlier `old` pieces was.
    const sameOrNext = (old, m) => {
        const was = old[m.from];
        const piece = pieces.findIndex((p) => (was.field ? p.field === was.field : p.node === was.node));
        if (piece < 0) return -1;
        return matches.findIndex((n) => n.from > piece || (n.from === piece && n.start >= m.start));
    };

    // Searches again after the page changed, staying where it was.
    const refresh = () => {
        clearTimeout(timer);
        timer = 0;
        const [oldPieces, oldMatches, oldCurrent] = [pieces, matches, current];
        const began = performance.now();
        collect(query);
        if (oldCurrent < 0) current = matches.length ? firstOnScreen() : -1;
        else {
            // A text the page made anew isn't found again; its matches
            // most likely have the same numbers.
            current = matches.length === oldMatches.length ? oldCurrent : sameOrNext(oldPieces, oldMatches[oldCurrent]);
            if (current < 0) current = Math.min(oldCurrent, matches.length - 1);
        }
        took = performance.now() - began;
        const same =
            current === oldCurrent &&
            matches.length === oldMatches.length &&
            matches.every((m, i) => {
                const o = oldMatches[i];
                return (
                    m.start === o.start &&
                    m.end === o.end &&
                    pieces[m.from].node === oldPieces[o.from].node &&
                    pieces[m.to].node === oldPieces[o.to].node
                );
            });
        if (!same) {
            // The page made the match's text anew: show it again, unless the
            // user went elsewhere since.
            if (current >= 0 && oldCurrent >= 0 && !left && !oldPieces[oldMatches[oldCurrent].from].node.isConnected)
                reveal();
            mark();
        }
        observer.takeRecords();
    };

    // --- Showing

    const styleRoot = (root) => {
        if (!root.adoptedStyleSheets.includes(sheet)) root.adoptedStyleSheets = [...root.adoptedStyleSheets, sheet];
    };

    const highlight = (name, list, priority) => {
        const marks = new Highlight();
        for (const m of list) {
            marks.add(rangeOf(m));
        }
        marks.priority = priority;
        CSS.highlights.set(name, marks);
    };

    const mark = () => {
        // WebKit doesn't always repaint after highlights change (it waits
        // for e.g. the pointer to move); an animation frame makes it update.
        requestAnimationFrame(() => {});
        if (current < 0) {
            CSS.highlights.delete("uberweb-match");
            CSS.highlights.delete("uberweb-current");
            return;
        }
        styleRoot(document);
        const list = toMark();
        for (const root of new Set([...list, matches[current]].map((m) => pieces[m.from].node.getRootNode())))
            if (root !== document && root.adoptedStyleSheets) styleRoot(root);
        highlight("uberweb-match", list, 1e6);
        highlight("uberweb-current", [matches[current]], 1e6 + 1);
    };

    // The element that shows `node`, also out of shadow trees.
    const parentOf = (node) => {
        if (node.assignedSlot) return node.assignedSlot;
        const parent = node.parentNode;
        return parent && parent.nodeType === 11 ? parent.host : parent && parent.nodeType === 1 ? parent : null;
    };

    const holds = (element, node) => {
        for (let n = node; n; n = parentOf(n)) if (n === element) return true;
        return false;
    };

    // Whether something that stays put while scrolling, such as a header,
    // hides the middle of `rect`.
    const covered = (rect, node) => {
        let hit = document.elementFromPoint((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
        for (; hit; hit = parentOf(hit)) {
            if (holds(hit, node)) return false;
            if (/sticky|fixed/.test(getComputedStyle(hit).position)) return true;
        }
        return false;
    };

    // How far to scroll to bring [from, to] into the middle of the view
    // [start, end], if it isn't in there.
    const shift = (from, to, start, end, force) => {
        if (!force && from >= start && to <= end) return 0;
        return to - from > end - start ? from - start : (from + to - start - end) / 2;
    };

    // Scrolls to the current match, in all that scrolls around it. Returns
    // whether it had to.
    const reveal = () => {
        const { node, field } = pieces[matches[current].from];
        const range = rangeOf(matches[current]);
        let moved = false;
        let rect = range.getBoundingClientRect();
        if (!rect.height) {
            // Not laid out while it is off screen (`content-visibility`).
            parentOf(node)?.scrollIntoView({ block: "center", inline: "nearest", behavior: "instant" });
            rect = range.getBoundingClientRect();
            moved = true;
        }
        let fixed = false;
        const by = (element, left, top) => {
            if (Math.abs(left) < 1 && Math.abs(top) < 1) return;
            element.scrollBy({ left, top, behavior: "instant" });
            const now = range.getBoundingClientRect();
            if (now.top !== rect.top || now.left !== rect.left) moved = true;
            rect = now;
        };
        for (let e = parentOf(node); e && e !== document.documentElement; e = parentOf(e)) {
            const style = getComputedStyle(e);
            if (e !== document.scrollingElement && e !== document.body && /auto|scroll|hidden/.test(style.overflow)) {
                const box = e.getBoundingClientRect();
                const [left, top] = [box.left + e.clientLeft, box.top + e.clientTop];
                const across = e.scrollWidth > e.clientWidth && style.overflowX !== "visible";
                const down = e.scrollHeight > e.clientHeight && style.overflowY !== "visible";
                by(
                    e,
                    across ? shift(rect.left, rect.right, left, left + e.clientWidth) : 0,
                    down ? shift(rect.top, rect.bottom, top, top + e.clientHeight) : 0,
                );
                if (field && e === copies.get(field)) {
                    field.scrollTop = e.scrollTop;
                    field.scrollLeft = e.scrollLeft;
                }
            }
            if (style.position === "fixed") fixed = true;
        }
        if (fixed) return moved;
        const view = document.documentElement;
        const [width, height] = [Math.min(view.clientWidth, innerWidth) || innerWidth, innerHeight];
        const seen = rect.top >= 0 && rect.bottom <= height && rect.left >= 0 && rect.right <= width;
        const hidden = seen && covered(rect, field || node);
        by(window, shift(rect.left, rect.right, 0, width), shift(rect.top, rect.bottom, 0, height, hidden));
        return moved;
    };

    let shown = 0;
    // Whether the user did something in the page since.
    let left = false;
    const leave = () => {
        left = true;
    };
    const LEAVING = ["wheel", "pointerdown", "keydown", "touchmove"];

    const show = () => {
        shown = performance.now();
        left = false;
        if (current < 0) return mark();
        const moved = reveal();
        mark();
        if (!moved) return;
        // Content that gets laid out only as it comes on screen moves it.
        const match = matches[current];
        requestAnimationFrame(() =>
            requestAnimationFrame(() => {
                if (matches[current] === match) reveal();
            }),
        );
    };

    // --- Following the page

    let timer = 0;
    let took = 0;
    let reported = "0 0";
    let waiting = null;

    const status = () => `${current + 1} ${matches.length}`;

    // Search again soon, but leave the page most of its time.
    const changed = () => {
        if (query === null || timer) return;
        timer = setTimeout(
            () => {
                refresh();
                if (waiting && status() !== reported) {
                    reported = status();
                    waiting(reported);
                    waiting = null;
                }
            },
            Math.max(300, took * 20),
        );
    };

    const ours = (node) => {
        for (const copy of copies.values()) if (copy.contains(node)) return true;
        return false;
    };
    const observer = new MutationObserver((records) => {
        const theirs = (r) =>
            !ours(r.target) && !(r.type === "childList" && [...r.addedNodes, ...r.removedNodes].every(ours));
        if (records.some(theirs)) changed();
    });
    const watchRoot = (root) =>
        observer.observe(root, {
            subtree: true,
            childList: true,
            characterData: true,
            attributes: true,
            attributeFilter: ["class", "style", "hidden", "open", "inert"],
        });
    const sizes = new ResizeObserver((entries) => {
        for (const { target } of entries) {
            const copy = copies.get(target);
            if (copy) placeCopy(target, copy);
        }
    });
    const resized = () => {
        // The find bar opening may have hidden the match.
        if (current >= 0 && performance.now() - shown < 1000) reveal();
        changed();
    };
    let scrolling = 0;
    const scrolled = (event) => {
        const copy = copies.get(event.target);
        if (copy) scrollCopy(event.target, copy);
        if (scrolling || matches.length <= MARKED) return;
        scrolling = setTimeout(() => {
            mark();
            scrolling = 0;
        }, 100);
    };

    const start = (q) => {
        const old = current < 0 ? null : [pieces, matches[current]];
        if (query === null) {
            watchRoot(document);
            document.addEventListener("scroll", scrolled, true);
            document.addEventListener("input", changed, true);
            addEventListener("resize", resized);
            for (const type of LEAVING) addEventListener(type, leave, { capture: true, passive: true });
            // A page gone back to starts afresh.
            addEventListener("pagehide", clear, { once: true });
        }
        clearTimeout(timer);
        timer = 0;
        const began = performance.now();
        collect(q);
        current = -1;
        if (matches.length) {
            // While the query is typed, stay at the match it began with.
            if (old) current = sameOrNext(...old);
            const rect = current < 0 ? null : rectOf(matches[current]);
            if (!rect || !rect.height || rect.bottom < 0 || rect.top > innerHeight) current = firstOnScreen();
        }
        took = performance.now() - began;
        show();
        observer.takeRecords();
    };

    const step = (q, by) => {
        if (q !== query) return start(q);
        if (timer) refresh();
        if (matches.length) current = (current + by + matches.length) % matches.length;
        show();
    };

    const clear = () => {
        if (query === null) return;
        clearTimeout(timer);
        timer = 0;
        observer.disconnect();
        document.removeEventListener("scroll", scrolled, true);
        document.removeEventListener("input", changed, true);
        removeEventListener("resize", resized);
        for (const type of LEAVING) removeEventListener(type, leave, true);
        removeEventListener("pagehide", clear);
        dropCopies(new Set());
        const roots = new Set(pieces.filter((p) => p.node).map((p) => p.node.getRootNode()));
        for (const root of roots.add(document))
            if (root.adoptedStyleSheets?.includes(sheet))
                root.adoptedStyleSheets = [...root.adoptedStyleSheets].filter((s) => s !== sheet);
        query = null;
        pieces = [];
        matches = [];
        groups = [];
        current = -1;
        mark();
    };

    window.__uberwebFind = (op, q, css) => {
        if (op === "watch") {
            waiting?.(reported);
            return new Promise((resolve) => {
                waiting = resolve;
            });
        }
        if (!sheet) {
            sheet = new CSSStyleSheet();
            sheet.replaceSync(css);
        }
        if (op === "find") start(q);
        else if (op === "next") step(q, 1);
        else if (op === "previous") step(q, -1);
        else {
            clear();
            waiting?.("0 0");
            waiting = null;
        }
        reported = status();
        return reported;
    };
}

return window.__uberwebFind(op, query, css);
