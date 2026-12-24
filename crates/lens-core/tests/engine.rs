//! The capture pipeline end to end, against a fake platform reader.

use lens_core::config::AppConfig;
use lens_core::engine::Engine;
use lens_core::platform::{AppInfo, FieldRead, FocusInfo, Limits, Reader, Signal, SignalKind, WindowRead};
use lens_core::store::{HitKind, Store};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct Fake {
    app: Option<AppInfo>,
    window: Option<WindowRead>,
    field: Option<FieldRead>,
    idle: f64,
    mic: bool,
    budgets: Vec<f64>,
}

#[derive(Clone, Default)]
struct FakeReader(Rc<RefCell<Fake>>);

impl Reader for FakeReader {
    fn frontmost(&self) -> Option<AppInfo> {
        self.0.borrow().app.clone()
    }
    fn read_window(&self, _app: &AppInfo, limits: &Limits) -> Option<WindowRead> {
        self.0.borrow_mut().budgets.push(limits.budget_ms);
        self.0.borrow().window.clone()
    }
    fn focused_field(&self, _app: &AppInfo) -> Option<FieldRead> {
        self.0.borrow().field.clone()
    }
    fn idle_seconds(&self) -> f64 {
        self.0.borrow().idle
    }
    fn in_call(&self) -> bool {
        self.0.borrow().mic
    }
}

fn app(pid: i32, bundle: &str, name: &str) -> AppInfo {
    AppInfo { pid, bundle_id: bundle.into(), name: name.into() }
}
fn safari() -> AppInfo {
    app(1, "com.apple.Safari", "Safari")
}
fn notes() -> AppInfo {
    app(2, "com.apple.Notes", "Notes")
}
fn window(title: &str, url: Option<&str>, lines: &[&str]) -> WindowRead {
    let lines: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    WindowRead { title: title.into(), url: url.map(Into::into), lines_without_focused: lines.clone(), lines_static: lines.clone(), lines, ..Default::default() }
}
fn composer() -> FocusInfo {
    FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Message".into()), path: "AXWindow > AXGroup > AXTextArea".into() }
}

fn setup() -> (tempfile::TempDir, FakeReader, Engine<FakeReader>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("lens.db")).unwrap();
    let reader = FakeReader::default();
    let engine = Engine::new(reader.clone(), store, AppConfig::default());
    (dir, reader, engine)
}

fn sig(kind: SignalKind, pid: i32, at: f64) -> Signal {
    Signal { kind, pid, at }
}

fn kinds(e: &Engine<FakeReader>) -> Vec<String> {
    e.store().events(0.0, f64::MAX, 1000).unwrap().into_iter().map(|e| e.kind).collect()
}

#[test]
fn app_switch_records_snapshot_events_and_dwell() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Pricing - Acme", Some("https://acme.com/pricing"), &["Acme pricing", "Pilot 5k"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 100.0), 100.0);
    assert!(e.next_wakeup(100.0) <= 100.15 + 1e-9);
    e.tick(100.1);
    assert_eq!(e.store().status().unwrap().snapshot_count, 0, "debounce not elapsed yet");
    e.tick(100.2);
    assert_eq!(e.store().status().unwrap().snapshot_count, 1);

    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().window = Some(window("Q1 plan", None, &["Call Anna Monday"]));
    e.on_signal(&sig(SignalKind::AppActivated, 2, 105.0), 105.0);
    e.tick(105.2);

    assert_eq!(kinds(&e), ["app_switch", "surface_enter", "snapshot", "app_switch", "surface_enter", "snapshot"]);
    let evs = e.store().events(0.0, f64::MAX, 100).unwrap();
    assert_eq!(evs[1].dwell_s, Some(5.0));
    assert_eq!(evs[1].url.as_deref(), Some("https://acme.com/pricing"));
    assert_eq!(evs[4].dwell_s, None);
    assert_eq!(e.store().recent(0.0, 10).unwrap()[1].trigger, "app_switch");
    assert_eq!(e.store().search("pilot", 10).unwrap().len(), 1);
    assert_eq!(e.store().search("Anna", 10).unwrap().len(), 1);
    let dwell = e.store().dwell_by_surface(0.0).unwrap();
    assert!(dwell.iter().any(|d| d.window_title == "Pricing - Acme" && d.seconds == 5.0));
}

#[test]
fn denied_app_pauses_without_naming_it_or_storing_text() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Docs", Some("https://docs.example.com"), &["Some docs"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 10.0), 10.0);
    e.tick(10.2);
    r.0.borrow_mut().app = Some(app(3, "com.1password.1password", "1Password"));
    r.0.borrow_mut().window = Some(window("Vault", None, &["secret vault entry"]));
    e.on_signal(&sig(SignalKind::AppActivated, 3, 20.0), 20.0);
    e.tick(20.2);

    assert!(e.store().search("vault", 10).unwrap().is_empty());
    let evs = e.store().events(0.0, f64::MAX, 100).unwrap();
    let last = evs.last().unwrap();
    assert_eq!(last.kind, "paused");
    assert_eq!(last.bundle_id, None);
    assert_eq!(last.detail["reason"], "app denied");
    assert_eq!(evs.iter().find(|x| x.kind == "surface_enter").unwrap().dwell_s, Some(10.0));
}

#[test]
fn typing_is_tracked_as_edits_with_events_in_order() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().window = Some(window("Anna", None, &["Anna: can you send the deck?"]));
    e.on_signal(&sig(SignalKind::AppActivated, 2, 100.0), 100.0);
    e.tick(100.2);

    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: String::new() });
    e.on_signal(&sig(SignalKind::FocusChanged, 2, 110.0), 110.0);
    for (at, v) in [(111.0, "See you"), (112.0, "See you Monday, we can do 30% off"), (112.5, "See you Monday"), (113.0, "")] {
        r.0.borrow_mut().field.as_mut().unwrap().value = v.into();
        e.on_signal(&sig(SignalKind::ValueChanged, 2, at), at);
    }
    e.tick(113.5);

    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!((edits[0].after.as_str(), edits[0].outcome.as_str()), ("See you Monday", "cleared"));
    assert_eq!(edits[0].deleted_fragments, vec![", we can do 30% off".to_string()]);

    let evs = e.store().events(0.0, f64::MAX, 100).unwrap();
    let end = evs.iter().find(|x| x.kind == "typing_end").expect("typing_end");
    assert_eq!(end.detail["outcome"], "cleared");
    let before: Vec<String> = e.store().events_before(end.id, 120.0).unwrap().into_iter().map(|x| x.kind).collect();
    assert!(before.ends_with(&["text_focus".to_string(), "typing_start".to_string()]), "{before:?}");
    let hits = e.store().search("Monday", 10).unwrap();
    assert!(hits.iter().any(|h| h.kind == HitKind::Edit));
}

