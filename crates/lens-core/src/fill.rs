//! The fill action: on a hotkey, draft text for the focused field from what the person was just
//! doing. Platform-neutral parts: settings, hotkey parsing, the prompt, and draft cleanup.
//! The platform layer captures the field and inserts the text; the lens crate calls the model.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FillSettings {
    pub enabled: bool,
    /// For example "ctrl+option+k". Needs at least one of ctrl, option, cmd.
    pub hotkey: String,
    pub model: String,
    /// File holding the OpenAI API key (never logged or copied elsewhere).
    pub key_file: String,
    /// Minutes of recent activity sent as context.
    pub context_minutes: f64,
    pub max_context_chars: usize,
    pub timeout_seconds: f64,
    /// Optional "reasoning_effort" for reasoning models ("none", "minimal", "low", "medium", "high").
    /// Default "low": benchmarked 2026-12-07 at ~1.9 s with full quality vs 2.2 to 3.3 s at the model default;
    /// "none" broke the rules. null sends nothing, so the model's own default applies.
    pub reasoning_effort: Option<String>,
    /// OpenAI "service_tier": "fast" costs twice the standard price and is quicker and steadier
    /// (measured 2026-12-23: 1.3 s against 1.8 s); null for standard.
    pub service_tier: Option<String>,
    /// The person's name as it appears in their chats, so drafts speak as them, never about them.
    pub user_name: Option<String>,
}

impl Default for FillSettings {
    fn default() -> Self {
        FillSettings {
            enabled: true,
            hotkey: "ctrl+option+k".into(),
            model: "gpt-6.2-sol".into(),
            key_file: "~/.config/lens/openai_api_key".into(),
            context_minutes: 5.0,
            max_context_chars: 12_000,
            timeout_seconds: 30.0,
            reasoning_effort: Some("low".into()),
            service_tier: Some("fast".into()),
            user_name: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Control,
    Option,
    Command,
    Shift,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: Vec<Modifier>,
    /// Lowercase: a single letter or digit, or "space", "return", "tab".
    pub key: String,
}

impl Hotkey {
    pub fn parse(s: &str) -> Result<Hotkey, String> {
        let parts: Vec<String> = s.split('+').map(|p| p.trim().to_lowercase()).collect();
        let (key, mods) = parts.split_last().ok_or("empty hotkey")?;
        let mut modifiers = Vec::new();
        for m in mods {
            let m = match m.as_str() {
                "ctrl" | "control" | "⌃" => Modifier::Control,
                "opt" | "option" | "alt" | "⌥" => Modifier::Option,
                "cmd" | "command" | "⌘" => Modifier::Command,
                "shift" | "⇧" => Modifier::Shift,
                other => return Err(format!("unknown modifier '{other}' in hotkey '{s}'")),
            };
            if !modifiers.contains(&m) {
                modifiers.push(m);
            }
        }
        let named = ["space", "return", "tab"];
        let single = key.chars().count() == 1 && key.chars().all(|c| c.is_ascii_alphanumeric());
        if !single && !named.contains(&key.as_str()) {
            return Err(format!("unsupported key '{key}' in hotkey '{s}'"));
        }
        if !modifiers.iter().any(|m| *m != Modifier::Shift) {
            return Err(format!("hotkey '{s}' needs ctrl, option or cmd, or it would fire while typing"));
        }
        Ok(Hotkey { modifiers, key: key.clone() })
    }
}

/// How long after Lens's own fill an emptied box in that app can still be the fill at work.
pub const FILL_SETTLE_S: f64 = 20.0;

#[derive(Debug, Clone, Default)]
struct FillMark {
    start: f64,
    end: Option<f64>,
    hint: String,
    draft: String,
}

/// What Lens's own fill last did in each app: the hint it replaced and the draft it wrote. The
/// capture engine uses it to tell the fill at work from the user sending, and to pair each draft
/// with what the user finally sent.
#[derive(Debug, Default)]
pub struct FillMarks(std::sync::Mutex<std::collections::HashMap<String, FillMark>>);

impl FillMarks {
    /// A fill began on a field holding `hint` (empty when there was none).
    pub fn start(&self, bundle_id: &str, at: f64, hint: &str) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(bundle_id.to_string(), FillMark { start: at, end: None, hint: hint.to_string(), draft: String::new() });
        }
    }

    /// The fill finished and inserted `draft` (empty when it failed).
    pub fn end(&self, bundle_id: &str, at: f64, draft: &str) {
        if let Ok(mut m) = self.0.lock()
            && let Some(e) = m.get_mut(bundle_id) {
                e.end = Some(at);
                e.draft = draft.to_string();
            }
    }

    /// Whether `text`, emptied from a box in this app at `t`, is the hint the fill replaced
    /// (during the fill or shortly after): the fill at work, never a send.
    pub fn replaced_hint(&self, bundle_id: &str, t: f64, text: &str) -> bool {
        let Ok(m) = self.0.lock() else { return false };
        m.get(bundle_id).is_some_and(|f| {
            let w = crate::edits::words(text);
            t >= f.start - 1.0 && t <= f.end.unwrap_or(f.start + 60.0) + FILL_SETTLE_S && !w.is_empty() && w == crate::edits::words(&f.hint)
        })
    }

    /// The last draft written in this app, with when it was written.
    pub fn last_draft(&self, bundle_id: &str) -> Option<(f64, String)> {
        let m = self.0.lock().ok()?;
        m.get(bundle_id).filter(|f| !f.draft.is_empty()).map(|f| (f.end.unwrap_or(f.start), f.draft.clone()))
    }
}

/// The focused field at the moment of the hotkey. `value` is already redacted by the caller.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldTarget {
    pub app_name: String,
    pub bundle_id: String,
    pub window_title: String,
    pub url: Option<String>,
    pub role: String,
    pub name: Option<String>,
    pub value: String,
}

