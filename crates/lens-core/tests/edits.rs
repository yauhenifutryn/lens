use lens_core::edits::{hunk, EditTracker, Hunk, Outcome};

fn h(location: usize, deleted: &str, inserted: &str) -> Option<Hunk> {
    Some(Hunk { location, deleted: deleted.into(), inserted: inserted.into() })
}

#[test]
fn diffs() {
    assert_eq!(hunk("Hi", "Hi Anna"), h(2, "", " Anna"));
    assert_eq!(hunk("Hi dear Anna", "Hi Anna"), h(3, "dear ", ""));
    assert_eq!(hunk("price 40k", "price 30k"), h(6, "4", "3"));
    assert_eq!(hunk("same", "same"), None);
    assert_eq!(hunk("Cześć 👋", "Cześć 👋 Anno"), h(7, "", " Anno"));
}

#[test]
fn typing_builds_one_session_with_before_and_after() {
    let mut t = EditTracker::new(30.0);
    t.focus("slack/composer", "", 0.0);
    t.change("slack/composer", "H", 1.0);
    t.change("slack/composer", "Hi", 1.2);
    let s = t.change("slack/composer", "Hi Anna", 2.0).unwrap();
    assert_eq!((s.before.as_str(), s.after.as_str(), s.edit_count, s.outcome), ("", "Hi Anna", 3, Outcome::Open));
}

#[test]
fn typed_then_deleted_text_is_kept() {
    let mut t = EditTracker::new(30.0);
    t.focus("f", "", 0.0);
    let mut v = String::new();
    for (i, ch) in "we can do 30% off".chars().enumerate() {
        v.push(ch);
        t.change("f", &v, i as f64 * 0.1);
    }
    for i in 0..7 {
        v.pop();
        t.change("f", &v, 3.0 + i as f64 * 0.1);
    }
    for (i, ch) in "a pilot".chars().enumerate() {
        v.push(ch);
        t.change("f", &v, 5.0 + i as f64 * 0.1);
    }
    let s = t.current("f").unwrap();
    assert_eq!(s.after, "we can do a pilot");
    assert_eq!(s.deleted_fragments, vec!["30% off".to_string()]);
}

#[test]
fn clearing_the_field_in_one_go_marks_it_sent_and_keeps_the_text() {
    let mut t = EditTracker::new(30.0);
    t.focus("f", "", 0.0);
    t.change("f", "See you Monday", 1.0);
    let s = t.change("f", "", 2.0).unwrap();
    assert_eq!((s.outcome, s.after.as_str()), (Outcome::Cleared, "See you Monday"));
    assert!(t.current("f").is_none());
    let n = t.change("f", "N", 3.0).unwrap();
    assert_eq!(n.before, "");
    assert_ne!(n.id, s.id);
}

#[test]
fn idle_gap_or_field_switch_starts_a_new_session() {
    let mut t = EditTracker::new(30.0);
    t.focus("a", "x", 0.0);
    let first = t.change("a", "xy", 1.0).unwrap();
    let second = t.change("a", "xyz", 100.0).unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(second.before, "xy");
    t.focus("b", "", 101.0);
    let third = t.change("b", "q", 102.0).unwrap();
    assert_ne!(third.id, second.id);
    let closed = t.drain_closed();
    assert!(closed.iter().any(|s| s.id == second.id && s.outcome == Outcome::Blurred));
    assert!(closed.iter().any(|s| s.id == first.id && s.outcome == Outcome::Idle));
}

#[test]
fn change_without_prior_focus_uses_value_as_baseline() {
    let mut t = EditTracker::new(30.0);
    assert!(t.change("f", "existing text", 0.0).is_none());
    assert_eq!(t.change("f", "existing text!", 1.0).unwrap().before, "existing text");
}

// Claude and ChatGPT for Mac are Electron apps with a rich-text composer. Its Accessibility value
// when empty is "\n", never "": recorded sessions go "\n" -> text -> "\n" on every send.

