//! Daemon lifecycle: single instance, logging, signals, Accessibility trust, capture thread.

use lens_core::config::{AppConfig, Paths};
use lens_core::engine::Engine;
use lens_core::privacy::{Decision, PrivacyFilter};
use lens_core::store::Store;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
static INSPECT: AtomicBool = AtomicBool::new(false);
static FILL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}
extern "C" fn on_inspect(_: libc::c_int) {
    INSPECT.store(true, Ordering::Relaxed);
}
extern "C" fn on_fill(_: libc::c_int) {
    FILL.store(true, Ordering::Relaxed);
}

/// Lens.app containing this binary, if any.
pub fn bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    (app.extension().is_some_and(|e| e == "app")).then_some(app)
}

/// The daemon's pid if it is alive.
pub fn running_pid() -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(Paths::pid_file()).ok()?.trim().parse().ok()?;
    (pid > 0 && unsafe { libc::kill(pid, 0) } == 0).then_some(pid)
}

/// Append-only log in the data folder. Never receives captured text, only metadata.
#[derive(Clone)]
struct Log(Arc<Mutex<std::fs::File>>);

impl Log {
    fn open() -> std::io::Result<Log> {
        let path = Paths::log();
        if std::fs::metadata(&path).map(|m| m.len() > 5_000_000).unwrap_or(false) {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Log(Arc::new(Mutex::new(f))))
    }

    fn line(&self, msg: &str) {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        if let Ok(mut f) = self.0.lock() {
            let _ = writeln!(f, "{ts} {msg}");
        }
    }
}

/// "ctrl+option+k" -> "⌃⌥K", as macOS menus show shortcuts.
fn hotkey_label(h: &str) -> String {
    h.split('+').map(|p| match p.trim().to_lowercase().as_str() {
        "ctrl" | "control" => "⌃".to_string(),
        "opt" | "option" | "alt" => "⌥".to_string(),
        "cmd" | "command" => "⌘".to_string(),
        "shift" => "⇧".to_string(),
        k => k.to_uppercase(),
    }).collect()
}

fn meta_set(k: &str, v: &str) {
    if let Ok(s) = Store::open(&Paths::database()) {
        let _ = s.set_meta(k, v);
    }
}

/// Asks the daemon to fill the focused field (same as pressing the hotkey).
pub fn fill(delay: f64) -> ExitCode {
    let Some(pid) = running_pid() else {
        eprintln!("daemon not running; start it with: lens start");
        return ExitCode::FAILURE;
    };
    if delay > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
    unsafe { libc::kill(pid, libc::SIGUSR2) };
    println!("asked the daemon (pid {pid}) to fill the focused field; see {}", Paths::log().display());
    ExitCode::SUCCESS
}

/// Exclusive lock on the pid file, held for the life of the process.
fn acquire_lock() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let mut f = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(Paths::pid_file()).ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return None;
    }
    f.set_len(0).ok()?;
    writeln!(f, "{}", std::process::id()).ok()?;
    Some(f)
}