#[test]
fn poll_fallback_captures_without_events_and_dedupes() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("A", Some("https://a.com"), &["first"]));
    e.tick(100.0);
    e.tick(101.5);
    e.tick(103.0);
    let rows = e.store().recent(0.0, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].trigger.as_str(), rows[0].duration, rows[0].sightings), ("poll", 3.0, 1));
    assert_eq!(kinds(&e), ["app_switch", "surface_enter", "snapshot"]);

    r.0.borrow_mut().window = Some(window("A", Some("https://a.com"), &["second"]));
    e.tick(103.5);
    assert_eq!(e.store().status().unwrap().snapshot_count, 1, "poll interval not elapsed");
    e.tick(104.6);
    assert_eq!(e.store().status().unwrap().snapshot_count, 2);
}

#[test]
fn idle_user_pauses_polling_once() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("A", Some("https://a.com"), &["first"]));
    e.tick(100.0);
    r.0.borrow_mut().idle = 700.0;
    r.0.borrow_mut().window = Some(window("A", Some("https://a.com"), &["changed while away"]));
    e.tick(102.0);
    e.tick(104.0);
    assert_eq!(e.store().status().unwrap().snapshot_count, 1);
    assert_eq!(kinds(&e).iter().filter(|k| *k == "paused").count(), 1);
}

/// Seconds in front, visit by visit.
fn visits(e: &Engine<FakeReader>) -> Vec<Option<f64>> {
    e.store().events(0.0, f64::MAX, 1000).unwrap().into_iter().filter(|e| e.kind == "surface_enter").map(|e| e.dwell_s).collect()
}

/// A page read or watched from `from` to `to` with nobody touching the Mac; its text grows all along.
fn watch(r: &FakeReader, e: &mut Engine<FakeReader>, from: f64, to: f64) {
    r.0.borrow_mut().app = Some(safari());
    let mut t = from;
    while t <= to {
        r.0.borrow_mut().idle = t - from;
        r.0.borrow_mut().window = Some(window("Chat", Some("https://a.com/chat"), &["a question about visas", &format!("line {t} of the answer")]));
        e.tick(t);
        t += 2.0;
    }
}

#[test]
fn reading_for_minutes_without_touching_anything_is_still_captured_and_counted() {
    let (_d, r, mut e) = setup();
    watch(&r, &mut e, 100.0, 500.0);
    assert_eq!(kinds(&e).iter().filter(|k| *k == "paused").count(), 0);
    assert!(!e.store().search("line 480", 10).unwrap().is_empty(), "text that came up while reading is kept");
    r.0.borrow_mut().idle = 0.0;
    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().window = Some(window("Plan", None, &["back at work"]));
    e.on_signal(&sig(SignalKind::AppActivated, 2, 502.0), 502.0);
    e.tick(503.0);
    assert_eq!(visits(&e)[0], Some(402.0));
}

#[test]
fn a_page_that_changes_by_itself_does_not_bring_an_absent_person_back() {
    let (_d, r, mut e) = setup();
    watch(&r, &mut e, 100.0, 110.0);
    for i in 0..5 {
        let at = 800.0 + f64::from(i) * 10.0;
        r.0.borrow_mut().idle = at - 104.0;
        r.0.borrow_mut().window = Some(window("Chat", Some("https://a.com/chat"), &["a question about visas", &format!("written while away {i}")]));
        e.on_signal(&sig(SignalKind::TitleChanged, 1, at), at);
        e.tick(at + 0.5);
        e.tick(at + 4.0);
    }
    assert_eq!(kinds(&e).iter().filter(|k| *k == "paused").count(), 1);
    assert_eq!(visits(&e).len(), 1, "no visits of nobody");
    assert!(visits(&e)[0].unwrap() < 10.0, "{:?}", visits(&e));
    assert!(!e.store().search("written while away", 10).unwrap().is_empty(), "the text itself is kept");
    // The person comes back to the same page.
    r.0.borrow_mut().idle = 0.0;
    e.tick(900.0);
    assert_eq!(visits(&e).len(), 2);
}

#[test]
fn the_wait_before_the_screen_locks_by_itself_is_not_viewing_time() {
    let lock = |idle_at_lock: f64| {
        let (_d, r, mut e) = setup();
        r.0.borrow_mut().app = Some(safari());
        r.0.borrow_mut().window = Some(window("Docs", Some("https://docs.example.com"), &["A page someone is reading"]));
        let mut t = 100.0;
        while t <= 500.0 {
            r.0.borrow_mut().idle = f64::clamp(t - 200.0, 0.0, idle_at_lock);
            e.tick(t);
            t += 1.0;
        }
        r.0.borrow_mut().app = Some(app(8, "com.apple.loginwindow", "loginwindow"));
        e.on_signal(&sig(SignalKind::AppActivated, 8, 500.0), 500.0);
        e.tick(501.0);
        (visits(&e)[0].unwrap(), e.store().recent(0.0, 10).unwrap()[0].duration)
    };
    let (visit, page) = lock(300.0);
    assert!((99.0..=102.0).contains(&visit) && (90.0..=102.0).contains(&page), "left at 200, locked at 500: {visit} {page}");
    let (visit, page) = lock(0.0);
    assert!(visit >= 399.0 && page >= 390.0, "locked by hand: {visit} {page}");
}

#[test]
fn a_call_listened_to_in_silence_keeps_its_time_after_it_ends() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().mic = true;
    watch(&r, &mut e, 100.0, 1500.0);
    r.0.borrow_mut().mic = false;
    r.0.borrow_mut().idle = 1402.0;
    e.tick(1502.0);
    assert!(visits(&e)[0].unwrap() >= 1390.0, "{:?}", visits(&e));
}

#[test]
fn a_call_is_not_idle_even_without_keyboard_or_mouse() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Meet - Weekly sync", Some("https://meet.google.com/abc"), &["Anna is presenting"]));
    e.tick(100.0);
    // Over ten minutes listening on a call: no input, but the microphone is in use.
    r.0.borrow_mut().idle = 700.0;
    r.0.borrow_mut().mic = true;
    r.0.borrow_mut().window = Some(window("Meet - Weekly sync", Some("https://meet.google.com/abc"), &["Slide 4: pricing"]));
    e.tick(102.0);
    assert_eq!(e.store().status().unwrap().snapshot_count, 2, "keeps capturing during the call");
    assert_eq!(kinds(&e).iter().filter(|k| *k == "paused").count(), 0);
}

