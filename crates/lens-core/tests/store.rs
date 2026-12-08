use lens_core::edits::EditTracker;
use lens_core::normalize::stable_hash;
use lens_core::privacy::SurfaceInfo;
use lens_core::store::{fts_query, HitKind, NewEvent, SnapshotInput, Store};

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("lens.db")).unwrap();
    (dir, store)
}

fn surface(title: &str, url: Option<&str>, bundle: &str) -> SurfaceInfo {
    SurfaceInfo { bundle_id: bundle.into(), app_name: "Notes".into(), window_title: title.into(), url: url.map(Into::into), is_browser: false, is_private_window: false }
}

fn input(text: &str, title: &str, focused_value: &str) -> SnapshotInput {
    input_on(text, surface(title, None, "com.apple.Notes"), focused_value)
}

fn input_on(text: &str, surface: SurfaceInfo, focused_value: &str) -> SnapshotInput {
    SnapshotInput {
        surface,
        text: text.into(),
        stable_hash: stable_hash(&text.replace(focused_value, "")),
        focused_role: Some("AXTextArea".into()),
        focused_name: None,
        focused_path: Some("AXWindow > AXTextArea".into()),
        trigger: "test".into(),
        trigger_at: 0.0,
        capture_ms: 5.0,
        redactions: 0,
    }
}

#[test]
fn identical_content_on_same_surface_updates_instead_of_inserting() {
    let (_d, mut s) = temp_store();
    let r1 = s.record_snapshot(&input("Renewal with Acme: 40k", "Q1", ""), 100.0).unwrap();
    let r2 = s.record_snapshot(&input("Renewal with Acme: 40k", "Q1", ""), 101.5).unwrap();
    assert!(r1.is_new && !r2.is_new);
    assert_eq!(r1.snapshot_id, r2.snapshot_id);
    assert_eq!(s.status().unwrap().snapshot_count, 1);
    let row = &s.recent(0.0, 10).unwrap()[0];
    assert_eq!((row.sightings, row.duration, row.last_seen), (1, 1.5, 101.5));
}

#[test]
fn same_content_on_different_surface_is_separate() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("hello", "A", ""), 1.0).unwrap();
    s.record_snapshot(&input("hello", "B", ""), 2.0).unwrap();
    assert_eq!(s.status().unwrap().snapshot_count, 2);
}

#[test]
fn changed_focused_field_updates_text_in_place_and_reindexes() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("Header\nDraft: hel", "Q1", "hel"), 1.0).unwrap();
    let r = s.record_snapshot(&input("Header\nDraft: hello partners", "Q1", "hello partners"), 2.0).unwrap();
    assert!(!r.is_new && r.text_changed);
    assert_eq!(s.status().unwrap().snapshot_count, 1);
    assert_eq!(s.search("partners", 10).unwrap().len(), 1);
    assert!(s.search("hel", 10).unwrap().is_empty());
}

#[test]
fn search_finds_text_title_and_url_with_snippets() {
    let (_d, mut s) = temp_store();
    let surf = surface("Slack | #sales", Some("https://app.slack.com/client/T1/C2"), "com.apple.Safari");
    s.record_snapshot(&input_on("Kasia asked about the pilot pricing", surf, ""), 10.0).unwrap();
    let hits = s.search("pilot pricing", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("pilot"));
    assert_eq!(s.search("sales", 10).unwrap().len(), 1);
    assert_eq!(s.search("slack", 10).unwrap().len(), 1);
    assert!(s.search("nonexistentword", 10).unwrap().is_empty());
}

#[test]
fn search_survives_fts_syntax_and_polish_diacritics() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("Q1 \"plan\" - draft (v2) Zażółć gęślą", "Q1", ""), 1.0).unwrap();
    assert_eq!(s.search("\"plan\" - (v2", 10).unwrap().len(), 1);
    assert!(s.search("AND OR NOT", 10).unwrap().is_empty());
    assert!(s.search("   ", 10).unwrap().is_empty());
    // remove_diacritics folds ę, ś, ą but not ł (a separate letter in Unicode).
    assert_eq!(s.search("gesla", 10).unwrap().len(), 1);
}

#[test]
fn recent_respects_the_window() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("old", "1", ""), 100.0).unwrap();
    s.record_snapshot(&input("new", "2", ""), 1000.0).unwrap();
    let texts: Vec<String> = s.recent(500.0, 10).unwrap().into_iter().map(|r| r.text).collect();
    assert_eq!(texts, vec!["new".to_string()]);
}