#[cfg(target_os = "macos")]
pub fn run() -> ExitCode {
    use lens_core::platform::SignalSource;

    if let Err(e) = Paths::ensure_home() {
        eprintln!("cannot create {}: {e}", Paths::home().display());
        return ExitCode::FAILURE;
    }
    let log = match Log::open() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot open log: {e}");
            return ExitCode::FAILURE;
        }
    };
    let config = match AppConfig::load_or_create(&Paths::config()) {
        Ok(c) => c,
        Err(e) => {
            log.line(&format!("fatal: {e}"));
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(_lock) = acquire_lock() else {
        eprintln!("lens daemon is already running");
        return ExitCode::FAILURE;
    };
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_inspect as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGUSR2, on_fill as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    log.line(&format!("lens {} daemon starting pid={} bundle={:?}", env!("CARGO_PKG_VERSION"), std::process::id(), bundle_path()));

    // Status meta comes from a short-lived handle; the capture thread opens its own.
    let meta = |k: &str, v: &str| {
        if let Ok(s) = Store::open(&Paths::database()) {
            let _ = s.set_meta(k, v);
        }
    };
    meta("pid", &std::process::id().to_string());
    meta("started_at", &lens_core::now().to_string());
    meta("version", env!("CARGO_PKG_VERSION"));

    // Accessibility permission: ask once (system dialog), then wait until the user grants it.
    let mut trusted = lens_macos::is_trusted(true);
    meta("ax_trusted", if trusted { "true" } else { "false" });
    if !trusted {
        log.line("waiting for Accessibility permission: System Settings > Privacy & Security > Accessibility > Lens");
        while !trusted {
            if STOP.load(Ordering::Relaxed) {
                return ExitCode::SUCCESS;
            }
            std::thread::sleep(Duration::from_secs(2));
            meta("heartbeat_at", &lens_core::now().to_string());
            trusted = lens_macos::is_trusted(false);
        }
        meta("ax_trusted", "true");
        log.line("Accessibility permission granted");
    }

    let filter = Arc::new(PrivacyFilter::new(config.privacy.clone()));
    let (tx, rx) = mpsc::channel();
    // Pause from the menu bar: capture and typing stop until resumed (not kept across restarts).
    let paused = Arc::new(AtomicBool::new(false));
    meta("paused", "false");

    // Capture thread: owns the store, the reader and the engine.
    let capture_log = log.clone();
    let capture_config = config.clone();
    let capture_paused = paused.clone();
    // When Lens's own fill runs: an emptied box then is not taken for a send.
    let fill_marks = Arc::new(lens_core::fill::FillMarks::default());
    let capture_marks = fill_marks.clone();
    std::thread::Builder::new()
        .name("lens-capture".into())
        .spawn(move || {
            let store = match Store::open(&Paths::database()) {
                Ok(s) => s,
                Err(e) => {
                    capture_log.line(&format!("fatal: cannot open database: {e}"));
                    std::process::exit(1);
                }
            };
            let mut engine = Engine::new(lens_macos::MacReader::new(), store, capture_config);
            let l = capture_log.clone();
            engine.set_logger(Box::new(move |m| l.line(m)));
            engine.set_pause_flag(capture_paused);
            engine.set_fill_marks(capture_marks);
            engine.run(rx, &STOP);
            capture_log.line("daemon stopped");
            std::process::exit(0);
        })
        .expect("spawn capture thread");

    // Inspect thread: dumps the frontmost window's tree on SIGUSR1.
    let inspect_filter = filter.clone();
    std::thread::Builder::new()
        .name("lens-inspect".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            if FILL.swap(false, Ordering::Relaxed) {
                // Accessibility and pasteboard work belongs on the main thread.
                let go = block2::RcBlock::new(lens_macos::fill::trigger);
                unsafe { objc2_foundation::NSOperationQueue::mainQueue().addOperationWithBlock(&go) };
            }
            if INSPECT.swap(false, Ordering::Relaxed) {
                let allowed = |b: &str| inspect_filter.decide_app(b) == Decision::Allow;
                let text = format!("inspect {}\n{}", chrono::Local::now(), lens_macos::dump_frontmost(&allowed));
                let path = Paths::inspect_file();
                if std::fs::write(&path, text).is_ok() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
            }
        })
        .expect("spawn inspect thread");

    // Fill action: hotkey -> focused field + recent context -> OpenAI draft -> inserted, never sent.
    if config.fill.enabled {
        let l = log.clone();
        let log_fn: lens_macos::fill::LogFn = Arc::new(move |m: &str| l.line(m));
        let fill_settings = config.fill.clone();
        let redactor = Arc::new(lens_core::redact::Redactor::new());
        let start_marks = fill_marks.clone();
        let generator: lens_macos::fill::Generator = Arc::new(move |field| {
            start_marks.start(&field.bundle_id, lens_core::now(), &field.value);
            let mut field = field.clone();
            field.value = redactor.redact(&field.value).0;
            let ctx = crate::openai::context(&fill_settings);
            let d = crate::openai::draft(&field, &ctx, &fill_settings)?;
            Ok((d.text, serde_json::json!({ "model": d.model, "model_ms": d.ms, "prompt_chars": d.context_chars, "replace_field": d.replace })))
        });
        let end_marks = fill_marks.clone();
        let sink: lens_macos::fill::Sink = Arc::new(move |r| {
            if let Some(b) = r["bundle_id"].as_str() {
                end_marks.end(b, lens_core::now(), r["draft"].as_str().unwrap_or(""));
            }
            if let Ok(mut s) = Store::open(&Paths::database()) {
                let _ = s.log_event(&lens_core::store::NewEvent {
                    at: lens_core::now(),
                    kind: "fill".into(),
                    bundle_id: r["bundle_id"].as_str().map(String::from),
                    app_name: r["app"].as_str().map(String::from),
                    surface_id: None,
                    snapshot_id: None,
                    edit_id: None,
                    detail: r.clone(),
                });
            }
        });
        let deny = config.privacy.deny_apps.clone();
        let denied: lens_macos::fill::Denied = Arc::new(move |b: &str| b == "local.koi.capture" || deny.iter().any(|d| d == b));
        if let Err(e) = lens_macos::fill::install(&config.fill.hotkey, generator, sink, denied, log_fn) {
            log.line(&format!("fill: {e}"));
        }
    }

    // MCP over HTTP on localhost, always on while Lens runs (Claude, ChatGPT and Viktor query this;
    // `lens tunnel start` puts a public HTTPS link in front of it).
    if config.mcp.serve {
        let port = config.mcp.port;
        let l = log.clone();
        std::thread::Builder::new()
            .name("lens-mcp".into())
            .spawn(move || {
                l.line(&format!("mcp: serving on 127.0.0.1:{port} (token required)"));
                if let Err(e) = crate::mcp::run_http(port, false) {
                    l.line(&format!("mcp: {e} (is `lens serve` already running on this port?)"));
                }
            })
            .expect("spawn mcp thread");

        // Keep the public link up across Lens restarts: start the configured tunnel once the
        // server listens. A tunnel that already runs (it outlives the daemon) is left alone.
        if let Some(p) = config.mcp.tunnel.as_deref().and_then(crate::tunnel::Provider::parse) {
            let l = log.clone();
            std::thread::Builder::new()
                .name("lens-tunnel".into())
                .spawn(move || {
                    let t0 = std::time::Instant::now();
                    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() && t0.elapsed().as_secs() < 10 {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    match crate::tunnel::start(p, port) {
                        Ok(host) => l.line(&format!("tunnel: {p:?} up at https://{host}")),
                        Err(e) => l.line(&format!("tunnel: {e}")),
                    }
                })
                .expect("spawn tunnel thread");
        }
    }

    // Local dashboard on its own loopback port (not the MCP port, so the tunnel never exposes it).
    if config.dashboard.enabled {
        let port = config.dashboard.port;
        let l = log.clone();
        std::thread::Builder::new()
            .name("lens-dashboard".into())
            .spawn(move || {
                l.line(&format!("dashboard: {}", crate::dashboard::url(port)));
                if let Err(e) = crate::dashboard::run(port) {
                    l.line(&format!("dashboard: {e}"));
                }
            })
            .expect("spawn dashboard thread");
    }

    // Hour and day summaries for finished hours, so assistants can rely on day_summary.
    std::thread::Builder::new()
        .name("lens-summaries".into())
        .spawn(|| crate::summaries::run_background(&STOP))
        .expect("spawn summaries thread");

    // Menu bar aperture: status, pause/resume, copy the MCP link, quit.
    let pause_log = log.clone();
    let ui = lens_macos::ui::UiConfig {
        paused: paused.clone(),
        hotkey_label: hotkey_label(&config.fill.hotkey),
        mcp_link: Arc::new(crate::tunnel::mcp_link),
        on_pause_changed: Arc::new(move |now: bool| {
            pause_log.line(if now { "capture paused from the menu bar" } else { "capture resumed from the menu bar" });
            meta_set("paused", if now { "true" } else { "false" });
            if let Ok(mut s) = Store::open(&Paths::database()) {
                let _ = s.log_event(&lens_core::store::NewEvent {
                    at: lens_core::now(),
                    kind: if now { "capture_paused" } else { "capture_resumed" }.into(),
                    bundle_id: None,
                    app_name: None,
                    surface_id: None,
                    snapshot_id: None,
                    edit_id: None,
                    detail: serde_json::json!({ "by": "menu bar" }),
                });
            }
        }),
        on_quit: Arc::new(|| STOP.store(true, Ordering::Relaxed)),
        open_dashboard: config.dashboard.enabled.then(|| {
            let url = crate::dashboard::url(config.dashboard.port);
            // Menu actions run on the main thread, where the window lives.
            Arc::new(move || lens_macos::window::show_dashboard(&url)) as lens_macos::ui::Callback
        }),
        log: { let l = log.clone(); Arc::new(move |m: &str| l.line(m)) },
    };
    if let Err(e) = lens_macos::ui::install(ui) {
        log.line(&format!("ui: {e}"));
    }
    if config.dashboard.enabled {
        // `lens dashboard` asks for the window over a distributed notification.
        let url = crate::dashboard::url(config.dashboard.port);
        lens_macos::window::listen_for_open_requests(move || lens_macos::window::show_dashboard(&url));
    }

    // Main thread: the AppKit run loop with the Accessibility observers.
    let allow_filter = filter.clone();
    let source_log = log.clone();
    let source = lens_macos::MacSignalSource::new(
        Arc::new(move |b: &str| allow_filter.decide_app(b) == Decision::Allow),
        config.capture.enable_web_accessibility,
        Arc::new(move |m: &str| source_log.line(m)),
    );
    if let Err(e) = source.run(tx) {
        log.line(&format!("fatal: {e}"));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(not(target_os = "macos"))]
pub fn run() -> ExitCode {
    eprintln!("only macOS capture exists so far (lens-windows and lens-linux are planned)");
    ExitCode::FAILURE
}

pub fn start() -> ExitCode {
    if let Some(pid) = running_pid() {
        println!("already running (pid {pid})");
        return ExitCode::SUCCESS;
    }
    let app = std::env::var_os("LENS_APP").map(PathBuf::from).or_else(bundle_path);
    let Some(app) = app else {
        eprintln!("Run this from the app bundle: build/Lens.app/Contents/MacOS/lens start (build it with scripts/build-app.sh)");
        return ExitCode::FAILURE;
    };
    // LaunchServices occasionally fails with -600 right after the previous instance exits: retry once.
    let launch = || std::process::Command::new("/usr/bin/open").arg("-g").arg(&app).args(["--args", "daemon"]).status()
        .map(|s| s.success()).unwrap_or(false);
    if !launch() && !{ std::thread::sleep(Duration::from_secs(2)); launch() } {
        eprintln!("could not open {}", app.display());
        return ExitCode::FAILURE;
    }
    for _ in 0..50 {
        if let Some(pid) = running_pid() {
            println!("started (pid {pid}); data in {}", Paths::home().display());
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("daemon did not start; see {}", Paths::log().display());
    ExitCode::FAILURE
}

pub fn stop() -> ExitCode {
    let Some(pid) = running_pid() else {
        println!("not running");
        return ExitCode::SUCCESS;
    };
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..50 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            println!("stopped");
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("daemon (pid {pid}) did not stop");
    ExitCode::FAILURE
}

pub fn inspect(delay: f64) -> ExitCode {
    let Some(pid) = running_pid() else {
        eprintln!("daemon not running; start it with: lens start");
        return ExitCode::FAILURE;
    };
    if delay > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
    let path = Paths::inspect_file();
    let before = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    unsafe { libc::kill(pid, libc::SIGUSR1) };
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if modified.is_some() && modified != before {
            print!("{}", std::fs::read_to_string(&path).unwrap_or_default());
            return ExitCode::SUCCESS;
        }
    }
    eprintln!("no inspect output; see {}", Paths::log().display());
    ExitCode::FAILURE
}
