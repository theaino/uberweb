//! Turns filter lists into what WebKit and the web process extension use:
//! content-blocker rules, and a serialized adblock-rust engine.

use std::collections::{HashMap, HashSet};

use adblock::Engine;
use adblock::content_blocking::{CbAction, CbRule, CbTrigger, CbType};
use adblock::lists::{FilterFormat, FilterSet, ParseOptions};
use adblock::resources::PermissionMask;

use super::resources::TRUSTED;

/// The most rules WebKit compiles into one content-blocker filter.
pub const MAX_RULES: usize = 150_000;

/// A filter list's text, and whether it may use the scriptlets uBO only
/// lets trusted lists use.
pub struct List {
    pub text: String,
    pub trusted: bool,
}

/// Whether a list from `url`, or a local file if `None`, is trusted:
/// uBlock Origin's own lists and the user's files are, like in uBO.
pub fn trusted(url: Option<&str>) -> bool {
    url.is_none_or(|url| url.starts_with("https://ublockorigin.github.io/uAssets/"))
}

fn parse_options(list: &List) -> ParseOptions {
    ParseOptions {
        format: if is_hosts_file(&list.text) {
            FilterFormat::Hosts
        } else {
            FilterFormat::Standard
        },
        permissions: if list.trusted {
            TRUSTED
        } else {
            PermissionMask::default()
        },
        ..ParseOptions::default()
    }
}

/// Whether a list is in hosts-file format (`0.0.0.0 ads.example`), going by
/// its first rule.
fn is_hosts_file(list: &str) -> bool {
    list.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with(['!', '#', '[']))
        .and_then(|line| line.split_whitespace().next())
        .is_some_and(|first| first.parse::<std::net::IpAddr>().is_ok())
}

/// An adblock-rust engine with all of `lists`, serialized for the web
/// process extension. Resources aren't part of it.
pub fn engine(lists: &[List]) -> Vec<u8> {
    let mut set = FilterSet::new(false);
    for list in lists {
        set.add_filter_list(list.text.clone(), parse_options(list));
    }
    Engine::new_with_filter_set(set).serialize()
}

/// Converts filter lists into WebKit content-blocker JSON, in parts of at
/// most [`MAX_RULES`] rules. Pages on the `allow`ed hosts, and their
/// subdomains, are left alone. Without `network`, only the rules that hide
/// elements are kept, for when the web process extension handles requests.
pub fn content_blocker(
    lists: &[List],
    allow: &[String],
    network: bool,
) -> Result<Vec<String>, String> {
    content_blocker_in_parts(lists, allow, network, MAX_RULES)
}

/// [`content_blocker`] with at most `max_rules` rules per part.
fn content_blocker_in_parts(
    lists: &[List],
    allow: &[String],
    network: bool,
    max_rules: usize,
) -> Result<Vec<String>, String> {
    let mut set = FilterSet::new(true);
    let mut unhide = Unhide::default();
    for list in lists {
        set.add_filter_list(unhide.take_from(&list.text), parse_options(list));
    }
    let (mut rules, _) = set
        .into_content_blocking()
        .expect("a FilterSet in debug mode converts");
    unhide.apply(&mut rules);
    if !network {
        // Exceptions stay: some, like `@@||example.com^$document`, turn off
        // element hiding too. The one that lets pages themselves load is
        // only needed with blocking rules.
        let page_exception = adblock::content_blocking::ignore_previous_fp_documents();
        rules.retain(|rule| match rule.action.typ {
            CbType::CssDisplayNone => true,
            CbType::IgnorePreviousRules => *rule != page_exception,
            _ => false,
        });
    }
    // The exceptions come last, as `ignore-previous-rules` only undoes the
    // rules before it in the same filter.
    let first_exception = rules
        .iter()
        .rposition(|r| r.action.typ != CbType::IgnorePreviousRules)
        .map_or(0, |i| i + 1);
    let mut exceptions = rules.split_off(first_exception);
    exceptions.extend(allow.iter().map(|host| allow_rule(host)));
    if exceptions.len() >= max_rules {
        return Err(format!(
            "the filter lists have {} exceptions; WebKit takes at most {max_rules}",
            exceptions.len()
        ));
    }
    let per_part = max_rules - exceptions.len();
    let parts: Vec<&[CbRule]> = if rules.is_empty() {
        vec![&[]]
    } else {
        rules.chunks(per_part).collect()
    };
    Ok(parts
        .into_iter()
        .map(|part| {
            let part: Vec<&CbRule> = part.iter().chain(&exceptions).collect();
            serde_json::to_string(&part).expect("rules serialize")
        })
        .collect())
}

