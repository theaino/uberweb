// Cosmetic filters the content blocker can't apply, run in a script world of
// their own: `hideSelectors` are plain CSS selectors to hide, `filters` are
// adblock-rust's procedural filters, like
// `{"selector": [{"type": "css-selector", "arg": "div"},
//                {"type": "has-text", "arg": "Sponsored"}],
//   "action": {"type": "remove"}}`.
// Procedural filters run again as the page changes.
(function (hideSelectors, filters) {
    'use strict';

    // A pattern from a filter: `/regex/flags`, or text matched as is
    // (anywhere in the subject, or all of it if `whole`).
    function pattern(arg, whole) {
        arg = unquote(arg.trim());
        const regex = /^\/(.+)\/([a-z]*)$/s.exec(arg);
        if (regex) {
            return new RegExp(regex[1], regex[2]);
        }
        const escaped = arg.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
        return new RegExp(whole ? `^${escaped}$` : escaped);
    }

    function unquote(text) {
        const quoted = /^(["'])(.*)\1$/s.exec(text);
        return quoted ? quoted[2] : text;
    }

    // `name="value"` or `name: value`, where either part may be a pattern.
    function pair(arg, separator) {
        const at = arg.search(separator);
        if (at < 0) {
            return [pattern(arg, true), null];
        }
        return [
            pattern(arg.slice(0, at), true),
            pattern(arg.slice(at).replace(separator, ''), true),
        ];
    }

    const all = () => Array.from(document.querySelectorAll('*'));

    // Each operator takes the elements so far, or `null` before the first,
    // which stands for the whole document, and returns the next ones.
    const operators = {
        'css-selector'(arg, elements) {
            if (elements === null) {
                return Array.from(document.querySelectorAll(arg));
            }
            const rest = arg.trimStart();
            const combinator = rest[0];
            if (combinator === '+' || combinator === '~') {
                const selector = rest.slice(1).trim();
                return elements.flatMap(element => {
                    const found = [];
                    for (let sibling = element.nextElementSibling; sibling;
                        sibling = sibling.nextElementSibling) {
                        if (sibling.matches(selector)) {
                            found.push(sibling);
                        }
                        if (combinator === '+') {
                            break;
                        }
                    }
                    return found;
                });
            }
            if (combinator === '>' || rest !== arg) {
                // A child or descendant selector.
                return elements.flatMap(element =>
                    Array.from(element.querySelectorAll(`:scope ${rest}`)));
            }
            // More of the same compound selector, like `.ad` after `div`.
            return elements.filter(element => element.matches(arg));
        },
        'has-text'(arg, elements) {
            const regex = pattern(arg, false);
            return (elements ?? all()).filter(element => regex.test(element.textContent));
        },
        'min-text-length'(arg, elements) {
            const length = parseInt(arg, 10);
            return (elements ?? all()).filter(element => element.textContent.length >= length);
        },
        'matches-attr'(arg, elements) {
            const [name, value] = pair(arg, /\s*=\s*/);
            return (elements ?? all()).filter(element =>
                Array.from(element.attributes).some(attribute =>
                    name.test(attribute.name) && (value === null || value.test(attribute.value))));
        },
        'matches-css'(arg, elements) {
            return matchesCss(arg, elements, null);
        },
        'matches-css-before'(arg, elements) {
            return matchesCss(arg, elements, '::before');
        },
        'matches-css-after'(arg, elements) {
            return matchesCss(arg, elements, '::after');
        },
        'matches-path'(arg, elements) {
            const regex = pattern(arg, false);
            return regex.test(location.pathname + location.search) ? elements : [];
        },
        'upward'(arg, elements) {
            const steps = Number(arg);
            return (elements ?? []).map(element => {
                if (Number.isInteger(steps) && steps > 0) {
                    for (let i = 0; i < steps && element; i++) {
                        element = element.parentElement;
                    }
                    return element;
                }
                return element.parentElement && element.parentElement.closest(arg);
            }).filter(Boolean);
        },
        'xpath'(arg, elements) {
            return (elements ?? [document]).flatMap(context => {
                const result = document.evaluate(arg, context, null,
                    XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
                const found = [];
                for (let i = 0; i < result.snapshotLength; i++) {
                    const node = result.snapshotItem(i);
                    if (node.nodeType === Node.ELEMENT_NODE) {
                        found.push(node);
                    }
                }
                return found;
            });
        },
    };

    function matchesCss(arg, elements, pseudo) {
        const [property, value] = pair(arg, /\s*:\s*/);
        return (elements ?? all()).filter(element => {
            const style = getComputedStyle(element, pseudo);
            return Array.from(style).some(name => property.test(name)
                && (value === null || value.test(style.getPropertyValue(name))));
        });
    }

    function select(filter) {
        let elements = null;
        for (const { type, arg } of filter.selector) {
            const operator = operators[type];
            if (!operator) {
                return [];
            }
            elements = operator(arg, elements);
            if (elements !== null && elements.length === 0) {
                return [];
            }
        }
        return elements ?? [];
    }

    // Elements an action was applied to, per filter, so each is done once.
    const done = filters.map(() => new WeakSet());

    function act(action, element) {
        switch (action?.type) {
        case undefined:
            element.style.setProperty('display', 'none', 'important');
            break;
        case 'remove':
            element.remove();
            break;
        case 'style':
            element.style.cssText += `;${action.arg}`;
            break;
        case 'remove-attr':
            for (const name of action.arg.split('|')) {
                element.removeAttribute(name.trim());
            }
            break;
        case 'remove-class':
            for (const name of action.arg.split('|')) {
                element.classList.remove(name.trim());
            }
            break;
        }
    }

    function run() {
        filters.forEach((filter, i) => {
            let elements;
            try {
                elements = select(filter);
            } catch (e) {
                return; // An invalid selector or pattern.
            }
            for (const element of elements) {
                if (!done[i].has(element)) {
                    done[i].add(element);
                    act(filter.action, element);
                }
            }
        });
    }

    // Each selector in a rule of its own: one invalid selector would void
    // a whole selector list.
    function addStyleSheet() {
        if (hideSelectors.length === 0) {
            return;
        }
        const style = document.createElement('style');
        style.textContent = hideSelectors
            .map(selector => `${selector} { display: none !important; }`)
            .join('\n');
        (document.head ?? document.documentElement).append(style);
    }

    let scheduled = false;
    function schedule() {
        if (!scheduled) {
            scheduled = true;
            setTimeout(() => {
                scheduled = false;
                run();
            }, 50);
        }
    }

    function start() {
        addStyleSheet();
        if (filters.length > 0) {
            run();
            new MutationObserver(schedule).observe(document.documentElement, {
                childList: true,
                subtree: true,
                characterData: true,
                attributes: true,
            });
        }
    }

    // The document has no root element yet when a page starts loading.
    if (document.documentElement) {
        start();
    } else {
        const waiting = new MutationObserver(() => {
            if (document.documentElement) {
                waiting.disconnect();
                start();
            }
        });
        waiting.observe(document, { childList: true });
    }
})
