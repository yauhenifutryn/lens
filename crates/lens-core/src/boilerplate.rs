//! App chrome filter. Accessibility text includes each app's own labels ("Hide sidebar", "Back",
//! "Send") ahead of the content. A short line that appears in most of one app's *different* windows
//! is chrome; content shows up in one window only. Learned per app from stored snapshots, applied
//! when text is handed to the model or an MCP client (the stored text stays complete).

use std::collections::{HashMap, HashSet};

/// Lines longer than this are treated as content even when they repeat.
const MAX_LABEL_CHARS: usize = 60;
/// A line counts as chrome when at least this share of the sampled windows contain it.
const MIN_SHARE: f64 = 0.6;
/// With fewer distinct windows than this there is no way to tell chrome from content.
const MIN_SAMPLES: usize = 3;
/// A line this many windows of an app show is a list beside the page (its chats, channels, folders),
/// not the page. Such lists change over time, so their lines miss MIN_SHARE.
const LIST_PAGES: usize = 5;
/// Windows of an app looked at to learn its labels, and the ones to learn its lists.
const LABEL_SAMPLES: usize = 20;
pub const LIST_SAMPLES: usize = 80;

#[derive(Debug, Default, Clone)]
pub struct Boilerplate {
    lines: HashSet<String>,
    lists: HashSet<String>,
}

impl Boilerplate {
    /// `samples`: one text per distinct window of the same app (the latest snapshot of each, newest first).
    pub fn learn(samples: &[&str]) -> Self {
        if samples.len() < MIN_SAMPLES {
            return Self::default();
        }
        let shown_by = |samples: &[&str], need: usize| -> HashSet<String> {
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for s in samples {
                let unique: HashSet<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty() && l.chars().count() <= MAX_LABEL_CHARS).collect();
                for l in unique {
                    *counts.entry(l).or_default() += 1;
                }
            }
            counts.into_iter().filter(|(_, n)| *n >= need).map(|(l, _)| l.to_string()).collect()
        };
        let recent = &samples[..samples.len().min(LABEL_SAMPLES)];
        Boilerplate { lines: shown_by(recent, (recent.len() as f64 * MIN_SHARE).ceil() as usize), lists: shown_by(samples, LIST_PAGES) }
    }

    /// The text without the lists beside the page: what a search should quote when it can.
    pub fn body(&self, text: &str) -> String {
        text.lines().filter(|l| !self.lists.contains(l.trim())).collect::<Vec<_>>().join("\n")
    }

    pub fn strip(&self, text: &str) -> String {
        if self.lines.is_empty() {
            return text.to_string();
        }
        text.lines().filter(|l| !self.lines.contains(l.trim())).collect::<Vec<_>>().join("\n")
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}
