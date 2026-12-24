//! Draft generation for the fill action: context pack from Lens's memory + OpenAI chat completion.
//! The API key is read from a file at call time and never logged.

use lens_core::fill::{build_messages, clean_draft, FieldTarget, FillSettings};
use lens_core::store::HitKind;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub struct Draft {
    pub text: String,
    pub raw: String,
    pub finish: String,
    pub model: String,
    pub ms: u128,
    pub context_chars: usize,
    /// Hidden "thinking" tokens the model spent before answering (0 when it reports none).
    pub reasoning_tokens: u64,
    /// The field held a hint: `text` is the whole message and replaces the field's text.
    pub replace: bool,
    pub output_tokens: u64,
}

fn expand(path: &str) -> std::path::PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => path.into(),
    }
}

pub fn api_key(s: &FillSettings) -> Result<String, String> {
    let path = expand(&s.key_file);
    let key = std::fs::read_to_string(&path).map_err(|_| format!("no OpenAI key at {}", path.display()))?;
    let key = key.trim().to_string();
    if key.is_empty() { Err(format!("OpenAI key file {} is empty", path.display())) } else { Ok(key) }
}

/// The context pack: the window in front, the last few pages read (full text, newest first), what
/// was typed, and recent events. Everything here was already filtered and redacted at capture.
/// Key order matters: the prompt is capped from the end, so the least important part goes last.
pub fn context(s: &FillSettings) -> Value {
    let base = match crate::mcp::current_context_value(s.context_minutes) {
        Ok(v) => v,
        Err(e) => return json!({ "error": e }),
    };
    let mut pages = Vec::new();
    if let Ok(store) = lens_core::store::Store::open_read_only(&lens_core::config::Paths::database()) {
        let since = lens_core::now() - s.context_minutes * 2.0 * 60.0;
        let mut snaps = store.recent(since, 100).unwrap_or_default();
        snaps.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen));
        let mut seen = std::collections::HashSet::new();
        let front_id = base["in_front"]["snapshot_id"].as_i64();
        let mut chrome = std::collections::HashMap::new();
        for x in snaps {
            if Some(x.id) == front_id || !seen.insert((x.app_name.clone(), x.window_title.clone())) {
                continue;
            }
            // Top and end: the newest messages of a chat are at the bottom.
            let text = lens_core::visits::head_tail(&crate::mcp::clean_text(&store, &mut chrome, &x.app_name, &x.text), 500, 1500);
            pages.push(json!({ "app": x.app_name, "title": x.window_title, "url": x.url, "text": text }));
            if pages.len() == 3 {
                break;
            }
        }
    }
    let events: Vec<Value> = base["events"].as_array().map(|e| e.iter().rev().take(20).rev().cloned().collect()).unwrap_or_default();
    // Sent messages are marked so the model writes the next one instead of repeating them.
    let typing: Vec<Value> = base["typing"].as_array().cloned().unwrap_or_default().into_iter().map(|mut t| {
        let sent = t["outcome"] == "cleared";
        t["already_sent"] = json!(sent);
        t
    }).collect();
    let voice = voice(&base["in_front"]);
    let mut ctx = json!({
        "now": base["now"],
        "in_front": base["in_front"],
        "typing": typing,
        "you_already_sent": already_sent(&base["in_front"]),
        "related_work": [],
        "looked_up": [],
        "voice_samples": voice["samples"],
        "voice_note": voice["note"],
        "voice_corrections": voice["corrections"],
        "usual_words": voice["usual_words"],
        "background_other_windows": pages,
        "recent_surfaces": base["recent_surfaces"],
        "events": events,
    });
    add_pages(&mut ctx, s);
    ctx
}

/// One chat completion with the fill's model, key and timeout. Returns the response body and
/// the request time.
pub fn post(messages: &[Value], s: &FillSettings) -> Result<(Value, u128), String> {
    let key = api_key(s)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs_f64(s.timeout_seconds)))
        .http_status_as_error(false)
        .build()
        .into();
    let t0 = Instant::now();
    let mut resp = agent
        .post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", &format!("Bearer {key}"))
        .send_json({
            let mut body = json!({ "model": s.model, "messages": messages });
            if let Some(e) = &s.reasoning_effort {
                body["reasoning_effort"] = json!(e);
            }
            if let Some(t) = &s.service_tier {
                body["service_tier"] = json!(t);
            }
            body
        })
        .map_err(|e| format!("OpenAI request failed: {e}"))?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().map_err(|e| format!("OpenAI response unreadable: {e}"))?;
    if status != 200 {
        let msg = body["error"]["message"].as_str().unwrap_or("unknown error");
        return Err(format!("OpenAI HTTP {status}: {msg}"));
    }
    Ok((body, t0.elapsed().as_millis()))
}

