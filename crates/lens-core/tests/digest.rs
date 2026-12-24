use lens_core::digest::{activities, background_due, bullets, clean_title, day_input, day_messages, input, needs_digest, Cached};
use lens_core::store::{SnapshotRow, Store};
use lens_core::visits::visits;

fn snap(id: i64, app: &str, title: &str, url: Option<&str>, first: f64, last: f64, dwell: f64) -> SnapshotRow {
    SnapshotRow {
        id,
        app_name: app.into(),
        bundle_id: format!("b.{app}"),
        window_title: title.into(),
        url: url.map(Into::into),
        text: format!("{title}\n{}", "some readable line of page text\n".repeat(12)),
        first_seen: first,
        last_seen: last,
        duration: dwell,
        ..Default::default()
    }
}

#[test]
fn titles_lose_browser_suffixes_and_unread_counts() {
    assert_eq!(clean_title("Google Chrome", "Partner talent brief | OpenAI Hackathon - Google Chrome"), "Partner talent brief | OpenAI Hackathon");
    assert_eq!(clean_title("Google Chrome", "Inbox - Google Chrome - Jenya (Work)"), "Inbox");
    assert_eq!(clean_title("Slack", "(3) general - START Warsaw - Slack"), "general - START Warsaw");
    assert_eq!(clean_title("Safari", "Untitled"), "");
    assert_eq!(clean_title("Claude", "Claude"), "", "a title that only repeats the app name says nothing");
    assert_eq!(clean_title("Finder", "Downloads"), "Downloads");
}

#[test]
fn activities_group_by_app_and_page_with_most_time_first_and_drop_flashes() {
    // Newest first, as the store returns them.
    let rows = vec![
        snap(5, "Safari", "Post | LinkedIn", Some("https://linkedin.com/feed"), 300.0, 302.0, 2.0),
        snap(4, "Google Chrome", "Report - Google Chrome", Some("https://x.app/report"), 200.0, 290.0, 90.0),
        snap(3, "Claude", "Claude", None, 150.0, 199.0, 40.0),
        snap(2, "Google Chrome", "Report - Google Chrome", Some("https://x.app/report"), 100.0, 149.0, 45.0),
        snap(1, "Google Chrome", "about:blank - Google Chrome", Some("about:blank"), 99.0, 99.5, 0.5),
    ];
    let a = activities(&visits(&rows));
    let names: Vec<_> = a.iter().map(|x| (x.app.as_str(), x.topic.as_str())).collect();
    assert_eq!(names, vec![("Google Chrome", "Report"), ("Claude", ""), ("Safari", "Post | LinkedIn")]);
    assert_eq!(a[0].seconds, 135.0, "time in view adds up across returns");
    assert_eq!(a[0].visits, 2, "left for Claude and came back");
    assert_eq!(a[0].domain.as_deref(), Some("x.app"));
    assert_eq!(a[0].latest_id, 4);
}

#[test]
fn input_is_capped_and_carries_the_hour_and_typing() {
    let rows: Vec<SnapshotRow> = (0..40)
        .map(|i| snap(i, "Notes", &format!("note {i}"), None, i as f64 * 10.0, i as f64 * 10.0 + 9.0, 9.0))
        .collect();
    let a = activities(&visits(&rows));
    let texts: Vec<String> = a.iter().map(|_| "x".repeat(5000)).collect();
    let s = input("10:00 to 11:00", &a, &texts, &["Sent: see you Friday".to_string()], 6000);
    assert!(s.chars().count() <= 6000 + 400, "capped near the budget, got {}", s.chars().count());
    assert!(s.contains("10:00 to 11:00"));
    assert!(s.contains("see you Friday"), "typing goes first, it is what the person did");
}

#[test]
fn bullets_are_parsed_from_model_output() {
    let raw = "Here is the summary:\n- **Lens:** Built a dashboard.\n* **Email:** Replied to Anna.\n\n- \n• **Research:** Read about tunnels.";
    assert_eq!(bullets(raw), vec!["**Lens:** Built a dashboard.", "**Email:** Replied to Anna.", "**Research:** Read about tunnels."]);
    assert!(bullets("nothing useful").is_empty());
}

#[test]
fn digests_are_redone_only_when_the_hour_changed() {
    let hour_end = 3600.0;
    // Nothing captured: nothing to summarize.
    assert!(!needs_digest(None, 0, hour_end, 4000.0));
    assert!(needs_digest(None, 5, hour_end, 4000.0));
    // Written after the hour ended: final.
    let done = Cached { created_at: 3700.0, size: 5 };
    assert!(!needs_digest(Some(&done), 9, hour_end, 9000.0));
    // Written mid-hour, the hour is over and grew: redo.
    let partial = Cached { created_at: 3000.0, size: 5 };
    assert!(needs_digest(Some(&partial), 7, hour_end, 4000.0));
    assert!(!needs_digest(Some(&partial), 5, hour_end, 4000.0));
    // Current hour: at most every 15 minutes, and only if something new came in.
    assert!(!needs_digest(Some(&partial), 9, hour_end, 3300.0), "only 5 minutes old");
    assert!(needs_digest(Some(&Cached { created_at: 2000.0, size: 5 }), 9, hour_end, 3300.0));
}

