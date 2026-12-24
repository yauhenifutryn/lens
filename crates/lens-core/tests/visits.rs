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

#[test]
fn excerpts_keep_only_the_lines_around_the_words_asked_for() {
    use lens_core::visits::around;
    let text = (1..=40).map(|i| if i == 20 { "Budget for Norblina: 12k".to_string() } else { format!("line {i}") }).collect::<Vec<_>>().join("\n");
    let ex = around(&text, "norblina budget", 2).unwrap();
    assert_eq!(ex, "…\nline 18\nline 19\nBudget for Norblina: 12k\nline 21\nline 22\n…");
    assert!(around(&text, "nowhere", 2).is_none());
    // Any word of the query counts; close matches merge into one window.
    let ex = around("a\nb\nfoo\nc\nbar\nd\ne\nf\ng", "foo bar", 1).unwrap();
    assert_eq!(ex, "…\nb\nfoo\nc\nbar\nd\n…");
    // Short and common words do not match everything; a phrase that occurs is matched whole.
    let page = "go to the shop\nwe scored well\nback to work\nthe head-to-head result";
    assert_eq!(around(page, "head-to-head", 0).unwrap(), "…\nthe head-to-head result");
    assert_eq!(around(page, "what did the team score to", 0).unwrap(), "…\nwe scored well\n…");
}

#[test]
fn new_lines_drop_what_the_previous_snapshot_already_showed() {
    use lens_core::visits::new_lines;
    let prev = "Inbox\nAnna: hi\nBob: see you";
    let next = "Inbox\nAnna: hi\nBob: see you\nAnna: the room is booked";
    assert_eq!(new_lines(prev, next), "Anna: the room is booked");
    assert_eq!(new_lines(prev, prev), "");
}

#[test]
fn a_passage_is_centred_on_the_densest_match() {
    use lens_core::visits::passage;
    let filler = "lorem ipsum dolor sit amet ".repeat(40);
    let text = format!("{filler}the invoice total was 3901 PLN for November{filler}");
    let p = passage(&text, "invoice november total", 200).unwrap();
    assert!(p.contains("invoice total was 3901 PLN for November"), "{p}");
    assert!(p.chars().count() <= 204, "{}", p.chars().count());
    assert!(p.starts_with('…') && p.ends_with('…'));
    assert!(passage(&text, "faktura", 200).is_none());
    assert!(passage("Faktura nr 12", "fakturę", 200).is_some(), "word forms count");
}

#[test]
fn a_shared_budget_keeps_short_texts_whole_and_long_ones_head_and_tail() {
    use lens_core::visits::fit_texts;
    let short = "title\nshort page".to_string();
    let long: String = (0..3000).map(|i| format!("line {i} of a long chat\n")).collect();
    let other: String = (0..2000).map(|i| format!("doc paragraph {i}\n")).collect();
    let out = fit_texts(&[short.as_str(), long.as_str(), other.as_str()], 36_000);
    assert_eq!(out[0], (short.clone(), false));
    assert!(out[1].1 && out[2].1);
    let total: usize = out.iter().map(|(t, _)| t.chars().count()).sum();
    assert!(total <= 36_500, "{total}");
    assert!(out[1].0.starts_with("line 0 ") && out[1].0.trim_end().ends_with("line 2999 of a long chat"), "head and newest tail kept");
    assert!(out[1].0.contains("[…]"));
}

#[test]
fn lines_only_in_earlier_versions_are_listed_with_when_they_were_seen() {
    use lens_core::visits::earlier_lines;
    let v = [(100.0, "a\nb\nc"), (200.0, "a\nc\nd"), (300.0, "a\nd\ne")];
    let got = earlier_lines(&v, "a\nd\ne");
    assert_eq!(got, vec![(100.0, 100.0, "b".to_string()), (100.0, 200.0, "c".to_string())]);
}

#[test]
fn around_finds_other_word_forms() {
    use lens_core::visits::around;
    let text = "header\nFaktura nr 12 za listopad\nfooter";
    assert_eq!(around(text, "fakturę", 0).as_deref(), Some("…\nFaktura nr 12 za listopad\n…"));
}

#[test]
fn a_passage_centres_on_the_line_that_holds_the_words_together() {
    // The words also occur one by one over a long stretch, more often than in the line meant.
    let scattered = "budget talk goes on here for a while. dinner was mentioned. some partner said so. budget again. ".repeat(4);
    let gap = "nothing to see in this part of the page at all. ".repeat(20);
    let text = format!("{scattered}\n{gap}\npartner dinner budget\n4,200 zl, approved by Anna\n{gap}");
    let p = lens_core::visits::passage(&text, "partner dinner budget", 300).unwrap();
    assert!(p.contains("4,200 zl, approved by Anna"), "{p}");
    // One or two words: the stretch that says most about them, not a lone title.
    let p = lens_core::visits::passage(&text, "partner budget", 300).unwrap();
    assert!(p.contains("budget talk"), "{p}");
}

#[test]
fn an_excerpt_holds_the_matching_parts_and_the_newest_end() {
    use lens_core::visits::excerpt;
    let mut lines: Vec<String> = (0..200).map(|i| format!("Kim: small talk number {i} about nothing much")).collect();
    lines[10] = "Kim: the boiler inspection is booked with Nordgas".into();
    lines[120] = "Kim: Nordgas moved the inspection, the boiler man comes on the ninth".into();
    lines[199] = "Kim: see you at lunch".into();
    let e = excerpt(&lines.join("\n"), "boiler inspection nordgas", 900);
    assert!(e.chars().count() <= 960, "{}", e.chars().count());
    assert!(e.contains("comes on the ninth") && e.contains("is booked with"), "both places: {e}");
    assert!(e.ends_with("see you at lunch"), "and the end: {e}");
    assert!(e.find("is booked").unwrap() < e.find("on the ninth").unwrap() && e.contains("[…]"), "in page order: {e}");
    // Room for one place only: the newer of two that match equally.
    let e = excerpt(&lines.join("\n"), "boiler inspection nordgas", 260);
    assert!(e.contains("on the ninth") && !e.contains("is booked with"), "{e}");
    assert_eq!(excerpt("a short page\nwith two lines", "boiler", 900), "a short page\nwith two lines", "a page that fits is whole");
    // One paragraph longer than the room is cut to the part that matters.
    let long = format!("{} the boiler code is on the fridge {}", "filler words here ".repeat(200), "more filler ".repeat(200));
    let e = excerpt(&long, "boiler code", 600);
    assert!(e.contains("boiler code is on the fridge") && e.chars().count() <= 660, "{e}");
}
