//! MCP server over Lens's memory: the same read-only tools over stdio (Claude Code / Desktop) and
//! Streamable HTTP (ChatGPT, claude.ai, Viktor through a tunnel or a deployment).
//!
//! HTTP auth: a random token, either as a secret path (`/mcp/<token>`, for connector UIs that only
//! take a URL) or as `Authorization: Bearer <token>` on `/mcp`. Without the token: 404.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use chrono::{Local, TimeZone};
use lens_core::config::Paths;
use lens_core::store::{EventRow, Store};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig,
                                               StreamableHttpService};
use rmcp::{schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

const INSTRUCTIONS: &str = "Lens is the user's personal screen memory: it runs on their Mac and records the visible text \
of every window they look at, what they type, and an ordered log of app switches, pages and dwell time. Use it \
whenever the user refers to their own recent or past activity, even without naming Lens: 'what was I working on', \
'what did I just read', 'that page / chat / email', 'what was I doing before I sent that', 'how did I spend the \
morning', 'summarize my last hour', or when knowing what is on their screen would make the answer better. When the \
user names Lens ('my lens', 'use Lens'), use these tools rather than any other memory tool. It is not for general \
knowledge.\n\nRouting: current_context for right now; recent_activity for the last minutes up to a day, as visits; \
attention for time and focus over hours; day_summary for a whole day ('what did I do yesterday') as a written \
overview with each hour; search_memory for a topic, person or phrase across all history; timeline \
for the order of actions (before_last_send for 'before I sent that'); read_session for one app's full screen \
record over a known time window; get_snapshot (one id or several) for the full text behind any visit or hit.\n\nRules: times are local. Excerpts are partial: open get_snapshot before quoting exact wording or \
numbers, and cite snapshot ids. If Lens has nothing, say so instead of guessing. If the user asks whether Lens \
works, call current_context and attention and report exactly what came back, including empty results and errors.";

pub(crate) fn when(t: f64) -> String {
    Local.timestamp_opt(t as i64, 0).single().map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max).collect::<String>()) }
}

pub(crate) fn store() -> Result<Store, String> {
    Store::open_read_only(&Paths::database()).map_err(|e| format!("cannot open Lens database: {e}"))
}

/// Snapshot text without the app's own labels (menus, buttons); the stored text stays complete.
pub fn clean_text(s: &Store, cache: &mut std::collections::HashMap<String, lens_core::boilerplate::Boilerplate>,
                  app: &str, text: &str) -> String {
    let bp = cache.entry(app.to_string()).or_insert_with(|| s.boilerplate_for(app).unwrap_or_default());
    bp.strip(text)
}

/// Serializes a tool result and appends one line to the daemon log: tool name, time, size, and
/// the error if any. Never arguments or content, so the log shows which client used Lens and how.
fn out(tool: &str, started: std::time::Instant, v: Result<Value, String>) -> String {
    let (text, status) = match v {
        Ok(v) => (serde_json::to_string_pretty(&v).unwrap_or_default(), "ok".to_string()),
        Err(e) => (json!({ "error": e }).to_string(), format!("error: {e}")),
    };
    let line = format!("{} mcp {tool} {status} {:.0}ms {} chars\n", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                       started.elapsed().as_secs_f64() * 1000.0, text.chars().count());
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(Paths::log()) {
        let _ = f.write_all(line.as_bytes());
    }
    text
}

