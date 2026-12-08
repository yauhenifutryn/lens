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
