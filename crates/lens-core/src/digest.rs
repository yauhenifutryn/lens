//! Digest: an hour of captured screen text made readable.
//!
//! Two layers. `activities` is deterministic: the hour's visits grouped by app and page, with
//! tidy titles and real time in view. On top, a model writes a few plain bullets from the
//! activities' cleaned text (`input`, `messages`, `bullets`). Bullets are cached per hour and
//! only rewritten when the hour has changed (`needs_digest`).

use crate::visits::Visit;
use serde_json::{json, Value};

/// A digest written for the hour still in progress is refreshed at most this often.
pub const REFRESH_SECONDS: f64 = 15.0 * 60.0;
/// Each activity's text in the prompt is cut to this many characters.
const TEXT_PER_ACTIVITY: usize = 1500;

#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub app: String,
    pub bundle_id: String,
    /// The window or page title without browser and app suffixes; empty when it says nothing.
    pub topic: String,
    pub domain: Option<String>,
    pub url: Option<String>,
    /// Time in view, summed over every stay.
    pub seconds: f64,
    /// Separate stays (leaving and coming back counts again).
    pub visits: usize,
    pub start: f64,
    pub end: f64,
    /// The newest snapshot, for opening the full text.
    pub latest_id: i64,
    pub snapshot_count: usize,
    /// The latest text of the longest-read visit, for the prompt.
    pub text: String,
}

/// When a digest was written and how much its hour held then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cached {
    pub created_at: f64,
    /// How much the hour held then (see `size`).
    pub size: i64,
}

const EMPTY_TITLES: &[&str] = &["untitled", "about:blank", "new tab", "start page", "favorites"];

/// "Partner brief | OpenAI - Google Chrome - Jenya (Work)" -> "Partner brief | OpenAI".
pub fn clean_title(app: &str, title: &str) -> String {
    let mut t = title.trim();
    // Unread counts: "(3) general".
    let unread = t.strip_prefix('(').and_then(|r| r.split_once(") "));
    if let Some((_, after)) = unread.filter(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '+')) {
        t = after;
    }
    let mut out = t.to_string();
    for sep in [" - ", " — ", " – "] {
        let needle = format!("{sep}{app}");
        if let Some(i) = out.find(&needle) {
            out.truncate(i);
        }
    }
    let out = out.trim().to_string();
    let lower = out.to_lowercase();
    if lower == app.to_lowercase() || EMPTY_TITLES.contains(&lower.as_str()) {
        String::new()
    } else {
        out
    }
}

/// Visits grouped by app and tidy title, most time first. Flashes (under a second) and untitled
/// windows seen for under 10 seconds are left out.
pub fn activities(visits: &[Visit]) -> Vec<Activity> {
    let mut out: Vec<Activity> = Vec::new();
    let mut best_read: Vec<f64> = Vec::new();
    let mut ordered: Vec<&Visit> = visits.iter().collect();
    ordered.sort_by(|a, b| a.start.total_cmp(&b.start));
    for v in ordered {
        let topic = clean_title(&v.app, &v.title);
        let seconds = v.in_view.max(0.0);
        let read = seconds.max(v.seconds());
        if read < 1.0 {
            continue;
        }
        match out.iter().position(|a| a.app == v.app && a.topic == topic) {
            Some(i) => {
                let a = &mut out[i];
                a.seconds += seconds;
                a.visits += v.visit_count;
                a.snapshot_count += v.snapshot_ids.len();
                if v.end >= a.end {
                    a.latest_id = v.latest_id;
                    a.url = v.url.clone();
                    a.domain = v.domain.clone();
                }
                a.start = a.start.min(v.start);
                a.end = a.end.max(v.end);
                if seconds > best_read[i] {
                    best_read[i] = seconds;
                    a.text = v.text.clone();
                }
            }
            None => {
                best_read.push(seconds);
                out.push(Activity {
                    app: v.app.clone(),
                    bundle_id: v.bundle_id.clone(),
                    topic,
                    domain: v.domain.clone(),
                    url: v.url.clone(),
                    seconds,
                    visits: v.visit_count,
                    start: v.start,
                    end: v.end,
                    latest_id: v.latest_id,
                    snapshot_count: v.snapshot_ids.len(),
                    text: v.text.clone(),
                });
            }
        }
    }
    // Untitled windows seen for under 10 s say nothing (a browser between pages, an empty tab).
    out.retain(|a| !(a.topic.is_empty() && a.seconds < 10.0 && a.end - a.start < 10.0));
    out.sort_by(|a, b| b.seconds.total_cmp(&a.seconds).then(b.end.total_cmp(&a.end)));
    out
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut c: String = s.chars().take(max).collect();
        c.push('…');
        c
    }
}

