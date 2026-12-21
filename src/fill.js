// Fills a login or a 2FA code into the page's top frame. Run as the body of
// an async function in uberweb's own script world, with these arguments:
//   op: "login", "totp", or "probe"
//   username, password: for "login"; username may be empty
//   code: for "totp"
// Returns what was filled: "username password", "password", "username",
// "code", or "" when no field fits. "probe" fills nothing, and returns
// "password" when the page has a password field, "code" when it has a
// field for a 2FA code, else "".
//
// The world is apart from the page's scripts, but shares the DOM, so the
// `input` and `change` events reach the page's own listeners, as typing would.

const usable = (input) =>
    !input.disabled &&
    !input.readOnly &&
    input.getClientRects().length > 0 &&
    getComputedStyle(input).visibility !== "hidden";
const textual = (input) => ["text", "email", "tel", "number"].includes(input.type);
const fill = (input, value) => {
    input.focus();
    input.value = value;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
};
// A field for a 2FA code: marked as one, or a short one named like one.
const codeLike = (input) =>
    input.autocomplete === "one-time-code" ||
    (textual(input) &&
        (input.inputMode === "numeric" || ["number", "tel"].includes(input.type) ||
            (input.maxLength >= 6 && input.maxLength <= 8)) &&
        /otp|totp|2fa|mfa|one.?time|two.?factor|verif|auth|token|code/i.test(
            [input.name, input.id, input.placeholder, input.getAttribute("aria-label")].join(" "),
        ));
const inputs = [...document.querySelectorAll("input")].filter(usable);
const active = inputs.includes(document.activeElement) ? document.activeElement : null;
const filled = [];

if (op === "login") {
    const passwordFields = inputs.filter((i) => i.type === "password");
    const passwordField = active?.type === "password" ? active : passwordFields[0];
    let userField;
    if (passwordField) {
        // The last text field before the password field.
        userField = inputs
            .filter(
                (i) =>
                    textual(i) &&
                    passwordField.compareDocumentPosition(i) & Node.DOCUMENT_POSITION_PRECEDING,
            )
            .pop();
    } else {
        // A form that asks for the username first, and the password on a
        // page of its own.
        userField =
            (active && textual(active) && active) ||
            inputs.find((i) => textual(i) && /username|email/.test(i.autocomplete)) ||
            inputs.find((i) => i.type === "email");
    }
    if (userField && username) {
        fill(userField, username);
        filled.push("username");
    }
    if (passwordField) {
        fill(passwordField, password);
        filled.push("password");
    }
} else if (op === "probe") {
    if (inputs.some((i) => i.type === "password")) {
        filled.push("password");
    } else if (inputs.some(codeLike)) {
        filled.push("code");
    }
} else if (op === "totp") {
    const field =
        (active && textual(active) && active) ||
        inputs.find((i) => i.autocomplete === "one-time-code") ||
        inputs.find(codeLike) ||
        inputs.find((i) => textual(i) && !i.value);
    if (field) {
        fill(field, code);
        filled.push("code");
    }
}
return filled.join(" ");