#[test]
fn a_rich_text_composer_that_empties_to_a_newline_is_sent() {
    let mut t = EditTracker::new(30.0);
    t.focus("claude/prompt", "\n", 0.0);
    t.change("claude/prompt", "w", 1.0);
    t.change("claude/prompt", "whats going", 2.0);
    t.change("claude/prompt", "whats going pelase fix", 3.0);
    let s = t.change("claude/prompt", "\n", 4.0).unwrap();
    assert_eq!((s.outcome, s.before.as_str(), s.after.as_str()), (Outcome::Cleared, "", "whats going pelase fix"));
    assert!(s.deleted_fragments.is_empty(), "the empty composer's newline is not deleted text: {:?}", s.deleted_fragments);
    assert!(t.current("claude/prompt").is_none());
}

#[test]
fn dictated_text_pasted_in_one_step_then_sent() {
    let mut t = EditTracker::new(30.0);
    t.focus("claude/prompt", "\n", 0.0);
    t.change("claude/prompt", "Picture number 5 is fine, I think. ", 1.0);
    let s = t.change("claude/prompt", "\n", 9.0).unwrap();
    assert_eq!((s.outcome, s.after.as_str(), s.edit_count), (Outcome::Cleared, "Picture number 5 is fine, I think. ", 2));
}

#[test]
fn two_quick_sends_are_two_sessions() {
    let mut t = EditTracker::new(30.0);
    t.focus("claude/prompt", "\n", 0.0);
    for (at, v) in [(1.0, "/goal clear"), (2.0, "\n"), (8.0, "now tis"), (9.0, "now tis goo"), (10.0, "\n")] {
        t.change("claude/prompt", v, at);
    }
    let sent: Vec<_> = t.drain_closed().into_iter().map(|s| (s.outcome, s.after)).collect();
    assert_eq!(sent, vec![(Outcome::Cleared, "/goal clear".to_string()), (Outcome::Cleared, "now tis goo".to_string())]);
}

#[test]
fn a_multi_line_message_is_sent_whole() {
    let mut t = EditTracker::new(30.0);
    t.focus("claude/prompt", "\n", 0.0);
    t.change("claude/prompt", "Two things:\n\u{2022} logo\n\u{2022} footer\n", 1.0);
    let s = t.change("claude/prompt", "\n", 2.0).unwrap();
    assert_eq!((s.outcome, s.after.as_str()), (Outcome::Cleared, "Two things:\n\u{2022} logo\n\u{2022} footer\n"));
}

#[test]
fn a_draft_sent_after_the_session_went_idle_is_still_sent() {
    // ChatGPT 650: "okay draft same email for them " was left for six minutes, finished, then sent.
    let mut t = EditTracker::new(30.0);
    t.focus("chatgpt/prompt", "\n", 0.0);
    t.change("chatgpt/prompt", "okay draft same email for them ", 1.0);
    t.expire_idle(60.0);
    let s = t.change("chatgpt/prompt", "\n", 360.0).unwrap();
    assert_eq!((s.outcome, s.after.as_str()), (Outcome::Cleared, "okay draft same email for them "));
}

#[test]
fn backspacing_to_an_empty_field_is_not_a_send() {
    for empty in ["", "\n"] {
        let mut t = EditTracker::new(30.0);
        t.focus("f", empty, 0.0);
        t.change("f", "hello", 1.0);
        for (i, v) in ["hell", "hel", "he", "h", empty].into_iter().enumerate() {
            t.change("f", v, 2.0 + i as f64 * 0.1);
        }
        let s = t.current("f").expect("still being edited");
        assert_eq!((s.outcome, s.after.as_str()), (Outcome::Open, ""));
        assert_eq!(s.deleted_fragments, vec!["hello".to_string()]);
    }
}

#[test]
fn held_or_word_backspace_to_empty_is_not_a_send() {
    // Option+Backspace removes a word at a time, and a held Backspace can be read several
    // characters apart, so the last step of a deletion can take more than one character.
    for empty in ["", "\n"] {
        let mut t = EditTracker::new(30.0);
        t.focus("f", empty, 0.0);
        for (i, v) in ["never mind this", "never mind ", "never ", empty].into_iter().enumerate() {
            t.change("f", v, 1.0 + i as f64 * 0.3);
        }
        let s = t.current("f").expect("still being edited");
        assert_eq!(s.outcome, Outcome::Open);
        assert_eq!(s.deleted_fragments, vec!["never mind this".to_string()]);
    }
}

