//! Decides whether an observation continues the current viewing or starts a new sighting.
//! A sighting is one uninterrupted visit; duration counts only time spent on that content.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SightingStats {
    pub first_seen: f64,
    pub last_seen: f64,
    pub duration: f64,
    pub sightings: i64,
}

pub struct SightingTracker {
    pub max_gap: f64,
    last: Option<(String, f64)>,
}

impl SightingTracker {
    pub fn new(max_gap: f64) -> Self {
        SightingTracker { max_gap, last: None }
    }

    pub fn observe(&mut self, key: &str, existing: Option<SightingStats>, now: f64) -> SightingStats {
        let continues = matches!(&self.last, Some((k, at)) if k == key && now >= *at && now - at <= self.max_gap);
        let last_at = self.last.as_ref().map(|(_, at)| *at).unwrap_or(now);
        self.last = Some((key.to_string(), now));
        let Some(mut s) = existing else {
            return SightingStats { first_seen: now, last_seen: now, duration: 0.0, sightings: 1 };
        };
        if continues {
            s.duration += now - last_at;
        } else {
            s.sightings += 1;
        }
        s.last_seen = s.last_seen.max(now);
        s
    }

    /// The content just observed now has a new key (it changed in place); keep continuity with it.
    pub fn rekey(&mut self, key: &str) {
        if let Some((k, _)) = self.last.as_mut() {
            *k = key.to_string();
        }
    }

    /// Call when the user leaves to something not recorded (skipped app, idle, screen locked).
    pub fn break_continuity(&mut self) {
        self.last = None;
    }
}