#[test]
fn store_keeps_one_digest_per_hour() {
    let dir = std::env::temp_dir().join(format!("lens-digest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("t.db");
    let _ = std::fs::remove_file(&path);
    let s = Store::open(&path).unwrap();
    s.put_digest("2026-12-07T09", &["**A:** one.".into()], "m", 100.0, 3).unwrap();
    s.put_digest("2026-12-07T09", &["**A:** two.".into()], "m", 200.0, 4).unwrap();
    s.put_digest("2026-12-07T10", &["**B:** x.".into()], "m", 300.0, 1).unwrap();
    s.put_digest("2026-12-08T10", &["**C:** y.".into()], "m", 300.0, 1).unwrap();
    let d = s.digests("2026-12-07").unwrap();
    assert_eq!(d.len(), 2);
    let nine = &d["2026-12-07T09"];
    assert_eq!(nine.bullets, vec!["**A:** two.".to_string()]);
    assert_eq!(nine.cached.created_at, 200.0);
    assert_eq!(nine.cached.size, 4);
}

#[test]
fn untitled_windows_seen_briefly_are_left_out_even_with_a_site() {
    let rows = vec![
        snap(2, "Safari", "Safari", Some("https://example.com/"), 50.0, 55.0, 5.0),
        snap(1, "Notes", "Groceries", None, 0.0, 3.0, 3.0),
    ];
    let a = activities(&visits(&rows));
    assert_eq!(a.iter().map(|x| x.topic.as_str()).collect::<Vec<_>>(), vec!["Groceries"]);
}

#[test]
fn the_day_is_summarized_from_the_hour_bullets() {
    let hours = vec![
        ("09:00".to_string(), vec!["**Lens:** Built a dashboard.".to_string()]),
        ("10:00".to_string(), vec!["**Email:** Replied to Anna about pricing.".to_string()]),
    ];
    let s = day_input("Monday 7 December", &hours);
    assert!(s.contains("Monday 7 December") && s.contains("09:00") && s.contains("Replied to Anna"));
    let m = day_messages(&s);
    assert_eq!(m.len(), 2);
    assert!(m[0]["content"].as_str().unwrap().contains("whole day"));
}

#[test]
fn background_waits_for_the_hour_to_end_and_settle() {
    let hour_end = 3600.0;
    assert!(!background_due(None, 5, hour_end, 3000.0), "the hour is still running");
    assert!(!background_due(None, 5, hour_end, 3630.0), "a minute of grace for the last snapshot");
    assert!(background_due(None, 5, hour_end, 3700.0));
    assert!(!background_due(Some(&Cached { created_at: 3700.0, size: 5 }), 9, hour_end, 9000.0), "final already");
    assert!(!background_due(None, 0, hour_end, 9000.0), "nothing captured");
}

#[test]
fn each_send_names_the_page_read_just_before_it_in_another_app() {
    use lens_core::digest::{sends_with_context, Seen};
    let seen = vec![
        Seen { app: "Safari".into(), title: "Invoice 12 - Gmail".into(), start: 100.0, end: 160.0 },
        Seen { app: "Slack".into(), title: "Anna Nowak (DM)".into(), start: 160.0, end: 400.0 },
        Seen { app: "Notes".into(), title: "Old note".into(), start: 0.0, end: 10.0 },
    ];
    let sends = vec![(200.0, "Slack".to_string(), "Anna Nowak (DM)".to_string(), "paid the invoice".to_string()),
                     (5.0, "Notes".to_string(), "Old note".to_string(), "hello".to_string())];
    let lines = sends_with_context(&sends, &seen);
    assert_eq!(lines[0], "Slack · Anna Nowak (DM): \"paid the invoice\" (after Safari · Invoice 12 - Gmail)");
    assert_eq!(lines[1], "Notes · Old note: \"hello\"");
}

#[test]
fn a_week_is_summarized_from_its_days() {
    use lens_core::digest::{week_input, week_messages};
    let input = week_input("Week 51, 14 to 20 December 2026", &[("Monday 14".into(), vec!["**Lens:** Fixed sends.".into()])]);
    assert!(input.contains("Monday 14") && input.contains("Fixed sends"));
    let m = week_messages(&input);
    assert!(m[0]["content"].as_str().unwrap().contains("week"));
}

#[test]
fn summaries_match_any_form_of_the_words() {
    use lens_core::digest::summary_matches;
    let b = vec!["**Faktury:** Sent the November invoices to the accountant.".to_string()];
    assert!(summary_matches(&b, "invoice november"));
    assert!(summary_matches(&b, "faktura"));
    assert!(!summary_matches(&b, "budget"));
    assert!(summary_matches(&b, "invoice accountant budget"), "most of 3+ words is enough");
}

#[test]
fn a_slack_channel_has_one_title_whatever_is_unread() {
    use lens_core::digest::clean_title;
    assert_eq!(clean_title("Slack", "general (Channel) - Team - 2 new items - Slack"), clean_title("Slack", "general (Channel) - Team - Slack"));
    assert_eq!(clean_title("Safari", "general (Channel) - Team - 1 new item - Slack"), "general (Channel) - Team - Slack");
    assert_eq!(clean_title("Safari", "What's new items list"), "What's new items list");
}