/// The prompt body for one hour: what was typed first (it is what the person did), then each
/// activity with its cleaned text, most time first, within `budget` characters.
/// `texts[i]` is the cleaned text of `activities[i]`.
pub fn input(label: &str, activities: &[Activity], texts: &[String], typed: &[String], budget: usize) -> String {
    let mut out = format!("Hour: {label}\n");
    if !typed.is_empty() {
        out.push_str("\nTyped by the person (newest last):\n");
        let cap = budget / 4;
        let mut used = 0;
        for t in typed {
            let line = format!("- {}\n", clip(t, 300));
            used += line.chars().count();
            if used > cap {
                break;
            }
            out.push_str(&line);
        }
    }
    out.push_str("\nWindows and pages, most time first:\n");
    for (i, a) in activities.iter().enumerate() {
        let left = budget.saturating_sub(out.chars().count());
        if left < 200 {
            break;
        }
        let mut head = format!("\n### {}", a.app);
        if !a.topic.is_empty() {
            head.push_str(&format!(" · {}", a.topic));
        }
        if let Some(d) = &a.domain {
            head.push_str(&format!(" · {d}"));
        }
        head.push_str(&format!(" · {} in view\n", minutes(a.seconds)));
        let text = texts.get(i).map(String::as_str).unwrap_or("");
        let room = left.saturating_sub(head.chars().count() + 2).min(TEXT_PER_ACTIVITY);
        out.push_str(&head);
        out.push_str(&clip(text.trim(), room));
        out.push('\n');
    }
    out
}

fn minutes(s: f64) -> String {
    if s < 60.0 {
        format!("{} s", s.round())
    } else {
        format!("{} min", (s / 60.0).round())
    }
}

const SYSTEM: &str = "You summarize one hour of a person's computer use from text Lens captured on their screen (window text, page text, what they typed).\n\
Write 2 to 5 bullets, most time first. Each bullet: a short bold topic, a colon, then one plain sentence on what was done, read or written, naming the concrete project, page, document, person or product.\n\
Format exactly: - **Topic:** Sentence.\n\
Rules:\n\
- Merge windows about the same thing into one bullet. Skip trivial ones.\n\
- Use only what the text shows. Do not guess intentions or outcomes.\n\
- Ignore menus, buttons, sidebars and other interface text.\n\
- Write in past tense without a subject (\"Reviewed...\", \"Asked Claude to...\").\n\
- Never repeat secrets, keys, passwords, phone numbers or full message bodies.\n\
- No em dashes. No preamble. Output only the bullets.";

pub fn messages(input: &str) -> Vec<Value> {
    vec![json!({ "role": "system", "content": SYSTEM }), json!({ "role": "user", "content": input })]
}

/// Bullet lines from the model's answer, markers removed, at most six.
pub fn bullets(raw: &str) -> Vec<String> {
    raw.lines()
        .filter_map(|l| {
            let l = l.trim();
            ["- ", "* ", "• "].iter().find_map(|m| l.strip_prefix(m)).map(str::trim).filter(|b| !b.is_empty()).map(str::to_string)
        })
        .take(6)
        .collect()
}

/// How much an hour holds: snapshots plus their text in 200-character steps, so a chat that
/// grows in place (same snapshot, longer text) counts as a change.
pub fn size(rows: &[crate::store::SnapshotRow]) -> i64 {
    rows.len() as i64 + rows.iter().map(|r| r.text.len() as i64).sum::<i64>() / 200
}

/// Whether an hour's digest has to be (re)written. A digest written after its hour ended is
/// final. One written mid-hour is redone once the hour has grown, and while the hour is still
/// running, no more often than every `REFRESH_SECONDS`.
pub fn needs_digest(cached: Option<&Cached>, size: i64, hour_end: f64, now: f64) -> bool {
    if size == 0 {
        return false;
    }
    match cached {
        None => true,
        Some(c) if c.created_at >= hour_end => false,
        Some(c) if now >= hour_end => c.size != size,
        Some(c) => now - c.created_at >= REFRESH_SECONDS && c.size != size,
    }
}