/// What the user already sent over the last 3 days that matters here: in this conversation, and
/// related messages elsewhere (see lens_core::fill::pick_sent).
fn already_sent(front: &Value) -> Vec<Value> {
    let (Some(app), Some(title)) = (front["app"].as_str(), front["title"].as_str()) else { return vec![] };
    let Ok(store) = lens_core::store::Store::open_read_only(&lens_core::config::Paths::database()) else { return vec![] };
    let now = lens_core::now();
    let rows = store.sent_messages(now - 3.0 * 86400.0, 300).unwrap_or_default();
    let terms = lens_core::fill::related_terms(&lens_core::digest::clean_title(app, title), front["text"].as_str().unwrap_or(""), 8);
    lens_core::fill::pick_sent(&rows, app, title, front["url"].as_str(), &terms, now)
}

/// For a message to people (not an AI assistant): real messages the user sent in similar places
/// (without drafts of Lens they sent unchanged: those are Lens's wording), drafts they corrected,
/// and their voice note (see summaries::voice_note). Null for AI chats.
fn voice(front: &Value) -> Value {
    let (Some(app), Some(title)) = (front["app"].as_str(), front["title"].as_str()) else { return Value::Null };
    let url = front["url"].as_str();
    if lens_core::fill::audience(app, url) != "people" {
        return Value::Null;
    }
    let Ok(store) = lens_core::store::Store::open_read_only(&lens_core::config::Paths::database()) else { return Value::Null };
    let since = lens_core::now() - 30.0 * 86400.0;
    let own_drafts: std::collections::HashSet<String> = store.draft_pairs(since, f64::MAX, 500).unwrap_or_default().into_iter()
        .filter(|p| p.source == "lens" && !p.edited).map(|p| p.final_text).collect();
    let mut rows = store.sent_messages(since, 400).unwrap_or_default();
    rows.retain(|r| !own_drafts.contains(&r.text));
    let terms = lens_core::fill::related_terms(&lens_core::digest::clean_title(app, title), front["text"].as_str().unwrap_or(""), 8);
    let short = |t: &str| t.chars().take(400).collect::<String>();
    let corrections: Vec<Value> = store.corrections(since, 4).unwrap_or_default().iter().map(|c| json!({ "draft": short(&c.draft), "sent": short(&c.sent) })).collect();
    json!({
        "samples": lens_core::fill::voice_samples(&rows, app, title, url, &terms, 8),
        "note": store.status().ok().and_then(|st| st.meta.get("voice_note").cloned()),
        "corrections": corrections,
        "usual_words": lens_core::fill::usual_words(&rows, app, url),
    })
}

