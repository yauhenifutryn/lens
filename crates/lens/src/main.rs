//! `lens`: the CLI and, when run as `lens daemon` from Lens.app, the capture daemon.

mod autostart;
mod daemon;
mod dashboard;
mod summaries;
mod mcp;
mod openai;
mod tunnel;

use chrono::{Local, TimeZone};
use clap::{Parser, Subcommand};
use lens_core::config::{AppConfig, Paths};
use lens_core::store::{HitKind, Store, StoreStatus};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "lens", version, about = "Lens: local memory of what you see and type, read as text from the accessibility layer")]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the daemon (opens Lens.app in the background so the Accessibility grant applies to it)
    Start,
    /// Stop the daemon
    Stop,
    /// Daemon, permission and database state
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Snapshots, typing and dwell from the last N minutes
    Recent {
        #[arg(long, default_value_t = 10.0)]
        minutes: f64,
        /// Print the full text of each snapshot
        #[arg(long)]
        full: bool,
        #[arg(long)]
        json: bool,
    },
    /// Full-text search over window text and typing
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
    /// The event log in order: app switches, surfaces with dwell, text focus, typing
    Timeline {
        #[arg(long, default_value_t = 10.0)]
        minutes: f64,
        /// Show the events in the N minutes before this event id
        #[arg(long)]
        before: Option<i64>,
        /// Show the events before the last sent message (a field emptied in one step)
        #[arg(long)]
        before_send: bool,
        #[arg(long)]
        json: bool,
    },
    /// Full text of one snapshot
    Show { id: i64 },
    /// Event-to-searchable latency of new snapshots
    Latency {
        #[arg(long, default_value_t = 60.0)]
        minutes: f64,
    },
    /// Dump the frontmost window's accessibility tree (done by the daemon, which holds the permission)
    Inspect {
        /// Wait this many seconds first, so you can switch to the window to inspect
        #[arg(long, default_value_t = 0.0)]
        delay: f64,
    },
    /// Print the config path and contents
    Config,
    /// Draft text for the focused field from recent activity (same as the hotkey, default ctrl+option+k)
    Fill {
        /// Wait this many seconds first, so you can click into the field
        #[arg(long, default_value_t = 0.0)]
        delay: f64,
        /// Print a draft for this field text instead of inserting (tests the model and context)
        #[arg(long)]
        preview: Option<String>,
        /// With --preview: use this model instead of the configured one
        #[arg(long)]
        model: Option<String>,
        /// With --preview: reasoning effort (none, minimal, low, medium, high) instead of the configured one
        #[arg(long)]
        effort: Option<String>,
        /// With --preview: service tier (default, fast) instead of the configured one
        #[arg(long)]
        tier: Option<String>,
        /// With --preview: use this JSON file as the context instead of live activity
        #[arg(long)]
        context_file: Option<std::path::PathBuf>,
    },
    /// MCP server over stdio (add to Claude Code / Claude Desktop as a local server)
    Mcp,
    /// MCP server over HTTP on 127.0.0.1 (for ChatGPT, claude.ai, Viktor via a tunnel)
    Serve {
        #[arg(long, default_value_t = 47470)]
        port: u16,
    },
    /// Open the dashboard window (or, with --browser, the page in the browser)
    Dashboard {
        #[arg(long)]
        browser: bool,
    },
    /// Open Lens at login (a per-user LaunchAgent): on, off or status
    Autostart {
        #[arg(value_parser = ["on", "off", "status"], default_value = "status")]
        action: String,
    },
    /// Public HTTPS link to the local MCP server (ngrok static domain, or a Cloudflare quick tunnel): start, stop or status
    Tunnel {
        #[arg(value_parser = ["start", "stop", "status"], default_value = "status")]
        action: String,
        /// ngrok (permanent free domain, the default) or cloudflare (random quick-tunnel hostname)
        #[arg(long)]
        provider: Option<String>,
    },
    /// Run the daemon in the foreground (Lens.app runs this; from a terminal the permission belongs to the terminal)
    Daemon,
}

