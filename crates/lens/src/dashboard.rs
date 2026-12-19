//! A small local dashboard for looking over what Lens captured: the day as a timeline of visits,
//! time per app and site, typing, search, the full text of any snapshot, and health (capture,
//! permission, tunnel, recent MCP calls).
//!
//! It listens on 127.0.0.1 on its own port, never the MCP port, so the tunnel does not expose
//! it. Requests must name 127.0.0.1 or localhost as their Host, which stops web pages from
//! reaching it through DNS rebinding. It only reads, except summaries and the voice note, which
//! need a POST with a custom header.

use crate::mcp::{clip, snapshot_json, store, when};
use crate::summaries::{self, hour_bounds, local_midnight, parse_date, period};
use axum::extract::{Query, Request};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use chrono::Local;
use lens_core::config::Paths;
use lens_core::digest::{self, Activity};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const DEFAULT_PORT: u16 = 47471;
const PAGE: &str = include_str!("dashboard.html");

pub fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

/// Only requests addressed to this machine by name or loopback address.
pub fn host_ok(host: Option<&str>, port: u16) -> bool {
    host.is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"))
}

#[derive(Deserialize)]
struct DayQ {
    date: Option<String>,
}
#[derive(Deserialize)]
struct SearchQ {
    q: String,
}
#[derive(Deserialize)]
struct HourQ {
    date: String,
    /// Without an hour: the whole day's summary.
    hour: Option<u32>,
}
#[derive(Deserialize)]
struct BundleQ {
    bundle: String,
}
#[derive(Deserialize)]
struct IdQ {
    id: i64,
}

