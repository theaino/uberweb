//! Visited pages, for address bar completion.
//!
//! Stored as a tab-separated text file, one line per record:
//! `<unix time>\t<visits>\t<uri>\t<title>`. Visits and title changes are
//! appended; on startup the records are merged into one line per page and
//! the file is rewritten. Pages are recorded without their query string and fragment.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct Entry {
    title: String,
    visits: u32,
    last: u64,
}

pub struct History {
    entries: HashMap<String, Entry>,
    /// Where it is stored, and the file open for appending; `None` keeps
    /// the history in memory only.
    file: Option<(PathBuf, File)>,
    /// Most pages kept; the least recently visited are dropped first.
    limit: usize,
}

impl Default for History {
    fn default() -> Self {
        History {
            entries: HashMap::new(),
            file: None,
            limit: usize::MAX,
        }
    }
}

/// A visited page.
pub struct Page {
    pub uri: String,
    pub title: String,
    /// When it was last visited, in seconds since 1970.
    pub last: u64,
}

pub struct Match {
    pub uri: String,
    pub title: String,
}

impl History {
    /// Loads and compacts the history at `path`, keeping at most `limit`
    /// pages; `None` keeps it in memory. A limit of 0 records nothing.
    /// Errors are reported and leave the history in memory only, since a
    /// broken history file shouldn't stop the browser.
    pub fn open(path: Option<PathBuf>, limit: usize) -> History {
        let in_memory = History {
            limit,
            ..History::default()
        };
        let Some(path) = path else {
            return in_memory;
        };
        match Self::load(&path, limit) {
            Ok(history) => history,
            Err(e) => {
                eprintln!("uberweb: history {}: {e}", path.display());
                in_memory
            }
        }
    }

    fn load(path: &Path, limit: usize) -> std::io::Result<History> {
        let mut entries = HashMap::new();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for line in text.lines() {
                    if let Some((uri, record)) = parse_line(line) {
                        merge(&mut entries, page_address(&uri), record);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        prune(&mut entries, limit);

        let file = write(path, &entries)?;
        Ok(History {
            entries,
            file: Some((path.to_owned(), file)),
            limit,
        })
    }

    /// The pages whose URI or title contains every word of `query`, the
    /// last visited first.
    pub fn recent(&self, query: &str) -> Vec<Page> {
        let query = query.to_lowercase();
        let mut pages: Vec<_> = self
            .entries
            .iter()
            .filter(|(uri, entry)| {
                let (uri, title) = (uri.to_lowercase(), entry.title.to_lowercase());
                query
                    .split_whitespace()
                    .all(|w| uri.contains(w) || title.contains(w))
            })
            .map(|(uri, entry)| Page {
                uri: uri.clone(),
                title: entry.title.clone(),
                last: entry.last,
            })
            .collect();
        pages.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.uri.cmp(&b.uri)));
        pages
    }

    /// Forgets the page at `uri`.
    pub fn remove(&mut self, uri: &str) -> std::io::Result<()> {
        self.entries.remove(uri);
        self.rewrite()
    }

    /// Forgets every page.
    pub fn clear(&mut self) -> std::io::Result<()> {
        self.entries.clear();
        self.rewrite()
    }

    fn rewrite(&mut self) -> std::io::Result<()> {
        if let Some((path, file)) = &mut self.file {
            *file = write(path, &self.entries)?;
        }
        Ok(())
    }

    /// Records a visit to `uri`.
    pub fn visit(&mut self, uri: &str, title: &str) {
        self.record(
            page_address(uri),
            Entry {
                title: title.to_owned(),
                visits: 1,
                last: now(),
            },
        );
    }

    /// Updates the title of an already visited page.
    pub fn set_title(&mut self, uri: &str, title: &str) {
        let uri = page_address(uri);
        match self.entries.get(&uri) {
            Some(entry) if !title.is_empty() && entry.title != title => {}
            _ => return,
        }
        self.record(
            uri,
            Entry {
                title: title.to_owned(),
                visits: 0,
                last: now(),
            },
        );
    }

    fn record(&mut self, uri: String, record: Entry) {
        if self.limit == 0 {
            return;
        }
        if let Some((_, file)) = &mut self.file
            && let Err(e) = writeln!(file, "{}", format_line(&uri, &record))
        {
            eprintln!("uberweb: can't write history: {e}");
            self.file = None;
        }
        merge(&mut self.entries, uri, record);
        // The file keeps the dropped pages until it is compacted at startup.
        prune(&mut self.entries, self.limit);
    }

