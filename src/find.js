// Find in page, run in the "uberweb" script world so pages can't see it.
// Called as a function body with `op` ("find", "next", "previous" or
// "clear") and `query`. Returns "<current> <count>", 1-based, or "0 0".
//
// Matches are marked with the CSS Highlight API; the browser's user style
// sheet gives `uberweb-match` and `uberweb-current` their colors.

const MAX = 1000;

if (!window.__uberwebFind) {
    let query = null;
    let ranges = [];
    let current = -1;

    const skip = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE"]);

    // All matches of `q` in the page's visible text, case-insensitive.
    // Text nodes are joined, so a match can span elements like <b>.
    const collect = (q) => {
        query = q;
        ranges = [];
        current = -1;
        const root = document.body || document.documentElement;
        if (!root || !q) return;
        const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
            acceptNode(node) {
                const parent = node.parentElement;
                if (!parent || skip.has(parent.tagName)) return NodeFilter.FILTER_REJECT;
                if (parent.checkVisibility && !parent.checkVisibility({ visibilityProperty: true }))
                    return NodeFilter.FILTER_REJECT;
                return NodeFilter.FILTER_ACCEPT;
            },
        });
        const nodes = [];
        const starts = [];
        let text = "";
        for (let node; (node = walker.nextNode()); ) {
            nodes.push(node);
            starts.push(text.length);
            text += node.data;
        }
        // Offset in the joined text -> [node, offset in node].
        const locate = (offset, isEnd) => {
            let lo = 0;
            let hi = nodes.length - 1;
            while (lo < hi) {
                const mid = (lo + hi + 1) >> 1;
                if (starts[mid] < offset || (!isEnd && starts[mid] === offset)) lo = mid;
                else hi = mid - 1;
            }
            return [nodes[lo], offset - starts[lo]];
        };
        // Lowercasing per character keeps offsets aligned with `text`.
        const lower = Array.from(text, (c) => (c.toLowerCase().length === c.length ? c.toLowerCase() : c)).join("");
        const needle = q.toLowerCase();
        for (let i = lower.indexOf(needle); i !== -1 && ranges.length < MAX; i = lower.indexOf(needle, i + needle.length)) {
            const range = document.createRange();
            range.setStart(...locate(i, false));
            range.setEnd(...locate(i + needle.length, true));
            ranges.push(range);
        }
    };

    const show = () => {
        // WebKit doesn't always repaint after highlights change (it waits for
        // e.g. the pointer to move); an animation frame makes it update.
        requestAnimationFrame(() => {});
        CSS.highlights.set("uberweb-match", new Highlight(...ranges));
        if (current < 0) {
            CSS.highlights.delete("uberweb-current");
            return;
        }
        const range = ranges[current];
        CSS.highlights.set("uberweb-current", new Highlight(range));
        let rect = range.getBoundingClientRect();
        const inView = () => rect.top >= 0 && rect.bottom <= innerHeight && rect.left >= 0 && rect.right <= innerWidth;
        if (!inView()) {
            // Scrolls nested scroll containers too, then centers the match.
            range.startContainer.parentElement.scrollIntoView({ block: "nearest", inline: "nearest" });
            rect = range.getBoundingClientRect();
            if (!inView()) scrollBy(rect.left < 0 || rect.right > innerWidth ? rect.left - innerWidth / 2 : 0, rect.top - innerHeight / 2);
        }
    };

    const stale = (q) => q !== query || (ranges.length > 0 && !ranges[0].startContainer.isConnected);

    window.__uberwebFind = {
        find(q) {
            collect(q);
            // Start at the first match on screen, like other browsers.
            if (ranges.length) {
                const first = ranges.findIndex((r) => r.getBoundingClientRect().bottom >= 0);
                current = first === -1 ? 0 : first;
            }
            show();
        },
        next(q) {
            if (stale(q)) return this.find(q);
            if (ranges.length) current = (current + 1) % ranges.length;
            show();
        },
        previous(q) {
            if (stale(q)) return this.find(q);
            if (ranges.length) current = (current - 1 + ranges.length) % ranges.length;
            show();
        },
        clear() {
            query = null;
            ranges = [];
            current = -1;
            CSS.highlights.delete("uberweb-match");
            CSS.highlights.delete("uberweb-current");
            requestAnimationFrame(() => {});
        },
        status: () => `${current + 1} ${ranges.length}`,
    };
}

window.__uberwebFind[op](query);
return window.__uberwebFind.status();