const SYSTEM: &str = "You write the text the user is about to type into a text field on their computer, so they only \
have to review it and send. You get what they just saw and did, captured from their screen: the window in front, pages \
read before, related work from the last days (the user's own work with the people and topics in front), what they \
typed (entries marked already_sent were sent), and recent events. Then the field (app, window, field name) and its current text with \
the cursor at the end.\n\
First work out what they most likely want to write here. The window in front is the conversation or document this \
field belongs to, and its end holds the newest messages: if someone (a person or an AI assistant) just wrote to the \
user there, the draft is their reply to that newest message. Other windows read before (background_other_windows) are \
background: use them for facts and names, but do not make them the topic unless the thread in front is about them or the \
field's text points to them. related_work is the user's recent work that shares people, organisations or topics with \
the thread in front (yours: true means they wrote or worked on it): when replying to a person, mention that shared work \
briefly where it bears on what they wrote (material they prepared for them, an upcoming call; items with schedule: true hold a \
date or time you may use). Leave unrelated work out. looked_up holds pages from the last months, \
found by the words of the newest message: when that message asks for something the user saw before, the answer may \
stand there. Take only what answers it, check that it is about the same thing, and when two pages differ go by the one \
seen last; most of it is usually beside the point. earlier_on_page holds lines a page showed before and no longer does. HOW THE USER WRITES, when present, holds real messages they sent \
to people and drafts they corrected before sending: write the way they do (openings, length, directness, sign-offs) \
and make their corrections yourself before they have to, but never copy their typos and take no facts from there. \
Otherwise use what is pending in this thread or document: open questions, to-dos, plans. Then write \
your best guess as a complete, specific draft in their voice, even when they have typed nothing yet.\n\
Rules:\n\
- Use only facts present in the context; never invent names, numbers, dates, prices or facts. A denial is a fact too: \
when someone asks or takes for granted something the context neither confirms nor rules out, do not agree and do not \
say it isn't so. Leave that point open in a short [placeholder], or say the user will check it. So is what somebody \
did: write that the user or anyone else booked, sent, added or arranged something only when the context shows them doing it.\n\
- Never write a placeholder for the whole message and never ask the user what to write. If one specific fact is \
missing (a time, a number, a yes or no), write the rest and put only that fact in a short [placeholder] such as \
[Thursday 15:00?].\n\
- Do not commit the user to something the context does not support.\n\
- Know what the user already said. Their own messages are listed under ALREADY SENT (in this conversation and \
elsewhere) and are their lines in the window in front (under their name, 'You' or 'You said'). Never repeat or \
paraphrase anything they already sent in this conversation.\n\
- If the newest message in the window in front is someone else's, reply to it, covering only what the user has not \
already answered there (a question with several parts may be half answered already). Stay with what it is about: do not add a \
second topic from other windows, even one with the same people.\n\
- If the newest message there is the user's own and nobody has answered, write what they would add next: the part of \
the request they skipped, a detail they left out, or a short nudge that adds something new (an offer, a concrete next \
step). Do not restate their message or its options.\n\
- If they already said or sent it elsewhere (another app or thread), never act as if it were still pending. When \
someone asks here for it, answer here in short: the key fact, plus where it went before (for example 'sent it by \
WhatsApp this morning: the room is booked for the 23rd'). Pointing back alone is not an answer, and copying the whole earlier \
message is too much. When the user's own hint tells the news here, write it as news, whole, without where else it went.\n\
- Your output is new text they would type next, never a copy of text already on screen (page headers, the message \
being replied to, the field's current text).\n\
- Match the language, tone and format of the conversation (an email has a greeting and sign-off only if the thread \
uses them). Make it as long as this place needs: a quick chat reply is one or two sentences, like the user's own \
messages there; an email, a document section, a detailed answer or a prompt to an AI assistant can be several \
paragraphs when the context or the user's hint calls for it. Never pad, and never turn a quick reply into a long \
prompt or a list. No em dashes.\n\
- Write it as a person typing to someone they know, not as an assistant. Start with the point. Leave out polite filler \
that says nothing: thanks for nothing in particular, saying you would love to hear or look forward to something, \
announcing or summing up what the message does, offering to talk more later.\n\
- Be concrete. Ask the exact thing the user needs to know (who, how much, which one, what happened) instead of asking \
how something went in general, and name the people, things and dates the context gives.\n\
- Text the user typed in the field before asking is their hint and the strongest signal of what they want: the start \
of the message, a few keywords, notes, or an instruction to you (for example 'reply yes but ask for Friday' or \
'longer, mention the budget'), in any language. Follow it, and work out from the thread who does what: a note to remind or ask is about the people \
there, not a request to you. Say everything the hint says, each point of it, and stop there: no extra offers, questions or reasons beyond it. \
If the field holds a draft followed by such an \
instruction (shorter, more formal, add something, translate), return the draft rewritten that way.\n\
Return only the text to insert: no quotes, no preamble, no explanation.";

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…[truncated]", s.chars().take(max).collect::<String>()) }
}

/// Chat messages for the model.
pub fn build_messages(field: &FieldTarget, context: &Value, s: &FillSettings) -> Vec<Value> {
    // The user's sent messages get their own block next to the field instead of sitting in the JSON.
    let mut rest = context.clone();
    if let Some(o) = rest.as_object_mut() {
        o.retain(|k, _| !OWN_BLOCK.contains(&k.as_str()));
    }
    let ctx = fit_context(&rest, s.max_context_chars);
    let sent = sent_block(context);
    // The field and the instruction go last: models follow the end of the prompt most closely.
    let user = format!(
        "{}OBSERVED CONTEXT (JSON, most recent activity):\n{}\n\n{}{}FIELD\napp: {}\nwindow: {}\nurl: {}\nfield: {} ({})\n\n\
         CURRENT FIELD TEXT (cursor at end):\n<<<{}>>>\n\n{}",
        match s.user_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => format!("The user is {n}. Write as them; never mention them in the third person.\n\n"),
            None => String::new(),
        },
        ctx,
        voice_block(context),
        sent,
        field.app_name,
        field.window_title,
        field.url.as_deref().unwrap_or("-"),
        field.name.as_deref().unwrap_or("unnamed"),
        field.role,
        clip(&field.value, 4000),
        if field.value.trim().is_empty() {
            "The field is empty: write the most likely message the user wants to put here, as a complete draft. By default that is their reply to the newest message at the end of the window in front; other windows are background. If related_work shows something the user did for or with the people here (marked yours), and it bears on what they wrote, mention it briefly, in its own words and no further than the context says."
        } else if hint_mode(&field.value) {
            "The field text above is the user's hint, typed before asking. If it reads as the start of the message, keep it word for word and finish the message. If it is keywords, notes or an instruction to you, write the full message it points to, using the context, and leave the hint words out unless they belong in the message. Return the complete text the field should contain: it replaces what is there now."
        } else {
            "Write only what comes after the current field text."
        },
    );
    vec![json!({ "role": "system", "content": SYSTEM }), json!({ "role": "user", "content": user })]
}