#[test]
fn default_config_captures_any_app_except_denied_ones() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(app(7, "ru.keepcoder.Telegram", "Telegram"));
    r.0.borrow_mut().window = Some(window("Anna", None, &["see you at 3"]));
    e.tick(100.0);
    assert_eq!(e.store().search("see you", 10).unwrap().len(), 1, "apps are not limited to a short list");
    // The lock screen and password prompts are never read.
    for (pid, bundle) in [(8, "com.apple.loginwindow"), (9, "com.apple.SecurityAgent")] {
        r.0.borrow_mut().app = Some(app(pid, bundle, "system"));
        r.0.borrow_mut().window = Some(window("Password", None, &["hunter2"]));
        e.on_signal(&sig(SignalKind::AppActivated, pid, 110.0 + pid as f64), 110.0 + pid as f64);
        e.tick(110.5 + pid as f64);
    }
    assert!(e.store().search("hunter2", 10).unwrap().is_empty());
}

#[test]
fn a_page_still_loading_is_not_stored_until_it_settles() {
    let (_d, r, mut e) = setup();
    let mut w = window("Loading…", Some("https://a.com"), &["half"]);
    w.loading = true;
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(w);
    e.on_signal(&sig(SignalKind::TitleChanged, 1, 100.0), 100.0);
    e.tick(100.2);
    assert_eq!(e.store().status().unwrap().snapshot_count, 0, "no half-loaded page stored");
    // Loaded 0.3 s later: the retry stores the finished page once.
    r.0.borrow_mut().window = Some(window("Pricing", Some("https://a.com/pricing"), &["Team: 15 EUR per seat"]));
    e.tick(100.7);
    assert_eq!(e.store().status().unwrap().snapshot_count, 1);
    assert_eq!(e.store().search("seat", 10).unwrap().len(), 1);
}

#[test]
fn a_page_that_never_finishes_loading_is_stored_after_three_seconds() {
    let (_d, r, mut e) = setup();
    let mut w = window("Live feed", Some("https://feed.example"), &["streaming update"]);
    w.loading = true;
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(w);
    e.on_signal(&sig(SignalKind::LoadComplete, 1, 100.0), 100.0);
    let mut t = 100.2;
    while t < 104.0 {
        e.tick(t);
        t += 0.2;
    }
    assert_eq!(e.store().status().unwrap().snapshot_count, 1, "stored once the wait runs out");
}

#[test]
fn secrets_are_redacted_and_private_windows_skipped() {
    let (_d, r, mut e) = setup();
    let key = ["sk-", "proj-", &"aB3x".repeat(12)].concat();
    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().window = Some(window("Keys", None, &[&format!("OPENAI_API_KEY {key}")]));
    e.tick(100.0);
    let text = &e.store().recent(0.0, 10).unwrap()[0].text;
    assert!(!text.contains(&key) && text.contains("[REDACTED:openai_key]"));

    let mut w = window("Private page", Some("https://x.com"), &["private stuff"]);
    w.is_private = true;
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(w);
    e.on_signal(&sig(SignalKind::AppActivated, 1, 110.0), 110.0);
    e.tick(110.2);
    assert!(e.store().search("private stuff", 10).unwrap().is_empty());
    assert_eq!(e.store().events(0.0, f64::MAX, 100).unwrap().last().unwrap().detail["reason"], "private window");
}

#[test]
fn password_fields_are_never_recorded() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Login", Some("https://a.com/login"), &["Sign in"]));
    e.tick(100.0);
    let secure = FocusInfo { role: "AXTextField".into(), subrole: Some("AXSecureTextField".into()), name: Some("Password".into()), path: "AXWindow > AXTextField".into() };
    r.0.borrow_mut().field = Some(FieldRead { focus: secure, value: String::new() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 101.0), 101.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "hunter2".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 102.0), 102.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "hunter22".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 103.0), 103.0);
    e.tick(104.0);
    assert!(e.store().recent_edits(0.0, 10).unwrap().is_empty());
    assert!(!kinds(&e).contains(&"text_focus".to_string()));
}

#[test]
fn user_pause_stops_capture_and_typing_until_resumed() {
    let (_d, r, mut e) = setup();
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    e.set_pause_flag(flag.clone());
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Private stuff", None, &["do not record this"]));
    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "secret draft".into() });
    e.on_signal(&sig(SignalKind::AppActivated, 1, 10.0), 10.0);
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 10.1), 10.1);
    e.tick(11.5);
    e.tick(13.0);
    assert!(e.store().search("record", 10).unwrap().is_empty());
    assert_eq!(e.store().status().unwrap().edit_count, 0);
    let paused: Vec<_> = e.store().events(0.0, f64::MAX, 100).unwrap().into_iter().filter(|x| x.kind == "paused").collect();
    assert_eq!(paused.len(), 1, "logged once, not on every tick");
    assert_eq!(paused[0].detail["reason"], "paused by user");

    flag.store(false, std::sync::atomic::Ordering::Relaxed);
    e.on_signal(&sig(SignalKind::AppActivated, 1, 20.0), 20.0);
    e.tick(20.2);
    assert_eq!(e.store().search("record", 10).unwrap().len(), 1, "captures again after resume");
}

#[test]
fn a_message_sent_from_an_electron_composer_is_stored_as_sent() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(app(4, "com.anthropic.claudefordesktop", "Claude"));
    r.0.borrow_mut().window = Some(window("Claude", None, &["How can I help?"]));
    e.on_signal(&sig(SignalKind::AppActivated, 4, 100.0), 100.0);
    e.tick(100.2);

    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 4, 110.0), 110.0);
    for (at, v) in [(111.0, "whats going"), (112.0, "whats going pelase fix"), (113.0, "\n")] {
        r.0.borrow_mut().field.as_mut().unwrap().value = v.into();
        e.on_signal(&sig(SignalKind::ValueChanged, 4, at), at);
    }
    // The emptied composer sits there afterwards; polling it must not disturb the result.
    e.tick(120.0);
    e.tick(160.0);

    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!((edits[0].after.as_str(), edits[0].outcome.as_str()), ("whats going pelase fix", "cleared"));
    let evs = e.store().events(0.0, f64::MAX, 100).unwrap();
    let ends: Vec<_> = evs.iter().filter(|x| x.kind == "typing_end").collect();
    assert_eq!(ends.len(), 1);
    assert_eq!((ends[0].detail["outcome"].as_str(), ends[0].detail["chars"].as_i64()), (Some("cleared"), Some(22)));
}