fn fill_preview(text: &str, model: Option<String>, effort: Option<String>, tier: Option<String>, context_file: Option<std::path::PathBuf>) -> ExitCode {
    let mut config = match AppConfig::load_or_create(&Paths::config()) { Ok(c) => c, Err(e) => return fail(e) };
    if tier.is_some() {
        config.fill.service_tier = tier;
    }
    if effort.is_some() {
        config.fill.reasoning_effort = effort;
    }
    if let Some(m) = model {
        config.fill.model = m;
    }
    let field = lens_core::fill::FieldTarget {
        app_name: "preview".into(),
        bundle_id: "preview".into(),
        window_title: "lens fill --preview".into(),
        url: None,
        role: "AXTextArea".into(),
        name: Some("message".into()),
        value: lens_core::redact::Redactor::new().redact(text).0,
    };
    let ctx = match context_file {
        Some(p) => match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
            Ok(v) => v,
            Err(e) => return fail(format!("context file: {e}")),
        },
        None => openai::context(&config.fill),
    };
    if std::env::var_os("LENS_DEBUG").is_some() {
        eprintln!("in front: {} / {}", ctx["in_front"]["app"], ctx["in_front"]["title"]);
        eprintln!("already sent: {}", serde_json::to_string_pretty(&ctx["you_already_sent"]).unwrap_or_default());
        for k in ["voice_note", "voice_samples", "voice_corrections"] {
            eprintln!("{k}: {}", serde_json::to_string_pretty(&ctx[k]).unwrap_or_default());
        }
    }
    match openai::draft(&field, &ctx, &config.fill) {
        Ok(d) => {
            // A hint is replaced by the whole draft; other text is continued.
            if d.replace { println!("{}", d.text) } else { println!("{}{}", field.value, d.text) }
            eprintln!("\n[{} in {} ms, prompt {} chars, output {} tokens of which reasoning {}, finish {}]", d.model, d.ms, d.context_chars, d.output_tokens, d.reasoning_tokens, d.finish);
            if std::env::var_os("LENS_DEBUG").is_some() {
                eprintln!("raw model output: {:?}", d.raw);
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn fail(msg: impl AsRef<str>) -> ExitCode {
    eprintln!("{}", msg.as_ref());
    ExitCode::FAILURE
}

fn clock(t: f64) -> String {
    Local.timestamp_opt(t as i64, ((t.fract()) * 1e9) as u32).single().map(|d| d.format("%H:%M:%S").to_string()).unwrap_or_default()
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
    if flat.chars().count() > max { format!("{}…", flat.chars().take(max).collect::<String>()) } else { flat }
}

fn host(url: &Option<String>) -> String {
    url.as_deref()
        .and_then(|u| u.split_once("://").map(|(_, r)| r.split(['/', '?', '#']).next().unwrap_or("").to_string()))
        .map(|h| format!("  {h}"))
        .unwrap_or_default()
}

fn open_store() -> Result<Store, String> {
    let path = Paths::database();
    if !path.exists() {
        return Err(format!("No database yet at {}. Start the daemon with: lens start", path.display()));
    }
    Store::open_read_only(&path).map_err(|e| format!("cannot open database: {e}"))
}

fn print_json<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn main() -> ExitCode {
    // Launched by LaunchServices from Lens.app without arguments: be the daemon.
    let args: Vec<String> = std::env::args().filter(|a| !a.starts_with("-psn_")).collect();
    if args.len() == 1 && unsafe { libc::getppid() } == 1 && daemon::bundle_path().is_some() {
        return daemon::run();
    }
    let cli = Cli::parse_from(args);
    let Some(cmd) = cli.command else {
        use clap::CommandFactory;
        let _ = Cli::command().print_help();
        println!("\n\nData: {}", Paths::home().display());
        return ExitCode::SUCCESS;
    };
    let now = lens_core::now();
    match cmd {
        Cmd::Daemon => daemon::run(),
        Cmd::Start => daemon::start(),
        Cmd::Stop => daemon::stop(),
        Cmd::Inspect { delay } => daemon::inspect(delay),
        Cmd::Fill { delay, preview, model, effort, tier, context_file } => match preview {
            None => daemon::fill(delay),
            Some(text) => fill_preview(&text, model, effort, tier, context_file),
        },
        Cmd::Mcp => mcp::run_stdio().map(|_| ExitCode::SUCCESS).unwrap_or_else(fail),
        Cmd::Serve { port } => mcp::run_http(port, true).map(|_| ExitCode::SUCCESS).unwrap_or_else(fail),
        Cmd::Dashboard { browser } => {
            let port = lens_core::config::AppConfig::load_or_create(&Paths::config()).map(|c| c.dashboard.port).unwrap_or(dashboard::DEFAULT_PORT);
            let url = dashboard::url(port);
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                eprintln!("the dashboard is served by the daemon; start it with: lens start");
                return ExitCode::FAILURE;
            }
            println!("{url}");
            #[cfg(target_os = "macos")]
            if !browser {
                lens_macos::window::request_open();
                return ExitCode::SUCCESS;
            }
            let _ = std::process::Command::new("/usr/bin/open").arg(&url).status();
            ExitCode::SUCCESS
        }
        Cmd::Autostart { action } => autostart::run(&action),
        Cmd::Tunnel { action, provider } => tunnel::run(&action, provider),
        Cmd::Config => {
            let _ = Paths::ensure_home();
            match AppConfig::load_or_create(&Paths::config()) {
                Ok(_) => {
                    println!("{}\n", Paths::config().display());
                    println!("{}", std::fs::read_to_string(Paths::config()).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        Cmd::Status { json } => {
            let pid = daemon::running_pid();
            let st = if Paths::database().exists() {
                open_store().and_then(|s| s.status().map_err(|e| e.to_string())).unwrap_or_default()
            } else {
                StoreStatus::default()
            };
            if json {
                print_json(&st);
                return ExitCode::SUCCESS;
            }
            let hb: f64 = st.meta.get("heartbeat_at").and_then(|v| v.parse().ok()).unwrap_or(0.0);
            println!("daemon:      {}", pid.map(|p| format!("running (pid {p})")).unwrap_or_else(|| "not running".into()));
            if pid.is_some() {
                println!("heartbeat:   {}", if hb > 0.0 { format!("{:.0}s ago", now - hb) } else { "none yet".into() });
            }
            let trusted = st.meta.get("ax_trusted").map(String::as_str) == Some("true");
            println!(
                "permission:  {}",
                if trusted { "Accessibility granted".to_string() } else { "Accessibility NOT granted: System Settings > Privacy & Security > Accessibility > turn on Lens".to_string() }
            );
            println!("snapshots:   {} on {} surfaces, last {}", st.snapshot_count, st.surface_count, st.last_snapshot_at.map(clock).unwrap_or_else(|| "never".into()));
            println!("typing:      {} sessions, last {}", st.edit_count, st.last_edit_at.map(clock).unwrap_or_else(|| "never".into()));
            println!("events:      {}", st.event_count);
            #[cfg(target_os = "macos")]
            println!("microphone:  {}", if lens_macos::reader::microphone_in_use() { "in use (a call: capture continues without input)" } else { "not in use" });
            if let Some(c) = st.meta.get("counters").filter(|c| c.as_str() != "{}") {
                println!("counters:    {c}");
            }
            if let Some(r) = st.meta.get("last_skip_reason").filter(|r| !r.is_empty()) {
                println!("paused:      {r}");
            }
            println!("database:    {}", Paths::database().display());
            println!("config:      {}", Paths::config().display());
            ExitCode::SUCCESS
        }
        Cmd::Recent { minutes, full, json } => {
            let store = match open_store() { Ok(s) => s, Err(e) => return fail(e) };
            let since = now - minutes * 60.0;
            let snaps = store.recent(since, 500).unwrap_or_default();
            let edits = store.recent_edits(since, 500).unwrap_or_default();
            let dwell = store.dwell_by_surface(since).unwrap_or_default();
            if json {
                print_json(&serde_json::json!({ "snapshots": snaps, "edits": edits, "dwell": dwell }));
                return ExitCode::SUCCESS;
            }
            println!("{} snapshots and {} typing sessions in the last {minutes} min\n", snaps.len(), edits.len());
            enum Item<'a> { S(&'a lens_core::store::SnapshotRow), E(&'a lens_core::store::EditRow) }
            let mut items: Vec<(f64, Item)> = snaps.iter().map(|s| (s.last_seen, Item::S(s))).chain(edits.iter().map(|e| (e.updated_at, Item::E(e)))).collect();
            items.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, item) in items {
                match item {
                    Item::S(r) => {
                        println!("{}  #{}  {}  \"{}\"{}  viewed {:.0}s x{}", clock(r.last_seen), r.id, r.app_name, one_line(&r.window_title, 70), host(&r.url), r.duration, r.sightings);
                        if let Some(role) = &r.focused_role {
                            println!("          focus: {role}{}  {}", r.focused_name.as_ref().map(|n| format!(" \"{}\"", one_line(n, 40))).unwrap_or_default(), r.focused_path.clone().unwrap_or_default());
                        }
                        if full {
                            for l in r.text.lines() { println!("          {l}"); }
                        } else {
                            println!("          {}", one_line(&r.text, 260));
                        }
                    }
                    Item::E(r) => {
                        println!("{}  TYPING  {}  \"{}\"  {}  {}, {} edits", clock(r.updated_at), r.app_name, one_line(&r.window_title, 60), r.field_role.clone().unwrap_or_default(), r.outcome, r.edit_count);
                        println!("          before: \"{}\"", one_line(&r.before, 120));
                        println!("          after:  \"{}\"", one_line(&r.after, 200));
                        if !r.deleted_fragments.is_empty() {
                            let f: Vec<String> = r.deleted_fragments.iter().map(|f| format!("\"{}\"", one_line(f, 60))).collect();
                            println!("          typed then deleted: {}", f.join(", "));
                        }
                    }
                }
                println!();
            }
            if !dwell.is_empty() {
                println!("time in front (closed visits):");
                for d in dwell.iter().take(10) {
                    println!("  {:>5.0}s  {}  \"{}\"{}", d.seconds, d.app_name, one_line(&d.window_title, 60), host(&d.url));
                }
            }
            ExitCode::SUCCESS
        }
        Cmd::Search { query, limit, json } => {
            let q = query.join(" ");
            if q.trim().is_empty() {
                return fail("usage: lens search \"<query>\"");
            }
            let store = match open_store() { Ok(s) => s, Err(e) => return fail(e) };
            let hits = match store.search(&q, limit) { Ok(h) => h, Err(e) => return fail(format!("search failed: {e}")) };
            if json {
                print_json(&hits);
                return ExitCode::SUCCESS;
            }
            if hits.is_empty() {
                println!("no matches for \"{q}\"");
            }
            for h in hits {
                let tag = if h.kind == HitKind::Edit { "TYPING".to_string() } else { format!("#{}", h.id) };
                println!("{}  {tag}  {}  \"{}\"{}", clock(h.last_seen), h.app_name, one_line(&h.window_title, 60), host(&h.url));
                println!("          {}\n", one_line(&h.snippet, 240));
            }
            ExitCode::SUCCESS
        }
        Cmd::Timeline { minutes, before, before_send, json } => {
            let store = match open_store() { Ok(s) => s, Err(e) => return fail(e) };
            let anchor = if before_send {
                let evs = store.events(0.0, f64::MAX, 100_000).unwrap_or_default();
                match evs.iter().rev().find(|e| e.kind == "typing_end" && e.detail["outcome"] == "cleared" && e.detail["search"] != true) {
                    Some(e) => Some(e.id),
                    None => return fail("no sent message (typing_end with outcome cleared) recorded yet"),
                }
            } else {
                before
            };
            let events = match anchor {
                Some(id) => store.events_before(id, minutes * 60.0),
                None => store.events(now - minutes * 60.0, f64::MAX, 5000),
            }
            .unwrap_or_default();
            if json {
                print_json(&events);
                return ExitCode::SUCCESS;
            }
            if let Some(id) = anchor {
                println!("events in the {minutes} min before event #{id}:\n");
            }
            for e in &events {
                let what = match e.kind.as_str() {
                    "app_switch" => format!("-> {}", e.app_name.clone().unwrap_or_default()),
                    "surface_enter" => format!(
                        "\"{}\"{}{}",
                        one_line(e.window_title.as_deref().unwrap_or(""), 70),
                        host(&e.url),
                        e.dwell_s.map(|d| format!("  ({d:.0}s)")).unwrap_or_else(|| "  (now)".into())
                    ),
                    "text_focus" => format!("{} {}", e.detail["role"].as_str().unwrap_or(""), e.detail["name"].as_str().map(|n| format!("\"{n}\"")).unwrap_or_default()),
                    "typing_start" => format!("edit #{}", e.edit_id.unwrap_or(0)),
                    "typing_end" => format!("edit #{} {} ({} edits, {} chars)", e.edit_id.unwrap_or(0), e.detail["outcome"].as_str().unwrap_or(""), e.detail["edits"], e.detail["chars"]),
                    "snapshot" => format!("snapshot #{} ({} chars, {})", e.snapshot_id.unwrap_or(0), e.detail["chars"], e.detail["trigger"].as_str().unwrap_or("")),
                    "paused" => e.detail["reason"].as_str().unwrap_or("").to_string(),
                    _ => e.detail.to_string(),
                };
                println!("{}  #{:<6} {:<13} {:<10} {}", clock(e.at), e.id, e.kind, e.app_name.clone().unwrap_or_default(), what);
            }
            if anchor.is_some()
                && let Ok(Some(target)) = store.events(0.0, f64::MAX, 100_000).map(|v| v.into_iter().find(|x| Some(x.id) == anchor)) {
                    println!("{}  #{:<6} {:<13} {:<10} <- anchor", clock(target.at), target.id, target.kind, target.app_name.unwrap_or_default());
                }
            ExitCode::SUCCESS
        }
        Cmd::Show { id } => {
            let store = match open_store() { Ok(s) => s, Err(e) => return fail(e) };
            match store.snapshot(id) {
                Ok(Some(r)) => {
                    println!("#{} {} \"{}\"\n{}\nfirst {} last {} viewed {:.0}s x{} trigger={}\n", r.id, r.app_name, r.window_title, r.url.unwrap_or_default(), clock(r.first_seen), clock(r.last_seen), r.duration, r.sightings, r.trigger);
                    println!("{}", r.text);
                    ExitCode::SUCCESS
                }
                _ => fail(format!("no snapshot #{id}")),
            }
        }
        Cmd::Latency { minutes } => {
            let store = match open_store() { Ok(s) => s, Err(e) => return fail(e) };
            let rows = store.latencies(now - minutes * 60.0, &["app_switch", "window", "title", "focus", "load"]).unwrap_or_default();
            if rows.is_empty() {
                println!("no event-triggered snapshots in the last {minutes} min");
                return ExitCode::SUCCESS;
            }
            let pct = |xs: &[f64], p: f64| {
                let mut v = xs.to_vec();
                v.sort_by(f64::total_cmp);
                v[((v.len() - 1) as f64 * p).round() as usize]
            };
            let all: Vec<f64> = rows.iter().map(|r| r.1).collect();
            let walks: Vec<f64> = rows.iter().map(|r| r.2).collect();
            println!("new snapshots from events in the last {minutes} min: {}", rows.len());
            println!("event -> searchable  p50 {:.0} ms  p90 {:.0} ms  max {:.0} ms", pct(&all, 0.5), pct(&all, 0.9), pct(&all, 1.0));
            println!("  of which tree walk p50 {:.0} ms  p90 {:.0} ms  max {:.0} ms", pct(&walks, 0.5), pct(&walks, 0.9), pct(&walks, 1.0));
            let mut triggers: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
            triggers.sort();
            triggers.dedup();
            for t in triggers {
                let xs: Vec<f64> = rows.iter().filter(|r| r.0 == t).map(|r| r.1).collect();
                println!("  {t:<11} n={:<4} p50 {:.0} ms  p90 {:.0} ms", xs.len(), pct(&xs, 0.5), pct(&xs, 0.9));
            }
            ExitCode::SUCCESS
        }
    }
}