/// Seconds after an hour ends before the background writes its summary, so the hour's last
/// snapshot (often still in view at the turn of the hour) is in.
pub const BACKGROUND_GRACE: f64 = 60.0;

/// Whether the background should write this hour's summary now: the hour is over (with grace)
/// and its summary is missing or was written before the hour grew.
pub fn background_due(cached: Option<&Cached>, size: i64, hour_end: f64, now: f64) -> bool {
    now >= hour_end + BACKGROUND_GRACE && needs_digest(cached, size, hour_end, now)
}

const DAY_SYSTEM: &str = "You summarize a person's whole day on their computer from hour-by-hour summaries of it.\n\
Write 3 to 6 bullets about the main threads of work across the day, most time first, not hour by hour. Each bullet: a \
short bold topic, a colon, then one or two plain sentences on what was done, naming the concrete projects, people and \
documents, and when in the day if it helps.\n\
Format exactly: - **Topic:** Sentence.\n\
Use only what the hour summaries say. Past tense without a subject. No em dashes. No preamble. Output only the bullets.";

/// The prompt body for a day: each hour's label and bullets, oldest first.
pub fn day_input(label: &str, hours: &[(String, Vec<String>)]) -> String {
    let mut out = format!("Day: {label}\n");
    for (h, bs) in hours {
        out.push_str(&format!("\n{h}\n"));
        for b in bs {
            out.push_str(&format!("- {b}\n"));
        }
    }
    out
}

pub fn day_messages(input: &str) -> Vec<Value> {
    vec![json!({ "role": "system", "content": DAY_SYSTEM }), json!({ "role": "user", "content": input })]
}

/// A stay on a window, for placing sends: what was in front before each.
#[derive(Debug, Clone)]
pub struct Seen {
    pub app: String,
    pub title: String,
    pub start: f64,
    pub end: f64,
}

/// One line per send `(at, app, title, text)`: where it went and what it said, plus the window of
/// another app in front during the 10 minutes before it (the email read before the reply in
/// Slack), so summaries can link the two.
pub fn sends_with_context(sends: &[(f64, String, String, String)], seen: &[Seen]) -> Vec<String> {
    sends.iter().map(|(at, app, title, text)| {
        let before = seen.iter()
            .filter(|s| s.app != *app && s.start < *at && s.end >= at - 600.0)
            .max_by(|a, b| a.end.min(*at).total_cmp(&b.end.min(*at)));
        let mut line = format!("{app} · {}: \"{}\"", clean_title(app, title), clip(text.trim(), 240));
        if let Some(b) = before {
            line.push_str(&format!(" (after {} · {})", b.app, clean_title(&b.app, &b.title)));
        }
        line
    }).collect()
}

const WEEK_SYSTEM: &str = "You summarize a person's week on their computer from day-by-day summaries of it.\n\
Write 4 to 7 bullets about the main threads of work across the week, most time first, not day by day. Each bullet: a \
short bold topic, a colon, then one or two plain sentences on what was done and how it moved during the week, naming the \
concrete projects, people and documents, and which days when it helps.\n\
Format exactly: - **Topic:** Sentence.\n\
Use only what the day summaries say. Past tense without a subject. No em dashes. No preamble. Output only the bullets.";

/// The prompt body for a week: each day's label and bullets, oldest first.
pub fn week_input(label: &str, days: &[(String, Vec<String>)]) -> String {
    day_input(label, days).replacen("Day: ", "Week: ", 1)
}

pub fn week_messages(input: &str) -> Vec<Value> {
    vec![json!({ "role": "system", "content": WEEK_SYSTEM }), json!({ "role": "user", "content": input })]
}

/// Whether summary bullets mention the query: every word in any form, or for three or more
/// content words, most of them (as search does).
pub fn summary_matches(bullets: &[String], query: &str) -> bool {
    let stems: Vec<(String, bool)> = crate::visits::query_stems(query).into_iter()
        .filter(|(w, _)| w.chars().count() >= 3 && !crate::visits::STOPWORDS.contains(&w.as_str())).collect();
    if stems.is_empty() {
        return false;
    }
    let words: std::collections::HashSet<String> = bullets.iter()
        .flat_map(|b| crate::visits::fold(b).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect::<Vec<_>>())
        .collect();
    let hit = stems.iter().filter(|(s, p)| words.iter().any(|w| if *p { w.starts_with(s.as_str()) } else { w == s })).count();
    if stems.len() >= 3 { hit * 5 >= stems.len() * 3 } else { hit == stems.len() }
}