fn chatgpt() -> AppInfo {
    app(5, "com.openai.chat", "ChatGPT")
}
/// A chat window: `history` is shown as static text, `draft` sits in the editable composer.
fn chat(history: &[&str], draft: &str) -> WindowRead {
    let mut w = window("ChatGPT", Some("app://-/index.html"), history);
    if !draft.is_empty() {
        w.lines.push(draft.into());
        w.lines_without_focused.push(draft.into());
    }
    w
}
fn type_into(e: &mut Engine<FakeReader>, r: &FakeReader, focus: FocusInfo, values: &[(f64, &str)]) {
    r.0.borrow_mut().field = Some(FieldRead { focus, value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, values[0].0 - 1.0), values[0].0 - 1.0);
    for (at, v) in values {
        r.0.borrow_mut().field.as_mut().unwrap().value = v.to_string();
        e.on_signal(&sig(SignalKind::ValueChanged, 5, *at), *at);
    }
}
fn new_chat_composer() -> FocusInfo {
    FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Ask ChatGPT".into()), path: "AXWindow > AXGroup > AXGroup > AXTextArea".into() }
}

#[test]
fn a_message_that_shows_up_in_the_chat_after_its_composer_was_replaced_counts_as_sent() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["What can I help with?"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "summarise the board"), (112.0, "summarise the board notes for Monday")]);
    // The new chat swaps in another composer; the old one never reads empty.
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 113.0), 113.0);
    assert_eq!(e.store().recent_edits(0.0, 10).unwrap()[0].outcome, "blurred", "not sent until it is seen");
    r.0.borrow_mut().window = Some(chat(&["summarise the board notes for Monday", "Here is a summary of the board notes"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 115.0), 115.0);
    e.tick(115.2);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert_eq!((edits[0].after.as_str(), edits[0].outcome.as_str()), ("summarise the board notes for Monday", "cleared"));
    let ends: Vec<_> = e.store().events(0.0, f64::MAX, 100).unwrap().into_iter().filter(|x| x.kind == "typing_end").collect();
    assert_eq!(ends.last().unwrap().detail["outcome"], "cleared", "the typing_end event says sent too, for counts and anchors");
}

#[test]
fn a_draft_left_in_the_composer_is_not_a_send() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["What can I help with?"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "draft about the venue"), (112.0, "draft about the venue budget for January")]);
    // Away and back: the draft is visible in the window, but only inside the editable composer.
    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().field = None;
    r.0.borrow_mut().window = Some(window("Notes", None, &["shopping list"]));
    e.on_signal(&sig(SignalKind::AppActivated, 2, 120.0), 120.0);
    e.tick(120.2);
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["What can I help with?"], "draft about the venue budget for January"));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 130.0), 130.0);
    e.tick(130.2);
    e.tick(400.0);
    assert_ne!(e.store().recent_edits(0.0, 10).unwrap()[0].outcome, "cleared");
}

#[test]
fn text_already_in_the_chat_before_typing_is_not_proof_of_a_send() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["the venue budget is 20500 PLN in total"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    // Quoting a line from the chat into the composer, then leaving it.
    type_into(&mut e, &r, composer(), &[(111.0, "the venue budget"), (112.0, "the venue budget is 20500 PLN in total")]);
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 113.0), 113.0);
    e.on_signal(&sig(SignalKind::AppActivated, 5, 115.0), 115.0);
    e.tick(115.2);
    assert_eq!(e.store().recent_edits(0.0, 10).unwrap()[0].outcome, "blurred");
}

#[test]
fn an_email_reply_typed_in_several_goes_counts_once_when_the_thread_shows_it() {
    // Gmail: the reply box closes on send instead of emptying, and the user left it twice while writing.
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["Ryan: here is my booking link"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "Great, I booked"), (112.0, "Great, I booked a slot on the 17th")]);
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 113.0), 113.0);
    // Back to the reply box, which still holds the first part.
    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "Great, I booked a slot on the 17th".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 120.0), 120.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "Great, I booked a slot on the 17th at 5 pm. Speak soon".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 121.0), 121.0);
    // Send: the box goes away and the thread shows the message.
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 123.0), 123.0);
    r.0.borrow_mut().window = Some(chat(&["Ryan: here is my booking link", "Great, I booked a slot on the 17th at 5 pm. Speak soon", "Message sent"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 125.0), 125.0);
    e.tick(125.2);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    let sent: Vec<&str> = edits.iter().filter(|x| x.outcome == "cleared").map(|x| x.after.as_str()).collect();
    assert_eq!(sent, vec!["Great, I booked a slot on the 17th at 5 pm. Speak soon"], "one send, not one per go: {edits:?}");
}

#[test]
fn a_message_left_and_then_sent_from_the_box_counts_once() {
    // Typed, left unsent for a moment, then sent from the same box: the box empties on send and the
    // chat shows the message. The earlier go must not count as a second send when the chat shows it.
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["What can I help with?"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "check how the"), (112.0, "check how the capture looks today")]);
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 113.0), 113.0);
    // Back: the box still holds the text, and Return empties it.
    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "check how the capture looks today".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 150.0), 150.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 151.0), 151.0);
    r.0.borrow_mut().window = Some(chat(&["What can I help with?", "check how the capture looks today"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 152.0), 152.0);
    e.tick(152.2);
    e.tick(160.0);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    let sent: Vec<f64> = edits.iter().filter(|x| x.outcome == "cleared").map(|x| x.started_at).collect();
    assert_eq!(sent.len(), 1, "one send, not two: {edits:?}");
    assert!(sent[0] >= 150.0, "the send is the go that emptied the box: {edits:?}");
    let seen = e.store().events(0.0, f64::MAX, 100).unwrap().into_iter().filter(|x| x.kind == "typing_sent_seen").count();
    assert_eq!(seen, 0);
}

/// A fill pastes `draft` into an empty composer, then the box is emptied at `clear_at`.
fn fill_then_clear(e: &mut Engine<FakeReader>, r: &FakeReader, marks: &std::sync::Arc<lens_core::fill::FillMarks>, draft: &str, clear_at: f64) {
    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 110.0), 110.0);
    marks.start("com.openai.chat", 110.5, "");
    r.0.borrow_mut().field.as_mut().unwrap().value = draft.into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 112.0), 112.0);
    marks.end("com.openai.chat", 112.1, draft);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, clear_at), clear_at);
}

#[test]
fn the_hint_a_fill_replaces_is_not_a_send() {
    let (_d, r, mut e) = setup();
    let marks = std::sync::Arc::new(lens_core::fill::FillMarks::default());
    e.set_fill_marks(marks.clone());
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["Ryan: see you at 5"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "tell him about"), (112.0, "tell him about the slides")]);
    // The fill replaces the hint: the box empties, then holds the draft, which stays unsent.
    marks.start("com.openai.chat", 113.0, "tell him about the slides");
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 114.0), 114.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "Hi Ryan, I prepared the slides for our call".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 114.1), 114.1);
    marks.end("com.openai.chat", 114.2, "Hi Ryan, I prepared the slides for our call");
    e.on_signal(&sig(SignalKind::AppActivated, 5, 118.0), 118.0);
    e.tick(118.2);
    e.tick(400.0);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert!(edits.iter().all(|x| x.outcome != "cleared"), "neither the hint nor the unsent draft is a send: {edits:?}");
}

