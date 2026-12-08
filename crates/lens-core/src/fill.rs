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
- Never repeat or paraphrase a message the user already sent (typing marked already_sent, or their own messages \
visible in the thread). If their own message is the newest in the thread and nobody has answered, do not restate it \
or its options; move on to another open item for these people, or a short nudge that adds something new.\n\
- Your output is new text they would type next, never a copy of text already on screen (page headers, the message \
being replied to, the field's current text).\n\
- Match the language, tone and format of the conversation (an email has a greeting and sign-off only if the thread \
uses them). Make it as long as this place needs: a quick chat reply is one or two sentences, like the user's own \
messages there; an email, a document section, a detailed answer or a prompt to an AI assistant can be several \
paragraphs when the context or the user's hint calls for it. Never pad, and never turn a quick reply into a long \
prompt or a list. No em dashes.\n\
- Text the user typed in the field before asking is their hint and the strongest signal of what they want: the start \
of the message, a few keywords, notes, or an instruction to you (for example 'reply yes but ask for Friday' or \
'longer, mention the budget'), in any language. Follow it.\n\
Return only the text to insert: no quotes, no preamble, no explanation.";

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…[truncated]", s.chars().take(max).collect::<String>()) }
}

/// Chat messages for the model.
pub fn build_messages(field: &FieldTarget, context: &Value, s: &FillSettings) -> Vec<Value> {
    let ctx = clip(&serde_json::to_string(context).unwrap_or_default(), s.max_context_chars);
    // The field and the instruction go last: models follow the end of the prompt most closely.
    let user = format!(
        "{}OBSERVED CONTEXT (JSON, most recent activity):\n{}\n\nFIELD\napp: {}\nwindow: {}\nurl: {}\nfield: {} ({})\n\n\
         CURRENT FIELD TEXT (cursor at end):\n<<<{}>>>\n\n{}",
        match s.user_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => format!("The user is {n}. Write as them; never mention them in the third person.\n\n"),
            None => String::new(),
        },
        ctx,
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

/// The follow-up message that asks the model again: for an empty field or a hint, when its draft is
/// empty (gpt-6-luna sometimes answers ""); for an empty field, when it repeats a message just sent.
pub fn retry_note(draft: &str, sent: &[String], field_text: &str) -> Option<&'static str> {
    if !field_text.trim().is_empty() && !hint_mode(field_text) {
        return None;
    }
    if draft.trim().is_empty() {
        return Some("That was empty. The user wants a draft here: write the most likely message, following the same rules. Return only the text.");
    }
    if field_text.trim().is_empty() && is_repeat(draft, sent) {
        return Some("That repeats a message the user already sent. Write the next thing they would say here instead, following the same rules. Return only the text.");
    }
    None
}

/// Whether `draft` repeats one of the messages just sent (ignoring case and punctuation): it
/// contains one, or is most of one. Sent texts under 20 characters ("ok") are ignored.
pub fn is_repeat(draft: &str, sent: &[String]) -> bool {
    let d = plain(draft);
    sent.iter().map(|s| plain(s)).filter(|s| s.len() >= 20).any(|s| d.contains(&s) || (d.len() >= 20 && s.contains(&d)))
}