/// Adds the pages seen before that matter here, each quoted as far as the prompt has room:
/// - related_work: the last 3 days' work that shares names, organisations or topics with the window in
///   front: what the user typed first, then pages they worked on, then pages they read. Lets a reply
///   to someone mention the work done for them (see lens_core::fill::rank_related);
/// - looked_up: pages of the last 90 days found by the words of the newest message, for when it asks
///   for something the user saw before.
fn add_pages(ctx: &mut Value, s: &FillSettings) {
    let front = ctx["in_front"].clone();
    let (Some(app), Some(title)) = (front["app"].as_str(), front["title"].as_str()) else { return };
    let Ok(store) = lens_core::store::Store::open_read_only(&lens_core::config::Paths::database()) else { return };
    let text = front["text"].as_str().unwrap_or("");
    let terms = lens_core::fill::related_terms(&lens_core::digest::clean_title(app, title), text, 12);
    let mut terms = lens_core::fill::without_user_name(terms, s.user_name.as_deref());
    terms.truncate(8);
    let typed = ctx["typing"].as_array().into_iter().flatten()
        .find(|t| t["app"] == front["app"] && t["title"] == front["title"] && t["already_sent"] != true)
        .and_then(|t| t["after"].as_str()).unwrap_or("");
    // The last lines alone, then with what was said just before: a short question drowns in the talk
    // around it, a long message has its question anywhere.
    let asked = [200, 600].map(|n| lens_core::fill::without_user_name(lens_core::fill::newest_words(text, typed, n), s.user_name.as_deref()));

    let now = lens_core::now();
    let front_surface = front["snapshot_id"].as_i64().and_then(|id| store.snapshot(id).ok().flatten()).map(|x| (x.app_name, x.window_title));
    // Titles without unread counts and the like: one channel is one page.
    let page = |a: &str, t: &str| (a.to_string(), match lens_core::digest::clean_title(a, t) { c if c.is_empty() => t.to_string(), c => c });
    let front_pages = [Some(page(app, title)), front_surface.map(|(a, t)| page(&a, &t))];
    let in_front = |a: &str, t: &str| front_pages.contains(&Some(page(a, t)));
    let mut pages = Pages { store: &store, chrome: Default::default(), query: [asked[1].clone(), terms.clone()].concat().join(" ") };

    let since = now - 3.0 * 86400.0;
    let worked = store.typed_surfaces(since).unwrap_or_default();
    let mut cands = Vec::new();
    for h in store.search_any(&terms, since, 60).unwrap_or_default().into_iter().filter(|h| !in_front(&h.app_name, &h.window_title)) {
        let typed = h.kind == HitKind::Edit;
        let Some(text) = pages.text(h.id, typed) else { continue };
        let worked_on = h.surface_id.is_some_and(|id| worked.contains(&id));
        cands.push(lens_core::fill::RelatedCandidate { id: h.id, app: h.app_name, title: h.window_title, url: h.url, at: h.last_seen, text, typed, worked_on });
    }
    let related = lens_core::fill::rank_related(cands, &terms, 6);
    let mut room = lens_core::fill::room(ctx, "related_work", &["related_work", "looked_up"], s.max_context_chars);
    let mut out = Vec::new();
    for r in &related {
        let mut v = json!({ "app": r.app, "title": r.title, "seen": crate::mcp::when(r.at), "yours": r.yours });
        if r.schedule {
            v["schedule"] = json!(true);
        }
        if !pages.quote(&mut v, r.id, r.typed, &mut room) {
            break;
        }
        out.push(v);
    }
    let known: std::collections::HashSet<(String, String)> = related.iter().take(out.len()).map(|r| page(&r.app, &r.title)).collect();
    ctx["related_work"] = json!(out);

    let mut seen = known;
    let mut found = Vec::new();
    for words in &asked {
        let hits: Vec<_> = store.search_any(words, now - 90.0 * 86400.0, 40).unwrap_or_default().into_iter()
            .filter(|h| h.kind == HitKind::Snapshot && !in_front(&h.app_name, &h.window_title)).collect();
        // One word in common is chance, unless it is all there is to look for.
        let (query, need) = (words.join(" "), words.len().min(2));
        let shares = |h: &lens_core::store::SearchHit| store.snapshot(h.id).ok().flatten()
            .is_some_and(|x| lens_core::visits::words_found(&format!("{}\n{}", x.window_title, x.text), &query) >= need);
        let best = lens_core::fill::pick_looked_up(&hits, |h| page(&h.app_name, &h.window_title), |h| h.rank, 3);
        found.extend(best.into_iter().filter(|h| shares(h) && seen.insert(page(&h.app_name, &h.window_title))).cloned());
    }
    let mut room = lens_core::fill::room(ctx, "looked_up", &["looked_up"], s.max_context_chars);
    let mut out = Vec::new();
    for h in found {
        let mut v = json!({ "app": h.app_name, "title": h.window_title, "seen": crate::mcp::when(h.last_seen) });
        if !pages.quote(&mut v, h.id, false, &mut room) {
            break;
        }
        out.push(v);
    }
    ctx["looked_up"] = json!(out);
}

/// Quotes stored pages for the prompt.
struct Pages<'a> {
    store: &'a lens_core::store::Store,
    chrome: std::collections::HashMap<String, lens_core::boilerplate::Boilerplate>,
    query: String,
}