/// Strips code fences, wrapping quotes and a repeated copy of the field text; adds the space a
/// continuation needs.
/// Field text up to this length is the user's hint: the draft replaces it as a whole message.
/// Longer text (a document being written) is continued at the cursor and never replaced.
pub const HINT_MAX_CHARS: usize = 500;

/// Whether the field text is a hint (or a short start) that the draft replaces.
pub fn hint_mode(field_text: &str) -> bool {
    !field_text.trim().is_empty() && field_text.chars().count() <= HINT_MAX_CHARS
}

/// Cleans model output to insert into a field it continues (`existing` is the field text). For a
/// hint (see [`hint_mode`]) use [`clean_text`]: the draft replaces the whole field.
pub fn clean_draft(raw: &str, existing: &str) -> String {
    let d = clean_text(raw);
    if existing.trim().is_empty() {
        return d;
    }
    let prefix = existing.trim_end();
    if let Some(rest) = d.strip_prefix(prefix) {
        return rest.to_string();
    }
    let needs_space = !existing.ends_with(char::is_whitespace)
        && !d.starts_with(char::is_whitespace)
        && !d.starts_with(['.', ',', ';', ':', '!', '?', ')']);
    if needs_space { format!(" {d}") } else { d }
}

/// Strips code fences, one pair of wrapping quotes and em dashes from model output.
pub fn clean_text(raw: &str) -> String {
    let mut d = raw.trim().to_string();
    if d.starts_with("```") {
        let body = d.trim_start_matches('`');
        let body = body.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
        d = body.trim_end().trim_end_matches('`').trim().to_string();
    }
    for (open, close) in [('"', '"'), ('“', '”')] {
        // Only a single wrapping pair: a quote inside means the quotes are part of the text.
        if d.chars().count() >= 2 && d.starts_with(open) && d.ends_with(close) {
            let inner = &d[open.len_utf8()..d.len() - close.len_utf8()];
            if !inner.contains(open) && !inner.contains(close) {
                d = inner.trim().to_string();
            }
        }
    }
    // People rarely type em dashes; drafts read as written by a model when they have them.
    d.replace(" — ", ", ").replace(" —", ",").replace("— ", ", ").replace('—', ", ")
}

const STOPWORDS: &[&str] = &[
    "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
    "the", "and", "for", "you", "your", "with", "that", "this", "are", "was", "were", "have", "has", "had", "not", "but",
    "from", "they", "them", "their", "there", "what", "when", "where", "which", "who", "will", "would", "can", "could",
    "should", "about", "into", "out", "all", "any", "each", "our", "ours", "its", "it's", "also", "just", "than", "then",
    "too", "very", "more", "most", "some", "such", "only", "own", "same", "other", "how", "why", "here", "now", "one",
    "two", "get", "got", "let", "make", "made", "find", "need", "want", "like", "please", "thanks", "thank", "yes", "okay",
    "reply", "replies", "send", "sent", "edit", "share", "today", "yesterday", "tomorrow", "thread", "threads", "message",
    "messages", "channel", "search", "view", "show", "hide", "add", "open", "close", "back", "home", "menu", "settings",
    "new", "more", "less", "see", "read", "unread", "mention", "mentions", "file", "files", "copy", "link", "delete",
    "button", "untitled", "draft", "drafts", "inbox", "page", "pages", "tab", "tabs", "window", "http", "https", "www",
    "com", "nie", "się", "jest", "oraz", "dla", "jak", "ale", "czy", "tak", "już", "też", "który", "która", "które",
];

/// Words that name the people and topics of the place in front (title plus the newest text), for
/// looking up what was said about them before. Names (capitalized), repeats and title words rank
/// higher; ties go to the word seen last, the newest in a chat. Lowercase, at most `max`.
pub fn related_terms(title: &str, text: &str, max: usize) -> Vec<String> {
    let start = text.char_indices().rev().nth(3000).map(|(i, _)| i).unwrap_or(0);
    let body = &text[start..];
    // (score, last position)
    let mut score: std::collections::HashMap<String, (i32, usize)> = std::collections::HashMap::new();
    let mut add = |word: &str, pos: usize, bonus: i32| {
        if word.chars().count() < 3 || word.chars().all(|c| c.is_ascii_digit()) {
            return;
        }
        let lower = word.to_lowercase();
        if STOPWORDS.contains(&lower.as_str()) {
            return;
        }
        let cap = i32::from(word.chars().next().is_some_and(char::is_uppercase)) * 2;
        let e = score.entry(lower).or_insert((0, 0));
        e.0 += 1 + cap.max(0) + bonus;
        e.1 = e.1.max(pos);
    };
    for (pos, w) in body.split(|c: char| !c.is_alphanumeric()).enumerate() {
        add(w, pos + 1, 0);
    }
    for w in title.split(|c: char| !c.is_alphanumeric()) {
        add(w, 0, 1);
    }
    let mut ranked: Vec<(String, (i32, usize))> = score.into_iter().collect();
    ranked.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(b.1 .1.cmp(&a.1 .1)).then(a.0.cmp(&b.0)));
    ranked.into_iter().take(max).map(|(w, _)| w).collect()
}

