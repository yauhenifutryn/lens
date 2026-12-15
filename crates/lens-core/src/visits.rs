//! Visits: snapshots of the same page or window folded into one entry, the way a person would
//! describe it ("20 minutes on the pricing page, came back twice"), instead of a pile of near
//! copies. The order of actions lives in the timeline; this is the "where was I" view.

use crate::store::SnapshotRow;

/// A stay shorter than this, with this little text, is a transient (a page flashing past).
const TRANSIENT_SECONDS: f64 = 1.0;
const TRANSIENT_CHARS: usize = 300;

#[derive(Debug, Clone)]
pub struct Visit {
    pub app: String,
    pub bundle_id: String,
    pub title: String,
    pub url: Option<String>,
    pub domain: Option<String>,
    pub start: f64,
    pub end: f64,
    /// Seconds actually in front: the snapshots' dwell, not the span (a page seen at 9:00 and
    /// again at 9:40 was not necessarily read for 40 minutes).
    pub in_view: f64,
    /// Oldest first.
    pub snapshot_ids: Vec<i64>,
    pub latest_id: i64,
    /// The latest text seen during the visit.
    pub text: String,
    /// Separate stays: leaving the page and coming back counts again.
    pub visit_count: usize,
    pub focused_name: Option<String>,
    pub focused_role: Option<String>,
    pub focused_path: Option<String>,
}

impl Visit {
    /// The span from the first to the last sighting.
    pub fn seconds(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// The page identity, the same rule as the store's surfaces: the place a URL names, else the title.
fn key(s: &SnapshotRow) -> (String, String) {
    let place = match s.url.as_deref().filter(|u| !u.is_empty()) {
        Some(u) => crate::normalize::place(u),
        None => s.window_title.clone(),
    };
    (s.bundle_id.clone(), place)
}

pub fn domain(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let host = rest.split(['/', ':', '?', '#']).next()?.trim_start_matches("www.");
    (!host.is_empty()).then(|| host.to_string())
}

/// Folds snapshots (newest first, as `Store::recent` returns them) into one visit per page or
/// window, ordered by when each was last seen (newest first). Transients are dropped, except the
/// newest visit: that is where the person is now.
pub fn visits(rows: &[SnapshotRow]) -> Vec<Visit> {
    let mut out: Vec<Visit> = Vec::new();
    let mut index: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    let mut previous: Option<(String, String)> = None;
    for s in rows.iter().rev() {
        let k = key(s);
        let came_back = previous.as_ref() != Some(&k);
        previous = Some(k.clone());
        if let Some(&i) = index.get(&k) {
            let v = &mut out[i];
            v.end = v.end.max(s.last_seen);
            v.in_view += s.duration;
            v.snapshot_ids.push(s.id);
            v.latest_id = s.id;
            v.title = s.window_title.clone();
            v.url = s.url.clone();
            v.text = s.text.clone();
            v.visit_count += usize::from(came_back);
            if s.focused_name.is_some() || s.focused_role.is_some() {
                v.focused_name = s.focused_name.clone();
                v.focused_role = s.focused_role.clone();
                v.focused_path = s.focused_path.clone();
            }
            continue;
        }
        index.insert(k, out.len());
        out.push(Visit {
            app: s.app_name.clone(),
            bundle_id: s.bundle_id.clone(),
            title: s.window_title.clone(),
            url: s.url.clone(),
            domain: s.url.as_deref().and_then(domain),
            start: s.first_seen,
            end: s.last_seen,
            in_view: s.duration,
            snapshot_ids: vec![s.id],
            latest_id: s.id,
            text: s.text.clone(),
            visit_count: 1,
            focused_name: s.focused_name.clone(),
            focused_role: s.focused_role.clone(),
            focused_path: s.focused_path.clone(),
        });
    }
    out.sort_by(|a, b| b.end.total_cmp(&a.end));
    out.into_iter()
        .enumerate()
        .filter(|(i, v)| *i == 0 || v.seconds() >= TRANSIENT_SECONDS || v.text.chars().count() >= TRANSIENT_CHARS)
        .map(|(_, v)| v)
        .collect()
}

/// The last lines of `text` that fit in `max` characters: chats and documents put the newest
/// content at the bottom. A single line longer than the budget keeps its end, marked with "…".
pub fn tail(text: &str, max: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut used = 0;
    for line in text.lines().rev() {
        let add = line.chars().count() + usize::from(!lines.is_empty());
        if used + add > max {
            if lines.is_empty() {
                let n = line.chars().count();
                let end: String = line.chars().skip(n.saturating_sub(max)).collect();
                return format!("…{end}");
            }
            break;
        }
        used += add;
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

/// The first lines that fit in `head` characters (title, headers) and the last that fit in `tail`
/// (the newest messages of a chat, the end of a document), joined by a "[…]" line. Text that fits
/// in both is returned whole. Unlike a plain cut, the newest content is never the part dropped.
pub fn head_tail(text: &str, head: usize, tail_max: usize) -> String {
    if text.chars().count() <= head + tail_max {
        return text.to_string();
    }
    let mut top = String::new();
    for line in text.lines() {
        if top.chars().count() + line.chars().count() + 1 > head {
            break;
        }
        top.push_str(line);
        top.push('\n');
    }
    format!("{top}[…]\n{}", tail(text, tail_max))
}

const STOPWORDS: &[&str] = &["the", "and", "for", "with", "that", "this", "from", "was", "are", "you", "what", "did", "not", "but", "has", "had", "have"];

/// The lines of `text` that contain `query` as a phrase or, when the phrase is not there, any of its
/// words (any case; words of 3+ letters, common words left out), each with `context` lines either
/// side; separate windows are joined by "…". None when nothing occurs.
pub fn around(text: &str, query: &str, context: usize) -> Option<String> {
    let phrase = query.trim().to_lowercase();
    let words: Vec<String> = if !phrase.is_empty() && text.to_lowercase().contains(&phrase) {
        vec![phrase]
    } else {
        query.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 3)
            .map(str::to_lowercase).filter(|w| !STOPWORDS.contains(&w.as_str())).collect()
    };
    if words.is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let hits: Vec<usize> = lines.iter().enumerate()
        .filter(|(_, l)| { let l = l.to_lowercase(); words.iter().any(|w| l.contains(w.as_str())) })
        .map(|(i, _)| i).collect();
    if hits.is_empty() {
        return None;
    }
    // Merge overlapping or touching windows.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for i in hits {
        let (a, b) = (i.saturating_sub(context), (i + context).min(lines.len() - 1));
        match windows.last_mut() {
            Some(w) if a <= w.1 + 1 => w.1 = w.1.max(b),
            _ => windows.push((a, b)),
        }
    }
    let mut out = Vec::new();
    for (a, b) in windows {
        if a > 0 && out.last() != Some(&"…") {
            out.push("…");
        }
        out.extend(&lines[a..=b]);
        if b + 1 < lines.len() {
            out.push("…");
        }
    }
    Some(out.join("\n"))
}

/// The lines of `next` that `prev` did not have: what changed on screen between two snapshots.
pub fn new_lines(prev: &str, next: &str) -> String {
    let seen: std::collections::HashSet<&str> = prev.lines().map(str::trim).collect();
    next.lines().filter(|l| !l.trim().is_empty() && !seen.contains(l.trim())).collect::<Vec<_>>().join("\n")
}