#[test]
fn a_fill_draft_sent_from_the_box_counts_once_the_chat_shows_it() {
    let (_d, r, mut e) = setup();
    let marks = std::sync::Arc::new(lens_core::fill::FillMarks::default());
    e.set_fill_marks(marks.clone());
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["Ryan: see you at 5"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    fill_then_clear(&mut e, &r, &marks, "Thanks, Ryan. Talk to you later today!", 115.0);
    r.0.borrow_mut().window = Some(chat(&["Ryan: see you at 5", "Thanks, Ryan. Talk to you later today!"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 116.0), 116.0);
    e.tick(116.2);
    let sent: Vec<String> = e.store().recent_edits(0.0, 10).unwrap().into_iter().filter(|x| x.outcome == "cleared").map(|x| x.after).collect();
    assert_eq!(sent, vec!["Thanks, Ryan. Talk to you later today!".to_string()]);
}

#[test]
fn an_emptied_email_body_is_not_a_send_without_gmail_confirming() {
    // Gmail closes the reply box on send; a body emptied while the box stays was deleted.
    let (_d, r, mut e) = setup();
    let body = FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Message Body".into()), path: "AXWebArea > AXGroup > AXTextArea".into() };
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(gmail_window(&["Ryan Anderson", "Talk later today"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 100.0), 100.0);
    e.tick(100.2);
    r.0.borrow_mut().field = Some(FieldRead { focus: body, value: "".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 101.0), 101.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "tell him about the slides".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 105.0), 105.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 106.0), 106.0);
    e.on_signal(&sig(SignalKind::AppActivated, 1, 108.0), 108.0);
    e.tick(108.2);
    e.tick(400.0);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert!(edits.iter().all(|x| x.outcome != "cleared"), "{edits:?}");
}

#[test]
fn a_one_time_code_is_kept_out_of_typing_and_window_text() {
    let (_d, r, mut e) = setup();
    let code_field = FocusInfo { role: "AXTextField".into(), subrole: None, name: Some("Kod SMS z 15.12.2026".into()), path: "AXWindow > AXWebArea > AXTextField".into() };
    r.0.borrow_mut().app = Some(safari());
    let mut w = window("Bank - potwierdzenie", Some("https://bank.example/confirm"), &["Potwierdź przelew", "Kod SMS z 15.12.2026"]);
    w.lines.push("81026622".into());
    w.focused = Some(code_field.clone());
    r.0.borrow_mut().window = Some(w);
    r.0.borrow_mut().field = Some(FieldRead { focus: code_field, value: "".into() });
    e.on_signal(&sig(SignalKind::AppActivated, 1, 100.0), 100.0);
    e.tick(100.2);
    r.0.borrow_mut().field.as_mut().unwrap().value = "81026622".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 101.0), 101.0);
    e.on_signal(&sig(SignalKind::AppActivated, 1, 140.0), 140.0);
    e.tick(140.2);
    assert!(e.store().recent_edits(0.0, 10).unwrap().is_empty(), "no typing recorded in a code field");
    assert!(e.store().search("81026622", 10).unwrap().is_empty(), "the code is not in the window text");
    assert_eq!(e.store().search("przelew", 10).unwrap().len(), 1, "the rest of the page is");
}

fn gmail_window(lines: &[&str]) -> WindowRead {
    window("Inbox (12) - me@gmail.com - Gmail", Some("https://mail.google.com/mail/u/0/#inbox"), lines)
}

#[test]
fn a_new_email_counts_as_sent_when_gmail_says_message_sent() {
    let (_d, r, mut e) = setup();
    let body = FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Message Body".into()), path: "AXWebArea > AXGroup > AXTextArea".into() };
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(gmail_window(&["Inbox", "New Message"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 100.0), 100.0);
    e.tick(100.2);
    r.0.borrow_mut().field = Some(FieldRead { focus: body.clone(), value: "".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 101.0), 101.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "Hi Anna, the contract is attached, see you Monday".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 105.0), 105.0);
    // Send: the compose window closes and the inbox shows the notice.
    r.0.borrow_mut().field = Some(FieldRead { focus: FocusInfo { role: "AXTextField".into(), subrole: None, name: Some("Search mail".into()), path: "AXWebArea > AXTextField".into() }, value: "".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 107.0), 107.0);
    r.0.borrow_mut().window = Some(gmail_window(&["Inbox", "Message sent", "Undo", "View message"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 108.0), 108.0);
    e.tick(108.2);
    let edits = e.store().recent_edits(0.0, 10).unwrap();
    assert_eq!(edits.iter().find(|x| x.after.starts_with("Hi Anna")).unwrap().outcome, "cleared");
}

#[test]
fn a_message_sent_notice_does_not_send_a_draft_in_another_app() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["What can I help with?"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "draft about the venue budget")]);
    r.0.borrow_mut().field = Some(FieldRead { focus: new_chat_composer(), value: "\n".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 113.0), 113.0);
    // A chat that merely contains the words "Message sent" on a line of its own.
    r.0.borrow_mut().window = Some(chat(&["What can I help with?", "Message sent"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 115.0), 115.0);
    e.tick(115.2);
    assert_ne!(e.store().recent_edits(0.0, 10).unwrap()[0].outcome, "cleared");
}

#[test]
fn the_same_sent_text_read_again_in_another_field_is_not_a_second_send() {
    let (_d, r, mut e) = setup();
    let meet = FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Send a message".into()), path: "AXWebArea > AXGroup > AXTextArea".into() };
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Meet - Board", Some("https://meet.google.com/abc"), &["Board"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 100.0), 100.0);
    e.tick(100.2);
    r.0.borrow_mut().field = Some(FieldRead { focus: meet.clone(), value: "".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 101.0), 101.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "Stanislaw, websites fix".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 103.0), 103.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 104.0), 104.0);
    // Another tab's title now, but the same box still read with the old text, then empty.
    r.0.borrow_mut().window = Some(window("Board Meeting - Claude", Some("https://claude.ai/chat/1"), &["Board"]));
    e.on_signal(&sig(SignalKind::AppActivated, 1, 110.0), 110.0);
    e.tick(110.2);
    r.0.borrow_mut().field = Some(FieldRead { focus: meet, value: "Stanislaw, websites fix".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 1, 111.0), 111.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 1, 112.0), 112.0);
    e.on_signal(&sig(SignalKind::AppActivated, 1, 150.0), 150.0);
    e.tick(150.2);
    let sent: Vec<String> = e.store().recent_edits(0.0, 10).unwrap().into_iter().filter(|x| x.outcome == "cleared").map(|x| x.window_title).collect();
    assert_eq!(sent, vec!["Meet - Board".to_string()], "one send, in the window it was typed in");
}