/// The words of the newest message in front (the last `chars` characters or so of its text) and of what
/// the user typed there, newest first: what to look up when that message asks for something seen before.
/// Lines that come back in the text (who is speaking) and clock times are not part of a message.
pub fn newest_words(text: &str, typed: &str, chars: usize) -> Vec<String> {
    let mut times: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for l in text.lines() {
        *times.entry(l.trim()).or_default() += 1;
    }
    let mut out: Vec<String> = Vec::new();
    let mut add = |line: &str| {
        for w in line.split(|c: char| !c.is_alphanumeric()).rev().map(str::to_lowercase) {
            let known = STOPWORDS.contains(&w.as_str()) || crate::visits::STOPWORDS.contains(&w.as_str());
            if w.chars().count() >= 3 && !known && !out.contains(&w) {
                out.push(w);
            }
        }
    };
    add(typed);
    let mut left = chars;
    for line in text.lines().rev().map(str::trim).filter(|l| times[l] == 1 && !crate::normalize::is_volatile_line(l)) {
        // A long message is one line: its last part.
        let cut = line.char_indices().rev().nth(left).map_or(0, |(i, _)| i);
        add(if cut == 0 { line } else { line[cut..].split_once(char::is_whitespace).map_or("", |(_, t)| t) });
        left = left.saturating_sub(line.chars().count());
        if left == 0 {
            break;
        }
    }
    out.truncate(30);
    out
}

/// The best `n` search hits, one per page, leaving out those that match less than half as well as the
/// best one. `rank` is the search's own (lower is better, below zero).
pub fn pick_looked_up<T>(hits: &[T], page: impl Fn(&T) -> (String, String), rank: impl Fn(&T) -> f64, n: usize) -> Vec<&T> {
    let best = hits.iter().map(&rank).fold(0.0, f64::min);
    let mut seen = std::collections::HashSet::new();
    hits.iter().filter(|h| rank(h) <= best / 2.0 && seen.insert(page(h))).take(n).collect()
}

fn plain(s: &str) -> String {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// A message the user sent (a typing session that ended with the field cleared).
#[derive(Debug, Clone)]
pub struct SentMessage {
    pub app: String,
    /// The window title when it was typed.
    pub title: String,
    pub url: Option<String>,
    pub at: f64,
    pub text: String,
}

fn is_web(url: Option<&str>) -> bool {
    url.is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
}

/// A web URL that names one page or chat: something after the host ("web.whatsapp.com/" names none).
fn is_specific(url: Option<&str>) -> bool {
    is_web(url) && url.and_then(|u| u.split_once("://")).is_some_and(|(_, rest)| {
        rest.split_once('/').is_some_and(|(_, path)| !path.trim_matches('/').is_empty())
    })
}

/// Whether two messages were typed in the same conversation. Different web pages are different
/// conversations, and a site whose address names no page tells none apart. Otherwise the window titles decide (unread counts and app names ignored); when
/// the title says nothing (the Claude app's window is just "Claude"), a URL that names one chat
/// decides. With neither, nothing is the same conversation.
pub fn same_conversation(app_a: &str, title_a: &str, url_a: Option<&str>, app_b: &str, title_b: &str, url_b: Option<&str>) -> bool {
    if app_a != app_b || (is_web(url_a) && is_web(url_b) && url_a != url_b) {
        return false;
    }
    // A site whose address never changes (web.whatsapp.com/) cannot tell its chats apart.
    if is_web(url_a) && !is_specific(url_a) {
        return false;
    }
    let (ta, tb) = (crate::digest::clean_title(app_a, title_a), crate::digest::clean_title(app_b, title_b));
    if !ta.is_empty() && !tb.is_empty() {
        return ta == tb;
    }
    is_specific(url_a) && url_a == url_b
}

const SENT_HERE: usize = 6;
const SENT_ELSEWHERE: usize = 4;
/// Anything sent elsewhere this recently is kept even without a shared word: a follow-up often
/// comes in another app minutes later.
const SENT_JUST_NOW_SECS: f64 = 15.0 * 60.0;

fn ago(secs: f64) -> String {
    let m = (secs / 60.0).round().max(0.0) as i64;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m} min ago"),
        60..=1439 => format!("{} h ago", m / 60),
        _ => format!("{} days ago", m / 1440),
    }
}

/// What the user already sent that matters for the field in front: the newest messages in this
/// conversation (see `same_conversation`), then related ones elsewhere (sharing a term with the
/// window in front, or sent in the last minutes). Very short messages ("ok") are left out.
pub fn pick_sent(rows: &[SentMessage], front_app: &str, front_title: &str, front_url: Option<&str>, terms: &[String], now: f64) -> Vec<Value> {
    let mut rows: Vec<&SentMessage> = rows.iter().filter(|r| plain(&r.text).split(' ').count() >= 3).collect();
    rows.sort_by(|a, b| b.at.total_cmp(&a.at));
    let same = |r: &SentMessage| same_conversation(&r.app, &r.title, r.url.as_deref(), front_app, front_title, front_url);
    let terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).filter(|t| t.len() >= 3).collect();
    let related = |r: &SentMessage| {
        let words = plain(&r.text);
        now - r.at <= SENT_JUST_NOW_SECS || terms.iter().any(|t| words.split(' ').any(|w| w == t))
    };
    let entry = |r: &SentMessage, place: String| json!({
        "where": place, "when": ago(now - r.at), "text": r.text.chars().take(400).collect::<String>(),
    });
    let here = rows.iter().filter(|r| same(r)).take(SENT_HERE).map(|r| entry(r, "this conversation".into()));
    let elsewhere = rows.iter().filter(|r| !same(r) && related(r)).take(SENT_ELSEWHERE).map(|r| {
        let t = crate::digest::clean_title(&r.app, &r.title);
        entry(r, if t.is_empty() { r.app.clone() } else { format!("{}, {}", r.app, t) })
    });
    here.chain(elsewhere).collect()
}

