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
    /// The person's name as it appears in their chats, so drafts speak as them, never about them.
    pub user_name: Option<String>,
}

impl Default for FillSettings {
    fn default() -> Self {
        FillSettings {
            enabled: true,
            hotkey: "ctrl+option+k".into(),
            model: "gpt-6-luna".into(),
            key_file: "~/.config/lens/openai_api_key".into(),
            context_minutes: 5.0,
            max_context_chars: 12_000,
            timeout_seconds: 30.0,
            reasoning_effort: Some("low".into()),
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
read before, related memory from the last days (matching the people and topics in front), what they typed (entries \
marked already_sent were sent), and recent events. Then the field (app, window, field name) and its current text with \
the cursor at the end.\n\
First work out what they most likely want to write here. The window in front is the conversation or document this \
field belongs to, and its end holds the newest messages: if someone (a person or an AI assistant) just wrote to the \
user there, the draft is their reply to that newest message. Other windows read before (background_other_windows) and related memory are background: use \
them for facts and names, but do not make them the topic unless the thread in front is about them or the field's text \
points to them. Otherwise use what is pending in this thread or document: open questions, to-dos, plans. Then write \
your best guess as a complete, specific draft in their voice, even when they have typed nothing yet.\n\
Rules:\n\
- Use only facts present in the context; never invent names, numbers, dates, prices or facts.\n\
- Never write a placeholder for the whole message and never ask the user what to write. If one specific fact is \
missing (a time, a number, a yes or no), write the rest and put only that fact in a short [placeholder] such as \
[Thursday 15:00?].\n\
- Do not commit the user to something the context does not support.\n\
- Know what the user already said. Their own messages are listed under ALREADY SENT (in this conversation and \
elsewhere) and are their lines in the window in front (under their name, 'You' or 'You said'). Never repeat or \
paraphrase anything they already sent in this conversation.\n\
- If the newest message in the window in front is someone else's, reply to it, covering only what the user has not \
already answered there (a question with several parts may be half answered already).\n\
- If the newest message there is the user's own and nobody has answered, write what they would add next: the part of \
the request they skipped, a detail they left out, or a short nudge that adds something new (an offer, a concrete next \
step). Do not restate their message or its options.\n\
- If they already said or sent it elsewhere (another app or thread), never act as if it were still pending. When \
someone asks here for it, answer here in short: the key fact, plus where it went before (for example 'sent it by \
WhatsApp this morning: the room is booked for the 23rd'). Pointing back alone is not an answer, and copying the whole earlier \
message is too much.\n\
- Your output is new text they would type next, never a copy of text already on screen (page headers, the message \
being replied to, the field's current text).\n\
- Match the language, tone and format of the conversation (an email has a greeting and sign-off only if the thread \
uses them). Make it as long as this place needs: a quick chat reply is one or two sentences, like the user's own \
messages there; an email, a document section, a detailed answer or a prompt to an AI assistant can be several \
paragraphs when the context or the user's hint calls for it. Never pad, and never turn a quick reply into a long \
prompt or a list. No em dashes.\n\
- Text the user typed in the field before asking is their hint and the strongest signal of what they want: the start \
of the message, a few keywords, notes, or an instruction to you (for example 'reply yes but ask for Friday' or \
'longer, mention the budget'), in any language. Follow it. If the field holds a draft followed by such an \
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
        o.remove("you_already_sent");
    }
    let ctx = clip(&serde_json::to_string(&rest).unwrap_or_default(), s.max_context_chars);
    let sent = sent_block(context);
    // The field and the instruction go last: models follow the end of the prompt most closely.
    let user = format!(
        "{}OBSERVED CONTEXT (JSON, most recent activity):\n{}\n\n{}FIELD\napp: {}\nwindow: {}\nurl: {}\nfield: {} ({})\n\n\
         CURRENT FIELD TEXT (cursor at end):\n<<<{}>>>\n\n{}",
        match s.user_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => format!("The user is {n}. Write as them; never mention them in the third person.\n\n"),
            None => String::new(),
        },
        ctx,
        sent,
        field.app_name,
        field.window_title,
        field.url.as_deref().unwrap_or("-"),
        field.name.as_deref().unwrap_or("unnamed"),
        field.role,
        clip(&field.value, 4000),
        if field.value.trim().is_empty() {
            "The field is empty: write the most likely message the user wants to put here, as a complete draft. By default that is their reply to the newest message at the end of the window in front; other windows are background."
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
WhatsApp this morning: the room is booked for the 23rd'), not a copy of the whole message; never act as if it were still pending:\n{}\n\n",
            elsewhere.iter().map(|i| line(i, true)).collect::<Vec<_>>().join("\n"));
    }
    out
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
