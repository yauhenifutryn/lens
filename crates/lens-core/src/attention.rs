//! Attention summary over the event log: where time went (apps, sites, windows), the longest
//! uninterrupted focus, how often the person switched, and what they did (messages sent, fills).
//! This is the "what is the person focused on" answer an assistant such as Viktor asks for.

use crate::store::EventRow;
use serde_json::{json, Value};
use std::collections::HashMap;

fn site(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let host = rest.split(['/', '?', '#']).next()?.trim_start_matches("www.");
    (!host.is_empty()).then(|| host.to_string())
}

fn ranked(map: HashMap<String, f64>, key: &str, n: usize) -> Vec<Value> {
    let mut v: Vec<_> = map.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().take(n).map(|(k, s)| json!({ key: k, "seconds": s.round() })).collect()
}

/// `events` in time order. The last surface without a closed dwell counts until `now`.
pub fn summarize(events: &[EventRow], now: f64) -> Value {
    let surfaces: Vec<&EventRow> = events.iter().filter(|e| e.kind == "surface_enter").collect();
    let last_id = surfaces.last().map(|e| e.id);
    // A pause after the last surface (screen locked, a non-allowlisted app in front, or paused from
    // the menu bar) ends that surface's time; Lens does not know what the person looks at since.
    let last_surface_pos = events.iter().rposition(|e| e.kind == "surface_enter");
    let pause = events.iter().enumerate().rev()
        .find(|(i, e)| (e.kind == "paused" || e.kind == "capture_paused") && last_surface_pos.is_none_or(|p| *i > p))
        .map(|(_, e)| e);
    let open_until = pause.map_or(now, |p| p.at);
    let mut by_app: HashMap<String, f64> = HashMap::new();
    let mut by_site: HashMap<String, f64> = HashMap::new();
    let mut by_surface: HashMap<String, f64> = HashMap::new();
    let mut total = 0.0;
    let mut longest: Option<(&EventRow, f64)> = None;
    for e in &surfaces {
        let secs = match e.dwell_s {
            Some(d) => d,
            None if Some(e.id) == last_id => (open_until - e.at).max(0.0),
            None => 0.0,
        };
        total += secs;
        let app = e.app_name.clone().unwrap_or_default();
        *by_app.entry(app.clone()).or_default() += secs;
        if let Some(s) = e.url.as_deref().and_then(site) {
            *by_site.entry(s).or_default() += secs;
        }
        let title = e.window_title.clone().unwrap_or_default();
        *by_surface.entry(format!("{app}\u{1f}{title}")).or_default() += secs;
        if longest.is_none_or(|(_, s)| secs > s) {
            longest = Some((e, secs));
        }
    }
    let top_surfaces: Vec<Value> = ranked(by_surface, "key", 10).into_iter().map(|v| {
        let key = v["key"].as_str().unwrap_or_default().to_string();
        let (app, title) = key.split_once('\u{1f}').unwrap_or(("", ""));
        json!({ "app": app, "title": title, "seconds": v["seconds"] })
    }).collect();
    json!({
        "total_seconds": total.round(),
        "now_on": match pause {
            Some(p) => Some(json!({ "paused": p.detail["reason"].as_str().unwrap_or("paused from the menu bar"),
                                    "app": p.app_name, "since_seconds": (now - p.at).max(0.0).round() })),
            None => surfaces.last().map(|e| json!({ "app": e.app_name, "title": e.window_title, "url": e.url })),
        },
        "by_app": ranked(by_app, "app", 10),
        "by_site": ranked(by_site, "site", 10),
        "top_surfaces": top_surfaces,
        "longest_focus": longest.map(|(e, s)| json!({ "app": e.app_name, "title": e.window_title, "url": e.url, "seconds": s.round() })),
        "app_switches": events.iter().filter(|e| e.kind == "app_switch").count(),
        "messages_sent": events.iter().filter(|e| e.kind == "typing_end" && e.detail["outcome"] == "cleared" && e.detail["search"] != true).count(),
        "fills": events.iter().filter(|e| e.kind == "fill" && e.detail["ok"] == true).count(),
    })
}