#[test]
fn edits_are_stored_upserted_and_searchable() {
    let (_d, mut s) = temp_store();
    let surf = surface("Anna (DM)", None, "com.tinyspeck.slackmacgap");
    let mut t = EditTracker::new(30.0);
    t.focus("composer", "", 0.0);
    let a = s.record_edit(&t.change("composer", "We can offer", 1.0).unwrap(), &surf, Some("AXTextArea")).unwrap();
    let b = s.record_edit(&t.change("composer", "We can offer a paid pilot", 2.0).unwrap(), &surf, Some("AXTextArea")).unwrap();
    assert_eq!(a, b);
    let edits = s.recent_edits(0.0, 10).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].after, "We can offer a paid pilot");
    let hits = s.search("paid pilot", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, HitKind::Edit);
}

#[test]
fn event_log_is_ordered_and_queryable_before_an_event() {
    let (_d, mut s) = temp_store();
    let r = s.record_snapshot(&input("x", "A", ""), 10.0).unwrap();
    let ev = |at: f64, kind: &str| NewEvent { at, kind: kind.into(), bundle_id: Some("com.apple.Notes".into()), app_name: Some("Notes".into()), surface_id: Some(r.surface_id), snapshot_id: None, edit_id: None, detail: serde_json::json!({}) };
    let enter = s.log_event(&ev(10.0, "surface_enter")).unwrap();
    s.log_event(&ev(50.0, "text_focus")).unwrap();
    s.log_event(&ev(55.0, "typing_start")).unwrap();
    let end = s.log_event(&ev(60.0, "typing_end")).unwrap();
    s.log_event(&ev(70.0, "app_switch")).unwrap();
    s.close_dwell(enter, r.surface_id, 30.0).unwrap();

    let all = s.events(0.0, f64::MAX, 100).unwrap();
    assert_eq!(all.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["surface_enter", "text_focus", "typing_start", "typing_end", "app_switch"]);
    assert_eq!(all[0].dwell_s, Some(30.0));
    assert_eq!(all[0].window_title.as_deref(), Some("A"));

    // "What happened in the 20 seconds before typing ended?"
    let before = s.events_before(end, 20.0).unwrap();
    assert_eq!(before.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["text_focus", "typing_start"]);

    let dwell = s.dwell_by_surface(0.0).unwrap();
    assert_eq!((dwell[0].window_title.as_str(), dwell[0].seconds), ("A", 30.0));
}

#[test]
fn fts_query_builder_quotes_tokens() {
    assert_eq!(fts_query("hello world").as_deref(), Some("\"hello\" \"world\""));
    assert_eq!(fts_query("pric*").as_deref(), Some("\"pric\"*"));
    assert_eq!(fts_query("say \"hi\"").as_deref(), Some("\"say\" \"hi\""));
    assert_eq!(fts_query("  "), None);
}

#[test]
fn read_only_handle_sees_writes_from_the_daemon() {
    let (d, mut s) = temp_store();
    s.record_snapshot(&input("visible to the CLI", "A", ""), 1.0).unwrap();
    let ro = Store::open_read_only(&d.path().join("lens.db")).unwrap();
    assert_eq!(ro.search("visible", 10).unwrap().len(), 1);
}

#[test]
fn a_growing_page_updates_one_row_instead_of_piling_up_copies() {
    let (_d, mut s) = temp_store();
    // A live transcript: each read has the earlier lines plus a new one.
    let mut lines = vec!["Weekly sync".to_string(), "Anna: hi all".to_string(), "Jenya: hi".to_string()];
    let first = s.record_snapshot(&input(&lines.join("\n"), "Call", ""), 100.0).unwrap();
    for i in 0..20 {
        lines.push(format!("Anna: point number {i}"));
        let r = s.record_snapshot(&input(&lines.join("\n"), "Call", ""), 101.5 + i as f64 * 1.5).unwrap();
        assert_eq!(r.snapshot_id, first.snapshot_id, "same row while the page keeps growing");
        assert!(!r.is_new && r.text_changed);
    }
    assert_eq!(s.status().unwrap().snapshot_count, 1);
    let hits = s.search("number 19", 10).unwrap();
    assert_eq!(hits.len(), 1, "the latest text is searchable");
    assert!(s.search("Anna hi all", 10).unwrap().len() == 1, "earlier lines are still there");
    let snap = s.snapshot(first.snapshot_id).unwrap().unwrap();
    assert!(snap.duration > 25.0, "viewing time keeps counting across updates, got {}", snap.duration);
}

#[test]
fn different_content_or_a_long_gap_still_makes_a_new_row() {
    let (_d, mut s) = temp_store();
    let a = s.record_snapshot(&input("one\ntwo\nthree\nfour", "Doc", ""), 100.0).unwrap();
    // Mostly different text on the same surface: a new snapshot.
    let b = s.record_snapshot(&input("alpha\nbeta\ngamma\nfour", "Doc", ""), 101.0).unwrap();
    assert_ne!(a.snapshot_id, b.snapshot_id);
    // Similar text but after a long gap (came back later): also a new snapshot.
    let c = s.record_snapshot(&input("alpha\nbeta\ngamma\nfour\nfive", "Doc", ""), 500.0).unwrap();
    assert_ne!(b.snapshot_id, c.snapshot_id);
}

