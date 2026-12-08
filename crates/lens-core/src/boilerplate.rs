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

#[derive(Debug, Default, Clone)]
pub struct Boilerplate {
    lines: HashSet<String>,
}

impl Boilerplate {
    /// `samples`: one text per distinct window of the same app (for example the latest snapshot of each).
    pub fn learn(samples: &[&str]) -> Self {
        if samples.len() < MIN_SAMPLES {
            return Self::default();
        }
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for s in samples {
            let unique: HashSet<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty() && l.chars().count() <= MAX_LABEL_CHARS).collect();
            for l in unique {
                *counts.entry(l).or_default() += 1;
            }
        }
        let need = (samples.len() as f64 * MIN_SHARE).ceil() as usize;
        Boilerplate { lines: counts.into_iter().filter(|(_, n)| *n >= need).map(|(l, _)| l.to_string()).collect() }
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