fn event_json(e: &EventRow) -> Value {
    json!({
        "id": e.id, "time": when(e.at), "kind": e.kind, "app": e.app_name, "title": e.window_title,
        "url": e.url, "snapshot_id": e.snapshot_id, "edit_id": e.edit_id,
        "dwell_s": e.dwell_s.map(|d| d.round()), "detail": e.detail,
    })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    #[schemars(description = "Words to find (full-text; all words must match)")]
    pub query: String,
    #[schemars(description = "Max results, default 10")]
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MinutesArgs {
    #[schemars(description = "How many minutes back, default 15")]
    pub minutes: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HoursArgs {
    #[schemars(description = "How many hours back, default 8")]
    pub hours: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TimelineArgs {
    #[schemars(description = "Window length in minutes, default 10")]
    pub minutes: Option<f64>,
    #[schemars(description = "Show the events in the window before this event id")]
    pub before_event_id: Option<i64>,
    #[schemars(description = "Anchor on the last sent message (typing_end with outcome cleared)")]
    pub before_last_send: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SnapshotArgs {
    #[schemars(description = "One snapshot id from another tool's result")]
    pub id: Option<i64>,
    #[schemars(description = "Several snapshot ids at once (up to 10); batch when several candidates look relevant")]
    pub ids: Option<Vec<i64>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RecentArgs {
    #[schemars(description = "How many minutes back, default 30 (up to a day)")]
    pub minutes: Option<f64>,
    #[schemars(description = "Max visits, default 15, max 40")]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DayArgs {
    #[schemars(description = "Local date as YYYY-MM-DD, or 'today' / 'yesterday'; default today")]
    pub date: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionArgs {
    #[schemars(description = "App name as other tools report it, any case (e.g. 'slack', 'Google Chrome')")]
    pub app: String,
    #[schemars(description = "Window start, local time as other tools print it ('2026-12-07 09:30' or '09:30' for today)")]
    pub from: String,
    #[schemars(description = "Window end, same format; default now")]
    pub to: Option<String>,
    #[schemars(description = "Max snapshots in time order, default 10, max 20")]
    pub limit: Option<i64>,
}

/// Parses local times as the tools print them: "YYYY-MM-DD HH:MM[:SS]" or "HH:MM[:SS]" (today).
pub(crate) fn parse_local(t: &str) -> Result<f64, String> {
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
    let t = t.trim();
    let dt = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(t, f).ok())
        .or_else(|| {
            ["%H:%M:%S", "%H:%M"].iter().find_map(|f| NaiveTime::parse_from_str(t, f).ok())
                .map(|tm| NaiveDate::from(Local::now().naive_local()).and_time(tm))
        })
        .ok_or_else(|| format!("cannot read time '{t}': use 'YYYY-MM-DD HH:MM' or 'HH:MM'"))?;
    Local.from_local_datetime(&dt).earliest().map(|d| d.timestamp() as f64).ok_or_else(|| format!("no such local time '{t}'"))
}

pub(crate) fn snapshot_json(x: &lens_core::store::SnapshotRow, max_chars: usize) -> Value {
    json!({ "id": x.id, "app": x.app_name, "title": x.window_title, "url": x.url,
        "domain": x.url.as_deref().and_then(lens_core::visits::domain),
        "first_seen": when(x.first_seen), "last_seen": when(x.last_seen), "seconds_in_view": x.duration.round(),
        "focused_field": x.focused_name, "focused_role": x.focused_role, "focused_path": x.focused_path,
        "text": clip(&x.text, max_chars) })
}

#[derive(Debug, Clone, Default)]
pub struct LensMcp;

impl LensMcp {
    pub fn new() -> Self {
        LensMcp
    }
}

/// What is on screen now plus the last few minutes; also the context pack for the fill action.
pub fn current_context_value(minutes: f64) -> Result<Value, String> {
    let s = store()?;
    let now = lens_core::now();
    let st = s.status().map_err(|e| e.to_string())?;
    let since = now - minutes * 60.0;
    let snaps = s.recent(since, 200).map_err(|e| e.to_string())?;
    let latest = snaps.iter().max_by(|a, b| a.last_seen.total_cmp(&b.last_seen));
    let edits = s.recent_edits(since, 10).map_err(|e| e.to_string())?;
    let events = s.events(since, f64::MAX, 400).map_err(|e| e.to_string())?;
    let mut chrome = std::collections::HashMap::new();
    let front_text = latest.map(|l| clean_text(&s, &mut chrome, &l.app_name, &l.text));
    Ok(json!({
        "now": when(now),
        "capture": { "paused_reason": st.meta.get("last_skip_reason"), "last_snapshot": st.last_snapshot_at.map(when) },
        "in_front": latest.map(|l| json!({
            "snapshot_id": l.id, "app": l.app_name, "title": l.window_title, "url": l.url,
            "focused_field": l.focused_name, "seen": when(l.last_seen),
            // Top and end: a chat's newest messages are at the bottom and must never be the part cut.
            "text": lens_core::visits::head_tail(front_text.as_deref().unwrap_or(&l.text), 1000, 5000) })),
        "typing": edits.iter().take(5).map(|e| json!({
            "app": e.app_name, "title": e.window_title, "outcome": e.outcome, "before": clip(&e.before, 500),
            "after": clip(&e.after, 1500), "deleted": e.deleted_fragments, "updated": when(e.updated_at) })).collect::<Vec<_>>(),
        "recent_surfaces": s.dwell_by_surface(since).map_err(|e| e.to_string())?.iter().take(12).map(|d| json!({
            "app": d.app_name, "title": d.window_title, "url": d.url, "seconds": d.seconds.round() })).collect::<Vec<_>>(),
        "events": events.iter().rev().take(40).rev().map(event_json).collect::<Vec<_>>(),
    }))
}

#[tool_router]
impl LensMcp {
    #[tool(description = "Lens screen memory, right now: the window in front of the user (full visible text), what they are typing, pages from the last few minutes, and the latest events. Use for 'what am I looking at', 'help with this', or to check that Lens works.")]
    fn current_context(&self, Parameters(a): Parameters<MinutesArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("current_context", t0, current_context_value(a.minutes.unwrap_or(5.0).clamp(1.0, 120.0)))
    }

    #[tool(description = "What the user was doing over the last N minutes (default 30): one entry per page or window, \
newest first, with time in view, how many times they came back (visit_count), domain, the focused field \
(focused_field, focused_role, focused_path: which thread, message box or form they were in) and the END of the latest \
text (newest chat messages, last typed lines), plus recent typing. The cheap first probe for any question about \
recent activity, including 'that thing I was just working on' asked from another app. The excerpt is an index, not \
evidence: open get_snapshot on snapshot_id before quoting wording, numbers or message bodies. For messaging apps \
(Slack, WhatsApp, Telegram, Gmail, Teams, LinkedIn) always open the snapshot. For older periods use attention, \
search_memory or read_session.")]
    fn recent_activity(&self, Parameters(a): Parameters<RecentArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("recent_activity", t0, (|| {
            let s = store()?;
            let since = lens_core::now() - a.minutes.unwrap_or(30.0).clamp(1.0, 24.0 * 60.0) * 60.0;
            let snaps = s.recent(since, 600).map_err(|e| e.to_string())?;
            let edits = s.recent_edits(since, 20).map_err(|e| e.to_string())?;
            let mut chrome = std::collections::HashMap::new();
            let visits: Vec<Value> = lens_core::visits::visits(&snaps).iter().take(a.limit.unwrap_or(15).clamp(1, 40)).map(|v| json!({
                "app": v.app, "title": v.title, "url": v.url, "domain": v.domain,
                "from": when(v.start), "to": when(v.end), "seconds_in_view": v.in_view.round(), "visit_count": v.visit_count,
                "focused_field": v.focused_name, "focused_role": v.focused_role, "focused_path": v.focused_path,
                "snapshot_id": v.latest_id,
                "latest_text": lens_core::visits::tail(&clean_text(&s, &mut chrome, &v.app, &v.text), 400),
            })).collect();
            Ok(json!({
                "visits": visits,
                "typed": edits.iter().map(|e| json!({ "app": e.app_name, "title": e.window_title, "outcome": e.outcome,
                    "after": clip(&e.after, 600), "updated": when(e.updated_at) })).collect::<Vec<_>>(),
            }))
        })())
    }

    #[tool(description = "A whole day in a few lines: a written summary of the day's main threads of work, then each \
hour with its summary bullets and top windows (app, title, site, minutes, snapshot_id). Use for 'what did I do \
yesterday', 'summarize my Tuesday', 'how did today go', or to find WHEN something happened before drilling in. \
Summaries are model-written overviews: before quoting wording, numbers or names, open the snapshot_id with \
get_snapshot. Hours not summarized yet show only their top windows.")]
    fn day_summary(&self, Parameters(a): Parameters<DayArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("day_summary", t0, (|| {
            let today = Local::now().date_naive();
            let d = match a.date.as_deref().map(str::trim) {
                None | Some("") | Some("today") => today,
                Some("yesterday") => today - chrono::Duration::days(1),
                Some(x) => chrono::NaiveDate::parse_from_str(x, "%Y-%m-%d").map_err(|_| format!("date '{x}' is not YYYY-MM-DD"))?,
            };
            crate::summaries::day_view(d)
        })())
    }

    #[tool(description = "The contiguous screen record of one app over a time window: its snapshots in time order with \
full text. Use after recent_activity, attention or timeline told you WHEN something happened and you need what was \
actually on screen; reading the session beats searching when you know the time and the app.")]
    fn read_session(&self, Parameters(a): Parameters<SessionArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("read_session", t0, (|| {
            let from = parse_local(&a.from)?;
            let to = match a.to.as_deref() { Some(t) => parse_local(t)?, None => lens_core::now() };
            let rows = store()?.session(&a.app, from, to, a.limit.unwrap_or(10).clamp(1, 20)).map_err(|e| e.to_string())?;
            Ok(json!({ "app": a.app, "from": when(from), "to": when(to),
                "snapshots": rows.iter().map(|x| snapshot_json(x, 12000)).collect::<Vec<_>>() }))
        })())
    }

    #[tool(description = "Search the user's own screen history in Lens (everything they saw or typed on their Mac, all history) for a topic, person, phrase, page or message. Returns snippets with snapshot ids; open get_snapshot before quoting.")]
    fn search_memory(&self, Parameters(a): Parameters<SearchArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("search_memory", t0, (|| {
            let hits = store()?.search(&a.query, a.limit.unwrap_or(10).clamp(1, 50)).map_err(|e| e.to_string())?;
            Ok(json!(hits.iter().map(|h| json!({ "kind": h.kind, "id": h.id, "app": h.app_name, "title": h.window_title,
                "url": h.url, "last_seen": when(h.last_seen), "snippet": h.snippet })).collect::<Vec<_>>()))
        })())
    }

    #[tool(description = "Ordered event log. Use before_last_send=true for 'what was I doing before I sent that message', or before_event_id for any anchor.")]
    fn timeline(&self, Parameters(a): Parameters<TimelineArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("timeline", t0, (|| {
            let s = store()?;
            let minutes = a.minutes.unwrap_or(10.0).clamp(0.5, 24.0 * 60.0);
            let anchor = if a.before_last_send.unwrap_or(false) {
                let evs = s.events(lens_core::now() - 7.0 * 86400.0, f64::MAX, 100_000).map_err(|e| e.to_string())?;
                Some(evs.iter().rev().find(|e| e.kind == "typing_end" && e.detail["outcome"] == "cleared")
                    .map(|e| e.id).ok_or("no sent message recorded in the last 7 days")?)
            } else {
                a.before_event_id
            };
            let events = match anchor {
                Some(id) => s.events_before(id, minutes * 60.0),
                None => s.events(lens_core::now() - minutes * 60.0, f64::MAX, 2000),
            }.map_err(|e| e.to_string())?;
            Ok(json!({ "anchor_event_id": anchor, "events": events.iter().map(event_json).collect::<Vec<_>>() }))
        })())
    }

    #[tool(description = "Where the user's attention went over the last N hours: time per app and per site, top windows, \
the longest uninterrupted focus, app switches, messages sent and fills. Use for 'what was I focused on', 'how did I \
spend the morning', or a status update.")]
    fn attention(&self, Parameters(a): Parameters<HoursArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("attention", t0, (|| {
            let hours = a.hours.unwrap_or(8.0).clamp(0.25, 7.0 * 24.0);
            let now = lens_core::now();
            let events = store()?.events(now - hours * 3600.0, f64::MAX, 200_000).map_err(|e| e.to_string())?;
            let mut v = lens_core::attention::summarize(&events, now);
            v["hours"] = json!(hours);
            v["from"] = json!(when(now - hours * 3600.0));
            Ok(v)
        })())
    }

    #[tool(description = "Full verbatim text of snapshots by id (one id, or ids for several at once), with the focused \
field (name, role, path). The only tool that returns untruncated window text: open it before quoting exact wording, \
numbers, times or message bodies, and before concluding something is not there.")]
    fn get_snapshot(&self, Parameters(a): Parameters<SnapshotArgs>) -> String {
        let t0 = std::time::Instant::now();
        out("get_snapshot", t0, (|| {
            let s = store()?;
            let mut ids: Vec<i64> = a.ids.unwrap_or_default();
            ids.extend(a.id);
            ids.truncate(10);
            if ids.is_empty() {
                return Err("give id or ids".into());
            }
            let mut found = Vec::new();
            for id in ids {
                match s.snapshot(id).map_err(|e| e.to_string())? {
                    Some(x) => found.push(snapshot_json(&x, 20000)),
                    None => found.push(json!({ "id": id, "error": "no such snapshot" })),
                }
            }
            Ok(json!({ "snapshots": found }))
        })())
    }
}

#[tool_handler]
impl ServerHandler for LensMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("lens", env!("CARGO_PKG_VERSION"))
                .with_title("Lens: personal screen memory")
                .with_description("What the user saw and typed on their Mac, for 'what was I working on' questions."))
            .with_instructions(INSTRUCTIONS)
    }
}

/// `lens mcp`: serve over stdio until the client disconnects.
pub fn run_stdio() -> Result<(), String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async {
        let service = LensMcp::new().serve(rmcp::transport::stdio()).await.map_err(|e| e.to_string())?;
        service.waiting().await.map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// The HTTP token, created on first use (0600 in the data folder). Never logged.
pub fn token() -> Result<String, String> {
    let path = Paths::home().join("mcp_token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() >= 32 {
            return Ok(t);
        }
    }
    Paths::ensure_home().map_err(|e| e.to_string())?;
    let t = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    std::fs::write(&path, &t).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(t)
}

async fn bearer(State(token): State<Arc<String>>, req: Request, next: Next) -> Result<Response, StatusCode> {
    let ok = req.headers().get("authorization").and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.strip_prefix("Bearer ").is_some_and(|t| t == token.as_str()));
    if ok { Ok(next.run(req).await) } else { Err(StatusCode::NOT_FOUND) }
}

/// `lens serve` (and the daemon): Streamable HTTP on 127.0.0.1:<port>. Put a tunnel in front for
/// remote clients. `until_ctrl_c` is false inside the daemon, which owns its own signal handling.
pub fn run_http(port: u16, until_ctrl_c: bool) -> Result<(), String> {
    let token = token()?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // Stateless JSON: survives tunnel reconnects and server restarts; no SSE needed for these tools.
        // Host checks are off because every route needs the token; the tunnel's public hostname varies.
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None)
            .disable_allowed_hosts();
        let svc = StreamableHttpService::new(|| Ok(LensMcp::new()), Arc::new(LocalSessionManager::default()), config);
        let secret = axum::Router::new().route_service(&format!("/mcp/{token}"), svc.clone());
        let header = axum::Router::new()
            .route_service("/mcp", svc)
            .route_layer(middleware::from_fn_with_state(Arc::new(token.clone()), bearer));
        let app = secret.merge(header).route("/", axum::routing::get(|| async { "lens" }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| e.to_string())?;
        // The connect URL goes to the person's terminal and a 0600 file, never to the daemon log.
        let local = format!("http://127.0.0.1:{port}/mcp/{token}");
        let file = Paths::home().join("mcp_connect.txt");
        let _ = std::fs::write(&file, format!("{local}\n"));
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        eprintln!("lens MCP on http://127.0.0.1:{port}/mcp (token required); secret URL in {}", file.display());
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                if until_ctrl_c {
                    let _ = tokio::signal::ctrl_c().await;
                } else {
                    std::future::pending::<()>().await;
                }
            })
            .await
            .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_local_times_in_the_formats_the_tools_print() {
        let full = parse_local("2026-12-07 09:30:00").unwrap();
        assert_eq!(parse_local("2026-12-07 09:30").unwrap(), full);
        assert_eq!(when(full), "2026-12-07 09:30:00");
        let today = parse_local("09:30").unwrap();
        assert_eq!(&when(today)[11..], "09:30:00");
        assert!(parse_local("yesterday").is_err());
    }
}
