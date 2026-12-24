// Stands in for Encrypted Media Extensions, which WebKitGTK is built
// without, in the page's own world before its scripts run. Evaluates to a
// function, which the extension calls with `report`: a native function
// that tells uberweb the page goes to play DRM video, so it shows the page
// with Chromium. (Not WebKit's console: ephemeral sessions don't pass
// console messages on.)
//
// Pages often only ask whether DRM works, so asking isn't reported: the
// stand-ins say that Widevine, which Chromium has, works, and only attaching
// keys to a video element, or starting a key session, which a page does to
// play protected media, is. But a page that takes WebKit for Safari may ask
// for Apple's FairPlay alone and gives up without it: asking
// for other systems and not for Widevine, too, is reported.
(report) => {
    if (navigator.requestMediaKeySystemAccess || !window.isSecureContext) return;
    // Never settles: the page is about to be shown by Chromium instead.
    const pending = () => new Promise(() => {});

    class MediaKeySession extends EventTarget {
        constructor() {
            super();
            this.sessionId = "";
            this.expiration = NaN;
            this.closed = pending();
            this.keyStatuses = new Map();
            this.onmessage = null;
            this.onkeystatuseschange = null;
        }
        generateRequest() {
            report();
            return pending();
        }
        load() {
            report();
            return pending();
        }
        update() {
            return pending();
        }
        close() {
            return Promise.resolve();
        }
        remove() {
            return Promise.resolve();
        }
    }
    class MediaKeys {
        createSession() {
            return new MediaKeySession();
        }
        setServerCertificate() {
            return Promise.resolve(true);
        }
        getStatusForPolicy() {
            return Promise.resolve("usable");
        }
    }
    class MediaKeySystemAccess {
        #configuration;
        constructor(keySystem, configuration) {
            this.keySystem = keySystem;
            this.#configuration = configuration;
        }
        getConfiguration() {
            return this.#configuration;
        }
        createMediaKeys() {
            return Promise.resolve(new MediaKeys());
        }
    }

    // Whether the page asked for a system that Chromium has, and whether it's
    // being waited for after asking for another.
    let askedForOurs = false;
    let waiting = false;
    const askedForOther = () => {
        if (askedForOurs || waiting) return;
        waiting = true;
        // Pages that go through the systems ask for Widevine soon after.
        setTimeout(() => {
            waiting = false;
            if (!askedForOurs) report();
        }, 1000);
    };

    const define = (object, name, value) =>
        Object.defineProperty(object, name, { value, configurable: true, writable: true });
    define(Navigator.prototype, "requestMediaKeySystemAccess", function (keySystem, configurations) {
        if (typeof keySystem !== "string" || !keySystem) {
            return Promise.reject(new TypeError("Invalid key system"));
        }
        if (keySystem !== "com.widevine.alpha" && keySystem !== "org.w3.clearkey") {
            // Not every page means to play what it asks for: Apple's and
            // Microsoft's are what those that do settle on.
            if (/^com\.(apple|microsoft)\./.test(keySystem)) askedForOther();
            return Promise.reject(new DOMException("Unsupported key system", "NotSupportedError"));
        }
        askedForOurs = true;
        const configuration = (configurations && configurations[0]) || {};
        return Promise.resolve(new MediaKeySystemAccess(keySystem, configuration));
    });
    define(HTMLMediaElement.prototype, "setMediaKeys", function (keys) {
        if (keys) report();
        return keys ? pending() : Promise.resolve();
    });
    Object.defineProperty(HTMLMediaElement.prototype, "mediaKeys", {
        get: () => null,
        configurable: true,
    });
    define(window, "MediaKeys", MediaKeys);
    define(window, "MediaKeySession", MediaKeySession);
    define(window, "MediaKeySystemAccess", MediaKeySystemAccess);
}
