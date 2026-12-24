use lens_core::edits::{status, EditSession, EditTracker, Outcome};
use lens_core::normalize::stable_hash;
use lens_core::privacy::SurfaceInfo;
use lens_core::store::{fts_query, HitKind, NewEvent, SearchFilter, SnapshotInput, Store};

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
        typed: vec![],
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
    assert!(s.search_any(&[], 0.0, 10).unwrap().is_empty());
}

fn session(id: &str, key: &str, after: &str, frags: &[&str], outcome: Outcome, at: f64) -> EditSession {
    EditSession { id: id.into(), field_key: key.into(), before: String::new(), after: after.into(), pasted: String::new(),
        deleted_fragments: frags.iter().map(|f| f.to_string()).collect(), edit_count: 3, started_at: at - 5.0, updated_at: at, outcome }
}
fn claude() -> SurfaceInfo {
    SurfaceInfo { bundle_id: "com.anthropic.claudefordesktop".into(), app_name: "Claude".into(), window_title: "Claude".into(),
        url: Some("https://claude.ai/epitaxy/local_a".into()), is_browser: false, is_private_window: false }
}

#[test]
fn sends_misfiled_as_deletions_by_the_old_tracker_are_repaired_once_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    {
        let mut s = Store::open(&path).unwrap();
        let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
        // What the old tracker stored for a send: the composer left as "\n", the message as the last deletion.
        s.record_edit(&session("a", key, "\n", &["\n", "ship it live and set the goal"], Outcome::Idle, 100.0), &claude(), Some("AXTextArea")).unwrap();
        // A real draft, and a short deletion, stay as they are.
        s.record_edit(&session("b", key, "still thinking about this", &[], Outcome::Blurred, 200.0), &claude(), Some("AXTextArea")).unwrap();
        s.record_edit(&session("c", key, "\n", &[" "], Outcome::Idle, 300.0), &claude(), Some("AXTextArea")).unwrap();
        // Backspaced to truly empty: a deletion, not a send.
        s.record_edit(&session("d", key, "", &["delete me please"], Outcome::Idle, 400.0), &claude(), Some("AXTextArea")).unwrap();
        let first = s.recent_edits(0.0, 10).unwrap().into_iter().find(|e| e.updated_at == 100.0).unwrap().id;
        s.log_event(&NewEvent { at: 100.0, kind: "typing_end".into(), bundle_id: None, app_name: Some("Claude".into()), surface_id: None,
            snapshot_id: None, edit_id: Some(first), detail: serde_json::json!({ "outcome": "idle" }) }).unwrap();
    }
    // A database from before the repair existed.
    rusqlite::Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key='repair_newline_sends_v1'", []).unwrap();
    let s = Store::open(&path).unwrap();
    let edits = s.recent_edits(0.0, 10).unwrap();
    let by = |t: f64| edits.iter().find(|e| e.updated_at == t).unwrap();
    assert_eq!((by(100.0).after.as_str(), by(100.0).outcome.as_str()), ("ship it live and set the goal", "cleared"));
    assert_eq!(by(200.0).outcome, "blurred");
    assert_eq!(by(300.0).outcome, "idle");
    assert_eq!(by(400.0).outcome, "idle");
    assert_eq!(s.search("goal", 10).unwrap().len(), 1, "the repaired text is searchable");
    assert_eq!(s.sent_messages(0.0, 10).unwrap().len(), 1);
    let ev = s.events(0.0, f64::MAX, 10).unwrap();
    assert_eq!(ev[0].detail["outcome"], "cleared", "its typing_end event is repaired too");
    assert_eq!(ev[0].detail["chars"], 29, "with the length of the message");
}

#[test]
fn search_filters_by_app_and_time_and_edit_hits_carry_their_text_and_status() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("venue budget for the meetup", "Budget", ""), 100.0).unwrap();
    let mut safari = surface("Venues", Some("https://x.com/v"), "com.apple.Safari");
    safari.app_name = "Safari".into();
    s.record_snapshot(&input_on("venue options Norblina", safari, ""), 500.0).unwrap();
    let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    s.record_edit(&session("e", key, "what venue should we pick", &[], Outcome::Cleared, 900.0), &claude(), Some("AXTextArea")).unwrap();

    let all = s.search_with("venue", &SearchFilter::default(), 10).unwrap();
    assert_eq!(all.len(), 3);
    let edit = all.iter().find(|h| h.kind == HitKind::Edit).unwrap();
    assert_eq!(edit.text.as_deref(), Some("what venue should we pick"));
    assert_eq!(edit.outcome.as_deref(), Some("cleared"));
    assert_eq!(status("cleared"), "sent");
    assert_eq!(status("blurred"), "not sent");

    let notes = s.search_with("venue", &SearchFilter { app: Some("notes".into()), ..Default::default() }, 10).unwrap();
    assert_eq!(notes.len(), 1, "app name, any case");
    let window = s.search_with("venue", &SearchFilter { since: Some(400.0), until: Some(600.0), ..Default::default() }, 10).unwrap();
    assert_eq!(window.iter().map(|h| h.last_seen).collect::<Vec<_>>(), vec![500.0]);
    let newest = s.search_with("venue", &SearchFilter { newest_first: true, ..Default::default() }, 10).unwrap();
    assert_eq!(newest.iter().map(|h| h.last_seen).collect::<Vec<_>>(), vec![900.0, 500.0, 100.0]);
}

