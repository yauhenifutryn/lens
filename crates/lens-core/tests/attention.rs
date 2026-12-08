use lens_core::attention::summarize;
use lens_core::store::EventRow;
use serde_json::json;

#[allow(clippy::too_many_arguments)]
fn ev(id: i64, at: f64, kind: &str, app: &str, title: &str, url: Option<&str>, dwell: Option<f64>, detail: serde_json::Value) -> EventRow {
    EventRow {
        id, at, kind: kind.into(), bundle_id: None, app_name: Some(app.into()), surface_id: Some(id),
        window_title: Some(title.into()), url: url.map(Into::into), snapshot_id: None, edit_id: None, dwell_s: dwell, detail,
    }
}

#[test]
fn summarizes_time_focus_and_actions() {
    let events = vec![
        ev(1, 1000.0, "app_switch", "Safari", "", None, None, json!({})),
        ev(2, 1000.0, "surface_enter", "Safari", "Inbox - Gmail", Some("https://mail.google.com/mail/u/0/"), Some(600.0), json!({})),
        ev(3, 1600.0, "surface_enter", "Safari", "Acme - LinkedIn", Some("https://www.linkedin.com/in/anna"), Some(120.0), json!({})),
        ev(4, 1720.0, "app_switch", "Notes", "", None, None, json!({})),
        ev(5, 1720.0, "surface_enter", "Notes", "Q1 plan", None, Some(300.0), json!({})),
        ev(6, 2020.0, "surface_enter", "Safari", "Inbox - Gmail", Some("https://mail.google.com/mail/u/0/"), None, json!({})),
        ev(7, 2050.0, "typing_end", "Safari", "Inbox - Gmail", Some("https://mail.google.com/mail/u/0/"), None, json!({"outcome": "cleared", "chars": 80})),
        ev(8, 2060.0, "fill", "Safari", "Inbox - Gmail", None, None, json!({"ok": true})),
    ];
    let s = summarize(&events, 2100.0);
    // The open surface (no dwell yet) counts until now: 2100 - 2020 = 80 s.
    assert_eq!(s["total_seconds"], 1100.0);
    assert_eq!(s["by_app"][0]["app"], "Safari");
    assert_eq!(s["by_app"][0]["seconds"], 800.0);
    assert_eq!(s["by_site"][0]["site"], "mail.google.com");
    assert_eq!(s["by_site"][0]["seconds"], 680.0);
    assert_eq!(s["top_surfaces"][0]["title"], "Inbox - Gmail");
    assert_eq!(s["longest_focus"]["title"], "Inbox - Gmail");
    assert_eq!(s["longest_focus"]["seconds"], 600.0);
    assert_eq!(s["app_switches"], 2);
    assert_eq!(s["messages_sent"], 1);
    assert_eq!(s["fills"], 1);
    assert_eq!(s["now_on"]["title"], "Inbox - Gmail");
}

#[test]
fn empty_window_is_zero_not_error() {
    let s = summarize(&[], 100.0);
    assert_eq!(s["total_seconds"], 0.0);
    assert!(s["now_on"].is_null());
}

#[test]
fn a_pause_after_the_last_surface_stops_the_clock_and_shows_in_now_on() {
    let events = vec![
        ev(1, 1000.0, "surface_enter", "Safari", "Inbox - Gmail", None, None, json!({})),
        // A non-allowlisted app came to the front at 1060 (or the person paused Lens).
        ev(2, 1060.0, "paused", "Claude", "", None, None, json!({"reason": "app not in allowlist"})),
    ];
    let s = summarize(&events, 5000.0);
    assert_eq!(s["total_seconds"], 60.0, "time stops at the pause, not at now");
    assert_eq!(s["now_on"]["paused"], "app not in allowlist");
    assert!(s["now_on"]["title"].is_null(), "do not claim the person is still on Gmail");
}
