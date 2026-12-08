use lens_core::debounce::{Debouncer, Trigger};

#[test]
fn single_event_fires_after_its_delay() {
    let mut d = Debouncer::new();
    d.push(Trigger::AppSwitch, 10.0, 0.15);
    assert_eq!(d.deadline(), Some(10.15));
    assert_eq!(d.take_due(10.1), None);
    assert_eq!(d.take_due(10.2), Some((Trigger::AppSwitch, 10.0)));
    assert_eq!(d.take_due(10.3), None);
    assert_eq!(d.deadline(), None);
}

#[test]
fn burst_keeps_first_time_strongest_trigger_and_earliest_deadline() {
    let mut d = Debouncer::new();
    d.push(Trigger::Value, 0.0, 1.0);
    d.push(Trigger::Focus, 0.1, 0.15);
    assert_eq!(d.deadline(), Some(0.25));
    assert_eq!(d.take_due(0.3), Some((Trigger::Focus, 0.0)));
}

#[test]
fn later_event_never_postpones_a_pending_capture() {
    let mut d = Debouncer::new();
    d.push(Trigger::Focus, 0.0, 0.15);
    d.push(Trigger::Value, 0.1, 1.0);
    assert_eq!(d.deadline(), Some(0.15));
    assert_eq!(d.take_due(0.15), Some((Trigger::Focus, 0.0)));
}

#[test]
fn trigger_names_round_trip() {
    for t in [Trigger::Poll, Trigger::Value, Trigger::Load, Trigger::Focus, Trigger::Title, Trigger::Window, Trigger::AppSwitch] {
        assert_eq!(Trigger::parse(t.as_str()), Some(t));
    }
    assert!(Trigger::AppSwitch > Trigger::Window && Trigger::Window > Trigger::Poll);
}