    /// Up to `limit` pages whose URI or title contains every word of
    /// `query`, best first: the shortest address that starts with the query
    /// (or the shortest of all, if none does), then pages whose address
    /// starts with the query, then the most visited, then the most recent.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Match> {
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(uri, entry)| {
                let uri_lower = uri.to_lowercase();
                let title = entry.title.to_lowercase();
                words
                    .iter()
                    .all(|w| uri_lower.contains(w) || title.contains(w))
                    .then(|| {
                        let prefix = autofill(uri, query.trim()).is_some();
                        ((prefix, entry.visits, entry.last), uri, entry)
                    })
            })
            .collect();
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        // The shortest of the best group (prefix matches, if there are any)
        // goes first, so autofill completes as little as possible.
        let prefix = found.first().is_some_and(|f| f.0.0);
        if let Some((shortest, _)) = found
            .iter()
            .enumerate()
            .take_while(|(_, f)| f.0.0 == prefix)
            .min_by_key(|(i, f)| (f.1.len(), *i))
        {
            found[..=shortest].rotate_right(1);
        }
        found
            .into_iter()
            .take(limit)
            .map(|(_, uri, entry)| Match {
                uri: uri.clone(),
                title: entry.title.clone(),
            })
            .collect()
    }
}

/// Replaces the file at `path` with `entries`, and opens it for appending.
fn write(path: &Path, entries: &HashMap<String, Entry>) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("tmp");
    let mut out = BufWriter::new(File::create(&temp)?);
    for (uri, entry) in entries {
        writeln!(out, "{}", format_line(uri, entry))?;
    }
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    std::fs::rename(&temp, path)?;
    OpenOptions::new().append(true).open(path)
}

/// `uri` without its query string and fragment:
/// `https://a.test/p?q=1#top` becomes `https://a.test/p`.
fn page_address(uri: &str) -> String {
    let end = uri.find(['?', '#']).unwrap_or(uri.len());
    uri[..end].to_owned()
}

fn merge(entries: &mut HashMap<String, Entry>, uri: String, record: Entry) {
    let entry = entries.entry(uri).or_default();
    entry.visits += record.visits;
    entry.last = entry.last.max(record.last);
    if !record.title.is_empty() {
        entry.title = record.title;
    }
}

/// Drops the least recently visited pages until at most `limit` are left.
fn prune(entries: &mut HashMap<String, Entry>, limit: usize) {
    let excess = entries.len().saturating_sub(limit);
    if excess == 0 {
        return;
    }
    let mut oldest: Vec<_> = entries
        .iter()
        .map(|(uri, e)| (e.last, uri.clone()))
        .collect();
    oldest.select_nth_unstable(excess - 1);
    for (_, uri) in &oldest[..excess] {
        entries.remove(uri);
    }
}

fn parse_line(line: &str) -> Option<(String, Entry)> {
    let mut fields = line.splitn(4, '\t');
    let last = fields.next()?.parse().ok()?;
    let visits = fields.next()?.parse().ok()?;
    let uri = fields.next()?.to_owned();
    let title = fields.next().unwrap_or_default().to_owned();
    Some((
        uri,
        Entry {
            title,
            visits,
            last,
        },
    ))
}

fn format_line(uri: &str, entry: &Entry) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    format!(
        "{}\t{}\t{}\t{}",
        entry.last,
        entry.visits,
        clean(uri),
        clean(&entry.title)
    )
}

