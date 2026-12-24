use lens_core::normalize::{clean_lines, stable_hash, surface_key};
use lens_core::sighting::{SightingStats, SightingTracker};

#[test]
fn hash_ignores_whitespace_and_volatile_times() {
    let a = "Anna Kowalska\n  2 minutes ago\nSounds good, send the deck\n10:42 AM";
    let b = "Anna Kowalska\n5 minutes ago\nSounds   good, send the deck\n10:45 AM\n";
    assert_eq!(stable_hash(a), stable_hash(b));
    assert_ne!(stable_hash(a), stable_hash("Anna Kowalska\nNo deal"));
}

#[test]
fn clean_lines_drops_empty_and_consecutive_duplicates() {
    assert_eq!(clean_lines(&["Inbox", "Inbox", "", "  Hello  ", "Inbox"]), "Inbox\nHello\nInbox");
}

#[test]
fn surface_key_ignores_unread_counts_and_url_fragments() {
    let k1 = surface_key("com.apple.Safari", "(3) Inbox", Some("https://Mail.example.com/#inbox"));
    let k2 = surface_key("com.apple.Safari", "Inbox", Some("https://mail.example.com/#sent"));
    let k3 = surface_key("com.apple.Safari", "Inbox", Some("https://other.example.com/"));
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
}

#[test]
fn first_observation_starts_one_sighting() {
    let mut t = SightingTracker::new(10.0);
    assert_eq!(t.observe("A", None, 100.0), SightingStats { first_seen: 100.0, last_seen: 100.0, duration: 0.0, sightings: 1 });
}

#[test]
fn continuous_viewing_accumulates_duration_not_sightings() {
    let mut t = SightingTracker::new(10.0);
    let mut s = t.observe("A", None, 100.0);
    s = t.observe("A", Some(s), 101.5);
    s = t.observe("A", Some(s), 103.0);
    assert_eq!((s.sightings, s.duration, s.first_seen, s.last_seen), (1, 3.0, 100.0, 103.0));
}

#[test]
fn returning_after_other_content_is_a_new_sighting_without_the_gap() {
    let mut t = SightingTracker::new(10.0);
    let mut a = t.observe("A", None, 100.0);
    a = t.observe("A", Some(a), 104.0);
    t.observe("B", None, 105.0);
    a = t.observe("A", Some(a), 600.0);
    assert_eq!((a.sightings, a.duration, a.last_seen), (2, 4.0, 600.0));
}

#[test]
fn long_silence_on_same_content_is_a_new_sighting() {
    let mut t = SightingTracker::new(10.0);
    let mut a = t.observe("A", None, 100.0);
    a = t.observe("A", Some(a), 102.0);
    a = t.observe("A", Some(a), 500.0);
    assert_eq!((a.sightings, a.duration), (2, 2.0));
}

#[test]
fn break_resets_continuity() {
    let mut t = SightingTracker::new(10.0);
    let mut a = t.observe("A", None, 100.0);
    t.break_continuity();
    a = t.observe("A", Some(a), 103.0);
    assert_eq!((a.sightings, a.duration), (2, 0.0));
}

#[test]
fn a_page_with_a_url_is_the_same_place_whatever_its_title_says() {
    // Chrome updates the address before the title: the first frame of a new page has the old title.
    let stale = surface_key("com.google.Chrome", "Community OS Hackathons", Some("http://127.0.0.1:8782/poland/index.html"));
    let fresh = surface_key("com.google.Chrome", "October Hackathon", Some("http://127.0.0.1:8782/poland/index.html"));
    assert_eq!(stale, fresh);
}

#[test]
fn route_fragments_stay_distinct_but_anchors_do_not() {
    let a = surface_key("com.google.Chrome", "Re: invoice", Some("https://mail.google.com/mail/u/0/#inbox/FMfcgzA"));
    let b = surface_key("com.google.Chrome", "Re: contract", Some("https://mail.google.com/mail/u/0/#inbox/FMfcgzB"));
    assert_ne!(a, b, "two Gmail threads are two places");
    let top = surface_key("com.apple.Safari", "Docs", Some("https://docs.example.com/guide"));
    let anchor = surface_key("com.apple.Safari", "Docs", Some("https://docs.example.com/guide#install"));
    assert_eq!(top, anchor, "jumping to a section is the same page");
}

#[test]
fn windows_without_a_url_are_still_told_apart_by_title() {
    assert_ne!(surface_key("com.apple.Notes", "Plan", None), surface_key("com.apple.Notes", "Budget", None));
}