#[test]
fn a_walk_cut_by_the_time_budget_is_read_again_with_more_time() {
    let (_d, r, mut e) = setup();
    let mut w = window("Long doc", Some("https://docs.example/d"), &["Introduction part"]);
    w.timed_out = true;
    w.truncated = true;
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(w);
    e.on_signal(&sig(SignalKind::TitleChanged, 1, 100.0), 100.0);
    e.tick(100.2);
    // The next read of the same window gets twice the time and finds the rest.
    r.0.borrow_mut().window = Some(window("Long doc", Some("https://docs.example/d"), &["Introduction part", "Conclusion with the budget numbers"]));
    e.tick(101.8);
    e.tick(103.4);
    let b = r.0.borrow().budgets.clone();
    assert_eq!(b.len(), 3, "{b:?}");
    assert!((b[1] - 2.0 * b[0]).abs() < 1e-9 && (b[2] - b[0]).abs() < 1e-9, "{b:?}");
    assert_eq!(e.store().search("conclusion budget", 10).unwrap().len(), 1);
}

#[test]
fn a_re_read_that_comes_back_shorter_does_not_replace_the_longer_one() {
    let (_d, r, mut e) = setup();
    let mut w = window("Long doc", Some("https://docs.example/d"), &["Introduction part", "Middle section text"]);
    w.timed_out = true;
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(w);
    e.on_signal(&sig(SignalKind::TitleChanged, 1, 100.0), 100.0);
    e.tick(100.2);
    let mut short = window("Long doc", Some("https://docs.example/d"), &["Intro"]);
    short.timed_out = true;
    r.0.borrow_mut().window = Some(short);
    e.tick(101.8);
    assert_eq!(e.store().status().unwrap().snapshot_count, 1, "the shorter re-read is dropped");
    assert_eq!(e.store().search("middle section", 10).unwrap().len(), 1);
}

#[test]
fn a_half_draft_emptied_after_the_full_message_went_to_another_chat_is_not_a_send() {
    let (_d, r, mut e) = setup();
    let chat_in = |r: &FakeReader, title: &str| {
        r.0.borrow_mut().app = Some(chatgpt());
        r.0.borrow_mut().window = Some(window(title, Some("app://-/index.html"), &["history"]));
    };
    chat_in(&r, "Chat A");
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    type_into(&mut e, &r, composer(), &[(111.0, "tell him about"), (112.0, "tell him about the slides")]);
    // Wrong chat: the user goes to chat B and sends the whole message there.
    chat_in(&r, "Chat B");
    e.on_signal(&sig(SignalKind::WindowChanged, 5, 115.0), 115.0);
    e.tick(115.2);
    type_into(&mut e, &r, composer(), &[(121.0, "tell him about the slides I prepared"), (122.0, "tell him about the slides I prepared for the call")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 125.0), 125.0);
    // Back in chat A, the half draft is emptied.
    chat_in(&r, "Chat A");
    e.on_signal(&sig(SignalKind::WindowChanged, 5, 130.0), 130.0);
    e.tick(130.2);
    r.0.borrow_mut().field = Some(FieldRead { focus: composer(), value: "tell him about the slides".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 133.0), 133.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 135.0), 135.0);
    e.tick(400.0);
    let sent: Vec<String> = e.store().recent_edits(0.0, 20).unwrap().into_iter().filter(|x| x.outcome == "cleared").map(|x| x.after).collect();
    assert_eq!(sent, vec!["tell him about the slides I prepared for the call".to_string()]);
}

fn slack_in(r: &FakeReader, e: &mut Engine<FakeReader>, title: &str, at: f64) {
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(window(title, Some("app://-/index.html"), &["history"]));
    e.on_signal(&sig(SignalKind::WindowChanged, 5, at), at);
    e.tick(at + 0.2);
}
fn sent_texts(e: &Engine<FakeReader>) -> Vec<String> {
    let mut v: Vec<(f64, String)> = e.store().recent_edits(0.0, 50).unwrap().into_iter().filter(|x| x.outcome == "cleared").map(|x| (x.updated_at, x.after)).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v.into_iter().map(|x| x.1).collect()
}

#[test]
fn a_box_that_empties_for_a_moment_while_typing_is_not_a_send() {
    let (_d, r, mut e) = setup();
    slack_in(&r, &mut e, "general - Team - Slack", 100.0);
    type_into(&mut e, &r, composer(), &[(111.0, "you can just send"), (112.0, "you can just send to me I think")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 113.0), 113.0);
    // The box comes back with the text, in a window whose title now counts a new item.
    slack_in(&r, &mut e, "general - Team - 1 new item - Slack", 113.5);
    type_into(&mut e, &r, composer(), &[(114.0, "you can just send to me I think if"), (115.0, "you can just send to me I think if Adam goes out")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 116.0), 116.0);
    e.tick(400.0);
    assert_eq!(sent_texts(&e), vec!["you can just send to me I think if Adam goes out".to_string()]);
}

#[test]
fn editing_a_sent_message_replaces_it_instead_of_counting_twice() {
    let (_d, r, mut e) = setup();
    slack_in(&r, &mut e, "general - Team - Slack", 100.0);
    type_into(&mut e, &r, composer(), &[(111.0, "please check my notes and write too long"), (112.0, "please check my notes and write too long today")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 113.0), 113.0);
    let edit_box = FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("Edit message".into()), path: "AXWindow > AXGroup > AXList > AXTextArea".into() };
    r.0.borrow_mut().field = Some(FieldRead { focus: edit_box, value: "please check my notes and write too long today".into() });
    e.on_signal(&sig(SignalKind::FocusChanged, 5, 120.0), 120.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "please check my notes and write a TLDR today".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 122.0), 122.0);
    r.0.borrow_mut().field.as_mut().unwrap().value = "".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 124.0), 124.0);
    e.tick(400.0);
    assert_eq!(sent_texts(&e), vec!["please check my notes and write a TLDR today".to_string()]);
}