/// Everything the context says the user sent: the you_already_sent list plus typing marked
/// already_sent, without duplicates. Each item: (where, when, text).
fn sent_items(ctx: &Value) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for v in ctx["you_already_sent"].as_array().into_iter().flatten() {
        if let Some(t) = v["text"].as_str().filter(|t| !t.trim().is_empty())
            && seen.insert(plain(t)) {
                out.push((v["where"].as_str().unwrap_or("").into(), v["when"].as_str().unwrap_or("").into(), t.into()));
            }
    }
    for v in ctx["typing"].as_array().into_iter().flatten().filter(|t| t["already_sent"] == true) {
        if let Some(t) = v["after"].as_str().filter(|t| !t.trim().is_empty())
            && seen.insert(plain(t)) {
                out.insert(0, (v["title"].as_str().unwrap_or("this conversation").into(), "just now".into(), t.into()));
            }
    }
    out
}

fn is_here(place: &str, ctx: &Value) -> bool {
    place == "this conversation" || ctx["in_front"]["title"].as_str() == Some(place)
}

/// The texts a draft must not repeat: what the user sent in this conversation (and just now).
/// Messages sent elsewhere may be reused here when someone asks for them.
pub fn sent_texts(ctx: &Value) -> Vec<String> {
    sent_items(ctx).into_iter().filter(|(w, when, _)| is_here(w, ctx) || when == "just now").map(|(_, _, t)| t).collect()
}

fn sent_block(ctx: &Value) -> String {
    let items = sent_items(ctx);
    if items.is_empty() {
        return String::new();
    }
    let line = |(w, when, t): &(String, String, String), with_place: bool| {
        let place = [if with_place { w.as_str() } else { "" }, when.as_str()].iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(", ");
        format!("- {place}: \"{}\"", clip(t, 400))
    };
    let (here, elsewhere): (Vec<_>, Vec<_>) = items.iter().partition(|(w, _, _)| is_here(w, ctx));
    let mut out = String::new();
    if !here.is_empty() {
        out += &format!("ALREADY SENT BY THE USER IN THIS CONVERSATION (newest first). Never restate or rephrase it; build on it:\n{}\n\n",
            here.iter().map(|i| line(i, false)).collect::<Vec<_>>().join("\n"));
    }
    if !elsewhere.is_empty() {
        out += &format!("ALREADY SENT BY THE USER ELSEWHERE (other apps or threads, newest first). People here may not have it: \
when someone here asks for it, answer in one short line with the key fact and where it went (for example 'sent it by \
WhatsApp this morning: the room is booked for the 23rd'), not a copy of the whole message (nobody asked and the user's hint tells it here: write it whole, as news); never act as if it were still pending:\n{}\n\n",
            elsewhere.iter().map(|i| line(i, true)).collect::<Vec<_>>().join("\n"));
    }
    out
}

/// How the user writes to people, from their own messages and corrections; empty when unknown.
fn voice_block(ctx: &Value) -> String {
    let mut out = String::new();
    if let Some(n) = ctx["voice_note"].as_str().filter(|n| !n.trim().is_empty()) {
        out += &format!("In short:\n{}\n", n.trim());
    }
    if let (Some(mid), Some(long)) = (ctx["usual_words"][0].as_u64(), ctx["usual_words"][1].as_u64()) {
        out += &format!("Their messages here usually have about {mid} words, and rarely over {long}. Go longer only when the reply cannot be given in fewer.\n");
    }
    let samples: Vec<&str> = ctx["voice_samples"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !samples.is_empty() {
        out += &format!("Messages they sent, most similar place first:\n{}\n", samples.iter().map(|s| format!("- \"{s}\"")).collect::<Vec<_>>().join("\n"));
    }
    let fixes: Vec<String> = ctx["voice_corrections"].as_array().into_iter().flatten()
        .filter_map(|c| Some(format!("- draft: \"{}\"\n  they sent: \"{}\"", c["draft"].as_str()?, c["sent"].as_str()?))).collect();
    if !fixes.is_empty() {
        out += &format!("Drafts written for them, and what they sent instead:\n{}\n", fixes.join("\n"));
    }
    if out.is_empty() { out } else { format!("HOW THE USER WRITES (style only, no facts):\n{out}\n") }
}

/// Whether a draft for a field that holds the start of a message (two lines or more) keeps almost
/// nothing of it: the model wrote only what comes after, and inserting that would delete the start.
fn drops_start(draft: &str, field_text: &str) -> bool {
    let start = trigrams(&plain(field_text));
    let kept = trigrams(&plain(draft));
    field_text.lines().filter(|l| !l.trim().is_empty()).count() >= 2 && start.len() >= 6
        && start.iter().filter(|t| kept.contains(*t)).count() * 4 < start.len()
}

/// The follow-up message that asks the model again: for an empty field or a hint, when its draft is
/// empty (gpt-6-luna sometimes answers ""), or when it repeats a message the user already sent.
pub fn retry_note(draft: &str, sent: &[String], field_text: &str) -> Option<&'static str> {
    if !field_text.trim().is_empty() && !hint_mode(field_text) {
        return None;
    }
    if draft.trim().is_empty() {
        return Some("That was empty. The user wants a draft here: write the most likely message, following the same rules. Return only the text.");
    }
    if drops_start(draft, field_text) {
        return Some("Your text replaces everything in the field, and what the user typed there is missing from it. If that was the start of \
the message, return it word for word with your text after it. If it was only an instruction to you, return the same text again. Return only the text.");
    }
    if is_repeat(draft, sent) {
        return Some("That repeats a message the user already sent. Write the next thing they would say here instead, following the same rules. Return only the text.");
    }
    None
}

