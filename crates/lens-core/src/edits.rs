//! Typing as edit sessions: before, after, and text typed then deleted.

use std::collections::HashMap;

/// One contiguous change between two versions of a field. `location` counts chars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub location: usize,
    pub deleted: String,
    pub inserted: String,
}

/// Common prefix / common suffix diff. Exact for single edits (typing, backspace, paste,
/// selection replace), which is what successive value notifications look like.
pub fn hunk(old: &str, new: &str) -> Option<Hunk> {
    if old == new {
        return None;
    }
    let a: Vec<char> = old.chars().collect();
    let b: Vec<char> = new.chars().collect();
    let mut p = 0;
    while p < a.len() && p < b.len() && a[p] == b[p] {
        p += 1;
    }
    let mut s = 0;
    while s < a.len() - p && s < b.len() - p && a[a.len() - 1 - s] == b[b.len() - 1 - s] {
        s += 1;
    }
    Some(Hunk {
        location: p,
        deleted: a[p..a.len() - s].iter().collect(),
        inserted: b[p..b.len() - s].iter().collect(),
    })
}

/// The field's content, with an empty rich-text composer read as empty. Claude and ChatGPT for Mac
/// (Electron) report "\n" for a composer with nothing in it, WebKit and native fields report "".
/// Spaces are content: the person typed them.
fn content(value: &str) -> &str {
    if value.chars().all(|c| matches!(c, '\n' | '\r' | '\u{200b}' | '\u{feff}')) { "" } else { value }
}

/// What an outcome means to a reader: "sent" (the field was emptied, or the text showed up in the
/// conversation), "typing" (still open) or "not sent" (left in the field, or the field was left).
pub fn status(outcome: &str) -> &'static str {
    match outcome {
        "cleared" => "sent",
        "open" => "typing",
        _ => "not sent",
    }
}

