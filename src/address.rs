//! Turning what the user typed into a URI WebKit can load.

use std::net::IpAddr;

use webkit6::glib;

/// URI schemes without `//` that are loaded as typed.
const OPAQUE_SCHEMES: &[&str] = &["about:", "data:", "view-source:"];

/// Full URIs pass through, existing paths become `file://` URIs, things that
/// look like a host get `https://`, and everything else becomes a search.
/// Hosts matching `http_hosts` get `http://` instead.
/// `search` is the configured search URL with `{}` for the terms.
pub fn resolve(input: &str, search: &str, http_hosts: &[HostPattern]) -> String {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    if input.contains("://") || OPAQUE_SCHEMES.iter().any(|s| lower.starts_with(s)) {
        input.to_owned()
    } else if let Ok(path) = std::fs::canonicalize(input) {
        format!("file://{}", path.display())
    } else if looks_like_host(input) {
        let scheme = if is_http_host(input, http_hosts) {
            "http"
        } else {
            "https"
        };
        format!("{scheme}://{input}")
    } else {
        search.replace("{}", &glib::Uri::escape_string(input, None, true))
    }
}

/// `example.com`, `example.com/path`, `localhost:8080`, but not `rust traits`.
fn looks_like_host(input: &str) -> bool {
    let host = input.split(['/', '?', '#']).next().unwrap_or_default();
    !input.contains(char::is_whitespace)
        && !host.is_empty()
        && (host.contains('.') || host.contains(':') || host.eq_ignore_ascii_case("localhost"))
}

/// Hosts that typed addresses open with `http://`: this machine and the
/// local network, whose servers rarely have certificates.
pub const DEFAULT_HTTP_HOSTS: &[&str] = &[
    "localhost",
    "*.localhost",
    "127.0.0.0/8",
    "::1",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "fc00::/7",
    "fe80::/10",
    "*.local",
    "*.lan",
    "*.home.arpa",
];

/// A host, a `*.` suffix that matches the names under it, or an IP address
/// or network in CIDR notation (`192.168.0.0/16`).
#[derive(Clone, Debug, PartialEq)]
pub enum HostPattern {
    Name(String),
    Suffix(String),
    Network(IpAddr, u8),
}

impl HostPattern {
    pub fn parse(pattern: &str) -> Result<HostPattern, String> {
        // `[::1]` as written in addresses, or `::1`.
        let pattern = pattern.trim().to_ascii_lowercase().replace(['[', ']'], "");
        let pattern = pattern.as_str();
        if let Some(suffix) = pattern.strip_prefix("*.") {
            if suffix.is_empty() || suffix.contains(['*', '/', ':']) {
                return Err(format!("`{pattern}` isn't a valid `*.` suffix"));
            }
            return Ok(HostPattern::Suffix(format!(".{suffix}")));
        }
        let (address, bits) = match pattern.split_once('/') {
            Some((address, bits)) => (address, Some(bits)),
            None => (pattern, None),
        };
        match (address.parse::<IpAddr>(), bits) {
            (Ok(ip), bits) => {
                let max = if ip.is_ipv4() { 32 } else { 128 };
                let bits = match bits {
                    None => max,
                    Some(bits) => bits.parse().ok().filter(|b| *b <= max).ok_or_else(|| {
                        format!("`{pattern}` needs a prefix length from 0 to {max}")
                    })?,
                };
                Ok(HostPattern::Network(ip, bits))
            }
            (Err(_), None) if !pattern.is_empty() && !pattern.contains(['*', ':']) => {
                Ok(HostPattern::Name(pattern.to_owned()))
            }
            _ => Err(format!(
                "`{pattern}` isn't a host, `*.` suffix, IP address or network"
            )),
        }
    }

    /// Whether `host`, lowercase and without brackets or port, matches.
    fn matches(&self, host: &str) -> bool {
        match self {
            HostPattern::Name(name) => host == name,
            HostPattern::Suffix(suffix) => host.ends_with(suffix.as_str()),
            HostPattern::Network(network, bits) => match (network, host.parse::<IpAddr>()) {
                (IpAddr::V4(n), Ok(IpAddr::V4(ip))) => {
                    same_prefix(u32::from(*n).into(), u32::from(ip).into(), *bits, 32)
                }
                (IpAddr::V6(n), Ok(IpAddr::V6(ip))) => {
                    same_prefix(u128::from(*n), u128::from(ip), *bits, 128)
                }
                _ => false,
            },
        }
    }
}