impl Pages<'_> {
    fn text(&mut self, id: i64, typed: bool) -> Option<String> {
        if typed {
            return Some(self.store.edit(id).ok()??.after);
        }
        let x = self.store.snapshot(id).ok()??;
        Some(crate::mcp::clean_text(self.store, &mut self.chrome, &x.app_name, &x.text))
    }

    /// Adds the page's text to `v`, using at most two fifths of `room` (the best pages come first and
    /// get the most) and taking what it used from it. A page read by scrolling is stored in pieces:
    /// its newest one, then the lines only earlier ones hold. False when no room is left.
    fn quote(&mut self, v: &mut Value, id: i64, typed: bool, room: &mut usize) -> bool {
        const LEAST: usize = 300;
        let size = |v: &Value| v.to_string().chars().count() + 1;
        let max = (*room * 2 / 5).max(LEAST).min(room.saturating_sub(size(v) + 60));
        if max < LEAST {
            return false;
        }
        let versions = if typed { vec![] } else { self.store.page_versions(id, 12).unwrap_or_default() };
        let latest = versions.last().map_or(id, |x| x.id);
        let Some(text) = self.text(latest, typed) else { return true };
        let quoted = lens_core::visits::excerpt(&text, &self.query, max);
        let left = max.saturating_sub(quoted.chars().count());
        v["passage"] = json!(quoted);
        if left >= LEAST {
            let mut before: Vec<(f64, String)> = Vec::new();
            if !versions.iter().any(|x| x.id == id) && !typed {
                before.extend(self.text(id, false).map(|t| (0.0, t)));
            }
            for x in versions.iter().filter(|x| x.id != latest) {
                before.extend(self.text(x.id, false).map(|t| (x.first_seen, t)));
            }
            let pairs: Vec<(f64, &str)> = before.iter().map(|(at, t)| (*at, t.as_str())).collect();
            let gone = lens_core::visits::earlier_lines(&pairs, &text).into_iter().map(|(_, _, l)| l).collect::<Vec<_>>().join("\n");
            if lens_core::visits::words_found(&gone, &self.query) > 0 {
                v["earlier_on_page"] = json!(lens_core::visits::excerpt(&gone, &self.query, left));
            }
        }
        *room = room.saturating_sub(size(v));
        true
    }
}

pub fn draft(field: &FieldTarget, ctx: &Value, s: &FillSettings) -> Result<Draft, String> {
    let messages = build_messages(field, ctx, s);
    let context_chars = messages.iter().map(|m| m["content"].as_str().map_or(0, |c| c.chars().count())).sum();
    let (mut body, mut ms) = post(&messages, s)?;
    // An empty draft, one that repeats something the user already sent here, or one that copies out
    // a message sent elsewhere, gets one more try.
    let sent = lens_core::fill::sent_texts(ctx);
    let first = body["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    let elsewhere = lens_core::fill::elsewhere_texts(ctx);
    let note = lens_core::fill::retry_note(&first, &sent, &field.value).or_else(|| lens_core::fill::copy_note(&first, &elsewhere, &field.value));
    if let Some(note) = note {
        let mut again = messages.clone();
        again.push(json!({ "role": "assistant", "content": first }));
        again.push(json!({ "role": "user", "content": note }));
        let (b2, ms2) = post(&again, s)?;
        body = b2;
        ms += ms2;
    }
    let raw = body["choices"][0]["message"]["content"].as_str().ok_or("OpenAI returned no text")?;
    let replace = lens_core::fill::hint_mode(&field.value);
    Ok(Draft {
        text: if replace { lens_core::fill::clean_text(raw) } else { clean_draft(raw, &field.value) },
        replace,
        raw: raw.to_string(),
        finish: body["choices"][0]["finish_reason"].as_str().unwrap_or("").to_string(),
        model: body["model"].as_str().unwrap_or(&s.model).to_string(),
        ms,
        context_chars,
        reasoning_tokens: body["usage"]["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
        output_tokens: body["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod live {
    /// Reads the real Lens database; run by hand with `cargo test -p lens -- --ignored live`.
    #[test]
    #[ignore]
    fn already_sent_reads_the_store() {
        let front = serde_json::json!({ "app": "Safari", "title": "Board Meeting - Claude", "text": "board meeting notes" });
        let got = super::already_sent(&front);
        let here = got.iter().filter(|v| v["where"] == "this conversation").count();
        eprintln!("already_sent: {} items, {} from this conversation, first when: {}", got.len(), here, got.first().map(|v| v["when"].to_string()).unwrap_or_default());
        assert!(here > 0, "sent messages in this conversation are found");
    }
}