/// Lowercase words joined by single spaces: compares typed text with what a window shows.
pub fn words(s: &str) -> String {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Whether a later go at a message in the same field carries on an earlier one: it contains it, or
/// it starts with the same eight words (the earlier text edited, not just added to).
pub fn continues(earlier: &str, later: &str) -> bool {
    let (a, b) = (words(earlier), words(later));
    if b.len() > a.len() && b.contains(&a) {
        return true;
    }
    let head = |s: &str| s.split(' ').take(8).collect::<Vec<_>>().join(" ");
    a.split(' ').count() >= 8 && head(&a) == head(&b)
}

/// Whether two field keys name the same box: same app, control path and name, and the same window
/// once unread counts are taken out of both titles (keys stored before that rule kept them).
pub fn same_field(a: &str, b: &str) -> bool {
    let norm = |k: &str| {
        let p: Vec<&str> = k.splitn(4, '|').collect();
        if p.len() < 4 { return k.to_string(); }
        format!("{}|{}|{}|{}", p[0], crate::normalize::normalize_title(p[1]), p[2], p[3])
    };
    norm(a) == norm(b)
}

/// Whether a later go in the same field is the same message as an earlier one: it carries the text
/// on, or the box still held the earlier text when the later go began (so it was never sent then).
pub fn same_message(earlier_after: &str, later_before: &str, later_after: &str) -> bool {
    let a = words(earlier_after);
    continues(earlier_after, later_after) || (!a.is_empty() && words(later_before).contains(&a))
}

/// A field that takes a message or document text (multi-line, or named like a message box), as
/// opposed to a form field such as an email, a name or a file name.
pub fn is_message_field(role: Option<&str>, name: Option<&str>) -> bool {
    const WORDS: &[&str] = &["message", "reply", "send", "ask", "prompt", "chat", "comment", "write", "compose", "body", "post", "say", "anything"];
    role == Some("AXTextArea") || name.is_some_and(|n| { let n = n.to_lowercase(); WORDS.iter().any(|w| n.contains(w)) })
}

/// A line a mail app shows right after sending ("Message sent" in Gmail), in English or Polish.
pub fn is_sent_notice(line: &str) -> bool {
    matches!(line.trim().trim_end_matches('.').to_lowercase().as_str(),
             "message sent" | "wiadomość wysłana" | "wiadomość została wysłana")
}

/// Gmail in a browser, by window title or URL.
pub fn is_gmail(title: &str, url: Option<&str>) -> bool {
    title.ends_with("- Gmail") || url.is_some_and(|u| u.contains("mail.google.com"))
}

/// Whether a Gmail window text shows `typed` as a sent message: Gmail puts "Show details" right
/// above the body of each message in a thread, which a draft in the reply box never has.
pub fn gmail_thread_shows(window_text: &str, typed: &str) -> bool {
    let typed = words(typed);
    let head: Vec<&str> = typed.split(' ').take(8).collect();
    if head.len() < 3 {
        return false;
    }
    let head = head.join(" ");
    window_text.match_indices("Show details\n").any(|(i, m)| {
        let body: String = window_text[i + m.len()..].chars().take(600).collect();
        words(&body).starts_with(&head)
    })
}

/// A field key ("bundle|title|path|name") that belongs to a search or address box, not a message.
pub fn is_search_field(field_key: &str) -> bool {
    let mut parts = field_key.split('|');
    let path = parts.nth(2).unwrap_or("");
    let name = parts.next().unwrap_or("").to_lowercase();
    path.contains("AXToolbar") || path.ends_with("AXSearchField") || path.ends_with("AXComboBox")
        || name.contains("search") || name.contains("address") || name.contains("find")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Open,
    /// The field was emptied in one step, usually because the message was sent.
    Cleared,
    Blurred,
    Idle,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Open => "open",
            Outcome::Cleared => "cleared",
            Outcome::Blurred => "blurred",
            Outcome::Idle => "idle",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EditSession {
    pub id: String,
    pub field_key: String,
    pub before: String,
    pub after: String,
    pub deleted_fragments: Vec<String>,
    /// The largest block inserted in one step (a paste, a fill, another assistant's text), when it
    /// is at least PASTE_MIN_CHARS: what the user then made of it is their voice.
    pub pasted: String,
    pub edit_count: i64,
    pub started_at: f64,
    pub updated_at: f64,
    pub outcome: Outcome,
}

/// A block inserted in one step from this length is a paste or a written draft, not typing.
pub const PASTE_MIN_CHARS: usize = 30;

impl EditSession {
    pub fn net_hunk(&self) -> Option<Hunk> {
        hunk(&self.before, &self.after)
    }

    /// Whether at least half of the text arrived in one step rather than being typed.
    pub fn mostly_inserted(&self) -> bool {
        !self.pasted.is_empty() && self.pasted.chars().count() * 2 >= self.after.chars().count() && words(&self.after).split(' ').count() >= 3
    }
}

/// Deleted text is kept exactly up to this many bytes per session.
const FRAGMENTS_EXACT: usize = 4_000;
/// Past that, only distinct lines are kept, newest first, up to this many bytes.
const FRAGMENTS_MAX: usize = 20_000;

/// Deleted fragments as they are stored. A field whose whole content is redrawn (a terminal, a
/// generated document) "deletes" nearly the same screen on every change: past FRAGMENTS_EXACT each
/// line is kept once. The latest fragment stays whole, so a backspace run can still grow it.
pub fn compact_fragments(frags: &[String]) -> Vec<String> {
    if frags.iter().map(String::len).sum::<usize>() <= FRAGMENTS_EXACT {
        return frags.to_vec();
    }
    let Some((last, rest)) = frags.split_last() else { return vec![] };
    let mut seen = std::collections::HashSet::new();
    let mut used = 0;
    let mut lines: Vec<&str> = rest.iter().rev().flat_map(|f| f.lines().rev()).map(str::trim)
        .filter(|l| !l.is_empty() && seen.insert(*l))
        .take_while(|l| { used += l.len() + 1; used <= FRAGMENTS_MAX })
        .collect();
    lines.reverse();
    let mut out = Vec::new();
    if !lines.is_empty() {
        out.push(lines.join("\n"));
    }
    out.push(last.clone());
    out
}

pub struct EditTracker {
    pub idle_gap: f64,
    baselines: HashMap<String, String>,
    open: HashMap<String, EditSession>,
    closed: Vec<EditSession>,
    /// Where the last pure deletion happened, to merge backspace runs into one fragment.
    last_deletion: HashMap<String, usize>,
}

impl EditTracker {
    pub fn new(idle_gap: f64) -> Self {
        EditTracker { idle_gap, baselines: HashMap::new(), open: HashMap::new(), closed: vec![], last_deletion: HashMap::new() }
    }

    /// The user focused a field; `value` is its content at that moment.
    pub fn focus(&mut self, field_key: &str, value: &str, now: f64) {
        self.close_others(field_key, Outcome::Blurred);
        if self.open.get(field_key).is_some_and(|s| now - s.updated_at > self.idle_gap) {
            self.close(field_key, Outcome::Idle);
        }
        self.baselines.insert(field_key.to_string(), content(value).to_string());
    }

    /// The field's value changed. Returns the updated session, or None when there is nothing
    /// to record (first time the field is seen, or no actual change).
    pub fn change(&mut self, field_key: &str, value: &str, now: f64) -> Option<EditSession> {
        let value = content(value);
        let Some(prev) = self.baselines.get(field_key).cloned() else {
            // Another field is read now, so typing elsewhere is over: a new chat whose window was
            // renamed as its first message went out, or a focus change that was not announced.
            self.close_others(field_key, Outcome::Blurred);
            self.baselines.insert(field_key.to_string(), value.to_string());
            return None;
        };
        let h = hunk(&prev, value)?;
        self.close_others(field_key, Outcome::Blurred);
        if self.open.get(field_key).is_some_and(|s| now - s.updated_at > self.idle_gap) {
            self.close(field_key, Outcome::Idle);
        }
        let mut s = self.open.remove(field_key).unwrap_or_else(|| EditSession {
            id: uuid::Uuid::new_v4().to_string(),
            field_key: field_key.to_string(),
            before: prev.clone(),
            after: prev.clone(),
            deleted_fragments: vec![],
            pasted: String::new(),
            edit_count: 0,
            started_at: now,
            updated_at: now,
            outcome: Outcome::Open,
        });
        self.baselines.insert(field_key.to_string(), value.to_string());
        s.updated_at = now;
        s.edit_count += 1;
        let n = h.inserted.chars().count();
        if n >= PASTE_MIN_CHARS && n > s.pasted.chars().count() {
            s.pasted = h.inserted.clone();
        }

        // Emptied in one step: keep the text that was there and close the session.
        if value.is_empty() && prev.chars().count() >= 2 && !self.ends_deletion_run(field_key, &prev) {
            s.outcome = Outcome::Cleared;
            self.last_deletion.remove(field_key);
            self.closed.push(s.clone());
            return Some(s);
        }

        if !h.deleted.is_empty() {
            let last = self.last_deletion.get(field_key).copied();
            match (h.inserted.is_empty(), last, s.deleted_fragments.last_mut()) {
                // Backspace run: the new deletion sits just before the previous one.
                (true, Some(l), Some(frag)) if h.location + h.deleted.chars().count() == l => {
                    *frag = format!("{}{}", h.deleted, frag);
                }
                // Forward-delete run.
                (true, Some(l), Some(frag)) if h.location == l => frag.push_str(&h.deleted),
                _ => {
                    s.deleted_fragments.push(h.deleted.clone());
                    if s.deleted_fragments.len() > 1 {
                        s.deleted_fragments = compact_fragments(&s.deleted_fragments);
                    }
                }
            }
            if h.inserted.is_empty() {
                self.last_deletion.insert(field_key.to_string(), h.location);
            } else {
                self.last_deletion.remove(field_key);
            }
        } else {
            self.last_deletion.remove(field_key);
        }
        s.after = value.to_string();
        self.open.insert(field_key.to_string(), s.clone());
        Some(s)
    }

    /// True when emptying `prev` is the last step of deleting backwards (Option+Backspace, or a held
    /// Backspace read a few characters apart): the step before was a deletion at the end of the
    /// text and at most one word was left. More than one word gone at once is a send.
    fn ends_deletion_run(&self, field_key: &str, prev: &str) -> bool {
        self.last_deletion.get(field_key) == Some(&prev.chars().count()) && prev.split_whitespace().count() <= 1
    }

    pub fn current(&self, field_key: &str) -> Option<&EditSession> {
        self.open.get(field_key)
    }

    /// Closes sessions quiet for longer than `idle_gap`.
    pub fn expire_idle(&mut self, now: f64) {
        let keys: Vec<String> = self.open.iter().filter(|(_, s)| now - s.updated_at > self.idle_gap).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.close(&k, Outcome::Idle);
        }
    }

    /// Closes every open session (shutdown).
    pub fn close_all(&mut self, outcome: Outcome) {
        let keys: Vec<String> = self.open.keys().cloned().collect();
        for k in keys {
            self.close(&k, outcome);
        }
    }

    /// Sessions closed since the last call, so their final outcome can be stored.
    pub fn drain_closed(&mut self) -> Vec<EditSession> {
        std::mem::take(&mut self.closed)
    }

    fn close_others(&mut self, key: &str, outcome: Outcome) {
        let keys: Vec<String> = self.open.keys().filter(|k| k.as_str() != key).cloned().collect();
        for k in keys {
            self.close(&k, outcome);
        }
    }

    fn close(&mut self, key: &str, outcome: Outcome) {
        if let Some(mut s) = self.open.remove(key) {
            s.outcome = outcome;
            self.last_deletion.remove(key);
            self.closed.push(s);
        }
    }
}