#[test]
fn typing_is_listed_by_time_and_app_and_search_boxes_are_recognised() {
    let (_d, mut s) = temp_store();
    let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    s.record_edit(&session("m", key, "please fix the build", &[], Outcome::Cleared, 100.0), &claude(), Some("AXTextArea")).unwrap();
    let safari = SurfaceInfo { bundle_id: "com.apple.Safari".into(), app_name: "Safari".into(), window_title: "Start".into(), url: None, is_browser: true, is_private_window: false };
    s.record_edit(&session("u", "com.apple.Safari|Start|AXWindow > AXToolbar > AXGroup > AXTextField|smart search field", "gmail.com", &[], Outcome::Blurred, 200.0), &safari, Some("AXTextField")).unwrap();
    let rows = s.edits_between(0.0, 1000.0, None, 50).unwrap();
    assert_eq!(rows.len(), 2);
    let address = rows.iter().find(|e| e.app_name == "Safari").unwrap();
    assert!(address.is_search, "address bar typing is a search, not a message");
    assert!(!rows.iter().find(|e| e.app_name == "Claude").unwrap().is_search);
    assert_eq!(address.field_name.as_deref(), Some("smart search field"));
    assert_eq!(s.edits_between(0.0, 1000.0, Some("claude"), 50).unwrap().len(), 1);
    assert!(s.edits_between(150.0, 1000.0, Some("claude"), 50).unwrap().is_empty());
    let id = rows.iter().find(|e| e.app_name == "Claude").unwrap().id;
    assert_eq!(s.edit(id).unwrap().unwrap().after, "please fix the build");
    assert!(s.edit(9999).unwrap().is_none());
    s.record_edit(&session("v", "com.apple.Safari|Start|AXWindow > AXToolbar > AXGroup > AXTextField|smart search field", "gmail.com", &[], Outcome::Cleared, 300.0), &safari, Some("AXTextField")).unwrap();
    let sent: Vec<String> = s.sent_messages(0.0, 10).unwrap().into_iter().map(|m| m.text).collect();
    assert_eq!(sent, vec!["please fix the build".to_string()], "an address bar entry is not a sent message");
}

#[test]
fn gmail_replies_that_show_up_in_the_thread_are_repaired_to_sent_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    let gmail = SurfaceInfo { bundle_id: "com.apple.Safari".into(), app_name: "Safari".into(),
        window_title: "Re: venue - me@gmail.com - Gmail".into(), url: Some("https://mail.google.com/mail/u/0/#inbox/abc".into()),
        is_browser: true, is_private_window: false };
    let key = "com.apple.Safari|Re: venue - me@gmail.com - Gmail|AXWebArea > AXGroup > AXTextArea|Message Body";
    {
        let mut s = Store::open(&path).unwrap();
        // Typed in two goes, then sent; and an unsent reply in another thread.
        s.record_edit(&session("p", key, "Great, I booked the room", &[], Outcome::Blurred, 100.0), &gmail, Some("AXTextArea")).unwrap();
        s.record_edit(&session("f", key, "Great, I booked the room for the 23rd.\n\nThanks,\nJenya", &[], Outcome::Idle, 160.0), &gmail, Some("AXTextArea")).unwrap();
        let other = "com.apple.Safari|Budget - me@gmail.com - Gmail|AXWebArea > AXGroup > AXTextArea|Message Body";
        s.record_edit(&session("u", other, "Let me think about the budget first", &[], Outcome::Idle, 400.0), &gmail, Some("AXTextArea")).unwrap();
        s.record_snapshot(&input_on("Re: venue\nAnna\nto me\nShow details\nGreat, I booked the room for the 23rd.\nThanks,\nJenya\nReply", gmail.clone(), ""), 170.0).unwrap();
        s.record_snapshot(&input_on("Budget\nAnna\nShow details\nWhat budget do we have?\nLet me think about the budget first", gmail.clone(), ""), 410.0).unwrap();
    }
    rusqlite::Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key='repair_gmail_sends_v1'", []).unwrap();
    let s = Store::open(&path).unwrap();
    let edits = s.recent_edits(0.0, 10).unwrap();
    let by = |t: f64| edits.iter().find(|e| e.updated_at == t).unwrap().outcome.clone();
    assert_eq!(by(160.0), "cleared", "the reply shows in the thread under Show details");
    assert_eq!(by(100.0), "blurred", "the first go is part of the same message");
    assert_eq!(by(400.0), "idle", "text under someone else's message is the draft box, not a sent message");
}

#[test]
fn a_send_read_twice_is_repaired_to_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    let key2 = "com.anthropic.claudefordesktop|Claude chat|AXWindow > AXTextArea|Prompt";
    {
        let mut s = Store::open(&path).unwrap();
        s.record_edit(&session("a", key, "and get the tale of it", &[], Outcome::Cleared, 100.0), &claude(), Some("AXTextArea")).unwrap();
        let mut dup = session("b", key2, "and get the tale of it", &[], Outcome::Cleared, 160.0);
        dup.before = dup.after.clone();
        dup.edit_count = 1;
        dup.started_at = 160.0;
        s.record_edit(&dup, &claude(), Some("AXTextArea")).unwrap();
        // Same text sent again much later, typed anew: a real second send.
        s.record_edit(&session("c", key, "and get the tale of it", &[], Outcome::Cleared, 5000.0), &claude(), Some("AXTextArea")).unwrap();
    }
    rusqlite::Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key='repair_duplicate_sends_v1'", []).unwrap();
    let s = Store::open(&path).unwrap();
    let times: Vec<f64> = s.recent_edits(0.0, 10).unwrap().into_iter().map(|e| e.updated_at).collect();
    assert_eq!(times, vec![5000.0, 100.0]);
    assert_eq!(s.search("tale", 10).unwrap().len(), 2);
}

#[test]
fn an_earlier_go_marked_sent_when_the_box_still_held_its_text_is_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    let seen = |s: &mut Store, id: i64, at: f64| {
        s.log_event(&NewEvent { at, kind: "typing_end".into(), bundle_id: None, app_name: Some("Claude".into()), surface_id: None,
            snapshot_id: None, edit_id: Some(id), detail: serde_json::json!({ "outcome": "cleared" }) }).unwrap();
        s.log_event(&NewEvent { at: at + 40.0, kind: "typing_sent_seen".into(), bundle_id: None, app_name: Some("Claude".into()),
            surface_id: None, snapshot_id: None, edit_id: Some(id), detail: serde_json::json!({}) }).unwrap();
    };
    {
        let mut s = Store::open(&path).unwrap();
        // Left unsent, then sent from the box 40 s later; the chat showing it marked the first go too.
        let first = s.record_edit(&session("a", key, "check how it looks", &[], Outcome::Cleared, 100.0), &claude(), Some("AXTextArea")).unwrap();
        seen(&mut s, first, 100.0);
        let mut sent = session("b", key, "check how it looks", &[], Outcome::Cleared, 140.0);
        sent.before = sent.after.clone();
        sent.edit_count = 1;
        sent.started_at = 140.0;
        s.record_edit(&sent, &claude(), Some("AXTextArea")).unwrap();
        // A message only ever confirmed by the chat stays sent.
        let other = s.record_edit(&session("c", key, "a real send", &[], Outcome::Cleared, 3000.0), &claude(), Some("AXTextArea")).unwrap();
        seen(&mut s, other, 3000.0);
    }
    rusqlite::Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key='repair_superseded_seen_v1'", []).unwrap();
    let s = Store::open(&path).unwrap();
    let rows: Vec<(f64, String)> = s.recent_edits(0.0, 10).unwrap().into_iter().map(|e| (e.updated_at, e.outcome)).collect();
    assert_eq!(rows, vec![(3000.0, "cleared".into()), (140.0, "cleared".into()), (100.0, "blurred".into())]);
    let evs = s.events(0.0, f64::MAX, 100).unwrap();
    assert_eq!(evs.iter().filter(|e| e.kind == "typing_sent_seen").count(), 1);
    assert!(evs.iter().any(|e| e.kind == "typing_end" && e.at == 100.0 && e.detail["outcome"] == "blurred"));
}