#[test]
fn fixing_a_typo_right_before_sending_still_counts_as_sent() {
    let mut t = EditTracker::new(30.0);
    t.focus("f", "\n", 0.0);
    t.change("f", "see you mondayy", 1.0);
    t.change("f", "see you monday", 1.5);
    let s = t.change("f", "\n", 2.0).unwrap();
    assert_eq!((s.outcome, s.after.as_str()), (Outcome::Cleared, "see you monday"));
}

#[test]
fn a_typed_space_is_content_not_an_empty_field() {
    let mut t = EditTracker::new(30.0);
    t.focus("f", "\n", 0.0);
    t.change("f", "draft text", 1.0);
    assert_eq!(t.change("f", " ", 2.0).unwrap().outcome, Outcome::Open);
}

#[test]
fn a_later_go_carries_on_an_earlier_one_when_it_adds_to_or_edits_it() {
    use lens_core::edits::continues;
    assert!(continues("Great, I booked", "Great, I booked a slot"));
    assert!(continues("Hey Filip, about what you told me, features should ship first", "Hey Filip, about what you told me, features should really ship first"));
    assert!(!continues("ok thanks", "ok thanks"), "the same short text twice is two messages");
    assert!(!continues("see you at the venue tomorrow", "budget for the venue"));
}

#[test]
fn text_still_in_the_box_when_typing_resumes_was_not_sent_yet() {
    use lens_core::edits::same_message;
    assert!(same_message("test", "test", "test"), "left in the box, then sent unchanged");
    assert!(same_message("ok thanks", "ok thanks", "ok thanks a lot"));
    assert!(!same_message("ok thanks", "", "ok thanks"), "typed again into an empty box: a second message");
}

#[test]
fn message_boxes_are_told_from_form_fields() {
    use lens_core::edits::is_message_field;
    assert!(is_message_field(Some("AXTextArea"), Some("Prompt")));
    assert!(is_message_field(Some("AXTextField"), Some("Message to Kacper")));
    assert!(is_message_field(Some("AXTextField"), Some("Ask anything")));
    assert!(!is_message_field(Some("AXTextField"), Some("Email or phone")));
    assert!(!is_message_field(Some("AXTextField"), Some("saveAsNameTextField")));
}

#[test]
fn a_pasted_block_is_kept_apart_from_typing() {
    let mut t = EditTracker::new(30.0);
    t.focus("f", "", 0.0);
    t.change("f", "H", 1.0);
    t.change("f", "Hi Ryan, I prepared the slides for our call later today.", 2.0);
    let s = t.change("f", "Hi Ryan, I prepared the slides for our call at 5.", 3.0).unwrap();
    assert_eq!(s.pasted, "i Ryan, I prepared the slides for our call later today.");
    let mut t = EditTracker::new(30.0);
    t.focus("g", "", 0.0);
    let s = t.change("g", "ok", 1.0).unwrap();
    assert_eq!(s.pasted, "", "short typing is not a paste");
}

#[test]
fn a_field_redrawn_many_times_keeps_each_deleted_line_once() {
    let mut t = EditTracker::new(30.0);
    let screen = |i: usize| format!("header of the tool that never changes at all {i}\n{}result {i}", "a steady line of output that repeats on each redraw\n".repeat(4));
    t.focus("f", &screen(0), 0.0);
    let mut last = None;
    for i in 1..200 {
        last = t.change("f", &screen(i).chars().rev().collect::<String>(), i as f64 * 0.1);
        last = t.change("f", &screen(i), i as f64 * 0.1 + 0.05).or(last);
    }
    let kept: usize = last.unwrap().deleted_fragments.iter().map(String::len).sum();
    assert!(kept <= 25_000, "{kept}");
}

#[test]
fn short_deletions_are_kept_exactly() {
    let f: Vec<String> = ["30% off", "30% off", "maybe"].iter().map(|s| s.to_string()).collect();
    assert_eq!(lens_core::edits::compact_fragments(&f), f);
}