/// Element-hiding exceptions (`#@#`). adblock-rust turns
/// `example.com#@#svg` into a rule that hides `svg` everywhere but
/// example.com, and `#@#svg` into one that hides it everywhere, as content
/// blockers can't unhide. So they are taken out of the lists, and taken off
/// the rules that hide the same selector instead.
#[derive(Default)]
struct Unhide {
    /// Selectors never hidden.
    everywhere: HashSet<String>,
    /// Selectors not hidden on these hosts and their subdomains.
    on: HashMap<String, Vec<String>>,
}

impl Unhide {
    /// Returns `text` without its element-hiding exceptions, keeping those
    /// that can be applied.
    fn take_from(&mut self, text: &str) -> String {
        let mut rest = String::with_capacity(text.len());
        for line in text.lines() {
            let Some((hosts, selector)) = cosmetic_exception(line.trim()) else {
                rest.push_str(line);
                rest.push('\n');
                continue;
            };
            // Exceptions for scriptlets and procedural filters, which the
            // content blocker doesn't run, need nothing.
            let Some(selector) = selector else { continue };
            if hosts.is_empty() {
                self.everywhere.insert(selector.to_owned());
                continue;
            }
            let hosts: Vec<String> = hosts.split(',').map(|h| h.trim().to_lowercase()).collect();
            // `~example.com` and `example.*` can't be expressed; such an
            // exception is dropped, so the element stays hidden.
            if hosts
                .iter()
                .all(|h| !h.starts_with('~') && !h.ends_with(".*"))
            {
                self.on
                    .entry(selector.to_owned())
                    .or_default()
                    .extend(hosts);
            }
        }
        rest
    }

    fn apply(&self, rules: &mut Vec<CbRule>) {
        rules.retain_mut(|rule| {
            if rule.action.typ != CbType::CssDisplayNone {
                return true;
            }
            let Some(selector) = rule.action.selector.as_deref() else {
                return true;
            };
            if self.everywhere.contains(selector) {
                return false;
            }
            let Some(hosts) = self.on.get(selector) else {
                return true;
            };
            // Content-blocker domains are `*host`: the host and its subdomains.
            let covered = |domain: &str| {
                let domain = domain.trim_start_matches('*');
                hosts.iter().any(|host| {
                    domain == host
                        || domain
                            .strip_suffix(host.as_str())
                            .is_some_and(|sub| sub.ends_with('.'))
                })
            };
            if let Some(domains) = &mut rule.trigger.if_domain {
                domains.retain(|d| !covered(d));
                return !domains.is_empty();
            }
            let unless = rule.trigger.unless_domain.get_or_insert_with(Vec::new);
            for host in hosts {
                let domain = format!("*{host}");
                if !unless.contains(&domain) {
                    unless.push(domain);
                }
            }
            true
        });
    }
}

/// Splits an element-hiding exception into its hosts and, for a plain CSS
/// one, its selector. `None` if `line` isn't one.
fn cosmetic_exception(line: &str) -> Option<(&str, Option<&str>)> {
    if line.starts_with('!') {
        return None;
    }
    // `#@#` plain; `#@?#` procedural, `#@$#` and `#@%#` AdGuard's CSS and JS.
    let (hosts, rest) = line.split_once("#@")?;
    let (kind, selector) = rest.split_once('#')?;
    if !matches!(kind, "" | "?" | "$" | "%") {
        return None;
    }
    let plain = kind.is_empty() && !selector.starts_with("+js(") && !selector.contains(":-abp-");
    Some((hosts, plain.then_some(selector.trim())))
}