#[test]
fn a_replaced_hint_and_a_deleted_gmail_draft_are_repaired_to_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    let chat_key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    let gmail = SurfaceInfo { bundle_id: "com.apple.Safari".into(), app_name: "Safari".into(), window_title: "Position - me@gmail.com - Gmail".into(),
        url: Some("https://mail.google.com/mail/u/0/#inbox/x".into()), is_browser: true, is_private_window: false };
    let mail_key = "com.apple.Safari|Position - me@gmail.com - Gmail|AXWebArea > AXTextArea|Message Body";
    let fill = |s: &mut Store, at: f64, bundle: &str, before: &str, draft: &str| {
        s.log_event(&NewEvent { at, kind: "fill".into(), bundle_id: Some(bundle.into()), app_name: None, surface_id: None, snapshot_id: None,
            edit_id: None, detail: serde_json::json!({ "ok": true, "ms": 2000, "field_before": before, "draft": draft }) }).unwrap();
    };
    {
        let mut s = Store::open(&path).unwrap();
        // Gmail: the draft deleted 5 s after the fill wrote it; then the hint replaced by the next fill.
        fill(&mut s, 200.0, "com.apple.Safari", "\n", "Thanks, Ryan. Talk later!");
        s.record_edit(&session("a", mail_key, "Thanks, Ryan. Talk later!", &[], Outcome::Cleared, 205.0), &gmail, Some("AXTextArea")).unwrap();
        fill(&mut s, 220.0, "com.apple.Safari", "tell him about the slides", "Hi Ryan, I prepared the slides");
        s.record_edit(&session("b", mail_key, "tell him about the slides", &[], Outcome::Cleared, 224.0), &gmail, Some("AXTextArea")).unwrap();
        // Claude: a fill draft accepted and sent from the box stays sent.
        fill(&mut s, 300.0, "com.anthropic.claudefordesktop", "\n", "Please rebuild and run the suite");
        s.record_edit(&session("c", chat_key, "Please rebuild and run the suite", &[], Outcome::Cleared, 303.0), &claude(), Some("AXTextArea")).unwrap();
    }
    rusqlite::Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key='repair_fill_clears_v1'", []).unwrap();
    let s = Store::open(&path).unwrap();
    let rows: Vec<(f64, String)> = s.recent_edits(0.0, 10).unwrap().into_iter().map(|e| (e.updated_at, e.outcome)).collect();
    assert_eq!(rows, vec![(303.0, "cleared".into()), (224.0, "blurred".into()), (205.0, "blurred".into())]);
}

#[test]
fn typing_in_secret_fields_recorded_before_the_rule_is_never_returned() {
    let (_d, mut s) = temp_store();
    let safari = SurfaceInfo { bundle_id: "com.apple.Safari".into(), app_name: "Safari".into(), window_title: "Login".into(), url: None, is_browser: true, is_private_window: false };
    s.record_edit(&session("o", "com.apple.Safari|Login|AXWebArea > AXTextField|Kod SMS z 15.12.2026", "81026622", &[], Outcome::Blurred, 100.0), &safari, Some("AXTextField")).unwrap();
    s.record_edit(&session("m", "com.apple.Safari|Login|AXWebArea > AXTextArea|Message", "hello there friend", &[], Outcome::Blurred, 110.0), &safari, Some("AXTextArea")).unwrap();
    let rows = s.edits_between(0.0, 1000.0, None, 10).unwrap();
    assert_eq!(rows.iter().map(|e| e.after.as_str()).collect::<Vec<_>>(), vec!["hello there friend"]);
    assert!(s.search("81026622", 10).unwrap().is_empty());
    assert_eq!(rows[0].field_key, "com.apple.Safari|Login|AXWebArea > AXTextArea|Message");
}

#[test]
fn drafts_are_paired_with_what_was_finally_sent() {
    let (_d, mut s) = temp_store();
    let key = "com.anthropic.claudefordesktop|Claude|AXWindow > AXTextArea|Prompt";
    // Lens's own fill wrote a draft at 100; the user cut it down and sent it.
    s.log_event(&NewEvent { at: 100.0, kind: "fill".into(), bundle_id: Some("com.anthropic.claudefordesktop".into()), app_name: Some("Claude".into()),
        surface_id: None, snapshot_id: None, edit_id: None,
        detail: serde_json::json!({ "ok": true, "field_before": "tell him slides", "draft": "Hi Ryan, I prepared the slides for our call later today." }) }).unwrap();
    let mut a = session("a", key, "Hi Ryan, slides are ready for later", &[], Outcome::Cleared, 110.0);
    a.started_at = 100.5;
    a.pasted = "Hi Ryan, I prepared the slides for our call later today.".into();
    s.record_edit(&a, &claude(), Some("AXTextArea")).unwrap();
    // Text pasted from elsewhere (another assistant), sent unchanged.
    let mut b = session("b", key, "Here is the summary you asked for, with the three points.", &[], Outcome::Cleared, 300.0);
    b.pasted = b.after.clone();
    s.record_edit(&b, &claude(), Some("AXTextArea")).unwrap();
    // Plain typing is not a draft.
    s.record_edit(&session("c", key, "typed by hand", &[], Outcome::Cleared, 400.0), &claude(), Some("AXTextArea")).unwrap();
    let pairs = s.draft_pairs(0.0, 1000.0, 10).unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!((pairs[0].source.as_str(), pairs[0].edited, pairs[0].status.as_str()), ("pasted", false, "sent"));
    assert_eq!((pairs[1].source.as_str(), pairs[1].edited, pairs[1].status.as_str()), ("lens", true, "sent"));
    assert_eq!(pairs[1].hint, "tell him slides");
    assert_eq!(pairs[1].final_text, "Hi Ryan, slides are ready for later");
}

