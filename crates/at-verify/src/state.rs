//! The event state machine.
//!
//! The ladder `Rumor -> Developing -> Confirmed` is monotonic. `Debunked` is terminal and
//! reachable from any state; an official denial is recognised through its cue words even though
//! it is semantically almost identical to the rumor it denies.

use at_core::EventState;

/// Thresholds for state transitions.
#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    /// Minimum weight for a `can_confirm` source to confirm.
    pub confirm_min_weight: f64,
    /// Minimum combined credibility for `Developing`.
    pub developing_min_credibility: f64,
}

/// Evidence available after attaching an item to an event.
#[derive(Debug, Clone, Copy)]
pub struct Evidence {
    /// The item is a denial from a `can_confirm` source that matches the event.
    pub official_denial: bool,
    /// The item is a denial-free report from a `can_confirm` source with weight at or above
    /// `confirm_min_weight`.
    pub confirming_report: bool,
    /// Independent supporting groups so far (including this item).
    pub independent_sources: u32,
    /// Combined (noisy-OR) credibility of supporting groups.
    pub credibility: f64,
}

/// Next state given the current one and the evidence.
pub fn next_state(current: EventState, ev: &Evidence, th: &Thresholds) -> EventState {
    if current == EventState::Debunked || ev.official_denial {
        return EventState::Debunked;
    }
    let candidate = if ev.confirming_report {
        EventState::Confirmed
    } else if ev.independent_sources >= 2 && ev.credibility >= th.developing_min_credibility {
        EventState::Developing
    } else {
        EventState::Rumor
    };
    if candidate.rank() > current.rank() {
        candidate
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EventState::*;

    const TH: Thresholds = Thresholds {
        confirm_min_weight: 0.85,
        developing_min_credibility: 0.6,
    };

    fn ev(denial: bool, confirm: bool, n: u32, cred: f64) -> Evidence {
        Evidence {
            official_denial: denial,
            confirming_report: confirm,
            independent_sources: n,
            credibility: cred,
        }
    }

    #[test]
    fn climbs_the_ladder() {
        assert_eq!(next_state(Rumor, &ev(false, false, 1, 0.3), &TH), Rumor);
        assert_eq!(
            next_state(Rumor, &ev(false, false, 2, 0.65), &TH),
            Developing
        );
        assert_eq!(
            next_state(Developing, &ev(false, true, 2, 0.9), &TH),
            Confirmed
        );
        assert_eq!(next_state(Rumor, &ev(false, true, 1, 0.95), &TH), Confirmed);
    }

    #[test]
    fn two_weak_sources_stay_rumor() {
        assert_eq!(next_state(Rumor, &ev(false, false, 2, 0.5), &TH), Rumor);
    }

    #[test]
    fn never_steps_down_the_ladder() {
        assert_eq!(
            next_state(Confirmed, &ev(false, false, 1, 0.1), &TH),
            Confirmed
        );
        assert_eq!(
            next_state(Developing, &ev(false, false, 1, 0.1), &TH),
            Developing
        );
    }

    #[test]
    fn debunk_from_any_state_and_terminal() {
        for s in [Rumor, Developing, Confirmed] {
            assert_eq!(next_state(s, &ev(true, false, 3, 0.9), &TH), Debunked);
        }
        assert_eq!(
            next_state(Debunked, &ev(false, true, 5, 0.99), &TH),
            Debunked
        );
    }
}