/// A rule that turns off the rules before it on pages of `host` and its
/// subdomains.
fn allow_rule(host: &str) -> CbRule {
    let host = host.replace('.', "\\.");
    CbRule {
        trigger: CbTrigger {
            url_filter: ".*".to_owned(),
            if_top_url: Some(vec![format!("^[a-z]+://([^/]*\\.)?{host}[:/]")]),
            ..CbTrigger::default()
        },
        action: CbAction {
            typ: CbType::IgnorePreviousRules,
            selector: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(text: &str) -> List {
        List {
            text: text.to_owned(),
            trusted: false,
        }
    }

    fn rules(json: &str) -> Vec<CbRule> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn converts_lists() {
        let lists = [list(
            "! Title: test\n||ads.example^\nexample.org##.banner\n##div:has-text(Ad)\n",
        )];
        let parts = content_blocker(&lists, &["good.example".to_owned()], true).unwrap();
        assert_eq!(parts.len(), 1);
        let all = rules(&parts[0]);
        assert!(all.iter().any(|r| r.action.typ == CbType::Block));
        assert!(all.iter().any(|r| r.action.typ == CbType::CssDisplayNone));
        // Procedural filters aren't CSS, so WebKit would drop the selectors
        // grouped with them; the extension runs them instead.
        assert!(!all.iter().any(|r| {
            r.action
                .selector
                .as_deref()
                .is_some_and(|s| s.contains("has-text"))
        }));
        let last = all.last().unwrap();
        assert_eq!(last.action.typ, CbType::IgnorePreviousRules);
        assert_eq!(
            last.trigger.if_top_url.as_deref(),
            Some(&["^[a-z]+://([^/]*\\.)?good\\.example[:/]".to_owned()][..])
        );

        let cosmetic = rules(&content_blocker(&lists, &[], false).unwrap()[0]);
        assert!(
            cosmetic
                .iter()
                .all(|r| r.action.typ == CbType::CssDisplayNone)
        );
        assert!(!cosmetic.is_empty());
    }

    #[test]
    fn applies_hiding_exceptions() {
        let lists = [list(concat!(
            "##.ad\n##.banner\na.example,b.example##.promo\n##svg\n",
            "a.example#@#.ad\n#@#.banner\nsub.a.example#@#.promo\n",
            "b.example#@#.promo\nc.example#@#svg\nd.example#@#.never-hidden\n",
            "~e.example#@#.ad\nexample.com#@#+js(noop)\n",
        ))];
        let all = rules(&content_blocker(&lists, &[], false).unwrap()[0]);
        let hiding = |selector: &str| -> Vec<&CbRule> {
            all.iter()
                .filter(|r| r.action.selector.as_deref() == Some(selector))
                .collect()
        };
        // Generic: hidden everywhere but the exception's hosts.
        let ad = hiding(".ad");
        assert_eq!(ad.len(), 1);
        assert_eq!(
            ad[0].trigger.unless_domain.as_deref(),
            Some(&["*a.example".to_owned()][..])
        );
        assert_eq!(
            hiding("svg")[0].trigger.unless_domain.as_deref(),
            Some(&["*c.example".to_owned()][..])
        );
        // An exception without hosts: never hidden.
        assert!(hiding(".banner").is_empty());
        // Site-specific: the excepted host goes; a subdomain's exception
        // can't narrow `*a.example`, so that one stays.
        let promo = hiding(".promo");
        assert_eq!(promo.len(), 1);
        assert_eq!(
            promo[0].trigger.if_domain.as_deref(),
            Some(&["*a.example".to_owned()][..])
        );
        // Exceptions alone never hide anything.
        assert!(hiding(".never-hidden").is_empty());
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn splits_large_rule_sets() {
        let text: String = (0..10)
            .map(|i| format!("||ads{i}.example^\n"))
            .chain(["@@||ok.example^\n".to_owned()])
            .collect();
        let lists = [list(&text)];
        let parts =
            content_blocker_in_parts(&lists, &["good.example".to_owned()], true, 8).unwrap();
        assert_eq!(parts.len(), 2);
        for part in &parts {
            let rules = rules(part);
            assert!(rules.len() <= 8);
            // Every part ends with all the exceptions: the `@@` rule, the
            // rule that lets pages themselves load, and the allowed site.
            let tail = &rules[rules.len() - 3..];
            assert!(
                tail.iter()
                    .all(|r| r.action.typ == CbType::IgnorePreviousRules)
            );
            assert!(tail[2].trigger.if_top_url.is_some());
        }
        assert!(content_blocker_in_parts(&lists, &[], true, 2).is_err());
    }

    #[test]
    fn builds_engines() {
        let bytes = engine(&[list("||ads.example^\n")]);
        let mut engine = Engine::default();
        engine.deserialize(&bytes).unwrap();
        let request = adblock::request::Request::new(
            "https://ads.example/a.js",
            "https://site.test/",
            "script",
            "get",
        )
        .unwrap();
        assert!(engine.check_network_request(&request).should_block());
    }

    #[test]
    fn detects_hosts_files() {
        assert!(is_hosts_file("# hosts\n\n0.0.0.0 ads.example\n"));
        assert!(is_hosts_file("::1 ads.example"));
        assert!(!is_hosts_file("! Title: x\n||ads.example^"));
        assert!(!is_hosts_file("[Adblock Plus 2.0]\nads.example"));
        assert!(trusted(None));
        assert!(trusted(Some(
            "https://ublockorigin.github.io/uAssets/filters/filters.txt"
        )));
        assert!(!trusted(Some("https://easylist.to/easylist/easylist.txt")));
    }
}