#[test]
fn search_finds_other_word_forms() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("Faktura nr 12 za listopad, do zapłaty 3901 PLN", "Faktury", ""), 100.0).unwrap();
    let hits = s.search("fakturę listopad", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].matched, "word_forms");
    assert_eq!(s.search("faktura listopad", 10).unwrap()[0].matched, "exact");
}

#[test]
fn search_with_an_extra_word_still_finds_the_page() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input("Board meeting notes for Monday: budget and venue", "Board notes", ""), 100.0).unwrap();
    s.record_snapshot(&input("Grocery list: milk, bread", "Groceries", ""), 100.0).unwrap();
    let hits = s.search("board meeting notes agenda", 10).unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].matched, "some_words");
    assert!(s.search("private stuff", 10).unwrap().is_empty(), "two-word queries need every word");
}

#[test]
fn search_returns_one_hit_per_page_with_its_versions() {
    let (_d, mut s) = temp_store();
    for i in 0..5 {
        s.record_snapshot(&input(&format!("Viktor launch case, draft {i}"), "Launch case", ""), 100.0 + i as f64 * 100.0).unwrap();
    }
    s.record_snapshot(&input("Viktor changelog notes", "Changelog", ""), 50.0).unwrap();
    let hits = s.search("viktor", 10).unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    let case = hits.iter().find(|h| h.window_title == "Launch case").unwrap();
    assert_eq!(case.versions, 5);
    assert!(case.last_seen >= 500.0 && case.first_seen <= 100.0);
}

#[test]
fn search_narrows_to_a_site() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input_on("pricing plans page", surface("Pricing", Some("https://www.viktor.com/pricing"), "com.apple.Safari"), ""), 100.0).unwrap();
    s.record_snapshot(&input_on("pricing discussion", surface("Notes", Some("https://github.com/x"), "com.apple.Safari"), ""), 100.0).unwrap();
    let f = SearchFilter { domain: Some("viktor.com".into()), ..Default::default() };
    let hits = s.search_with("pricing", &f, 10).unwrap();
    assert_eq!(hits.iter().map(|h| h.window_title.as_str()).collect::<Vec<_>>(), vec!["Pricing"]);
}

#[test]
fn page_versions_lists_every_snapshot_of_the_page_in_time_order() {
    let (_d, mut s) = temp_store();
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(s.record_snapshot(&input(&format!("Spec draft {i}"), "Spec", ""), 100.0 + i as f64 * 100.0).unwrap().snapshot_id);
    }
    s.record_snapshot(&input("Other page", "Other", ""), 150.0).unwrap();
    let v = s.page_versions(ids[1], 50).unwrap();
    assert_eq!(v.iter().map(|x| x.id).collect::<Vec<_>>(), ids);
}

#[test]
fn draft_stats_count_what_became_of_lens_drafts() {
    let (_d, mut s) = temp_store();
    let key = "com.tinyspeck.slackmacgap|Slack|AXWindow > AXTextArea|Message";
    let slack = SurfaceInfo { bundle_id: "com.tinyspeck.slackmacgap".into(), app_name: "Slack".into(), window_title: "Anna (DM)".into(), url: None, is_browser: false, is_private_window: false };
    let mut put = |at: f64, draft: &str, fin: &str, out: Outcome, id: &str| {
        s.log_event(&NewEvent { at, kind: "fill".into(), bundle_id: Some("com.tinyspeck.slackmacgap".into()), app_name: Some("Slack".into()),
            surface_id: None, snapshot_id: None, edit_id: None, detail: serde_json::json!({ "ok": true, "draft": draft }) }).unwrap();
        let mut e = session(id, key, fin, &[], out, at + 10.0);
        e.started_at = at + 1.0;
        e.pasted = draft.into();
        s.record_edit(&e, &slack, Some("AXTextArea")).unwrap();
    };
    put(100.0, "Sure, Friday works for the venue list.", "Sure, Friday works for the venue list.", Outcome::Cleared, "a");
    put(200.0, "Thanks, see you at 5 today", "Thanks, see you at 6 today", Outcome::Cleared, "b");
    put(300.0, "Long draft nobody wanted to send today", "Long draft nobody wanted to send today", Outcome::Blurred, "c");
    let st = s.draft_stats(0.0).unwrap();
    assert_eq!((st.lens_drafts, st.sent_as_is, st.edited_sent, st.not_sent), (3, 1, 1, 1));
    assert!((st.mean_edit_ratio - (1.0 / 6.0) / 2.0).abs() < 1e-6, "{}", st.mean_edit_ratio);
}

#[test]
fn session_for_a_web_app_finds_its_browser_windows_by_title_or_address() {
    let (_d, mut s) = temp_store();
    let safari = |t: &str, u: &str| SurfaceInfo { app_name: "Safari".into(), ..surface(t, Some(u), "com.apple.Safari") };
    s.record_snapshot(&input_on("thread about the venue", safari("executive-board (Channel) - Slack", "https://app.slack.com/client/T1/C1"), ""), 100.0).unwrap();
    s.record_snapshot(&input_on("an unrelated article", safari("News", "https://example.com/a"), ""), 150.0).unwrap();
    s.record_snapshot(&input_on("inbox listing", safari("Inbox (3) - mail", "https://mail.google.com/mail/u/0/"), ""), 200.0).unwrap();
    let texts = |app: &str| s.session(app, 50.0, 400.0, 10).unwrap().into_iter().map(|r| r.text).collect::<Vec<_>>();
    assert_eq!(texts("Slack"), vec!["thread about the venue"]);
    assert_eq!(texts("Safari").len(), 3, "a real app name still wins");
    assert_eq!(s.apps_between(50.0, 400.0).unwrap(), vec![("Safari".to_string(), 3)]);
}