#[test]
fn a_form_field_that_empties_is_not_a_sent_message() {
    let (_d, r, mut e) = setup();
    slack_in(&r, &mut e, "New letter", 100.0);
    let subject = FocusInfo { role: "AXTextField".into(), subrole: None, name: Some("Temat".into()), path: "AXWebArea > AXGroup > AXTextField".into() };
    type_into(&mut e, &r, subject, &[(111.0, "request to speed up"), (112.0, "request to speed up the case")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 113.0), 113.0);
    // The page then shows the subject back, as forms do.
    r.0.borrow_mut().field = None;
    r.0.borrow_mut().window = Some(window("New letter", Some("app://-/index.html"), &["Preview", "request to speed up the case"]));
    e.on_signal(&sig(SignalKind::WindowChanged, 5, 116.0), 116.0);
    e.tick(116.2);
    e.tick(400.0);
    let rows = e.store().recent_edits(0.0, 10).unwrap();
    assert_eq!(rows.len(), 1, "the text is still kept");
    assert_eq!(rows[0].after, "request to speed up the case");
    assert!(sent_texts(&e).is_empty());
}

#[test]
fn a_draft_cut_from_one_chat_and_sent_in_another_counts_once_where_it_was_sent() {
    let (_d, r, mut e) = setup();
    slack_in(&r, &mut e, "Chat A", 100.0);
    type_into(&mut e, &r, composer(), &[(111.0, "why did we add"), (112.0, "why did we add slide three")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 113.0), 113.0);
    slack_in(&r, &mut e, "Chat B", 114.0);
    type_into(&mut e, &r, composer(), &[(115.0, "why did we add slide three")]);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 116.0), 116.0);
    e.tick(400.0);
    let sent: Vec<(String, String)> = e.store().recent_edits(0.0, 20).unwrap().into_iter().filter(|x| x.outcome == "cleared").map(|x| (x.window_title, x.after)).collect();
    assert_eq!(sent, vec![("Chat B".to_string(), "why did we add slide three".to_string())]);
}

#[test]
fn terminal_output_is_not_typing_but_its_text_is_kept() {
    let (_d, r, mut e) = setup();
    let term = app(9, "com.googlecode.iterm2", "iTerm2");
    let area = FocusInfo { role: "AXTextArea".into(), subrole: None, name: Some("shell".into()), path: "AXWindow > AXTextArea".into() };
    r.0.borrow_mut().app = Some(term);
    for (i, out) in ["$ cargo test", "$ cargo test\nrunning 10 tests", "$ cargo test\nrunning 10 tests\ntest result: ok"].iter().enumerate() {
        let lines: Vec<&str> = out.lines().collect();
        let mut w = window("zsh", None, &lines);
        w.lines_without_focused = vec![];
        w.focused = Some(area.clone());
        r.0.borrow_mut().window = Some(w);
        r.0.borrow_mut().field = Some(FieldRead { focus: area.clone(), value: out.to_string() });
        let at = 10.0 + i as f64 * 2.0;
        e.on_signal(&sig(if i == 0 { SignalKind::AppActivated } else { SignalKind::ValueChanged }, 9, at), at);
        e.tick(at + 1.2);
    }
    assert_eq!(e.store().status().unwrap().edit_count, 0);
    assert_eq!(e.store().search("test result", 10).unwrap().len(), 1);
}

#[test]
fn a_still_screen_is_read_less_often_until_something_happens() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    r.0.borrow_mut().window = Some(window("Docs", Some("https://docs.example.com"), &["A page someone is reading"]));
    // Nobody touches anything for 30 s: `idle` grows with the clock.
    let reads = |e: &mut Engine<FakeReader>, from: f64, touched: Option<f64>| {
        let before = r.0.borrow().budgets.len();
        let mut t = from;
        while t < from + 30.0 {
            r.0.borrow_mut().idle = touched.unwrap_or(t - from);
            e.tick(t);
            t += 0.5;
        }
        r.0.borrow().budgets.len() - before
    };
    let still = reads(&mut e, 100.0, None);
    let active = reads(&mut e, 200.0, Some(0.1));
    assert!(active >= 19, "reading speed is unchanged while the user moves: {active}");
    assert!(still <= 9, "{still}");
    // Viewing time still counts as one continuous visit.
    let row = &e.store().recent(0.0, 10).unwrap()[0];
    assert!(row.duration >= 50.0, "{}", row.duration);
}

#[test]
fn a_screen_that_keeps_changing_is_read_at_full_speed() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(safari());
    let mut t = 100.0;
    while t < 130.0 {
        r.0.borrow_mut().idle = t - 100.0;
        r.0.borrow_mut().window = Some(window("Meet", Some("https://meet.google.com/abc"), &["Captions are on", "People in the call", &format!("caption number {t} spoken by someone")]));
        e.tick(t);
        t += 0.5;
    }
    assert!(r.0.borrow().budgets.len() >= 19, "{}", r.0.borrow().budgets.len());
}

#[test]
fn the_loop_sleeps_until_there_is_work_on_a_still_screen() {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(notes());
    r.0.borrow_mut().window = Some(window("Plan", None, &["the same text all along"]));
    // The daemon loop: sleep until the next wakeup (at most a second), then tick.
    let (mut now, mut turns) = (100.0, 0);
    while now < 130.0 && turns < 1000 {
        r.0.borrow_mut().idle = now - 100.0;
        now += (e.next_wakeup(now) - now).clamp(0.001, 1.0);
        e.tick(now);
        turns += 1;
    }
    assert!(turns <= 60, "{turns} turns in 30 s: the loop is spinning");
}

/// The first message of a new chat: the app renames its window as the message goes out, so the box is
/// never seen empty under the old name.
fn first_message(text: &str, shown_as: &str) -> Vec<String> {
    let (_d, r, mut e) = setup();
    slack_in(&r, &mut e, "ChatGPT", 100.0);
    type_into(&mut e, &r, new_chat_composer(), &[(111.0, "please"), (112.0, text)]);
    r.0.borrow_mut().window = Some(window("Compare models", Some("app://-/index.html"), &["Compare models", shown_as, "Thinking"]));
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::TitleChanged, 5, 114.0), 114.0);
    e.tick(114.5);
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 115.0), 115.0);
    e.tick(116.0);
    e.tick(120.0);
    e.tick(400.0);
    e.tick(800.0);
    sent_texts(&e)
}

#[test]
fn the_first_message_of_a_new_chat_counts_as_sent_when_the_window_is_renamed() {
    let text = "please compare the three free models we discussed today";
    assert_eq!(first_message(text, text), vec![text.to_string()]);
    assert!(first_message(text, "an older answer about something else").is_empty(), "not shown: a draft left behind");
}

#[test]
fn a_long_message_the_chat_shows_cut_short_still_counts_as_sent() {
    let text = (0..400).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
    let cut = (0..300).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ") + "\nShow more";
    assert_eq!(first_message(&text, &cut), vec![text.clone()]);
    // Only the opening is shown, as when a shorter message that began the same way was sent before.
    let opening = (0..30).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
    assert!(first_message(&text, &opening).is_empty());
}

const PASTED: &str = "Post this as a reply in the thread rather than editing the message";