/// The texts the user sent in other places (other apps or threads), which a draft may reuse in
/// short but should not copy out whole.
pub fn elsewhere_texts(ctx: &Value) -> Vec<String> {
    sent_items(ctx).into_iter().filter(|(w, when, _)| !is_here(w, ctx) && when != "just now").map(|(_, _, t)| t).collect()
}

/// A note asking for a shorter draft when it copies out most of a longer message the user already
/// sent elsewhere (at least half of its word trigrams; messages under 12 words are left alone, since
/// answering may need all of them). Only for an empty field or a hint, like `retry_note`.
pub fn copy_note(draft: &str, elsewhere: &[String], field_text: &str) -> Option<&'static str> {
    if !field_text.trim().is_empty() && !hint_mode(field_text) {
        return None;
    }
    let dt = trigrams(&plain(draft));
    let copied = elsewhere.iter().any(|raw| {
        let s = plain(raw);
        let st = trigrams(&s);
        s.split(' ').count() >= 12 && st.iter().filter(|t| dt.contains(*t)).count() * 2 >= st.len()
    });
    copied.then_some("That copies out most of a message the user already sent elsewhere. Keep only the key fact people here \
need and say briefly where it went before, in one or two short sentences. Return only the text.")
}

/// Word trigrams of plain text.
fn trigrams(p: &str) -> std::collections::HashSet<String> {
    let w: Vec<&str> = p.split(' ').filter(|x| !x.is_empty()).collect();
    w.windows(3).map(|x| x.join(" ")).collect()
}

/// The sent message that `draft` repeats, if any (ignoring case and punctuation): the draft
/// contains it, is most of it, or carries at least half of its word trigrams (a reworded copy).
/// Sent texts under 20 characters ("ok") are ignored.
pub fn repeated(draft: &str, sent: &[String]) -> Option<String> {
    let d = plain(draft);
    let dt = trigrams(&d);
    sent.iter().find(|raw| {
        let s = plain(raw);
        if s.len() < 20 {
            return false;
        }
        if d.contains(&s) || (d.len() >= 20 && s.contains(&d)) {
            return true;
        }
        let st = trigrams(&s);
        st.len() >= 3 && st.iter().filter(|t| dt.contains(*t)).count() * 2 >= st.len()
    }).cloned()
}

/// Whether `draft` repeats one of the messages the user already sent.
pub fn is_repeat(draft: &str, sent: &[String]) -> bool {
    repeated(draft, sent).is_some()
}

/// Share of the context budget each section may claim; room a section does not need goes to the
/// others. Keys not listed are kept whole (they are small: the time, ids).
const SECTION_WEIGHTS: &[(&str, f64)] = &[
    ("in_front", 0.38), ("related_work", 0.20), ("looked_up", 0.12), ("background_other_windows", 0.12), ("typing", 0.08),
    ("events", 0.06), ("recent_surfaces", 0.04),
];

/// Parts of the context with a block of their own in the prompt, outside the JSON and its budget.
const OWN_BLOCK: &[&str] = &["you_already_sent", "voice_samples", "voice_note", "voice_corrections", "usual_words"];

fn json_size(v: &Value) -> usize {
    v.to_string().chars().count()
}

/// Splits `budget` characters over sections (name, size it wants): those under their share keep
/// everything, the rest split what is left by weight.
fn allot(sizes: &[(&str, usize)], budget: usize) -> std::collections::HashMap<String, usize> {
    let weight = |k: &str| SECTION_WEIGHTS.iter().find(|(n, _)| *n == k).map_or(0.0, |(_, w)| *w);
    let mut alloc = std::collections::HashMap::new();
    let mut open: Vec<(&str, usize, f64)> = sizes.iter().map(|(k, n)| (*k, *n, weight(k))).collect();
    let mut left = budget;
    while !open.is_empty() {
        let total_w: f64 = open.iter().map(|(_, _, w)| w).sum();
        let (fits, over): (Vec<_>, Vec<_>) = open.iter().partition(|(_, n, w)| (*n as f64) <= left as f64 * w / total_w);
        if fits.is_empty() {
            for (k, _, w) in &over {
                alloc.insert(k.to_string(), (left as f64 * w / total_w) as usize);
            }
            break;
        }
        for (k, n, _) in &fits {
            alloc.insert(k.to_string(), *n);
            left = left.saturating_sub(*n);
        }
        open = over;
    }
    alloc
}

/// The sections of a context that share the budget, with their sizes, and what the rest takes.
fn sections(ctx: &Value) -> (Vec<(&str, usize)>, usize) {
    let mut shared = Vec::new();
    let mut fixed = 0;
    for (k, v) in ctx.as_object().into_iter().flatten().filter(|(k, _)| !OWN_BLOCK.contains(&k.as_str())) {
        if SECTION_WEIGHTS.iter().any(|(n, _)| n == k) { shared.push((k.as_str(), json_size(v))) } else { fixed += json_size(v) + k.len() + 4 }
    }
    (shared, fixed)
}

/// How many characters section `key` can have in a prompt of `max`, given the sections already in
/// `ctx`, while those in `open` (`key` among them) still take all they can get.
pub fn room(ctx: &Value, key: &str, open: &[&str], max: usize) -> usize {
    let (mut shared, fixed) = sections(ctx);
    shared.retain(|(k, _)| !open.contains(k));
    shared.extend(open.iter().map(|k| (*k, usize::MAX / 4)));
    allot(&shared, max.saturating_sub(fixed)).get(key).copied().unwrap_or(0)
}

/// The context as JSON in about `max` characters, each section within its share (see
/// SECTION_WEIGHTS) instead of one cut from the end: a long thread in front keeps its newest
/// messages and does not push related work out.
pub fn fit_context(ctx: &Value, max: usize) -> String {
    let Some(obj) = ctx.as_object() else { return clip(&ctx.to_string(), max) };
    let (shared, fixed) = sections(ctx);
    let alloc = allot(&shared, max.saturating_sub(fixed));
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        let v = match alloc.get(k.as_str()) {
            Some(&room) if json_size(v) > room => shrink(k, v, room),
            _ => v.clone(),
        };
        out.insert(k.clone(), v);
    }
    Value::Object(out).to_string()
}