#[test]
fn people_who_leave_a_call_stay_in_its_record() {
    let (_d, mut s) = temp_store();
    let meet = || surface("Meet - Partnerships Kickoff", Some("https://meet.google.com/abc-defg-hij"), "com.apple.Safari");
    let call = |names: &[&str]| {
        let mut l = vec!["Partnerships Kickoff", "Turn off microphone", "Leave call", "Send a message", "Karol Wozniak 15:01 Hi guys"];
        l.extend_from_slice(names);
        l.join("\n")
    };
    let all = call(&["Stanislaw Tomaszewski", "Karol Wozniak", "Konrad Brzoskowski", "Antoni Malocha", "Yauheni Futryn"]);
    let r1 = s.record_snapshot(&input_on(&all, meet(), ""), 100.0).unwrap();
    // Three people leave: the grid now shows two tiles, and the count line changes.
    let later = call(&["Karol Wozniak", "Yauheni Futryn"]) + "\n4";
    let r2 = s.record_snapshot(&input_on(&later, meet(), ""), 110.0).unwrap();
    assert_eq!(r1.snapshot_id, r2.snapshot_id, "still one record for the call");
    let text = s.snapshot(r2.snapshot_id).unwrap().unwrap().text;
    for name in ["Stanislaw Tomaszewski", "Konrad Brzoskowski", "Antoni Malocha", "Karol Wozniak"] {
        assert!(text.contains(name), "{name} kept: {text}");
    }
    assert_eq!(s.search("Brzoskowski", 5).unwrap().len(), 1, "a name that left is still searchable");
    // The same content seen again (hash match) keeps the merged lines too.
    let r3 = s.record_snapshot(&input_on(&later, meet(), ""), 120.0).unwrap();
    assert!(s.snapshot(r3.snapshot_id).unwrap().unwrap().text.contains("Antoni Malocha"));
}

#[test]
fn counters_and_clock_lines_that_change_do_not_pile_up() {
    let (_d, mut s) = temp_store();
    let page = |t: &str| format!("Dashboard\nOrders today\nRevenue by region\nTop products this week\n{t}\n3 minutes ago");
    let mut id = 0;
    for (i, t) in ["12", "13", "14", "15:01", "15:02"].iter().enumerate() {
        id = s.record_snapshot(&input_on(&page(t), surface("Dash", None, "com.example"), ""), 100.0 + i as f64).unwrap().snapshot_id;
    }
    let text = s.snapshot(id).unwrap().unwrap().text;
    assert_eq!(text, page("15:02"), "single-token and clock lines are not kept");
}

#[test]
fn search_shows_the_latest_version_of_a_note_typed_in_several_sessions() {
    let (_d, mut s) = temp_store();
    let note = SurfaceInfo { bundle_id: "com.apple.TextEdit".into(), app_name: "TextEdit".into(), window_title: "Trial.txt".into(),
        url: None, is_browser: false, is_private_window: false };
    let key = "com.apple.TextEdit|Trial.txt|AXWindow > AXTextArea|";
    let first = "questions for the trial call\nSalary?\nEnterprise sales?";
    let last = "questions for the trial call\nSalary?\nEnterprise sales?\nHow long hiring takes?\nHow salary is structured";
    s.record_edit(&session("a", key, first, &[], Outcome::Idle, 1000.0), &note, Some("AXTextArea")).unwrap();
    s.record_edit(&session("b", key, last, &[], Outcome::Blurred, 5000.0), &note, Some("AXTextArea")).unwrap();
    let f = lens_core::store::SearchFilter::default();
    let edits: Vec<_> = s.search_with("trial call salary", &f, 10).unwrap().into_iter().filter(|h| h.outcome.is_some()).collect();
    assert_eq!(edits.len(), 1, "one hit for the note: {edits:?}");
    assert!(edits[0].text.as_deref().unwrap().contains("How long hiring takes"), "latest text: {:?}", edits[0].text);
    assert_eq!(edits[0].versions, 2);
    // Asked about a time before the later session: the version as it was then.
    let early = lens_core::store::SearchFilter { until: Some(2000.0), ..Default::default() };
    let e: Vec<_> = s.search_with("trial call salary", &early, 10).unwrap().into_iter().filter(|h| h.outcome.is_some()).collect();
    assert!(!e[0].text.as_deref().unwrap().contains("hiring"));
    // Another unsent draft later in the same box is not a version of the note.
    s.record_edit(&session("x", key, "completely different shopping list eggs milk", &[], Outcome::Idle, 5500.0), &note, Some("AXTextArea")).unwrap();
    let again: Vec<_> = s.search_with("trial call salary", &f, 10).unwrap().into_iter().filter(|h| h.outcome.is_some()).collect();
    assert!(again[0].text.as_deref().unwrap().contains("How long hiring takes"), "{again:?}");
    // Sent messages in one box are separate messages, never merged.
    let chat = "com.tinyspeck|general|AXTextArea|Message";
    s.record_edit(&session("c", chat, "the trial call salary is fine", &[], Outcome::Cleared, 6000.0), &note, Some("AXTextArea")).unwrap();
    s.record_edit(&session("d", chat, "trial call salary moved to friday", &[], Outcome::Cleared, 7000.0), &note, Some("AXTextArea")).unwrap();
    let sent = s.search_with("trial call salary", &f, 10).unwrap().into_iter().filter(|h| h.outcome.as_deref() == Some("cleared")).count();
    assert_eq!(sent, 2);
}

#[test]
fn a_send_is_checked_against_the_chat_read_afterwards() {
    let (_d, mut s) = temp_store();
    let wa = || SurfaceInfo { bundle_id: "net.whatsapp.WhatsApp".into(), app_name: "WhatsApp".into(), window_title: "WhatsApp".into(),
        url: None, is_browser: false, is_private_window: false };
    let key = "net.whatsapp.WhatsApp|WhatsApp|AXGroup > AXTextArea|Compose message";
    let gone = s.record_edit(&session("a", key, "Quick perk for members: DM me for the private registration link!", &[], Outcome::Cleared, 1000.0), &wa(), Some("AXTextArea")).unwrap();
    let real = s.record_edit(&session("b", key, "Free tickets to the conference in Helsinki, link inside", &[], Outcome::Cleared, 1100.0), &wa(), Some("AXTextArea")).unwrap();
    let never = s.record_edit(&session("c", key, "a message nobody ever saw on screen afterwards at all", &[], Outcome::Cleared, 9000.0), &wa(), Some("AXTextArea")).unwrap();
    s.record_snapshot(&input_on("General\nAntoni: house party friday\nYou: Free tickets to the conference in Helsinki, link inside\nSent", wa(), ""), 1200.0).unwrap();
    assert_eq!(s.seen_after_send(real).unwrap(), Some(true));
    assert_eq!(s.seen_after_send(gone).unwrap(), Some(false), "chat read again, text not in it");
    assert_eq!(s.seen_after_send(never).unwrap(), None, "chat never read again: unknown");
}

