//! Coalesces bursts of events into one capture.

/// What caused a capture. The order is the priority when several arrive together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Trigger {
    Poll,
    Value,
    Load,
    Focus,
    Title,
    Window,
    AppSwitch,
}

const ALL: [Trigger; 7] =
    [Trigger::Poll, Trigger::Value, Trigger::Load, Trigger::Focus, Trigger::Title, Trigger::Window, Trigger::AppSwitch];

impl Trigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Trigger::Poll => "poll",
            Trigger::Value => "value",
            Trigger::Load => "load",
            Trigger::Focus => "focus",
            Trigger::Title => "title",
            Trigger::Window => "window",
            Trigger::AppSwitch => "app_switch",
        }
    }

    pub fn parse(s: &str) -> Option<Trigger> {
        ALL.into_iter().find(|t| t.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    trigger: Trigger,
    first_at: f64,
    fire_at: f64,
}

/// Keeps the earliest event time (honest latency), the strongest trigger, and the earliest
/// deadline: a later event never postpones a capture that is already scheduled.
#[derive(Debug, Default)]
pub struct Debouncer {
    pending: Option<Pending>,
}

impl Debouncer {
    pub fn new() -> Self {
        Debouncer { pending: None }
    }

    pub fn push(&mut self, trigger: Trigger, now: f64, delay: f64) {
        let fire_at = now + delay.max(0.0);
        self.pending = Some(match self.pending {
            None => Pending { trigger, first_at: now, fire_at },
            Some(p) => Pending { trigger: p.trigger.max(trigger), first_at: p.first_at.min(now), fire_at: p.fire_at.min(fire_at) },
        });
    }

    pub fn deadline(&self) -> Option<f64> {
        self.pending.map(|p| p.fire_at)
    }

    /// The pending capture if its deadline has passed: (trigger, time of the first event).
    pub fn take_due(&mut self, now: f64) -> Option<(Trigger, f64)> {
        match self.pending {
            Some(p) if now + 1e-9 >= p.fire_at => {
                self.pending = None;
                Some((p.trigger, p.first_at))
            }
            _ => None,
        }
    }
}