/// `text` arrives in the box (typed word by word or in one block), sits there for 6 s and the box
/// empties at 118. `then` is what is in front from 119 on. Returns what counts as sent.
fn emptied_after(text: &str, typed: bool, then: impl Fn(&FakeReader)) -> Vec<String> {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(chatgpt());
    r.0.borrow_mut().window = Some(chat(&["You said: hello", "Hi, how can I help"], ""));
    e.on_signal(&sig(SignalKind::AppActivated, 5, 100.0), 100.0);
    e.tick(100.2);
    let words: Vec<&str> = text.split(' ').collect();
    let steps: Vec<String> = if typed { (1..=words.len()).map(|n| words[..n].join(" ")).collect() } else { vec![text.to_string()] };
    let steps: Vec<(f64, &str)> = steps.iter().enumerate().map(|(i, s)| (111.0 + i as f64 * 0.05, s.as_str())).collect();
    type_into(&mut e, &r, composer(), &steps);
    r.0.borrow_mut().field.as_mut().unwrap().value = "\n".into();
    e.on_signal(&sig(SignalKind::ValueChanged, 5, 118.0), 118.0);
    then(&r);
    let mut t = 119.0;
    while t < 400.0 {
        e.tick(t);
        t += 1.0;
    }
    assert!(e.store().recent_edits(0.0, 10).unwrap().iter().any(|x| x.after == text), "the text itself is always kept");
    sent_texts(&e)
}

#[test]
fn a_pasted_draft_that_is_deleted_is_not_a_send() {
    assert!(emptied_after(PASTED, false, |_| {}).is_empty(), "the same chat was read again without it");
}

#[test]
fn a_pasted_or_dictated_message_the_chat_shows_is_a_send() {
    let shown = |r: &FakeReader| r.0.borrow_mut().window = Some(chat(&["You said: hello", "Hi, how can I help", PASTED], ""));
    assert_eq!(emptied_after(PASTED, false, shown), vec![PASTED.to_string()]);
}

#[test]
fn a_pasted_message_whose_chat_is_not_read_again_still_counts_as_sent() {
    let other_app = |r: &FakeReader| {
        r.0.borrow_mut().app = Some(notes());
        r.0.borrow_mut().window = Some(window("Plan", None, &["something else"]));
    };
    assert_eq!(emptied_after(PASTED, false, other_app), vec![PASTED.to_string()]);
    let other_chat = |r: &FakeReader| r.0.borrow_mut().window = Some(window("Trip ideas", Some("app://-/index.html"), &["Trip ideas", "Where to go in May"]));
    assert_eq!(emptied_after(PASTED, false, other_chat), vec![PASTED.to_string()]);
    let cut_short = |r: &FakeReader| r.0.borrow_mut().window.as_mut().unwrap().timed_out = true;
    assert_eq!(emptied_after(PASTED, false, cut_short), vec![PASTED.to_string()]);
}

#[test]
fn a_typed_message_counts_as_sent_even_when_the_chat_does_not_show_it() {
    assert_eq!(emptied_after(PASTED, true, |_| {}), vec![PASTED.to_string()]);
}

/// A chat window: its messages, and what is typed in its message box.
fn chat_with_box(messages: &[&str], typed: &str) -> WindowRead {
    let shown: Vec<String> = ["Team chat", "Channels", "Messages"].iter().chain(messages).map(|s| s.to_string()).collect();
    let mut lines = shown.clone();
    lines.extend((!typed.is_empty()).then(|| typed.to_string()));
    WindowRead { title: "Alex - Chat".into(), lines_without_focused: shown.clone(), lines_static: shown, lines, focused: Some(composer()), ..Default::default() }
}

fn front_text_after(steps: &[(f64, WindowRead)]) -> String {
    let (_d, r, mut e) = setup();
    r.0.borrow_mut().app = Some(notes());
    for (at, w) in steps {
        r.0.borrow_mut().window = Some(w.clone());
        e.on_signal(&sig(SignalKind::AppActivated, 2, *at), *at);
        e.tick(at + 0.2);
    }
    let rows = e.store().recent(0.0, 10).unwrap();
    rows[0].text.clone()
}

#[test]
fn a_message_deleted_from_its_box_does_not_stay_in_the_window_text() {
    let draft = "Why did you tell them it was ready when it was not?";
    let text = front_text_after(&[
        (100.0, chat_with_box(&["Alex: the parcel is on its way"], draft)),
        (105.0, chat_with_box(&["Alex: the parcel is on its way"], "")),
        (110.0, chat_with_box(&["Alex: the parcel is on its way", "Me: can you call them today?"], "")),
    ]);
    assert!(!text.contains(draft), "deleted, never sent: {text}");
    // Written over by other text, hours later, on the same page.
    let text = front_text_after(&[
        (100.0, chat_with_box(&["Alex: the parcel is on its way"], draft)),
        (9000.0, chat_with_box(&["Alex: the parcel is on its way"], "Can you call them?")),
    ]);
    assert!(!text.contains(draft) && text.contains("Can you call them?"), "{text}");
}

#[test]
fn a_sent_message_and_messages_scrolled_away_stay_in_the_window_text() {
    let (old, sent) = ("Alex: the parcel is on its way", "Can you call them today please?");
    let more = ["Alex: sure, after lunch then", "Alex: they said it left on Monday", "Alex: it should be here tomorrow", "Alex: I will let you know"];
    let mut last = vec![sent];
    last.extend(more);
    let text = front_text_after(&[
        (100.0, chat_with_box(&[old], sent)),
        (103.0, chat_with_box(&[old, sent], "")),
        (106.0, chat_with_box(&[old, sent, more[0], more[1], more[2], more[3]], "")),
        (109.0, chat_with_box(&last, "")),
        (112.0, chat_with_box(&more, "")),
    ]);
    assert!(text.contains(old) && text.contains(sent), "{text}");
}

#[test]
fn a_long_document_keeps_the_lines_scrolled_out_of_its_editor() {
    // A document editor is one big editable field that shows only the lines on screen.
    let para = |i: usize| format!("Paragraph {i} of the report says something about region {i} and goes on for a while so that it fills a line of the page.");
    let doc = |from: usize, to: usize| {
        let shown: Vec<String> = ["Report", "File", "Edit"].iter().map(|s| s.to_string()).collect();
        let mut lines = shown.clone();
        lines.extend((from..to).map(para));
        WindowRead { title: "Report".into(), lines_without_focused: shown.clone(), lines_static: shown, lines, focused: Some(composer()), ..Default::default() }
    };
    let text = front_text_after(&[(100.0, doc(0, 30)), (104.0, doc(8, 38))]);
    assert!(text.contains(&para(0)) && text.contains(&para(37)), "{text}");
}