#[test]
fn invisible_direction_marks_in_app_names_do_not_break_the_app_filter() {
    let (_d, mut s) = temp_store();
    let wa = SurfaceInfo { bundle_id: "net.whatsapp.WhatsApp".into(), app_name: "\u{200e}WhatsApp".into(),
        window_title: "\u{200e}WhatsApp".into(), url: None, is_browser: false, is_private_window: false };
    s.record_snapshot(&input_on("General\nfree tickets to the conference", wa, ""), 10.0).unwrap();
    let f = lens_core::store::SearchFilter { app: Some("whatsapp".into()), ..Default::default() };
    let hits = s.search_with("tickets", &f, 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].app_name, "WhatsApp");
    assert_eq!(hits[0].window_title, "WhatsApp");
}

#[test]
fn a_page_hit_shows_its_latest_matching_version_not_an_earlier_denser_one() {
    let (_d, mut s) = temp_store();
    let chat = || surface("Venture notes", Some("app://-/index.html"), "com.openai.codex");
    // An early, short reply matches the words densely; the chat later grows a new reply and the
    // old one scrolls off (a different page text each time, so they are separate versions).
    let early = "Ask one partner to cover dinner. I'd test Market One Capital first.";
    let late = "Who I'd ask first to cover dinner\n1. Market One Capital via Adam, the warmest ask\n2. Inovo via Patryk\n3. Credo Ventures, builders beyond Warsaw\nDraft for Dawid: Inovo could cover dinner";
    let a = s.record_snapshot(&input_on(early, chat(), ""), 100.0).unwrap().snapshot_id;
    let b = s.record_snapshot(&input_on(late, chat(), ""), 5000.0).unwrap().snapshot_id;
    assert_ne!(a, b);
    let hits = s.search_with("cover dinner market capital", &lens_core::store::SearchFilter::default(), 10).unwrap();
    assert_eq!(hits.len(), 1, "one hit per page");
    assert_eq!(hits[0].id, b, "the latest version that matches");
    assert_eq!(hits[0].earlier_id, Some(a), "and the best-matching earlier one");
    assert_eq!(hits[0].versions, 2);
    // Asked about the time of the early reply: that version.
    let then = lens_core::store::SearchFilter { until: Some(200.0), ..Default::default() };
    assert_eq!(s.search_with("cover dinner market capital", &then, 10).unwrap()[0].id, a);
}

fn raw(dir: &tempfile::TempDir) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.path().join("lens.db")).unwrap()
}

#[test]
fn the_search_index_keeps_no_second_copy_of_the_text() {
    let (d, mut s) = temp_store();
    s.record_snapshot(&input("Renewal with Acme: 40k", "Q1", ""), 1.0).unwrap();
    let copies: i64 = raw(&d).query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('snapshots_fts_content','edits_fts_content')", [], |r| r.get(0)).unwrap();
    assert_eq!(copies, 0);
    assert_eq!(s.search("acme", 10).unwrap().len(), 1);
}