#[test]
fn session_returns_one_apps_snapshots_in_time_order_within_the_window() {
    let (_d, mut s) = temp_store();
    let slack = |t: &str| SurfaceInfo { app_name: "Slack".into(), ..surface(t, None, "com.tinyspeck.slackmacgap") };
    s.record_snapshot(&input_on("first thread message", slack("general"), ""), 100.0).unwrap();
    s.record_snapshot(&input("notes in between", "plan", ""), 200.0).unwrap();
    s.record_snapshot(&input_on("second thread reply", slack("design"), ""), 300.0).unwrap();
    s.record_snapshot(&input_on("much later", slack("random"), ""), 5000.0).unwrap();
    let rows = s.session("slack", 50.0, 400.0, 10).unwrap();
    let texts: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts, vec!["first thread message", "second thread reply"], "case-insensitive app, oldest first, window only");
}

#[test]
fn typing_into_a_search_box_that_rewrites_the_url_stays_one_surface() {
    let (_d, mut s) = temp_store();
    let page = |q: &str| surface("Integrations", Some(&format!("https://app.viktor.com/integrations?search={q}")), "com.apple.Safari");
    s.record_snapshot(&input_on("results for c", page("c"), ""), 100.0).unwrap();
    s.record_snapshot(&input_on("results for cus", page("cus"), ""), 101.0).unwrap();
    s.record_snapshot(&input_on("results for custom", page("custom"), ""), 102.5).unwrap();
    assert_eq!(s.status().unwrap().surface_count, 1);
    assert_eq!(s.recent(0.0, 1).unwrap()[0].url.as_deref(), Some("https://app.viktor.com/integrations?search=custom"));
    // A different search after a long break is a new place.
    s.record_snapshot(&input_on("results for slack", page("slack"), ""), 500.0).unwrap();
    assert_eq!(s.status().unwrap().surface_count, 2);
}

#[test]
fn two_different_searches_in_a_row_are_two_places() {
    let (_d, mut s) = temp_store();
    let g = |q: &str| surface("Google", Some(&format!("https://www.google.com/search?q={q}")), "com.google.Chrome");
    s.record_snapshot(&input_on("cats results", g("cats"), ""), 100.0).unwrap();
    s.record_snapshot(&input_on("dogs results", g("dogs"), ""), 101.0).unwrap();
    assert_eq!(s.status().unwrap().surface_count, 2);
}

#[test]
fn between_returns_snapshots_that_started_in_the_window_in_time_order() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("before the day", "a", ""), 50.0).unwrap();
    s.record_snapshot(&input("morning", "b", ""), 120.0).unwrap();
    s.record_snapshot(&input("noon", "c", ""), 150.0).unwrap();
    let rows = s.between(100.0, 200.0, 50).unwrap();
    let texts: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts, vec!["morning", "noon"]);
}

#[test]
fn days_lists_local_dates_with_snapshot_counts_newest_first() {
    let (_d, mut s) = temp_store();
    let day1 = 1_796_550_000.0; // 2026-12-06 local
    s.record_snapshot(&input("one", "a", ""), day1).unwrap();
    s.record_snapshot(&input("two", "b", ""), day1 + 60.0).unwrap();
    s.record_snapshot(&input("three", "c", ""), day1 + 86_400.0).unwrap();
    let days = s.days().unwrap();
    assert_eq!(days.len(), 2);
    assert!(days[0].0 > days[1].0, "newest first");
    assert_eq!((days[0].1, days[1].1), (1, 2));
}

#[test]
fn search_any_matches_any_term_within_the_window() {
    let (_d, mut s) = temp_store();
    let now = 10_000_000.0;
    s.record_snapshot(&input("Rem said the UW room fits 30 people", "rooms", ""), now - 3600.0).unwrap();
    s.record_snapshot(&input("milk and bread", "groceries", ""), now - 3600.0).unwrap();
    s.record_snapshot(&input("the UW room booking from last year", "old", ""), now - 30.0 * 86400.0).unwrap();
    let hits = s.search_any(&["uw".to_string(), "nothing".to_string()], now - 7.0 * 86400.0, 10).unwrap();
    assert_eq!(hits.len(), 1, "any term matches, older than the window does not");
    assert_eq!(hits[0].window_title, "rooms");
    assert!(hits[0].snippet.contains("[UW]"));
    assert!(s.search_any(&[], 0.0, 10).unwrap().is_empty());
}
