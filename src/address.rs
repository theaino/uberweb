//! Turning what the user typed into a URI WebKit can load.

use webkit6::glib;

/// URI schemes without `//` that are loaded as typed.
const OPAQUE_SCHEMES: &[&str] = &["about:", "data:", "view-source:"];

/// Full URIs pass through, existing paths become `file://` URIs, things that
/// look like a host get `https://`, and everything else becomes a search.
/// `search` is the configured search URL with `{}` for the terms.
pub fn resolve(input: &str, search: &str) -> String {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    if input.contains("://") || OPAQUE_SCHEMES.iter().any(|s| lower.starts_with(s)) {
        input.to_owned()
    } else if let Ok(path) = std::fs::canonicalize(input) {
        format!("file://{}", path.display())
    } else if looks_like_host(input) {
        format!("https://{input}")
    } else {
        search.replace("{}", &glib::Uri::escape_string(input, None, true))
    }
}

/// `example.com`, `example.com/path`, `localhost:8080`, but not `rust traits`.
fn looks_like_host(input: &str) -> bool {
    let host = input.split(['/', '?', '#']).next().unwrap_or_default();
    !input.contains(char::is_whitespace)
        && !host.is_empty()
        && (host.contains('.') || host.contains(':') || host == "localhost")
}

#[cfg(test)]
mod tests {
    use super::resolve;

    const SEARCH: &str = "https://search.test/?q={}";

    #[test]
    fn resolves_inputs() {
        assert_eq!(resolve("https://a.test/x", SEARCH), "https://a.test/x");
        assert_eq!(resolve("about:blank", SEARCH), "about:blank");
        assert_eq!(
            resolve("data:text/html,<b>hi</b>", SEARCH),
            "data:text/html,<b>hi</b>"
        );
        assert_eq!(
            resolve("view-source:https://a.test", SEARCH),
            "view-source:https://a.test"
        );
        assert_eq!(
            resolve("example.com/path", SEARCH),
            "https://example.com/path"
        );
        assert_eq!(resolve("localhost:8080", SEARCH), "https://localhost:8080");
        assert_eq!(
            resolve("rust traits", SEARCH),
            "https://search.test/?q=rust%20traits"
        );
        assert_eq!(resolve("a&b", SEARCH), "https://search.test/?q=a%26b");
    }
}