/// Whether the first `bits` of `width`-bit addresses `a` and `b` agree.
fn same_prefix(a: u128, b: u128, bits: u8, width: u32) -> bool {
    let shift = width - u32::from(bits);
    a.checked_shr(shift).unwrap_or(0) == b.checked_shr(shift).unwrap_or(0)
}

/// Whether the host of `input`, an address without a scheme like
/// `localhost:8080/path` or `[::1]:80`, matches one of `patterns`.
fn is_http_host(input: &str, patterns: &[HostPattern]) -> bool {
    let authority = input.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    let host = host.to_ascii_lowercase();
    patterns.iter().any(|p| p.matches(&host))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = "https://search.test/?q={}";

    fn patterns(patterns: &[&str]) -> Vec<HostPattern> {
        patterns
            .iter()
            .map(|p| HostPattern::parse(p).unwrap())
            .collect()
    }

    fn resolve(input: &str, search: &str) -> String {
        super::resolve(input, search, &patterns(DEFAULT_HTTP_HOSTS))
    }

    #[test]
    fn http_hosts_are_configurable() {
        let custom = patterns(&["dev.test", "*.corp", "203.0.113.0/24", "[2001:db8::]/32"]);
        let resolve = |input| super::resolve(input, SEARCH, &custom);
        assert_eq!(resolve("dev.test:3000"), "http://dev.test:3000");
        assert_eq!(resolve("wiki.CORP/x"), "http://wiki.CORP/x");
        assert_eq!(resolve("corp.example"), "https://corp.example");
        assert_eq!(resolve("203.0.113.9"), "http://203.0.113.9");
        assert_eq!(resolve("203.0.114.9"), "https://203.0.114.9");
        assert_eq!(resolve("[2001:db8:1::5]"), "http://[2001:db8:1::5]");
        assert_eq!(resolve("localhost"), "https://localhost");
        assert_eq!(
            super::resolve("localhost", SEARCH, &[]),
            "https://localhost"
        );
        assert_eq!(
            patterns(&["0.0.0.0/0"])[0],
            HostPattern::Network("0.0.0.0".parse().unwrap(), 0)
        );
        assert!(super::resolve("8.8.8.8", SEARCH, &patterns(&["0.0.0.0/0"])).starts_with("http:"));
        for bad in [
            "*.",
            "a*b",
            "10.0.0.0/33",
            "::1/129",
            "10.0.0.0/x",
            "",
            "*.a/b",
        ] {
            assert!(HostPattern::parse(bad).is_err(), "{bad}");
        }
    }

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
        assert_eq!(resolve("localhost:8080", SEARCH), "http://localhost:8080");
        assert_eq!(resolve("LocalHost/x", SEARCH), "http://LocalHost/x");
        assert_eq!(resolve("app.localhost", SEARCH), "http://app.localhost");
        assert_eq!(
            resolve("127.0.0.1:3000/a", SEARCH),
            "http://127.0.0.1:3000/a"
        );
        assert_eq!(resolve("127.1.2.3", SEARCH), "http://127.1.2.3");
        assert_eq!(resolve("[::1]:8080", SEARCH), "http://[::1]:8080");
        for local in [
            "192.168.1.1",
            "10.0.0.5:8080/admin",
            "172.16.0.1",
            "169.254.1.1",
            "[fd00::1]",
            "[fe80::1]:80",
            "nas.local",
            "Router.LAN",
            "printer.home.arpa",
        ] {
            assert_eq!(resolve(local, SEARCH), format!("http://{local}"));
        }
        assert_eq!(resolve("172.32.0.1", SEARCH), "https://172.32.0.1");
        assert_eq!(resolve("8.8.8.8", SEARCH), "https://8.8.8.8");
        assert_eq!(resolve("[2001:db8::1]", SEARCH), "https://[2001:db8::1]");
        assert_eq!(resolve("plan.example", SEARCH), "https://plan.example");
        assert_eq!(resolve("localhost.test", SEARCH), "https://localhost.test");
        assert_eq!(
            resolve("rust traits", SEARCH),
            "https://search.test/?q=rust%20traits"
        );
        assert_eq!(resolve("a&b", SEARCH), "https://search.test/?q=a%26b");
    }
}