fn reply(v: Result<Value, String>) -> Response {
    match v {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

fn activity_json(a: &Activity) -> Value {
    json!({
        "app": a.app, "bundle": a.bundle_id, "topic": a.topic, "domain": a.domain, "url": a.url,
        "seconds": a.seconds.round(), "visits": a.visits, "from": when(a.start), "to": when(a.end),
        "snapshot_id": a.latest_id, "snapshots": a.snapshot_count,
    })
}

fn day(date: Option<String>) -> Result<Value, String> {
    let s = store()?;
    let today = Local::now().date_naive();
    let d = parse_date(date.as_deref());
    let (start, end) = (local_midnight(d), local_midnight(d.succ_opt().unwrap_or(d)));
    let now = lens_core::now();
    let until = end.min(now);
    let events = s.events(start, end, 200_000).map_err(|e| e.to_string())?;
    let summary = lens_core::attention::summarize(&events, until);
    let snaps = s.between(start, end, 20_000).map_err(|e| e.to_string())?;
    let digests = s.digests(&d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    let ready = summaries::ready();
    let hours: Vec<Value> = summaries::rows_by_hour(&snaps)
        .into_iter()
        .map(|(h, rows)| {
            let acts = summaries::activities(&rows);
            let (hs, he) = hour_bounds(d, h);
            // Time in front comes from the event log, the same measure as the day total.
            let in_hour: Vec<_> = events.iter().filter(|e| e.at >= hs && e.at < he).cloned().collect();
            let seconds = lens_core::attention::summarize(&in_hour, he.min(now))["total_seconds"].as_f64().unwrap_or(0.0);
            let key = period(d, h);
            let cached = digests.get(&key);
            let size = digest::size(&rows);
            let mut apps: Vec<(String, String, f64)> = Vec::new();
            for a in &acts {
                match apps.iter_mut().find(|x| x.0 == a.bundle_id) {
                    Some(x) => x.2 += a.seconds,
                    None => apps.push((a.bundle_id.clone(), a.app.clone(), a.seconds)),
                }
            }
            apps.sort_by(|a, b| b.2.total_cmp(&a.2));
            json!({
                "hour": h, "period": key, "seconds": seconds.round(), "snapshots": rows.len(),
                "apps": apps.iter().map(|(b, n, t)| json!({ "bundle": b, "app": n, "seconds": t.round() })).collect::<Vec<_>>(),
                "activities": acts.iter().map(activity_json).collect::<Vec<_>>(),
                "digest": cached.map(|c| json!({ "bullets": c.bullets, "model": c.model, "at": when(c.cached.created_at) })),
                "stale": ready.is_ok() && digest::needs_digest(cached.map(|c| &c.cached), size, he, now),
            })
        })
        .collect();
    let edits = s.recent_edits(start, 2000).map_err(|e| e.to_string())?;
    let typed: Vec<Value> = edits.iter().filter(|e| e.updated_at < end).take(40).map(|e| json!({
        "app": e.app_name, "title": e.window_title, "field": e.field_role, "outcome": if e.is_search { "search" } else { e.outcome.as_str() },
        "text": clip(&e.after, 240), "edits": e.edit_count, "at": when(e.updated_at),
    })).collect();
    let days: Vec<Value> = s.days().map_err(|e| e.to_string())?.into_iter().map(|(d, n)| json!({ "date": d, "snapshots": n })).collect();
    Ok(json!({
        "date": d.format("%Y-%m-%d").to_string(), "is_today": d == today,
        "summary": summary, "snapshots": snaps.len(),
        "pages": snaps.iter().map(|x| (x.bundle_id.as_str(), x.url.as_deref().unwrap_or(x.window_title.as_str()))).collect::<std::collections::HashSet<_>>().len(),
        "typing_sessions": edits.iter().filter(|e| e.updated_at < end).count(),
        "day_summary": summaries::day(d, false).ok().flatten(),
        "summaries": match &ready { Ok(f) => json!({ "on": true, "model": f.model }), Err(e) => json!({ "on": false, "why": e }) },
        "hours": hours, "typed": typed, "days": days,
    }))
}

/// App icons, rendered once per app.
static ICONS: std::sync::Mutex<Option<HashMap<String, Option<Vec<u8>>>>> = std::sync::Mutex::new(None);

fn icon(bundle: &str) -> Option<Vec<u8>> {
    if bundle.is_empty() || bundle.len() > 200 || !bundle.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
        return None;
    }
    let mut cache = ICONS.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(HashMap::new);
    if let Some(v) = map.get(bundle) {
        return v.clone();
    }
    #[cfg(target_os = "macos")]
    let png = lens_macos::window::app_icon_png(bundle, 64);
    #[cfg(not(target_os = "macos"))]
    let png = None;
    map.insert(bundle.to_string(), png.clone());
    png
}

/// The last MCP calls from the daemon log (tool, result, time; never arguments or content).
fn mcp_calls(limit: usize) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(Paths::log()) else { return vec![] };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(256 * 1024)));
    let mut buf = String::new();
    let _ = f.read_to_string(&mut buf);
    buf.lines()
        .filter_map(|l| {
            let mut it = l.splitn(4, ' ');
            let (date, time, tag, rest) = (it.next()?, it.next()?, it.next()?, it.next()?);
            (tag == "mcp" && !rest.starts_with("serving")).then(|| {
                let mut p = rest.splitn(2, ' ');
                let tool = p.next().unwrap_or("");
                let tail = p.next().unwrap_or("");
                let ms = tail.split_whitespace().find(|w| w.ends_with("ms")).unwrap_or("");
                json!({ "at": format!("{date} {}", &time[..time.len().min(8)]), "tool": tool, "ok": tail.starts_with("ok"), "ms": ms.trim_end_matches("ms") })
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .take(limit)
        .collect()
}

fn status() -> Result<Value, String> {
    let s = store()?;
    let st = s.status().map_err(|e| e.to_string())?;
    let meta = |k: &str| st.meta.get(k).cloned().unwrap_or_default();
    let counters: Value = serde_json::from_str(&meta("counters")).unwrap_or(json!({}));
    // Host only: the link's token stays in its 0600 file and the menu bar.
    let link = crate::tunnel::mcp_link().unwrap_or_default();
    let host = link.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").to_string();
    let public = !host.starts_with("127.0.0.1");
    let autostart = std::env::var_os("HOME")
        .map(|h| std::path::Path::new(&h).join("Library/LaunchAgents/local.lens.autostart.plist").exists())
        .unwrap_or(false);
    let heartbeat: f64 = meta("heartbeat_at").parse().unwrap_or(0.0);
    Ok(json!({
        "now": when(lens_core::now()),
        "running": crate::daemon::running_pid().is_some() && lens_core::now() - heartbeat < 90.0,
        "paused": meta("paused") == "true",
        "accessibility": meta("ax_trusted") == "true",
        "last_snapshot": st.last_snapshot_at.map(when),
        "seconds_since_snapshot": st.last_snapshot_at.map(|t| (lens_core::now() - t).round()),
        "snapshots": st.snapshot_count, "surfaces": st.surface_count, "events": st.event_count, "edits": st.edit_count,
        "db_bytes": std::fs::metadata(Paths::database()).map(|m| m.len()).unwrap_or(0),
        "tunnel": { "public": public, "host": host },
        "autostart": autostart,
        "counters": counters,
        "mcp_calls": mcp_calls(25),
    }))
}

#[derive(Deserialize)]
struct VoiceBody {
    note: String,
}

/// The voice note and what became of Lens's drafts over 30 days.
fn voice() -> Result<Value, String> {
    let s = store()?;
    let meta = s.status().map_err(|e| e.to_string())?.meta;
    let since = lens_core::now() - 30.0 * 86400.0;
    let stats = s.draft_stats(since).map_err(|e| e.to_string())?;
    let recent: Vec<Value> = s.draft_pairs(since, f64::MAX, 50).map_err(|e| e.to_string())?.into_iter()
        .filter(|p| p.source == "lens").take(6)
        .map(|p| json!({ "at": when(p.at), "app": p.app_name, "status": p.status, "edited": p.edited,
            "draft": clip(&p.draft, 240), "final": clip(&p.final_text, 240) })).collect();
    Ok(json!({
        "note": meta.get("voice_note").cloned().unwrap_or_default(),
        "by_user": meta.get("voice_note_by_user").is_some_and(|v| v == "true"),
        "at": meta.get("voice_note_at").and_then(|t| t.parse::<f64>().ok()).map(when),
        "stats": stats,
        "recent": recent,
    }))
}

async fn guard(req: Request, next: Next) -> Result<Response, StatusCode> {
    let port = req.uri().port_u16().unwrap_or(0);
    let host = req.headers().get("host").and_then(|v| v.to_str().ok());
    let listen = PORT.load(std::sync::atomic::Ordering::Relaxed);
    if host_ok(host, if port != 0 { port } else { listen }) { Ok(next.run(req).await) } else { Err(StatusCode::FORBIDDEN) }
}

static PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(DEFAULT_PORT);

/// Serves the dashboard until the process exits.
pub fn run(port: u16) -> Result<(), String> {
    PORT.store(port, std::sync::atomic::Ordering::Relaxed);
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let app = axum::Router::new()
            .route("/", get(|| async { Html(PAGE) }))
            .route("/api/status", get(|| async { reply(tokio::task::spawn_blocking(status).await.unwrap_or_else(|e| Err(e.to_string()))) }))
            .route("/api/day", get(|Query(q): Query<DayQ>| async move {
                reply(tokio::task::spawn_blocking(move || day(q.date)).await.unwrap_or_else(|e| Err(e.to_string())))
            }))
            .route("/api/search", get(|Query(q): Query<SearchQ>| async move {
                reply(tokio::task::spawn_blocking(move || {
                    let hits = store()?.search(&q.q, 30).map_err(|e| e.to_string())?;
                    Ok(json!(hits.iter().map(|h| json!({ "kind": h.kind, "id": h.id, "app": h.app_name, "title": h.window_title,
                        "url": h.url, "last_seen": when(h.last_seen), "snippet": h.snippet })).collect::<Vec<_>>()))
                }).await.unwrap_or_else(|e| Err(e.to_string())))
            }))
            .route("/api/snapshot", get(|Query(q): Query<IdQ>| async move {
                reply(tokio::task::spawn_blocking(move || {
                    let x = store()?.snapshot(q.id).map_err(|e| e.to_string())?.ok_or("no such snapshot")?;
                    Ok(snapshot_json(&x, 60_000))
                }).await.unwrap_or_else(|e| Err(e.to_string())))
            }))
            // POST with a custom header: a web page elsewhere cannot send it without a CORS
            // preflight, which this server never answers, so it cannot spend OpenAI calls.
            .route("/api/digest", post(|headers: HeaderMap, Query(q): Query<HourQ>| async move {
                if headers.get("x-lens").is_none() {
                    return StatusCode::FORBIDDEN.into_response();
                }
                reply(tokio::task::spawn_blocking(move || {
                    let d = parse_date(Some(&q.date));
                    match q.hour {
                        Some(h) => summaries::hour(d, h),
                        None => summaries::day(d, true).map(|v| v.unwrap_or(Value::Null)),
                    }
                }).await.unwrap_or_else(|e| Err(e.to_string())))
            }))
            .route("/api/voice", get(|| async { reply(tokio::task::spawn_blocking(voice).await.unwrap_or_else(|e| Err(e.to_string()))) }))
            // Same rule as /api/digest: the custom header keeps other web pages out.
            .route("/api/voice", post(|headers: HeaderMap, Json(b): Json<VoiceBody>| async move {
                if headers.get("x-lens").is_none() {
                    return StatusCode::FORBIDDEN.into_response();
                }
                reply(tokio::task::spawn_blocking(move || {
                    let w = lens_core::store::Store::open(&Paths::database()).map_err(|e| e.to_string())?;
                    let note = b.note.trim().replace('\u{2014}', ",");
                    w.set_meta("voice_note", &note).map_err(|e| e.to_string())?;
                    w.set_meta("voice_note_by_user", if note.is_empty() { "" } else { "true" }).map_err(|e| e.to_string())?;
                    if note.is_empty() {
                        w.set_meta("voice_note_pairs", "").map_err(|e| e.to_string())?;
                    }
                    voice()
                }).await.unwrap_or_else(|e| Err(e.to_string())))
            }))
            .route("/logo.png", get(|| async {
                #[cfg(target_os = "macos")]
                let png = tokio::task::spawn_blocking(|| lens_macos::window::symbol_png(lens_macos::ui::ICON, 96)).await.ok().flatten();
                #[cfg(not(target_os = "macos"))]
                let png: Option<Vec<u8>> = None;
                match png {
                    Some(png) => ([("content-type", "image/png"), ("cache-control", "max-age=86400")], png).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }))
            .route("/api/icon", get(|Query(q): Query<BundleQ>| async move {
                match tokio::task::spawn_blocking(move || icon(&q.bundle)).await.ok().flatten() {
                    Some(png) => ([("content-type", "image/png"), ("cache-control", "max-age=86400")], png).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }))
            .layer(middleware::from_fn(guard));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| e.to_string())?;
        axum::serve(listener, app).await.map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::host_ok;

    #[test]
    fn only_loopback_hosts_on_our_port_get_in() {
        assert!(host_ok(Some("127.0.0.1:47471"), 47471));
        assert!(host_ok(Some("localhost:47471"), 47471));
        assert!(!host_ok(Some("evil.example:47471"), 47471), "DNS rebinding keeps the attacker's host name");
        assert!(!host_ok(Some("127.0.0.1:47470"), 47471));
        assert!(!host_ok(None, 47471));
    }
}
