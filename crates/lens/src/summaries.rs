//! Hour and day summaries ("digests"), shared by the Lens window, the MCP `day_summary` tool and
//! the background writer.
//!
//! An hour is summarized from its activities' cleaned text (already redacted at capture) and
//! what was typed; a day from its hours' bullets. Both are cached in the `digests` table and only
//! rewritten when what they cover has changed. The model is `dashboard.summaryModel`, else the
//! fill's model, with the fill's key. Each call logs one metadata line (period, time, tokens).

use crate::mcp::{clean_text, store, when};
use chrono::{Duration as Days, Local, NaiveDate, TimeZone, Timelike};
use lens_core::config::{AppConfig, Paths};
use lens_core::digest::{self, Activity};
use lens_core::fill::FillSettings;
use lens_core::store::SnapshotRow;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

/// One model call at a time, whoever asks (window, MCP, background).
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn local_midnight(d: NaiveDate) -> f64 {
    Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight")).earliest().map(|t| t.timestamp() as f64).unwrap_or(0.0)
}

pub fn parse_date(date: Option<&str>) -> NaiveDate {
    date.and_then(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d").ok()).unwrap_or_else(|| Local::now().date_naive())
}

pub fn hour_bounds(d: NaiveDate, h: u32) -> (f64, f64) {
    let start = local_midnight(d);
    (start + f64::from(h) * 3600.0, start + f64::from(h + 1) * 3600.0)
}

pub fn period(d: NaiveDate, h: u32) -> String {
    format!("{}T{h:02}", d.format("%Y-%m-%d"))
}

pub fn day_key(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// The settings summaries are written with, or why they are off.
pub fn ready() -> Result<FillSettings, String> {
    let cfg = AppConfig::load_or_create(&Paths::config()).map_err(|e| e.to_string())?;
    if !cfg.dashboard.summaries {
        return Err("summaries are off (dashboard.summaries in config.json)".into());
    }
    crate::openai::api_key(&cfg.fill)?;
    let mut s = cfg.fill;
    if let Some(m) = cfg.dashboard.summary_model.filter(|m| !m.trim().is_empty()) {
        s.model = m;
    }
    Ok(s)
}

/// One metadata line in the daemon log (never captured text).
pub fn log_line(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(Paths::log()) {
        let _ = writeln!(f, "{} {msg}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"));
    }
}

/// A day's snapshots by the hour they were first seen in.
pub fn rows_by_hour(rows: &[SnapshotRow]) -> BTreeMap<u32, Vec<SnapshotRow>> {
    let mut by_hour: BTreeMap<u32, Vec<SnapshotRow>> = BTreeMap::new();
    for x in rows {
        let h = Local.timestamp_opt(x.first_seen as i64, 0).single().map(|t| t.hour()).unwrap_or(0);
        by_hour.entry(h).or_default().push(x.clone());
    }
    by_hour
}

pub fn activities(rows: &[SnapshotRow]) -> Vec<Activity> {
    let newest_first: Vec<_> = rows.iter().rev().cloned().collect();
    digest::activities(&lens_core::visits::visits(&newest_first))
}

fn call(messages: &[Value], s: &FillSettings) -> Result<(Vec<String>, String, String), String> {
    let (body, ms) = crate::openai::post(messages, s)?;
    let bullets = digest::bullets(body["choices"][0]["message"]["content"].as_str().unwrap_or(""));
    if bullets.is_empty() {
        return Err("the model returned no summary".into());
    }
    let model = body["model"].as_str().unwrap_or(&s.model).to_string();
    let usage = format!(
        "{}ms {} tokens in {} out",
        ms,
        body["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        body["usage"]["completion_tokens"].as_u64().unwrap_or(0)
    );
    Ok((bullets, model, usage))
}

fn digest_json(key: &str, bullets: &[String], model: &str, at: f64, cached: bool) -> Value {
    json!({ "period": key, "bullets": bullets, "model": model, "at": when(at), "cached": cached })
}

/// The summary of one hour: the cached one while it is still current, else a new one.
pub fn hour(d: NaiveDate, h: u32) -> Result<Value, String> {
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let fill = ready()?;
    let (hs, he) = hour_bounds(d, h);
    let key = period(d, h);
    let s = store()?;
    let rows = s.between(hs, he, 5000).map_err(|e| e.to_string())?;
    let size = digest::size(&rows);
    let now = lens_core::now();
    let cached = s.digests(&key).unwrap_or_default().remove(&key);
    if let Some(c) = cached.filter(|c| !digest::needs_digest(Some(&c.cached), size, he, now)) {
        return Ok(digest_json(&key, &c.bullets, &c.model, c.cached.created_at, true));
    }
    if rows.is_empty() {
        return Err("nothing captured in this hour".into());
    }
    let acts = activities(&rows);
    let top = &acts[..acts.len().min(14)];
    let mut chrome = HashMap::new();
    let texts: Vec<String> = top.iter().map(|a| clean_text(&s, &mut chrome, &a.app, &a.text)).collect();
    let typed = typed_lines(&s, hs, he)?;
    let label = format!("{:02}:00 to {:02}:00 on {}", h, (h + 1) % 24, d.format("%A %-d %B"));
    let input = digest::input(&label, top, &texts, &typed, 12_000);
    let (bullets, model, usage) = call(&digest::messages(&input), &fill)?;
    lens_core::store::Store::open(&Paths::database())
        .and_then(|w| w.put_digest(&key, &bullets, &model, now, size))
        .map_err(|e| e.to_string())?;
    log_line(&format!("digest {key} ok {usage}, {} chars", input.chars().count()));
    Ok(digest_json(&key, &bullets, &model, now, false))
}

/// What was typed in `[from, to)`, oldest first: each send with where it went and the page of
/// another app read just before it; text left unsent marked so.
fn typed_lines(s: &lens_core::store::Store, from: f64, to: f64) -> Result<Vec<String>, String> {
    let edits: Vec<_> = s.recent_edits(from, 500).map_err(|e| e.to_string())?.into_iter()
        .filter(|e| e.updated_at < to && !e.after.trim().is_empty() && !e.is_search).rev().collect();
    // Single sightings, not visits: a visit spans every stay on a page, so it would claim to be in
    // front between stays.
    let seen: Vec<digest::Seen> = s.between(from - 600.0, to, 5000).map_err(|e| e.to_string())?.into_iter()
        .map(|x| digest::Seen { app: x.app_name, title: x.window_title, start: x.first_seen, end: x.last_seen.max(x.first_seen + x.duration) }).collect();
    Ok(edits.iter().map(|e| {
        if e.outcome == "cleared" {
            let line = digest::sends_with_context(&[(e.updated_at, e.app_name.clone(), e.window_title.clone(), e.after.clone())], &seen).remove(0);
            format!("sent in {line}")
        } else {
            format!("{} (not sent): {}", e.app_name, e.after.trim())
        }
    }).collect())
}

/// One hour in detail for assistants: its summary, every window with minutes and snapshot ids
/// (up to 10), and what was typed or sent in it.
pub fn hour_view(d: NaiveDate, h: u32) -> Result<Value, String> {
    let s = store()?;
    let (hs, he) = hour_bounds(d, h);
    let rows = s.between(hs, he, 5000).map_err(|e| e.to_string())?;
    let summary = if ready().is_ok() && lens_core::now() >= he {
        hour(d, h).ok().map(|v| v["bullets"].clone())
    } else {
        s.digests(&period(d, h)).unwrap_or_default().remove(&period(d, h)).map(|c| json!(c.bullets))
    };
    let acts = activities(&rows);
    let later = s.recent_edits(hs, 500).map_err(|e| e.to_string())?;
    let edits: Vec<Value> = later.iter()
        .filter(|e| e.updated_at < he && !e.after.trim().is_empty() && !e.is_search).rev()
        .map(|e| json!({ "time": when(e.updated_at), "app": e.app_name, "title": e.window_title, "edit_id": e.id,
            "status": crate::mcp::typing_fate(e, &later)["status"], "text": crate::mcp::clip(e.after.trim(), 300) }))
        .collect();
    Ok(json!({
        "date": day_key(d),
        "hour": format!("{:02}:00-{:02}:00", h, (h + 1) % 24),
        "summary": summary,
        "windows": acts.iter().take(10).map(|a| json!({
            "app": a.app, "title": if a.topic.is_empty() { a.app.clone() } else { a.topic.clone() },
            "site": a.domain, "minutes": (a.seconds / 60.0 * 10.0).round() / 10.0, "snapshot_id": a.latest_id,
        })).collect::<Vec<_>>(),
        "windows_total": acts.len(),
        "sends_in_context": typed_lines(&s, hs, he)?.into_iter().filter(|l| l.starts_with("sent in ")).collect::<Vec<_>>(),
        "typed": edits,
        "note": "Summaries are model-written overviews. Open get_snapshot on a snapshot_id (or edit_ids) before quoting.",
    }))
}

/// The Monday of the week `spec` names: "this", "last", "YYYY-Www", or any date in it.
pub fn week_start(spec: &str) -> Result<NaiveDate, String> {
    use chrono::Datelike;
    let today = Local::now().date_naive();
    let monday = |d: NaiveDate| d - Days::days(i64::from(d.weekday().num_days_from_monday()));
    match spec.trim().to_lowercase().as_str() {
        "" | "this" | "this week" => Ok(monday(today)),
        "last" | "last week" => Ok(monday(today) - Days::days(7)),
        x if x.contains("-w") => {
            let (y, w) = x.split_once("-w").ok_or("week as YYYY-Www")?;
            let (y, w): (i32, u32) = (y.parse().map_err(|_| "week as YYYY-Www")?, w.parse().map_err(|_| "week as YYYY-Www")?);
            NaiveDate::from_isoywd_opt(y, w, chrono::Weekday::Mon).ok_or_else(|| format!("no week {x}"))
        }
        x => NaiveDate::parse_from_str(x, "%Y-%m-%d").map(monday).map_err(|_| format!("week '{x}' is not this, last, YYYY-Www or a date")),
    }
}

pub fn week_key(monday: NaiveDate) -> String {
    use chrono::Datelike;
    let w = monday.iso_week();
    format!("{}-W{:02}", w.year(), w.week())
}

/// A week for assistants: each day's summary (written from its hours when missing) and a week
/// summary made from them, cached until a day changes.
pub fn week_view(spec: &str) -> Result<Value, String> {
    let monday = week_start(spec)?;
    let today = Local::now().date_naive();
    let can_write = ready().is_ok();
    let mut days = Vec::new();
    for i in 0..7 {
        let d = monday + Days::days(i);
        if d > today {
            break;
        }
        let v = if can_write { day(d, true).unwrap_or_else(|_| day(d, false).ok().flatten()) } else { day(d, false)? };
        if let Some(v) = v {
            let bullets: Vec<String> = v["bullets"].as_array().map(|b| b.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
            days.push((d, bullets));
        }
    }
    let key = week_key(monday);
    let s = store()?;
    let size: i64 = days.iter().map(|(d, b)| {
        s.digests(&day_key(*d)).unwrap_or_default().get(&day_key(*d)).map(|c| c.cached.size).unwrap_or(0) + b.len() as i64
    }).sum();
    let cached = s.digests(&key).unwrap_or_default().remove(&key);
    let week_end = local_midnight(monday + Days::days(7));
    let now = lens_core::now();
    let summary = match cached {
        Some(c) if !can_write || !digest::needs_digest(Some(&c.cached), size, week_end, now) => Some(c.bullets),
        _ if can_write && !days.is_empty() => {
            let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let fill = ready()?;
            let labelled: Vec<(String, Vec<String>)> = days.iter().map(|(d, b)| (d.format("%A %-d %B").to_string(), b.clone())).collect();
            let label = format!("{key}, {} to {}", monday.format("%-d %B"), (monday + Days::days(6)).format("%-d %B %Y"));
            let input = digest::week_input(&label, &labelled);
            let (bullets, model, usage) = call(&digest::week_messages(&input), &fill)?;
            lens_core::store::Store::open(&Paths::database())
                .and_then(|w| w.put_digest(&key, &bullets, &model, now, size))
                .map_err(|e| e.to_string())?;
            log_line(&format!("digest {key} ok {usage}"));
            Some(bullets)
        }
        _ => None,
    };
    Ok(json!({
        "week": key,
        "from": day_key(monday),
        "week_summary": summary,
        "days": days.iter().map(|(d, b)| json!({ "date": day_key(*d), "summary": b })).collect::<Vec<_>>(),
        "note": "Model-written overviews. For one day use day_summary with date; for one hour add hour. Open snapshots before quoting.",
    }))
}

/// The summary of a whole day, made from its hour summaries. With `write` false it only returns
/// what is cached (possibly none, possibly older than the newest hours).
pub fn day(d: NaiveDate, write: bool) -> Result<Option<Value>, String> {
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let s = store()?;
    let key = day_key(d);
    let mut all = s.digests(&key).unwrap_or_default();
    let cached = all.remove(&key);
    let mut hours: Vec<(String, lens_core::store::Digest)> = all.into_iter().filter(|(k, _)| k.len() == key.len() + 3).collect();
    hours.sort_by(|a, b| a.0.cmp(&b.0));
    if hours.is_empty() {
        return Ok(None);
    }
    // Changes whenever an hour summary is added or rewritten.
    let size = hours.iter().map(|(_, h)| h.cached.size + 1).sum::<i64>();
    let now = lens_core::now();
    let day_end = local_midnight(d + Days::days(1));
    if let Some(c) = cached.as_ref().filter(|c| !write || !digest::needs_digest(Some(&c.cached), size, day_end, now)) {
        return Ok(Some(digest_json(&key, &c.bullets, &c.model, c.cached.created_at, true)));
    }
    if !write {
        return Ok(None);
    }
    let fill = ready()?;
    let labelled: Vec<(String, Vec<String>)> =
        hours.iter().map(|(k, h)| (format!("{}:00", &k[k.len() - 2..]), h.bullets.clone())).collect();
    let input = digest::day_input(&d.format("%A %-d %B %Y").to_string(), &labelled);
    let (bullets, model, usage) = call(&digest::day_messages(&input), &fill)?;
    lens_core::store::Store::open(&Paths::database())
        .and_then(|w| w.put_digest(&key, &bullets, &model, now, size))
        .map_err(|e| e.to_string())?;
    log_line(&format!("digest {key} ok {usage}"));
    Ok(Some(digest_json(&key, &bullets, &model, now, false)))
}

/// A day for assistants: the day's bullets (written if missing or behind), each hour's bullets
/// with its top windows and snapshot ids to open, and plain top windows for hours not summarized yet.
pub fn day_view(d: NaiveDate) -> Result<Value, String> {
    let s = store()?;
    let (start, end) = (local_midnight(d), local_midnight(d + Days::days(1)));
    let rows = s.between(start, end, 20_000).map_err(|e| e.to_string())?;
    let digests = s.digests(&day_key(d)).unwrap_or_default();
    let can_write = ready().is_ok();
    let day_summary = if can_write { day(d, true).unwrap_or_else(|_| day(d, false).ok().flatten()) } else { day(d, false)? };
    let by_hour = rows_by_hour(&rows);
    // Hours inside the captured span with nothing on record: the screen was off, locked or idle.
    let not_captured: Vec<String> = match (by_hour.keys().next(), by_hour.keys().last()) {
        (Some(&a), Some(&b)) => (a..b).filter(|h| !by_hour.contains_key(h)).map(|h| format!("{:02}:00-{:02}:00", h, h + 1)).collect(),
        _ => vec![],
    };
    let hours: Vec<Value> = by_hour
        .into_iter()
        .map(|(h, rows)| {
            let acts = activities(&rows);
            let c = digests.get(&period(d, h));
            json!({
                "hour": format!("{:02}:00-{:02}:00", h, (h + 1) % 24),
                "summary": c.map(|c| c.bullets.clone()),
                "top_windows": acts.iter().take(3).map(|a| json!({
                    "app": a.app, "title": if a.topic.is_empty() { a.app.clone() } else { a.topic.clone() },
                    "site": a.domain, "minutes": (a.seconds / 60.0 * 10.0).round() / 10.0, "snapshot_id": a.latest_id,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({
        "date": day_key(d),
        "day_summary": day_summary.map(|v| v["bullets"].clone()),
        "hours": hours,
        "not_captured": not_captured,
        "note": "Hours in not_captured have no record (screen off, locked or idle); nothing happened on this Mac that Lens saw. Summaries are model-written overviews of captured screen text, not evidence. Open get_snapshot on a snapshot_id before quoting wording, numbers or names.",
    }))
}

/// The user's voice note: rules about how they write to people, distilled by the summary model
/// from the last 30 days of drafts they edited before sending. Rewritten when there are new
/// pairs (3 at least), never once the user has edited the note themself (clearing it hands it back).
pub fn voice_note(force: bool) -> Result<Option<String>, String> {
    let s = store()?;
    let meta = s.status().map_err(|e| e.to_string())?.meta;
    let current = meta.get("voice_note").cloned().filter(|n| !n.trim().is_empty());
    if meta.get("voice_note_by_user").is_some_and(|v| v == "true") {
        return Ok(current);
    }
    let now = lens_core::now();
    let pairs: Vec<(String, String)> = s.draft_pairs(now - 30.0 * 86400.0, now, 500).map_err(|e| e.to_string())?.into_iter()
        .filter(|p| p.status == "sent" && p.edited && lens_core::fill::audience(&p.app_name, p.url.as_deref()) == "people")
        .take(40).map(|p| (p.draft, p.final_text)).collect();
    if pairs.len() < 3 || (!force && meta.get("voice_note_pairs").is_some_and(|n| *n == pairs.len().to_string())) {
        return Ok(current);
    }
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let fill = ready()?;
    let (body, ms) = crate::openai::post(&lens_core::fill::voice_messages(&lens_core::fill::voice_input(&pairs)), &fill)?;
    let note = body["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().replace('\u{2014}', ",");
    if note.is_empty() {
        return Err("the model returned no voice note".into());
    }
    let w = lens_core::store::Store::open(&Paths::database()).map_err(|e| e.to_string())?;
    for (k, v) in [("voice_note", note.as_str()), ("voice_note_at", &now.to_string()), ("voice_note_pairs", &pairs.len().to_string())] {
        w.set_meta(k, v).map_err(|e| e.to_string())?;
    }
    log_line(&format!("voice note ok {ms}ms from {} pairs", pairs.len()));
    Ok(Some(note))
}

/// Writes summaries for finished hours of today and yesterday, then their day summaries, every
/// few minutes while `dashboard.backgroundSummaries` is on. A failing hour is tried at most three times.
pub fn run_background(stop: &'static std::sync::atomic::AtomicBool) {
    let mut failures: HashMap<String, u32> = HashMap::new();
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let on = AppConfig::load_or_create(&Paths::config()).map(|c| c.dashboard.summaries && c.dashboard.background_summaries).unwrap_or(false);
        if on && ready().is_ok() {
            let today = Local::now().date_naive();
            for d in [today - Days::days(1), today] {
                if let Err(e) = background_day(d, &mut failures) {
                    log_line(&format!("digest background {}: {e}", day_key(d)));
                }
            }
            if let Err(e) = voice_note(false) {
                log_line(&format!("voice note: {e}"));
            }
        }
        for _ in 0..300 {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

fn background_day(d: NaiveDate, failures: &mut HashMap<String, u32>) -> Result<(), String> {
    let s = store()?;
    let (start, end) = (local_midnight(d), local_midnight(d + Days::days(1)));
    let rows = s.between(start, end, 20_000).map_err(|e| e.to_string())?;
    let digests = s.digests(&day_key(d)).unwrap_or_default();
    let now = lens_core::now();
    let mut wrote = false;
    for (h, rows) in rows_by_hour(&rows) {
        let key = period(d, h);
        let (_, he) = hour_bounds(d, h);
        if failures.get(&key).copied().unwrap_or(0) >= 3 || !digest::background_due(digests.get(&key).map(|c| &c.cached), digest::size(&rows), he, now) {
            continue;
        }
        match hour(d, h) {
            Ok(v) => wrote |= v["cached"] == false,
            Err(e) => {
                *failures.entry(key.clone()).or_default() += 1;
                log_line(&format!("digest {key} error: {e}"));
            }
        }
    }
    let day_missing = !s.digests(&day_key(d)).unwrap_or_default().contains_key(&day_key(d));
    if wrote || day_missing {
        day(d, true)?;
    }
    Ok(())
}