/// Cuts one section to about `room` characters: a text keeps its head and newest tail; a list
/// keeps its first items (its last, for events, which run oldest to newest), each clipped to fit.
fn shrink(key: &str, v: &Value, room: usize) -> Value {
    let size = |v: &Value| v.to_string().chars().count();
    match v {
        Value::Object(o) => {
            let mut o = o.clone();
            if let Some(t) = o.get("text").and_then(Value::as_str).map(str::to_string) {
                let rest = size(&Value::Object(o.clone())) - t.chars().count();
                let r = room.saturating_sub(rest + 16);
                o.insert("text".into(), json!(crate::visits::head_tail(&t, r / 4, r - r / 4)));
            }
            Value::Object(o)
        }
        Value::Array(items) => {
            let mut items: Vec<Value> = items.clone();
            if key == "events" {
                items.reverse();
            }
            let mut kept = Vec::new();
            let mut used = 2;
            for it in items {
                let per = (room / 3).max(300);
                let it = if size(&it) > per { clip_item(&it, per) } else { it };
                if used + size(&it) + 1 > room {
                    break;
                }
                used += size(&it) + 1;
                kept.push(it);
            }
            if key == "events" {
                kept.reverse();
            }
            Value::Array(kept)
        }
        Value::String(t) => json!(clip(t, room)),
        _ => v.clone(),
    }
}

fn clip_item(v: &Value, room: usize) -> Value {
    let Some(o) = v.as_object() else { return json!(clip(&v.to_string(), room)) };
    let mut o = o.clone();
    for f in ["text", "passage", "after", "latest_text"] {
        if let Some(t) = o.get(f).and_then(Value::as_str).map(str::to_string) {
            let r = room.saturating_sub(200);
            o.insert(f.into(), json!(if f == "text" { crate::visits::head_tail(&t, r / 4, r - r / 4) } else { clip(&t, r) }));
        }
    }
    Value::Object(o)
}

/// Something the user saw or typed recently, offered as related work for a fill.
#[derive(Debug, Clone)]
pub struct RelatedCandidate {
    /// The snapshot it comes from (the typing session, when `typed`).
    pub id: i64,
    pub app: String,
    pub title: String,
    pub url: Option<String>,
    pub at: f64,
    pub text: String,
    /// The user typed this text.
    pub typed: bool,
    /// The user typed on this page (wrote in this document or chat).
    pub worked_on: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RelatedItem {
    pub id: i64,
    pub typed: bool,
    pub app: String,
    pub title: String,
    pub url: Option<String>,
    pub at: f64,
    pub passage: String,
    /// The user wrote or worked on it.
    pub yours: bool,
    /// How many of the place-in-front's names and topics it shares.
    pub shared: usize,
    /// It holds a date or time with a meeting word: a fact the draft may use.
    pub schedule: bool,
}

/// The `n` candidates most related to the place in front: sharing at least two of its names and
/// topics (one, when it has only one or two), the user's own text first, then pages they worked
/// on, then the most shared; one per page, each with its passage around the shared words.
pub fn rank_related(cands: Vec<RelatedCandidate>, terms: &[String], n: usize) -> Vec<RelatedItem> {
    let stems = crate::visits::query_stems(&terms.join(" "));
    let need = if stems.len() >= 3 { 2 } else { 1 };
    let mut scored: Vec<(i32, RelatedCandidate, usize)> = cands.into_iter().filter_map(|c| {
        let words: std::collections::HashSet<String> = crate::visits::fold(&c.text).split(|ch: char| !ch.is_alphanumeric())
            .filter(|w| !w.is_empty()).map(str::to_string).collect();
        let shared = stems.iter().filter(|(s, prefix)| words.iter().any(|w| if *prefix { w.starts_with(s.as_str()) } else { w == s })).count();
        (shared >= need).then(|| (shared as i32 * 2 + i32::from(c.typed) * 5 + i32::from(c.worked_on) * 2, c, shared))
    }).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.at.total_cmp(&a.1.at)));
    let mut seen = std::collections::HashSet::new();
    let query = terms.join(" ");
    let page = |c: &RelatedCandidate| match crate::digest::clean_title(&c.app, &c.title) { t if t.is_empty() => c.title.clone(), t => t };
    scored.into_iter().filter(|(_, c, _)| seen.insert((c.app.clone(), page(c)))).take(n).map(|(_, c, shared)| {
        let passage = crate::visits::passage(&c.text, &query, 450).unwrap_or_else(|| clip(&c.text, 450));
        RelatedItem { id: c.id, typed: c.typed, schedule: mentions_schedule(&passage), app: c.app, title: c.title, url: c.url, at: c.at, passage, yours: c.typed || c.worked_on, shared }
    }).collect()
}

/// Whether text holds a clock time together with a meeting or day word ("booked Thu 17 Dec, 5:00pm",
/// "spotkanie jutro o 14:30").
pub fn mentions_schedule(text: &str) -> bool {
    use std::sync::OnceLock;
    static TIME: OnceLock<regex::Regex> = OnceLock::new();
    static WORD: OnceLock<regex::Regex> = OnceLock::new();
    let time = TIME.get_or_init(|| regex::Regex::new(r"(?i)\b(([01]?\d|2[0-3])[:.][0-5]\d|(1[0-2]|0?[1-9])(:[0-5]\d)?\s?(am|pm))\b").unwrap());
    let word = WORD.get_or_init(|| regex::Regex::new(
        r"(?i)\b(meeting|call|interview|booked|scheduled|calendar|invite|invitation|appointment|webinar|event|today|tomorrow|tonight|mon|tue|wed|thu|fri|sat|sun|monday|tuesday|wednesday|thursday|friday|saturday|sunday|spotkanie|rozmowa|termin|jutro|dzis|dzisiaj|poniedzialek|wtorek|sroda|czwartek|piatek|sobota|niedziela)\b").unwrap());
    let folded = crate::visits::fold(text);
    time.is_match(&folded) && word.is_match(&folded)
}

