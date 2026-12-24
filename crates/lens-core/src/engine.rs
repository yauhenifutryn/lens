//! The capture engine: platform-neutral, single-threaded.
//!
//! Signals from the platform are debounced into captures. Each capture reads the frontmost window
//! through the [`Reader`], applies the privacy filter, redacts, dedupes into snapshots, and derives
//! events (app switch, surface enter with dwell, text focus, typing start/end, paused).
//! A poll every `poll_interval` seconds is the fallback when an app sends no notifications.

use crate::config::{AppConfig, CaptureSettings};
use crate::debounce::{Debouncer, Trigger};
use crate::edits::{EditSession, EditTracker};
use crate::normalize::{clean_lines, normalize_title, stable_hash};
use crate::platform::{AppInfo, FocusInfo, Reader, Signal, SignalKind};
use crate::privacy::{is_browser, Decision, PrivacyFilter, SurfaceInfo};
use crate::redact::Redactor;
use crate::store::{NewEvent, SnapshotInput, Store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// The surface currently in front, for dwell accounting.
struct Current {
    surface_id: i64,
    event_id: i64,
    entered_at: f64,
}

/// What we remember about a stored typing session.
#[derive(Clone)]
struct SessionMeta {
    surface: SurfaceInfo,
    surface_id: i64,
    role: String,
    /// The app's conversation text (outside editable fields) when typing began, normalized.
    shown_at_start: String,
}

/// How long after typing stops a message may still show up in the conversation as sent.
const SEEN_SENT_WINDOW: f64 = 180.0;
/// More text than this in a window's editable fields is a document, not a message being written.
const MESSAGE_MAX: usize = 2000;
/// A sent message is on screen this long after its box emptied.
const SENT_SHOWS_S: f64 = 3.0;

/// Lowercase words only, for comparing typed text with what a window shows.
use crate::edits::words;

pub type Logger = Box<dyn FnMut(&str)>;

/// A still screen is polled at most this many times slower.
const STILL_MAX_STEPS: u32 = 3;
/// How long to wait for a loading page before storing it anyway, and how often to look again.
const LOADING_WAIT: f64 = 3.0;
const LOADING_RETRY: f64 = 0.4;
/// How many reads with twice the time a window whose walk ran out of time gets.
const SLOW_REREADS: u32 = 3;
/// Apps that come to the front when the screen locks or its saver starts.
const LOCK_SCREENS: [&str; 2] = ["com.apple.loginwindow", "com.apple.ScreenSaver.Engine"];

pub struct Engine<R: Reader> {
    reader: R,
    store: Store,
    filter: PrivacyFilter,
    redactor: Redactor,
    settings: CaptureSettings,
    edits: EditTracker,
    /// Per app: when its window was last read and the text it showed outside editable fields.
    shown: HashMap<String, (f64, String)>,
    /// Sessions that ended without a visible clear, waiting to be seen in the conversation.
    unconfirmed: Vec<(EditSession, SessionMeta)>,
    /// Inserted drafts counted as sent when their box emptied, until the conversation is read again.
    doubted: Vec<(EditSession, SessionMeta, i64)>,
    /// Per app: whether the last read showed a "Message sent" line, and when one last appeared.
    notice_shown: HashMap<String, bool>,
    notice_at: HashMap<String, f64>,
    debouncer: Debouncer,
    last_capture_at: f64,
    /// Polls in a row that found the same screen.
    still_polls: u32,
    last_bundle: Option<String>,
    current: Option<Current>,
    paused_reason: Option<&'static str>,
    /// When a call last showed the person present without any input.
    on_call_at: f64,
    /// When the browser first reported the current page as still loading.
    loading_since: Option<f64>,
    /// The last stored read whose walk ran out of time: (bundle id, title, chars stored, re-reads
    /// so far). The next reads of that app get twice the time, at most SLOW_REREADS times.
    slow_window: Option<(String, String, usize, u32)>,
    /// Set by the person (menu bar "Pause capture"); checked before every read.
    user_paused: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    fill_marks: Option<std::sync::Arc<crate::fill::FillMarks>>,
    /// The last allowed (redacted) surface per process, used to attribute typing.
    surface_by_pid: HashMap<i32, (i64, SurfaceInfo)>,
    last_focus_key: Option<String>,
    sessions: HashMap<String, SessionMeta>,
    counters: BTreeMap<String, u64>,
    last_heartbeat: f64,
    logger: Option<Logger>,
}

impl<R: Reader> Engine<R> {
    pub fn new(reader: R, mut store: Store, config: AppConfig) -> Self {
        store.set_continuity_gap(config.capture.continuity_gap);
        Engine {
            reader,
            store,
            filter: PrivacyFilter::new(config.privacy),
            redactor: Redactor::new(),
            edits: EditTracker::new(config.capture.edit_idle_gap),
            shown: HashMap::new(),
            unconfirmed: Vec::new(),
            doubted: Vec::new(),
            notice_shown: HashMap::new(),
            notice_at: HashMap::new(),
            settings: config.capture,
            debouncer: Debouncer::new(),
            last_capture_at: f64::NEG_INFINITY,
            still_polls: 0,
            last_bundle: None,
            current: None,
            paused_reason: None,
            on_call_at: f64::NEG_INFINITY,
            loading_since: None,
            slow_window: None,
            user_paused: None,
            fill_marks: None,
            surface_by_pid: HashMap::new(),
            last_focus_key: None,
            sessions: HashMap::new(),
            counters: BTreeMap::new(),
            last_heartbeat: 0.0,
            logger: None,
        }
    }

    pub fn set_logger(&mut self, logger: Logger) {
        self.logger = Some(logger);
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn counters(&self) -> &BTreeMap<String, u64> {
        &self.counters
    }

    fn log(&mut self, msg: &str) {
        if let Some(l) = self.logger.as_mut() {
            l(msg);
        }
    }

    fn count(&mut self, key: &str) {
        *self.counters.entry(key.to_string()).or_default() += 1;
    }

    // ---- signals and timing ----

    pub fn on_signal(&mut self, sig: &Signal, now: f64) {
        let d = self.settings.event_debounce;
        match sig.kind {
            SignalKind::AppActivated => self.debouncer.push(Trigger::AppSwitch, sig.at, d),
            SignalKind::WindowChanged => self.debouncer.push(Trigger::Window, sig.at, d),
            SignalKind::TitleChanged => self.debouncer.push(Trigger::Title, sig.at, d),
            SignalKind::LoadComplete => self.debouncer.push(Trigger::Load, sig.at, d),
            SignalKind::FocusChanged => {
                self.field_signal(sig.pid, now, true);
                self.debouncer.push(Trigger::Focus, sig.at, d);
            }
            SignalKind::ValueChanged => {
                self.field_signal(sig.pid, now, false);
                self.debouncer.push(Trigger::Value, sig.at, self.settings.value_debounce);
            }
        }
    }

    /// Shares when Lens's own fill runs, so an emptied box then is not taken for a send.
    pub fn set_fill_marks(&mut self, marks: std::sync::Arc<crate::fill::FillMarks>) {
        self.fill_marks = Some(marks);
    }

    /// Shares the "paused by the person" flag (menu bar). While set, nothing is read or stored.
    pub fn set_pause_flag(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.user_paused = Some(flag);
    }

    fn is_user_paused(&self) -> bool {
        self.user_paused.as_ref().is_some_and(|f| f.load(Ordering::Relaxed))
    }

    /// Runs whatever is due: a debounced capture, else the poll fallback; then closes idle typing.
    pub fn tick(&mut self, now: f64) {
        if let Some((trigger, at)) = self.debouncer.take_due(now) {
            self.capture(trigger, at, now);
        } else if self.debouncer.deadline().is_none() && now - self.last_capture_at >= self.poll_wait(now) - 1e-9 {
            self.poll_field(now);
            self.capture(Trigger::Poll, now, now);
        }
        self.edits.expire_idle(now);
        self.drain_edits();
    }

    /// Seconds between polls. Reading a window costs the app in front as much as Lens, so a screen
    /// that came back unchanged, with nobody touching anything since, is read up to
    /// STILL_MAX_STEPS times less often. Any input, event or change returns to the normal pace.
    fn poll_wait(&self, now: f64) -> f64 {
        let base = self.settings.poll_interval;
        if self.still_polls == 0 || now - self.last_capture_at < base || self.reader.idle_seconds() < now - self.last_capture_at {
            return base;
        }
        // Never near the gap after which viewing counts as interrupted.
        (base * f64::from(1 + self.still_polls.min(STILL_MAX_STEPS - 1))).min(self.settings.continuity_gap / 2.0).max(base)
    }

    /// Absolute time of the next scheduled work. Must agree with `tick`: a time already past at
    /// which `tick` does nothing makes the daemon loop spin.
    pub fn next_wakeup(&self, now: f64) -> f64 {
        let poll = self.last_capture_at + self.poll_wait(now);
        // A pending event capture replaces the poll.
        self.debouncer.deadline().unwrap_or(poll)
    }

    /// Closes open typing sessions and the current dwell (daemon exit).
    pub fn shutdown(&mut self, now: f64) {
        self.edits.close_all(crate::edits::Outcome::Idle);
        self.drain_edits();
        self.close_current(now);
        let _ = self.store.set_meta("stopped_at", &now.to_string());
    }

    /// Writes liveness and counters for `lens status`.
    pub fn heartbeat(&mut self, now: f64) {
        self.last_heartbeat = now;
        let _ = self.store.set_meta("heartbeat_at", &now.to_string());
        let _ = self.store.set_meta("counters", &serde_json::to_string(&self.counters).unwrap_or_default());
        let _ = self.store.set_meta("last_skip_reason", self.paused_reason.unwrap_or(""));
    }

    /// The daemon loop: wait for a signal or the next deadline, handle it, repeat until `stop`.
    /// A panic inside one step is logged and the loop continues.
    pub fn run(mut self, rx: Receiver<Signal>, stop: &AtomicBool) {
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let now = crate::now();
            let wait = (self.next_wakeup(now) - now).clamp(0.0, 1.0);
            let received = rx.recv_timeout(Duration::from_secs_f64(wait));
            let step = catch_unwind(AssertUnwindSafe(|| {
                match received {
                    Ok(sig) => {
                        self.on_signal(&sig, crate::now());
                        // Drain whatever else arrived in the same burst before capturing.
                        while let Ok(more) = rx.try_recv() {
                            self.on_signal(&more, crate::now());
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return false,
                }
                let now = crate::now();
                self.tick(now);
                if now - self.last_heartbeat >= 5.0 {
                    self.heartbeat(now);
                }
                true
            }));
            match step {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => {
                    self.count("panic");
                    self.log("panic in capture step; continuing");
                }
            }
        }
        self.shutdown(crate::now());
        self.heartbeat(crate::now());
    }

    // ---- capture ----

    fn redact(&self, s: &str) -> (String, i64) {
        if self.filter.config.redact_secrets {
            let (t, n) = self.redactor.redact(s);
            (t, n as i64)
        } else {
            (s.to_string(), 0)
        }
    }

    fn capture(&mut self, trigger: Trigger, trigger_at: f64, now: f64) {
        self.last_capture_at = now;
        let still_before = std::mem::take(&mut self.still_polls);
        if self.is_user_paused() {
            self.last_bundle = None;
            return self.pause("paused by user", trigger_at, trigger_at, None);
        }
        let Some(app) = self.reader.frontmost() else { return };
        if let Decision::Skip(why) = self.filter.decide_app(&app.bundle_id) {
            self.last_bundle = None;
            if self.paused_reason != Some(why) {
                // Bundle ids are metadata, never content; logging them makes skips diagnosable.
                self.log(&format!("skip app {} ({}) trigger={}", app.bundle_id, app.pid, trigger.as_str()));
            }
            // A screen that locks by itself does so minutes after the person left.
            let end = if LOCK_SCREENS.contains(&app.bundle_id.as_str()) { self.last_present(now).min(trigger_at) } else { trigger_at };
            return self.pause(why, trigger_at, end, None);
        }
        // Reading and watching need no input, so only a long silence means nobody is there. On a call
        // people listen for longer than that; an active microphone means present.
        let mut away = self.reader.idle_seconds() > self.settings.idle_seconds;
        if away && self.reader.in_call() {
            self.on_call_at = now;
            away = false;
        }
        if away {
            // Viewing ended with the last sign of the person; the event is logged now.
            self.pause("user idle", now, self.last_present(now), Some(&app));
            // A page that changes by itself (an answer being written) is still read, but is no visit.
            if trigger == Trigger::Poll {
                return;
            }
        }
        let mut limits = self.settings.limits();
        let slow = self.slow_window.clone().filter(|w| w.0 == app.bundle_id && w.3 < SLOW_REREADS);
        if slow.is_some() {
            limits.budget_ms *= 2.0;
        }
        let Some(read) = self.reader.read_window(&app, &limits) else {
            self.count("skip: no window");
            return;
        };
        let raw = SurfaceInfo {
            bundle_id: app.bundle_id.clone(),
            app_name: app.name.clone(),
            window_title: read.title.clone(),
            url: read.url.clone(),
            is_browser: is_browser(&app.bundle_id),
            is_private_window: read.is_private,
        };
        if let Decision::Skip(why) = self.filter.decide(&raw) {
            self.surface_by_pid.remove(&app.pid);
            return self.pause(why, trigger_at, trigger_at, Some(&app));
        }
        // A half-loaded page is a transient: wait for it to settle instead of storing a
        // fragment, but never longer than LOADING_WAIT (some pages never report done).
        if read.loading {
            if self.loading_since.is_none() {
                self.log(&format!("page loading in {}, waiting up to {LOADING_WAIT}s trigger={}", app.bundle_id, trigger.as_str()));
            }
            let since = *self.loading_since.get_or_insert(trigger_at);
            if now - since < LOADING_WAIT {
                self.count("skip: page loading");
                self.debouncer.push(trigger, now, LOADING_RETRY);
                return;
            }
        }
        self.loading_since = None;

        let mut redactions = 0;
        let mut surface = raw;
        let (title, n) = self.redact(&surface.window_title);
        surface.window_title = title;
        redactions += n;
        if let Some(u) = surface.url.take() {
            let (u, n) = if self.filter.config.redact_secrets { self.redactor.redact_url(&u) } else { (u, 0) };
            surface.url = Some(u);
            redactions += n as i64;
        }
        // A one-time code or PIN in the focused field stays out of the stored window text too.
        let secret_focus = read.focused.as_ref().and_then(|f| f.name.as_deref()).is_some_and(crate::privacy::is_secret_field_name);
        let (text, n) = self.redact(&clean_lines(if secret_focus { &read.lines_without_focused } else { &read.lines }));
        redactions += n;
        if text.is_empty() {
            self.count("skip: empty text");
            return;
        }
        // A re-read of a window whose walk ran out of time: keep whichever read got more.
        let chars = text.chars().count();
        if let Some((_, title, stored, tries)) = slow.as_ref().filter(|w| w.1 == read.title)
            && chars < *stored
        {
            self.count("skip: shorter re-read");
            self.slow_window = Some((app.bundle_id.clone(), title.clone(), *stored, tries + 1));
            return;
        }
        self.slow_window = match (read.timed_out, slow.filter(|w| w.1 == read.title)) {
            (true, Some((b, t, _, tries))) => Some((b, t, chars, tries + 1)),
            (true, None) => Some((app.bundle_id.clone(), read.title.clone(), chars, 0)),
            (false, _) => None,
        };
        let (hash_base, _) = self.redact(&clean_lines(&read.lines_without_focused));
        let focused_name = read.focused.as_ref().and_then(|f| f.name.as_deref()).map(|n| self.redact(n).0);
        // What is in message boxes: the lines not shown outside editable fields. A long text is a
        // document, whose lines also leave the screen by scrolling.
        let (shown, _) = self.redact(&clean_lines(&read.lines_static));
        let shown: std::collections::HashSet<&str> = shown.lines().map(str::trim).collect();
        let mut typed: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !shown.contains(l)).map(String::from).collect();
        if typed.iter().map(|l| l.chars().count()).sum::<usize>() > MESSAGE_MAX {
            typed.clear();
        }

        if self.last_bundle.as_deref() != Some(app.bundle_id.as_str()) {
            let from = self.last_bundle.replace(app.bundle_id.clone());
            self.event(trigger_at, "app_switch", Some(&app), None, None, None, json!({ "from": from, "to": app.bundle_id }));
        }

        let input = SnapshotInput {
            surface: surface.clone(),
            text,
            stable_hash: stable_hash(&hash_base),
            focused_role: read.focused.as_ref().map(|f| f.role.clone()),
            focused_name,
            focused_path: read.focused.as_ref().map(|f| f.path.clone()),
            trigger: trigger.as_str().to_string(),
            trigger_at,
            capture_ms: read.elapsed_ms,
            redactions,
            typed,
        };
        let r = match self.store.record_snapshot(&input, now) {
            Ok(r) => r,
            Err(e) => {
                self.count("store error");
                return self.log(&format!("store error: {e}"));
            }
        };
        if away {
            self.store.break_continuity();
        } else {
            self.paused_reason = None;
        }
        self.surface_by_pid.insert(app.pid, (r.surface_id, surface.clone()));
        self.shown.insert(app.bundle_id.clone(), (now, words(&read.lines_static.join("\n"))));
        let notice = read.lines_static.iter().any(|l| crate::edits::is_sent_notice(l));
        if notice && !self.notice_shown.insert(app.bundle_id.clone(), notice).unwrap_or(false) {
            self.notice_at.insert(app.bundle_id.clone(), now);
        } else if !notice {
            self.notice_shown.insert(app.bundle_id.clone(), false);
        }
        if !read.timed_out {
            self.take_back_unseen(r.surface_id, &app.bundle_id, now);
        }
        self.confirm_seen_sends(&app.bundle_id, now);

        if !away && self.current.as_ref().map(|c| c.surface_id) != Some(r.surface_id) {
            self.close_current(trigger_at);
            let detail = json!({ "title": surface.window_title, "url": surface.url });
            if let Some(event_id) = self.event(trigger_at, "surface_enter", Some(&app), Some(r.surface_id), None, None, detail) {
                self.current = Some(Current { surface_id: r.surface_id, event_id, entered_at: trigger_at });
            }
        }
        if r.is_new {
            let chars = input.text.chars().count();
            self.event(now, "snapshot", Some(&app), Some(r.surface_id), Some(r.snapshot_id), None,
                       json!({ "trigger": trigger.as_str(), "chars": chars }));
            self.count("snapshot new");
            self.log(&format!(
                "snapshot #{} new app={} trigger={} nodes={} chars={} walk={:.0}ms latency={:.0}ms{}{}",
                r.snapshot_id, app.bundle_id, trigger.as_str(), read.node_count, chars, read.elapsed_ms,
                (crate::now() - trigger_at) * 1000.0,
                if read.truncated { " truncated" } else { "" },
                if redactions > 0 { format!(" redactions={redactions}") } else { String::new() },
            ));
        } else {
            self.count(if r.text_changed { "snapshot text updated" } else { "snapshot seen again" });
            if trigger == Trigger::Poll && !r.text_changed {
                self.still_polls = still_before.saturating_add(1);
            }
        }
        // Fallback for apps that send no focus notifications.
        if let Some(f) = read.focused.as_ref()
            && self.filter.allows_field(&f.role, f.subrole.as_deref(), f.name.as_deref()) {
                let key = field_key(&surface, f);
                self.focus_event(&key, &app, r.surface_id, f, trigger_at);
            }
    }

    /// The last moment the person was known to be there: their last input, or a call.
    fn last_present(&self, now: f64) -> f64 {
        (now - self.reader.idle_seconds()).max(self.on_call_at)
    }

    fn pause(&mut self, reason: &'static str, at: f64, dwell_end: f64, app: Option<&AppInfo>) {
        self.store.break_continuity();
        if self.paused_reason.is_none()
            && let Err(e) = self.store.end_viewing(dwell_end)
        {
            self.log(&format!("store error: {e}"));
        }
        self.close_current(dwell_end);
        if self.paused_reason != Some(reason) {
            self.paused_reason = Some(reason);
            self.event(at, "paused", app, None, None, None, json!({ "reason": reason }));
            self.log(&format!("paused: {reason}"));
        }
        self.count(&format!("skip: {reason}"));
    }

    fn close_current(&mut self, at: f64) {
        if let Some(c) = self.current.take() {
            let dwell = (at - c.entered_at).max(0.0);
            if let Err(e) = self.store.close_dwell(c.event_id, c.surface_id, dwell) {
                self.log(&format!("store error: {e}"));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn event(&mut self, at: f64, kind: &str, app: Option<&AppInfo>, surface_id: Option<i64>, snapshot_id: Option<i64>,
             edit_id: Option<i64>, detail: Value) -> Option<i64> {
        let ev = NewEvent {
            at,
            kind: kind.to_string(),
            bundle_id: app.map(|a| a.bundle_id.clone()),
            app_name: app.map(|a| a.name.clone()),
            surface_id,
            snapshot_id,
            edit_id,
            detail,
        };
        match self.store.log_event(&ev) {
            Ok(id) => Some(id),
            Err(e) => {
                self.log(&format!("store error: {e}"));
                None
            }
        }
    }

    // ---- typing ----

    /// The focused text field of the frontmost app, if typing there may be recorded.
    fn allowed_field(&mut self, pid: Option<i32>) -> Option<(AppInfo, i64, SurfaceInfo, FocusInfo, String)> {
        let app = self.reader.frontmost()?;
        if pid.is_some_and(|p| p != app.pid) || crate::privacy::is_terminal(&app.bundle_id) {
            return None;
        }
        let (surface_id, surface) = self.surface_by_pid.get(&app.pid)?.clone();
        let field = self.reader.focused_field(&app)?;
        if !self.filter.allows_field(&field.focus.role, field.focus.subrole.as_deref(), field.focus.name.as_deref()) {
            return None;
        }
        let mut value = field.value;
        if value.chars().count() > self.settings.max_chars {
            value = value.chars().take(self.settings.max_chars).collect();
        }
        Some((app, surface_id, surface, field.focus, value))
    }

    fn field_signal(&mut self, pid: i32, now: f64, is_focus: bool) {
        if self.is_user_paused() {
            return;
        }
        let Some((app, surface_id, surface, focus, value)) = self.allowed_field(Some(pid)) else { return };
        let key = field_key(&surface, &focus);
        if is_focus {
            self.edits.focus(&key, &value, now);
            self.focus_event(&key, &app, surface_id, &focus, now);
        } else {
            self.focus_event(&key, &app, surface_id, &focus, now);
            self.note_value(&key, &value, &app, surface_id, &surface, &focus, now);
        }
        self.drain_edits();
    }

    /// Poll fallback for apps that send no value notifications.
    fn poll_field(&mut self, now: f64) {
        if self.is_user_paused() {
            return;
        }
        let Some((app, surface_id, surface, focus, value)) = self.allowed_field(None) else { return };
        let key = field_key(&surface, &focus);
        self.note_value(&key, &value, &app, surface_id, &surface, &focus, now);
        self.drain_edits();
    }

    fn focus_event(&mut self, key: &str, app: &AppInfo, surface_id: i64, focus: &FocusInfo, at: f64) {
        if self.last_focus_key.as_deref() == Some(key) {
            return;
        }
        self.last_focus_key = Some(key.to_string());
        let name = focus.name.as_deref().map(|n| self.redact(n).0);
        self.event(at, "text_focus", Some(app), Some(surface_id), None, None,
                   json!({ "role": focus.role, "name": name, "path": focus.path }));
    }

    #[allow(clippy::too_many_arguments)]
    fn note_value(&mut self, key: &str, value: &str, app: &AppInfo, surface_id: i64, surface: &SurfaceInfo,
                  focus: &FocusInfo, now: f64) {
        let Some(session) = self.edits.change(key, value, now) else { return };
        let is_new = !self.sessions.contains_key(&session.id);
        let shown_at_start = match self.sessions.get(&session.id) {
            Some(m) => m.shown_at_start.clone(),
            None => self.shown.get(&surface.bundle_id).map(|(_, t)| t.clone()).unwrap_or_default(),
        };
        self.sessions.insert(session.id.clone(), SessionMeta { surface: surface.clone(), surface_id, role: focus.role.clone(), shown_at_start });
        if let Some(edit_id) = self.store_edit(&session)
            && is_new {
                self.event(session.started_at, "typing_start", Some(app), Some(surface_id), None, Some(edit_id),
                           json!({ "role": focus.role }));
            }
    }

    fn store_edit(&mut self, s: &EditSession) -> Option<i64> {
        let meta = self.sessions.get(&s.id)?.clone();
        self.store_edit_with(s, &meta)
    }

    fn store_edit_with(&mut self, s: &EditSession, meta: &SessionMeta) -> Option<i64> {
        let (surface, role) = (meta.surface.clone(), meta.role.clone());
        let mut safe = s.clone();
        safe.before = self.redact(&s.before).0;
        safe.after = self.redact(&s.after).0;
        safe.deleted_fragments = s.deleted_fragments.iter().map(|f| self.redact(f).0).collect();
        safe.pasted = self.redact(&s.pasted).0;
        match self.store.record_edit(&safe, &surface, Some(&role)) {
            Ok(id) => Some(id),
            Err(e) => {
                self.log(&format!("edit store error: {e}"));
                None
            }
        }
    }

    /// Stores the final state of sessions the tracker closed and logs `typing_end`.
    fn drain_edits(&mut self) {
        for mut s in self.edits.drain_closed() {
            // An emptied box is not always a send. The hint Lens's own fill replaced never is; and in an
            // email body (Gmail closes the box on send) it counts only once the thread or the "Message
            // sent" notice shows it.
            if s.outcome == crate::edits::Outcome::Cleared && !crate::edits::is_search_field(&s.field_key)
                && let Some(meta) = self.sessions.get(&s.id)
            {
                if !is_message_box(&s, meta) {
                    s.outcome = crate::edits::Outcome::Blurred;
                    self.count("typing form field emptied");
                } else if self.fill_marks.as_ref().is_some_and(|m| m.replaced_hint(&meta.surface.bundle_id, s.updated_at, &s.after)) {
                    s.outcome = crate::edits::Outcome::Blurred;
                    s.after.clear();
                    self.count("typing hint replaced by fill");
                } else if crate::edits::is_gmail(&meta.surface.window_title, meta.surface.url.as_deref()) {
                    s.outcome = crate::edits::Outcome::Blurred;
                    self.count("typing clear held until seen");
                } else if self.store.sent_elsewhere_containing(&meta.surface.bundle_id, &s.field_key, &s.after, s.updated_at).unwrap_or(false) {
                    s.outcome = crate::edits::Outcome::Blurred;
                    self.count("typing half draft cleared after moving");
                }
            }
            // A box read again with text it already sent (from another tab's title, so another field
            // key) empties in one step with no typing of its own: a misread, not a second send.
            if s.outcome == crate::edits::Outcome::Cleared && s.before == s.after && s.edit_count <= 1
                && let Some(meta) = self.sessions.get(&s.id)
                && self.store.sent_recently(&meta.surface.bundle_id, &s.after, s.updated_at - 600.0, &s.id).unwrap_or(false)
            {
                let _ = self.store.drop_edit(&s.id);
                self.sessions.remove(&s.id);
                self.count("typing duplicate send dropped");
                continue;
            }
            // Sent from the box after an earlier go in it: the earlier go is part of this send, so it
            // must not become a second one when the conversation shows the text.
            if s.outcome == crate::edits::Outcome::Cleared {
                self.unconfirmed.retain(|(u, _)| !(u.field_key == s.field_key && u.started_at < s.started_at
                    && crate::edits::same_message(&u.after, &s.before, &s.after)));
            }
            let Some(edit_id) = self.store_edit(&s) else { continue };
            if s.outcome == crate::edits::Outcome::Cleared && !crate::edits::is_search_field(&s.field_key) {
                match self.store.supersede_sends(&s.field_key, &s.before, &s.after, s.updated_at, edit_id) {
                    Ok(n) if n > 0 => self.count("typing earlier send replaced"),
                    Ok(_) => {}
                    Err(e) => self.log(&format!("edit store error: {e}")),
                }
            }
            let Some(meta) = self.sessions.remove(&s.id) else { continue };
            let app = AppInfo { pid: 0, bundle_id: meta.surface.bundle_id.clone(), name: meta.surface.app_name.clone() };
            self.event(s.updated_at, "typing_end", Some(&app), Some(meta.surface_id), None, Some(edit_id),
                       json!({ "outcome": s.outcome.as_str(), "edits": s.edit_count, "chars": s.after.chars().count(),
                               "search": crate::edits::is_search_field(&s.field_key) }));
            self.count(&format!("typing {}", s.outcome.as_str()));
            if self.last_focus_key.as_deref() == Some(s.field_key.as_str()) && s.outcome != crate::edits::Outcome::Cleared {
                self.last_focus_key = None;
            }
            if s.outcome == crate::edits::Outcome::Cleared && s.mostly_inserted() && is_message_box(&s, &meta)
                && !shows_message(&meta.shown_at_start, &words(&s.after))
            {
                self.doubted.push((s, meta, edit_id));
                continue;
            }
            // No clear was seen (a replaced composer, a missed read): it may still show up as sent.
            if s.outcome != crate::edits::Outcome::Cleared && is_message_box(&s, &meta) && words(&s.after).split(' ').count() >= 3 {
                let bundle = meta.surface.bundle_id.clone();
                self.unconfirmed.push((s, meta));
                if let Some(&(at, _)) = self.shown.get(&bundle) {
                    self.confirm_seen_sends(&bundle, at);
                }
            }
        }
    }

    /// A written draft (a fill, another assistant's text, dictation) is as easily thrown away as sent,
    /// and both empty the box at once. When the same place, read again in full, does not show the text,
    /// it was not sent after all; it may still turn up later, like any other unconfirmed typing.
    fn take_back_unseen(&mut self, surface_id: i64, bundle: &str, now: f64) {
        let Some((_, shown)) = self.shown.get(bundle).cloned() else { return };
        for (mut s, meta, edit_id) in std::mem::take(&mut self.doubted) {
            let age = now - s.updated_at;
            if age > SEEN_SENT_WINDOW || (meta.surface.bundle_id == bundle && shows_message(&shown, &words(&s.after))) {
                continue;
            }
            if meta.surface_id != surface_id || age < SENT_SHOWS_S {
                self.doubted.push((s, meta, edit_id));
                continue;
            }
            match self.store.take_back_send(edit_id) {
                Ok(true) => {
                    self.count("typing draft discarded");
                    s.outcome = crate::edits::Outcome::Blurred;
                    self.unconfirmed.push((s, meta));
                }
                Ok(false) => {}
                Err(e) => self.log(&format!("edit store error: {e}")),
            }
        }
    }

    /// Typing that now shows up in the app's conversation (outside any editable field) was sent,
    /// unless the same text was already shown when typing began (a quote). Only reads taken after
    /// the typing stopped count, for up to SEEN_SENT_WINDOW.
    fn confirm_seen_sends(&mut self, bundle: &str, now: f64) {
        let Some((at, shown)) = self.shown.get(bundle).cloned() else { return };
        let notice_at = self.notice_at.get(bundle).copied();
        let pending = std::mem::take(&mut self.unconfirmed);
        // A message typed in several goes (the user left the box and came back) is one message: an
        // earlier go whose text a later go in the same field carries on is never a send of its own.
        let later: Vec<(String, f64, String, String)> = pending.iter().map(|(s, _)| (s.field_key.clone(), s.started_at, s.before.clone(), s.after.clone())).collect();
        for (mut s, meta) in pending {
            if now - s.updated_at > SEEN_SENT_WINDOW {
                continue;
            }
            if later.iter().any(|(k, t, before, after)| *k == s.field_key && *t > s.started_at && crate::edits::same_message(&s.after, before, after)) {
                continue;
            }
            let text = words(&s.after);
            let seen = meta.surface.bundle_id == bundle && at >= s.updated_at && shows_message(&shown, &text) && !shows_message(&meta.shown_at_start, &text);
            // Gmail closes a new email's window on send and says "Message sent" instead.
            let noticed = meta.surface.bundle_id == bundle
                && crate::edits::is_gmail(&meta.surface.window_title, meta.surface.url.as_deref())
                && notice_at.is_some_and(|t| t >= s.updated_at && t - s.updated_at <= 60.0);
            let seen = seen || noticed;
            if !seen {
                self.unconfirmed.push((s, meta));
                continue;
            }
            s.outcome = crate::edits::Outcome::Cleared;
            if let Some(edit_id) = self.store_edit_with(&s, &meta) {
                if let Err(e) = self.store.mark_sent(edit_id) {
                    self.log(&format!("edit store error: {e}"));
                }
                let app = AppInfo { pid: 0, bundle_id: meta.surface.bundle_id.clone(), name: meta.surface.app_name.clone() };
                self.event(now, "typing_sent_seen", Some(&app), Some(meta.surface_id), None, Some(edit_id),
                           json!({ "chars": s.after.chars().count() }));
                self.count("typing sent (seen in conversation)");
            }
        }
    }
}

/// Whether the words on screen hold a typed message: all of it, or for a long one its first
/// SHOWN_WORDS, since chats cut long messages short ("Show more").
fn shows_message(shown: &str, text: &str) -> bool {
    const SHOWN_WORDS: usize = 100;
    let opening = text.match_indices(' ').nth(SHOWN_WORDS - 1).map_or(text, |(i, _)| &text[..i]);
    shown.contains(opening)
}

/// Whether a typing session was in a box that takes messages or text, not a form field (an email, a
/// subject, a sign-in name) that empties when the form is done.
fn is_message_box(s: &EditSession, meta: &SessionMeta) -> bool {
    crate::edits::is_message_field(Some(&meta.role), s.field_key.rsplit('|').next())
}

/// Identifies one text field: app, window (minus unread counters), control path and name.
pub fn field_key(surface: &SurfaceInfo, f: &FocusInfo) -> String {
    format!("{}|{}|{}|{}", surface.bundle_id, normalize_title(&surface.window_title), f.path, f.name.as_deref().unwrap_or(""))
}