/// What completes `query` to `uri`, if `query` starts its address: as
/// written, or without the scheme and `www.`, ignoring ASCII case.
/// `autofill("https://www.example.com/", "ex")` is `Some("ample.com/")`.
pub fn autofill<'a>(uri: &'a str, query: &str) -> Option<&'a str> {
    if query.is_empty() {
        return None;
    }
    let host = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    [uri, host, host.strip_prefix("www.").unwrap_or(host)]
        .into_iter()
        .find_map(|form| {
            form.get(..query.len())
                .filter(|start| start.eq_ignore_ascii_case(query))
                .map(|_| &form[query.len()..])
        })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uris(history: &History, query: &str) -> Vec<String> {
        history
            .search(query, 10)
            .into_iter()
            .map(|m| m.uri)
            .collect()
    }

    #[test]
    fn searches_and_ranks() {
        let mut history = History::default();
        history.visit("https://docs.rs/kdl", "kdl - Rust");
        history.visit("https://www.example.com/", "Example Domain");
        history.visit("https://news.test/example", "");
        history.visit("https://news.test/example", "");
        assert_eq!(
            uris(&history, "example"),
            ["https://www.example.com/", "https://news.test/example"]
        );
        assert_eq!(uris(&history, "rust KDL"), ["https://docs.rs/kdl"]);
        assert!(uris(&history, " ").is_empty());
    }

    #[test]
    fn puts_the_shortest_first() {
        let mut history = History::default();
        history.visit("https://example.com/a/long/page", "");
        history.visit("https://example.com/a/long/page", "");
        history.visit("https://example.com/b", "");
        history.visit("https://example.com/", "");
        history.visit("https://ex.test/example", "");
        history.visit("https://ex.test/example", "");
        history.visit("https://ex.test/example", "");
        assert_eq!(
            uris(&history, "exam"),
            [
                "https://example.com/",
                "https://example.com/a/long/page",
                "https://example.com/b",
                "https://ex.test/example",
            ]
        );
        assert_eq!(
            uris(&history, "page long"),
            ["https://example.com/a/long/page"]
        );
        // Without a prefix match, the shortest of all comes first.
        assert_eq!(
            uris(&history, "com"),
            [
                "https://example.com/",
                "https://example.com/a/long/page",
                "https://example.com/b",
            ]
        );
    }

    #[test]
    fn autofills_addresses() {
        let uri = "https://www.Example.com/a";
        assert_eq!(autofill(uri, "ex"), Some("ample.com/a"));
        assert_eq!(autofill(uri, "WWW.EX"), Some("ample.com/a"));
        assert_eq!(autofill(uri, "https://www.e"), Some("xample.com/a"));
        assert_eq!(autofill(uri, "example.com/a"), Some(""));
        assert_eq!(autofill(uri, "ample"), None);
        assert_eq!(autofill(uri, ""), None);
        assert_eq!(autofill("https://ä.test/", "\u{e4}"), Some(".test/"));
        assert_eq!(autofill("https://ä.test/", "h\u{e4}"), None);

        let mut history = History::default();
        history.visit("https://news.test/example", "");
        history.visit("https://news.test/example", "");
        history.visit("http://example.com/", "");
        assert_eq!(uris(&history, "https://n")[0], "https://news.test/example");
        assert_eq!(uris(&history, "exa")[0], "http://example.com/");
    }

    #[test]
    fn drops_the_query_and_fragment() {
        assert_eq!(page_address("https://a.test/p?q=1#top"), "https://a.test/p");
        assert_eq!(page_address("https://a.test/p?q=1"), "https://a.test/p");
        assert_eq!(page_address("https://a.test/p#x?y"), "https://a.test/p");
        assert_eq!(page_address("https://a.test/"), "https://a.test/");

        let mut history = History::default();
        history.visit("https://a.test/search?q=secret", "");
        history.set_title("https://a.test/search?q=other", "Search");
        let found = history.search("a.test", 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uri, "https://a.test/search");
        assert_eq!(found[0].title, "Search");
    }

    #[test]
    fn persists_and_compacts() {
        let dir = std::env::temp_dir().join(format!("uberweb-test-{}", std::process::id()));
        let path = dir.join("history.tsv");
        let mut history = History::open(Some(path.clone()), 10);
        history.visit("https://a.test/", "");
        history.set_title("https://a.test/", "A");
        history.visit("https://a.test/", "A");
        drop(history);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);

        let history = History::open(Some(path.clone()), 10);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\t2\thttps://a.test/\tA"));
        assert_eq!(history.search("a.test", 1)[0].title, "A");

        let mut history = history;
        history.visit("https://b.test/", "B");
        history.remove("https://a.test/").unwrap();
        history.visit("https://c.test/", "C");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("a.test") && text.contains("b.test") && text.contains("c.test"));
        assert_eq!(history.recent("").len(), 2);
        assert_eq!(history.recent("B test")[0].uri, "https://b.test/");
        history.clear().unwrap();
        assert!(history.recent("").is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_the_most_recent_pages() {
        let mut entries = HashMap::new();
        for (uri, last) in [("a", 3), ("b", 1), ("c", 2)] {
            merge(
                &mut entries,
                uri.to_owned(),
                Entry {
                    title: String::new(),
                    visits: 1,
                    last,
                },
            );
        }
        prune(&mut entries, 2);
        let mut kept: Vec<_> = entries.keys().map(String::as_str).collect();
        kept.sort();
        assert_eq!(kept, ["a", "c"]);

        let mut history = History::open(None, 0);
        history.visit("https://a.test/", "");
        assert!(uris(&history, "a.test").is_empty());
    }
}