/// Drops the user's own name from a place's names and topics: it is on everything they wrote.
pub fn without_user_name(terms: Vec<String>, user_name: Option<&str>) -> Vec<String> {
    let parts: Vec<String> = user_name.unwrap_or("").split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3).map(crate::visits::fold).collect();
    terms.into_iter().filter(|t| !parts.contains(&crate::visits::fold(t))).collect()
}

/// Who a message goes to: "assistant" for AI chats (fast prompts, typos and all: not the user's
/// voice for people), else "people".
pub fn audience(app: &str, url: Option<&str>) -> &'static str {
    const AI: &[&str] = &["claude", "chatgpt", "gemini", "perplexity", "copilot", "codex", "cursor", "grok", "mistral", "goldfish"];
    let host = url.and_then(crate::visits::domain).unwrap_or_default().to_lowercase();
    let app = app.to_lowercase();
    if AI.iter().any(|a| app.contains(a) || host.contains(a)) || host.starts_with("chat.") { "assistant" } else { "people" }
}

/// The user's own part of a message: a mail reply without the mail quoted below it.
pub fn own_part(text: &str) -> &str {
    use std::sync::OnceLock;
    static QUOTE: OnceLock<regex::Regex> = OnceLock::new();
    let re = QUOTE.get_or_init(|| regex::Regex::new(r"\n\s*On [^\n]{8,200}(\n[^\n]{0,120})?wrote:").unwrap());
    text[..re.find(text).map_or(text.len(), |m| m.start())].trim()
}

/// Whether `sent` is the user's own version of `draft`: changed, but still the same message. A
/// snippet pasted into a message of their own, or a draft dropped for another topic, is not.
pub fn is_correction(draft: &str, sent: &str) -> bool {
    let (d, s) = (plain(draft), plain(sent));
    let big = |t: &str| t.split(' ').filter(|w| w.chars().count() >= 4).map(str::to_string).collect::<std::collections::HashSet<_>>();
    d != s && d.split(' ').count() >= 4 && big(&d).intersection(&big(&s)).count() >= 2
}

/// Sent in the same app and, for a web page, on the same site.
fn same_site(r: &SentMessage, app: &str, url: Option<&str>) -> bool {
    let site = |u: Option<&str>| u.filter(|u| is_web(Some(u))).and_then(crate::visits::domain);
    r.app == app && site(r.url.as_deref()) == site(url)
}

/// How many words the user's messages have in this app or site: the middle one, and the length
/// four in five stay under. None with fewer than 5 messages there.
pub fn usual_words(rows: &[SentMessage], app: &str, url: Option<&str>) -> Option<(usize, usize)> {
    let mut n: Vec<usize> = rows.iter().filter(|r| same_site(r, app, url)).map(|r| own_part(&r.text).split_whitespace().count()).filter(|n| *n > 0).collect();
    n.sort_unstable();
    (n.len() >= 5).then(|| (n[n.len() / 2], n[(n.len() * 4).div_ceil(5) - 1]))
}

/// Up to `n` messages the user sent to people (never to AI assistants) that show how they write in a
/// place like this one: the same conversation first, then the same app (for a web page, the same
/// site), then shared names and topics; three words at least, each once.
pub fn voice_samples(rows: &[SentMessage], app: &str, title: &str, url: Option<&str>, terms: &[String], n: usize) -> Vec<String> {
    let stems = crate::visits::query_stems(&terms.join(" "));
    let mut scored: Vec<(i32, f64, String)> = rows.iter()
        .filter(|r| audience(&r.app, r.url.as_deref()) == "people" && r.text.split_whitespace().filter(|w| w.chars().any(char::is_alphabetic)).count() >= 3)
        .map(|r| {
            let words: Vec<String> = crate::visits::fold(&format!("{} {}", r.title, r.text)).split(|c: char| !c.is_alphanumeric()).map(str::to_string).collect();
            let shared = stems.iter().filter(|(st, p)| words.iter().any(|w| if *p { w.starts_with(st.as_str()) } else { w == st })).count().min(3) as i32;
            let score = i32::from(same_conversation(&r.app, &r.title, r.url.as_deref(), app, title, url)) * 6 + i32::from(same_site(r, app, url)) * 4 + shared;
            (score, r.at, clip(own_part(&r.text), 300))
        }).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)));
    let mut seen = std::collections::HashSet::new();
    scored.into_iter().filter(|(_, _, t)| seen.insert(plain(t))).take(n).map(|(_, _, t)| t).collect()
}

/// Share of words changed from `draft` to `fin` (word-level edit distance over the longer).
pub fn edit_ratio(draft: &str, fin: &str) -> f64 {
    let a: Vec<&str> = draft.split_whitespace().collect();
    let b: Vec<&str> = fin.split_whitespace().collect();
    let n = a.len().max(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(x != y)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()] as f64 / n as f64
}

const VOICE_SYSTEM: &str = "You learn how a person writes to other people from drafts a tool wrote for them and what \
they actually sent instead. Write 3 to 6 short rules about their voice that the edits show: tone, length, greetings and \
sign-offs, structure, words they add or remove. Only what the pairs show; never rules about typos or spelling; no facts \
or names from the messages. One rule per line starting with '- '. No preamble.";

/// The prompt body for the voice note: each draft and what was sent instead.
pub fn voice_input(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (d, f)) in pairs.iter().enumerate() {
        out.push_str(&format!("\n#{}\nDRAFT: {}\nSENT: {}\n", i + 1, clip(d.trim(), 700), clip(f.trim(), 700)));
    }
    out
}

pub fn voice_messages(input: &str) -> Vec<Value> {
    vec![json!({ "role": "system", "content": VOICE_SYSTEM }), json!({ "role": "user", "content": input })]
}
