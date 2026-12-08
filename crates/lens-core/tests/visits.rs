use lens_core::store::SnapshotRow;
use lens_core::visits::{tail, visits};

fn snap(id: i64, app: &str, title: &str, url: Option<&str>, text: &str, first: f64, last: f64) -> SnapshotRow {
    SnapshotRow {
        id,
        app_name: app.into(),
        bundle_id: format!("b.{app}"),
        window_title: title.into(),
        url: url.map(Into::into),
        text: text.into(),
        first_seen: first,
        last_seen: last,
        ..Default::default()
    }
}

fn long(s: &str) -> String {
    format!("{s}\n{}", "content line that is long enough to count\n".repeat(10))
}

#[test]
fn consecutive_snapshots_of_one_page_become_one_visit_with_the_latest_text() {
    // Newest first, as Store::recent returns them.
    let rows = vec![
        snap(3, "Slack", "general", None, &long("third"), 130.0, 160.0),
        snap(2, "Chrome", "Pricing", Some("https://a.com/pricing#team"), &long("new"), 110.0, 125.0),
        snap(1, "Chrome", "Pricing", Some("https://a.com/pricing"), &long("old"), 100.0, 110.0),
    ];
    let mut rows = rows;
    rows[1].duration = 12.0;
    rows[2].duration = 8.0;
    let v = visits(&rows);
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].app, "Slack", "newest first");
    let chrome = &v[1];
    assert_eq!(chrome.snapshot_ids, vec![1, 2]);
    assert_eq!(chrome.latest_id, 2);
    assert!(chrome.text.starts_with("new"));
    assert_eq!(chrome.domain.as_deref(), Some("a.com"));
    assert_eq!(chrome.seconds(), 25.0, "span from first to last sighting");
    assert_eq!(chrome.in_view, 20.0, "time actually in front, summed from the snapshots");
}

#[test]
fn a_flash_of_a_half_loaded_page_is_dropped_but_the_current_one_is_kept() {
    let rows = vec![
        snap(3, "Chrome", "Loading", Some("https://b.com"), "tiny", 120.4, 120.6),
        snap(2, "Chrome", "x", Some("https://c.com"), "flash", 110.0, 110.3),
        snap(1, "Notes", "plan", None, &long("plan"), 100.0, 109.0),
    ];
    let v = visits(&rows);
    let apps: Vec<_> = v.iter().map(|x| x.url.clone().unwrap_or_default()).collect();
    assert_eq!(apps, vec!["https://b.com".to_string(), String::new()], "c.com flash dropped, latest kept");
}

#[test]
fn returning_to_a_page_later_merges_into_one_entry_with_a_visit_count() {
    let mut rows = vec![
        snap(3, "Notes", "plan", None, &long("plan v2"), 140.0, 150.0),
        snap(2, "Slack", "general", None, &long("chat"), 120.0, 139.0),
        snap(1, "Notes", "plan", None, &long("plan"), 100.0, 119.0),
    ];
    rows[0].duration = 10.0;
    rows[2].duration = 19.0;
    rows[0].focused_role = Some("AXTextArea".into());
    let v = visits(&rows);
    assert_eq!(v.len(), 2);
    let notes = &v[0];
    assert_eq!(notes.app, "Notes", "ordered by when last seen");
    assert_eq!(notes.visit_count, 2, "left and came back");
    assert_eq!(notes.in_view, 29.0);
    assert!(notes.text.starts_with("plan v2"), "latest text");
    assert_eq!(notes.focused_role.as_deref(), Some("AXTextArea"));
    assert_eq!(v[1].visit_count, 1);
}

#[test]
fn tail_keeps_the_latest_lines_within_the_budget() {
    let text = "first line\nsecond line\nthird line";
    assert_eq!(tail(text, 22), "second line\nthird line");
    assert_eq!(tail("abcdefghij", 4), "…ghij");
    assert_eq!(tail(text, 1000), text);
}

#[test]
fn head_tail_keeps_the_top_and_the_newest_end() {
    let text = format!("Title line\n{}\nNEWEST MESSAGE: please reopen the deck", "middle line of an old chat\n".repeat(400));
    let s = lens_core::visits::head_tail(&text, 100, 300);
    assert!(s.starts_with("Title line"), "the top (title, header) stays");
    assert!(s.ends_with("please reopen the deck"), "the newest end stays");
    assert!(s.contains("[…]"), "the cut is marked");
    assert!(s.chars().count() <= 100 + 300 + 10);
    assert_eq!(lens_core::visits::head_tail("short", 100, 300), "short");
}
