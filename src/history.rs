//! Visited pages, for address bar completion.
//!
//! Stored as a tab-separated text file, one line per record:
//! `<unix time>\t<visits>\t<uri>\t<title>`. Visits and title changes are
//! appended; on startup the records are merged into one line per page and
//! the file is rewritten.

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

#[derive(Default)]
pub struct History {
    entries: HashMap<String, Entry>,
    /// `None` keeps the history in memory only.
    file: Option<File>,
}

pub struct Match {
    pub uri: String,
    pub title: String,
}

impl History {
    /// Loads and compacts the history at `path`; `None` keeps it in memory.
    /// Errors are reported and leave the history in memory only, since a
    /// broken history file shouldn't stop the browser.
    pub fn open(path: Option<PathBuf>) -> History {
        let Some(path) = path else {
            return History::default();
        };
        match Self::load(&path) {
            Ok(history) => history,
            Err(e) => {
                eprintln!("uberweb: history {}: {e}", path.display());
                History::default()
            }
        }
    }

    fn load(path: &Path) -> std::io::Result<History> {
        let mut entries = HashMap::new();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for line in text.lines() {
                    if let Some((uri, record)) = parse_line(line) {
                        merge(&mut entries, uri, record);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension("tmp");
        let mut out = BufWriter::new(File::create(&temp)?);
        for (uri, entry) in &entries {
            writeln!(out, "{}", format_line(uri, entry))?;
        }
        out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        std::fs::rename(&temp, path)?;

        let file = OpenOptions::new().append(true).open(path)?;
        Ok(History {
            entries,
            file: Some(file),
        })
    }

    /// Records a visit to `uri`.
    pub fn visit(&mut self, uri: &str, title: &str) {
        self.record(
            uri.to_owned(),
            Entry {
                title: title.to_owned(),
                visits: 1,
                last: now(),
            },
        );
    }

    /// Updates the title of an already visited page.
    pub fn set_title(&mut self, uri: &str, title: &str) {
        match self.entries.get(uri) {
            Some(entry) if !title.is_empty() && entry.title != title => {}
            _ => return,
        }
        self.record(
            uri.to_owned(),
            Entry {
                title: title.to_owned(),
                visits: 0,
                last: now(),
            },
        );
    }

    fn record(&mut self, uri: String, record: Entry) {
        if let Some(file) = &mut self.file
            && let Err(e) = writeln!(file, "{}", format_line(&uri, &record))
        {
            eprintln!("uberweb: can't write history: {e}");
            self.file = None;
        }
        merge(&mut self.entries, uri, record);
    }

    /// Up to `limit` pages whose URI or title contains every word of
    /// `query`, best first: pages whose address starts with the query, then
    /// the most visited, then the most recent.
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
                        let prefix = strip_scheme(&uri_lower).starts_with(&query);
                        ((prefix, entry.visits, entry.last), uri, entry)
                    })
            })
            .collect();
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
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

fn merge(entries: &mut HashMap<String, Entry>, uri: String, record: Entry) {
    let entry = entries.entry(uri).or_default();
    entry.visits += record.visits;
    entry.last = entry.last.max(record.last);
    if !record.title.is_empty() {
        entry.title = record.title;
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

/// `https://www.example.com/` -> `example.com/`, so typing a host matches.
fn strip_scheme(uri: &str) -> &str {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    rest.strip_prefix("www.").unwrap_or(rest)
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
    fn persists_and_compacts() {
        let dir = std::env::temp_dir().join(format!("uberweb-test-{}", std::process::id()));
        let path = dir.join("history.tsv");
        let mut history = History::open(Some(path.clone()));
        history.visit("https://a.test/", "");
        history.set_title("https://a.test/", "A");
        history.visit("https://a.test/", "A");
        drop(history);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);

        let history = History::open(Some(path.clone()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\t2\thttps://a.test/\tA"));
        assert_eq!(history.search("a.test", 1)[0].title, "A");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