#[test]
fn a_database_with_the_old_index_is_rebuilt_once_and_finds_everything_it_did() {
    let (d, mut s) = temp_store();
    s.record_snapshot(&input_on("Umowa z firmą Acme", surface("Oferta", Some("https://acme.com/x"), "com.apple.Safari"), ""), 10.0).unwrap();
    // A screen redrawn many times: every fragment repeats nearly the same lines.
    let screens: Vec<String> = (0..60).map(|i| format!("build step {i} done\n{}", "the same status line of the tool, long enough to matter\n".repeat(3))).collect();
    let frags: Vec<&str> = screens.iter().map(String::as_str).collect();
    s.record_edit(&session("e1", "com.apple.Notes|w|AXTextArea|", "final words", &frags, Outcome::Blurred, 20.0), &surface("Plan", None, "com.apple.Notes"), Some("AXTextArea")).unwrap();
    s.record_edit(&session("e2", "com.apple.Notes|w|AXTextArea|", "short one", &["we can do 30% off"], Outcome::Blurred, 30.0), &surface("Plan", None, "com.apple.Notes"), Some("AXTextArea")).unwrap();
    drop(s);
    let c = raw(&d);
    c.execute_batch(
        "DROP TABLE snapshots_fts; DROP TABLE edits_fts;
         CREATE VIRTUAL TABLE snapshots_fts USING fts5(text, window_title, app_name, url, tokenize='unicode61 remove_diacritics 2');
         CREATE VIRTUAL TABLE edits_fts USING fts5(after_text, deleted, window_title, app_name, tokenize='unicode61 remove_diacritics 2');
         INSERT INTO snapshots_fts(rowid, text, window_title, app_name, url) SELECT n.id, n.text, s.window_title, s.app_name, coalesce(s.url,'') FROM snapshots n JOIN surfaces s ON s.id=n.surface_id;
         INSERT INTO edits_fts(rowid, after_text, deleted, window_title, app_name) SELECT e.id, e.after_text, e.deleted_fragments, s.window_title, s.app_name FROM edits e JOIN surfaces s ON s.id=e.surface_id;").unwrap();
    c.execute("UPDATE edits SET deleted_fragments=?1 WHERE session_id='e1'", [serde_json::to_string(&screens).unwrap()]).unwrap();
    drop(c);

    let s = Store::open(&d.path().join("lens.db")).unwrap();
    let copies: i64 = raw(&d).query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('snapshots_fts_content','edits_fts_content')", [], |r| r.get(0)).unwrap();
    assert_eq!(copies, 0);
    for q in ["umowa", "firma acme", "oferta", "final words", "30% off", "step 0", "step 41"] {
        assert_eq!(s.search(q, 10).unwrap().len(), 1, "{q}");
    }
    let edits = s.recent_edits(0.0, 10).unwrap();
    let long: usize = edits.iter().find(|e| e.after == "final words").unwrap().deleted_fragments.iter().map(String::len).sum();
    assert!(long < 2500, "repeated lines are kept once: {long} bytes");
    assert_eq!(edits.iter().find(|e| e.after == "short one").unwrap().deleted_fragments, vec!["we can do 30% off".to_string()]);
}

#[test]
fn a_screen_that_outgrows_one_row_keeps_its_older_lines() {
    let (_d, mut s) = temp_store();
    // A terminal: all of its text is in the focused field, so every read has the same stable hash.
    let mut at = 0.0;
    for part in 0..8 {
        let value: String = (0..150).map(|i| format!("part {part} line {i} output of a long running command, unique{part}x{i}\n")).collect();
        s.record_snapshot(&input(&format!("Shell\n{value}"), "zsh", &value), at).unwrap();
        at += 2.0;
    }
    for q in ["unique0x3", "unique4x149", "unique7x10"] {
        assert_eq!(s.search(q, 10).unwrap().len(), 1, "{q}");
    }
}

#[test]
fn a_hit_snippet_shows_the_matched_words_in_brackets() {
    let (_d, mut s) = temp_store();
    s.record_snapshot(&input(&format!("{} Faktury za grudzień {}", "x ".repeat(400), "y ".repeat(400)), "Finanse", ""), 1.0).unwrap();
    let h = &s.search("faktura", 10).unwrap()[0];
    assert!(h.snippet.contains("[Faktury]"), "{}", h.snippet);
    assert!(h.snippet.chars().count() < 200);
    // A match in the title only still shows the start of the page.
    assert!(!s.search("finanse", 10).unwrap()[0].snippet.is_empty());
}

#[test]
fn messages_typed_in_a_window_do_not_bury_the_page_a_search_names() {
    let (_d, mut s) = temp_store();
    let page = surface("Board meeting agenda - Docs", Some("https://docs.example.com/1"), "com.apple.Safari");
    s.record_snapshot(&input_on(&format!("Agenda for Thursday\n{}", "a paragraph of the long document about plans\n".repeat(80)), page, ""), 10.0).unwrap();
    for i in 0..12 {
        let e = session(&format!("m{i}"), &format!("com.anthropic.claudefordesktop|w{i}|AXTextArea|Prompt"), &format!("ok thanks go on {i}"), &[], Outcome::Cleared, 100.0 + i as f64);
        s.record_edit(&e, &surface("Board meeting", None, "com.anthropic.claudefordesktop"), Some("AXTextArea")).unwrap();
    }
    let hits = s.search("board meeting", 20).unwrap();
    let at = hits.iter().position(|h| h.kind == HitKind::Snapshot).unwrap();
    assert!(at < 2, "the page is at place {at}");
    // A message whose own words match still comes first.
    let said = session("said", "com.apple.Notes|w|AXTextArea|", "the board meeting moved to Friday", &[], Outcome::Cleared, 500.0);
    s.record_edit(&said, &surface("Anna", None, "com.apple.Notes"), Some("AXTextArea")).unwrap();
    let typed: Vec<_> = s.search("board meeting", 20).unwrap().into_iter().filter(|h| h.kind == HitKind::Edit).collect();
    assert_eq!(typed[0].text.as_deref(), Some("the board meeting moved to Friday"));
}

#[test]
fn a_long_gap_after_a_moment_is_reported_and_a_short_pause_is_not() {
    let (_d, mut s) = temp_store();
    let mut log = |at: f64, kind: &str| {
        s.log_event(&NewEvent { at, kind: kind.into(), bundle_id: None, app_name: None, surface_id: None, snapshot_id: None, edit_id: None,
            detail: serde_json::json!({ "reason": "user idle" }) }).unwrap();
    };
    log(1000.0, "app_switch");
    log(1100.0, "paused");
    log(1300.0, "app_switch");
    log(2000.0, "paused");
    log(2005.0, "paused");
    log(9000.0, "app_switch");
    log(9100.0, "paused");
    assert_eq!(s.gap_after(1050.0).unwrap(), Some((2000.0, 9000.0)));
    assert_eq!(s.gap_after(100.0).unwrap(), None, "the gap began much later");
    assert_eq!(s.gap_after(9050.0).unwrap(), None, "still paused now, not a known gap");
}

#[test]
fn a_page_keeps_its_name_when_its_window_says_only_the_app_for_a_moment() {
    let (_d, mut s) = temp_store();
    let at = |title: &str| SurfaceInfo { window_title: title.into(), ..claude() };
    s.record_snapshot(&input_on("Trip plan\nbook the train", at("Trip plan - Claude"), ""), 10.0).unwrap();
    s.record_snapshot(&input_on("Trip plan\nbook the train and hotel", at("Claude"), ""), 500.0).unwrap();
    assert_eq!(s.search("hotel", 5).unwrap()[0].window_title, "Trip plan - Claude");
    s.record_snapshot(&input_on("Trip plan\nbook the plane", at("Rome plan - Claude"), ""), 900.0).unwrap();
    assert_eq!(s.search("plane", 5).unwrap()[0].window_title, "Rome plan - Claude", "a real new name replaces it");
}

#[test]
fn chats_filed_under_one_app_window_are_split_by_name_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lens.db");
    let gpt = |title: &str| surface(title, Some("app://-/index.html"), "com.openai.codex");
    let (a, b, edit);
    {
        let mut s = Store::open(&path).unwrap();
        a = s.record_snapshot(&input_on("Venture notes\ncall Inovo about dinner", gpt("Venture notes"), ""), 100.0).unwrap();
        s.log_event(&NewEvent { at: 100.0, kind: "surface_enter".into(), bundle_id: None, app_name: None, surface_id: Some(a.surface_id),
            snapshot_id: None, edit_id: None, detail: serde_json::json!({ "title": "Venture notes" }) }).unwrap();
        // The text of a page updated in place starts with lines that dropped off it, then the title.
        b = s.record_snapshot(&input_on("an older line kept\nInstall tests\nrun the installer", gpt("Install tests"), ""), 900.0).unwrap();
        s.log_event(&NewEvent { at: 900.0, kind: "snapshot".into(), bundle_id: None, app_name: None, surface_id: Some(b.surface_id),
            snapshot_id: Some(b.snapshot_id), edit_id: None, detail: serde_json::json!({}) }).unwrap();
        s.log_event(&NewEvent { at: 905.0, kind: "text_focus".into(), bundle_id: None, app_name: None, surface_id: Some(a.surface_id),
            snapshot_id: None, edit_id: None, detail: serde_json::json!({}) }).unwrap();
        s.record_edit(&session("x", "com.openai.codex|Install tests|AXTextArea|Ask", "use the beta channel", &[], Outcome::Cleared, 910.0),
            &gpt("Install tests"), Some("AXTextArea")).unwrap();
        edit = s.recent_edits(0.0, 5).unwrap()[0].id;
        s.record_snapshot(&input_on("Trip plan - Claude Code\nbook the train", claude(), ""), 2000.0).unwrap();
    }
    // As it was stored before: everything on the first chat's row, under the last chat's name.
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(&format!(
        "UPDATE snapshots SET surface_id={0} WHERE surface_id={1}; UPDATE events SET surface_id={0} WHERE surface_id={1};
         UPDATE edits SET surface_id={0} WHERE surface_id={1}; DELETE FROM surfaces WHERE id={1};
         UPDATE surfaces SET surface_key='old', window_title='Install tests' WHERE id={0};
         DELETE FROM meta WHERE key='repair_app_windows_v1';", a.surface_id, b.surface_id)).unwrap();
    drop(raw);
    for _ in 0..2 {
        let mut s = Store::open(&path).unwrap();
        let title = |s: &Store, q: &str| {
            let mut v: Vec<String> = s.search(q, 5).unwrap().iter().map(|h| h.window_title.clone()).collect();
            v.dedup();
            v
        };
        assert_eq!(title(&s, "Inovo"), ["Venture notes"]);
        assert_eq!(title(&s, "installer"), ["Install tests"]);
        assert_eq!(s.edit(edit).unwrap().unwrap().window_title, "Install tests");
        assert_eq!(title(&s, "train"), ["Trip plan - Claude Code"]);
        let ev = s.events(0.0, f64::MAX, 10).unwrap();
        let on = |k: &str| ev.iter().find(|e| e.kind == k).unwrap().surface_id;
        assert_ne!(on("surface_enter"), on("snapshot"));
        assert_eq!(on("text_focus"), on("snapshot"), "an event with no name of its own follows the chat before it");
        // New reads land on the repaired rows.
        let again = s.record_snapshot(&input_on("Venture notes\ncall Inovo about dinner", gpt("Venture notes"), ""), 5000.0).unwrap();
        assert_eq!(again.snapshot_id, a.snapshot_id);
    }
}

#[test]
fn corrections_are_what_the_user_made_of_drafts_to_people() {
    let (_d, mut s) = temp_store();
    let slack = SurfaceInfo { bundle_id: "com.tinyspeck.slackmacgap".into(), app_name: "Slack".into(), window_title: "Anna (DM) - Slack".into(), url: None, ..claude() };
    let key = "com.tinyspeck.slackmacgap|Anna (DM)|AXWindow > AXTextArea|Message";
    let fill = |at: f64, draft: &str| NewEvent { at, kind: "fill".into(), bundle_id: Some("com.tinyspeck.slackmacgap".into()), app_name: Some("Slack".into()),
        surface_id: None, snapshot_id: None, edit_id: None, detail: serde_json::json!({ "ok": true, "title": "\u{200e}Anna (DM) - 1 new item - Slack", "field_before": "", "draft": draft }) };
    let mut send = |id: &str, pasted: &str, text: &str, at: f64| {
        let mut e = session(id, key, text, &[], Outcome::Cleared, at);
        e.started_at = at - 5.0;
        e.pasted = pasted.into();
        s.record_edit(&e, &slack, Some("AXTextArea")).unwrap();
    };
    // A draft pasted from another tool and corrected.
    send("a", "Could you kindly confirm the venue booking for Thursday?", "is the venue booking confirmed for Thursday?", 1000.0);
    // Sent as it was: nothing to learn.
    send("b", "The invoices went out this morning.", "The invoices went out this morning.", 2000.0);
    // A pasted link inside the user's own message is not a draft of it.
    send("c", "https://example.com/some/long/link/to/a/page", "have a look at this one before we meet, I think the second part is what we need", 3000.0);
    // Lens's draft was thrown away and the message written by hand.
    send("d", "", "which caterer did you use, and what did lunch cost per person?", 4060.0);
    // Thrown away for a message about something else.
    send("e", "", "lunch at one?", 5060.0);
    for (at, d) in [(4000.0, "Thanks! I'd love to hear how you handled the caterer and what lunch cost."), (5000.0, "Thanks for sharing the budget overview, looks great.")] {
        s.log_event(&fill(at, d)).unwrap();
    }
    let got: Vec<(String, String)> = s.corrections(0.0, 10).unwrap().into_iter().map(|c| (c.draft, c.sent)).collect();
    assert_eq!(got, vec![
        ("Thanks! I'd love to hear how you handled the caterer and what lunch cost.".to_string(), "which caterer did you use, and what did lunch cost per person?".to_string()),
        ("Could you kindly confirm the venue booking for Thursday?".to_string(), "is the venue booking confirmed for Thursday?".to_string()),
    ]);
}

#[test]
fn a_message_scrolled_away_keeps_the_name_of_who_wrote_it() {
    let (_d, mut s) = temp_store();
    let chat = |msgs: &[(&str, &str, &str)]| {
        let mut l = vec!["Team chat".to_string(), "Channels".into(), "Search the team".into()];
        l.extend(msgs.iter().flat_map(|(who, at, text)| [who.to_string(), at.to_string(), text.to_string()]));
        l.join("\n")
    };
    let all = [("Kim Berg", "9:01 AM", "The pump is paid for"), ("Lee Park", "9:05 AM", "Great, I will tell them"), ("Kim Berg", "9:09 AM", "Can you also book the van?"),
        ("Lee Park", "9:12 AM", "The van is booked now"), ("Kim Berg", "9:15 AM", "Perfect, see you there"), ("Lee Park", "9:20 AM", "On my way to you")];
    let page = || surface("general - Chat", None, "com.example.chat");
    s.record_snapshot(&input_on(&chat(&all[..5]), page(), ""), 100.0).unwrap();
    s.record_snapshot(&input_on(&chat(&all[1..]), page(), ""), 105.0).unwrap();
    let id = s.record_snapshot(&input_on(&chat(&all[2..]), page(), ""), 110.0).unwrap().snapshot_id;
    let text = s.snapshot(id).unwrap().unwrap().text;
    assert!(text.starts_with("Kim Berg\n9:01 AM\nThe pump is paid for\nLee Park\n9:05 AM\nGreat, I will tell them\n"), "{text}");
    assert_eq!(text.matches("The pump is paid for").count(), 1);
}