#[test]
fn tracking_parameters_and_their_order_do_not_make_a_new_place() {
    let a = surface_key("com.google.Chrome", "x", Some("https://www.google.com/search?q=lens+mcp&ved=0ahUK&sxsrf=AB1&biw=1512"));
    let b = surface_key("com.google.Chrome", "y", Some("https://www.google.com/search?biw=1400&q=lens+mcp&sca_esv=99"));
    assert_eq!(a, b);
    let c = surface_key("com.google.Chrome", "x", Some("https://shop.example/item?utm_source=mail&id=7&fbclid=Z"));
    let d = surface_key("com.google.Chrome", "x", Some("https://shop.example/item?id=7"));
    assert_eq!(c, d);
    let e = surface_key("com.google.Chrome", "x", Some("https://shop.example/item?id=8"));
    assert_ne!(d, e, "meaningful parameters still separate pages");
}

#[test]
fn a_query_that_only_grows_or_shrinks_is_the_same_page_evolving() {
    use lens_core::normalize::query_evolved;
    let base = "https://app.viktor.com/integrations";
    assert!(query_evolved(&format!("{base}?search=cus"), &format!("{base}?search=custom")), "typing");
    assert!(query_evolved(&format!("{base}?search=custom"), &format!("{base}?search=cu")), "backspacing");
    assert!(query_evolved(base, &format!("{base}?mcp_connected=true")), "a flag appears");
    assert!(!query_evolved("https://www.google.com/search?q=cats", "https://www.google.com/search?q=dogs"), "a new search");
    assert!(!query_evolved(&format!("{base}?search=cus"), "https://app.viktor.com/settings?search=cus"), "another page");
}

#[test]
fn unread_counts_inside_a_title_do_not_make_it_another_window() {
    use lens_core::normalize::normalize_title;
    let base = normalize_title("executive-board (Channel) - START Warsaw - Slack");
    assert_eq!(normalize_title("executive-board (Channel) - START Warsaw - 1 new item - Slack"), base);
    assert_eq!(normalize_title("executive-board (Channel) - START Warsaw - 12 new items - Slack"), base);
    assert_eq!(normalize_title("(3) Inbox - Gmail"), "Inbox - Gmail");
}

#[test]
fn an_app_whose_address_never_changes_tells_its_chats_apart_by_title() {
    let chat = |title: &str, url: &str| surface_key("com.openai.codex", title, Some(url));
    assert_ne!(chat("Venture notes", "app://-/index.html"), chat("Install tests", "app://-/index.html"));
    assert_eq!(chat("Venture notes", "app://-/index.html"), chat("(2) Venture notes", "app://-/index.html?restoreLastRoute=1"));
    // An app window at a web address, and a local file in a browser, are still the page the address names.
    let app = |title: &str| surface_key("com.anthropic.claudefordesktop", title, Some("https://claude.ai/chat/1"));
    assert_eq!(app("Claude"), app("Trip plan - Claude"));
    let slides = |title: &str| surface_key("com.apple.Safari", title, Some("file:///Users/me/deck.html"));
    assert_eq!(slides("1. Cover"), slides("2. Team"));
    // Without a title the address is all there is.
    assert_ne!(chat("", "file:///a.html"), chat("", "file:///b.html"));
}

#[test]
fn a_window_named_after_its_app_takes_the_name_of_the_page_in_it() {
    use lens_core::normalize::window_name;
    assert_eq!(window_name("Claude", "Claude", Some("Trip plan - Claude Code"), false), "Trip plan - Claude Code");
    assert_eq!(window_name("Claude", "", Some("Trip plan"), false), "Trip plan");
    assert_eq!(window_name("Claude", "Claude", None, false), "Claude");
    assert_eq!(window_name("Claude", "Claude", Some("Claude"), false), "Claude");
    assert_eq!(window_name("Safari", "Docs", Some("Another frame"), false), "Docs", "a real title stays");
    // Leaving a chat, the window is already called after the next one; the page is not.
    assert_eq!(window_name("Claude", "Rome trip — Claude", Some("Trip plan - Claude Code"), true), "Trip plan - Claude Code");
    assert_eq!(window_name("Claude", "Rome trip — Claude", Some("Claude"), true), "Rome trip — Claude");
    assert_eq!(window_name("Claude", "Rome trip — Claude", None, true), "Rome trip — Claude");
}

#[test]
fn a_chat_app_that_never_names_its_window_is_filed_under_the_open_chat() {
    use lens_core::normalize::open_chat;
    let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(open_chat(&own(&["\u{200e}Chats, 4", "Anna Nowak", "\u{200e}Start video call with Anna Nowak", "\u{200e}Start voice call with Anna Nowak", "\u{200e}More"])).as_deref(), Some("Anna Nowak"));
    assert_eq!(open_chat(&own(&["\u{200e}Open call dropdown menu with General | Club", "\u{200e}message, hi"])).as_deref(), Some("General | Club"));
    assert_eq!(open_chat(&own(&["\u{200e}Chats, 4", "\u{200e}Your message, Start video call with Anna when ready", "Call with Ben"])), None, "a message is not the header");
}
