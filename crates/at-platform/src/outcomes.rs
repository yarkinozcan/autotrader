//! Outcome tracking: decides, after the fact, whether an event's sources were right, so the
//! verifier's source credibility learns from experience instead of staying at its priors.
//!
//! An event resolves in one of three ways:
//! - **Denied** (state DEBUNKED): its sources were wrong.
//! - **Confirmed** by an official or wire source: its sources were right.
//! - **Neither, but it produced signals:** once `horizon_hours` have passed since its first signal,
//!   the market decides. Each signal votes right if the price moved its way by a meaningful amount
//!   (at least `min_move`, and at least `expected_fraction` of the move it expected), wrong if it
//!   moved as far the other way, and abstains otherwise. A tie or all abstentions teaches nothing.
//!
//! Events that never produce signals and never resolve are dropped after `max_age_days` without a
//! verdict: an unremarkable story is not evidence either way.

use std::collections::BTreeMap;

use at_core::{EventState, EventUpdate, Id, Signal, Timestamp};
use chrono::Duration;
use serde::{Deserialize, Serialize};

/// `[platform.outcomes]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutcomesConfig {
    /// Feed outcomes back to source credibility.
    pub enabled: bool,
    /// How long after its first signal an unresolved event is judged by the market.
    pub horizon_hours: u64,
    /// Smallest price move (fraction) that counts as the market agreeing or disagreeing.
    pub min_move: f64,
    /// A move must also reach this share of the move the signal expected.
    pub expected_fraction: f64,
    /// Unresolved events without signals are forgotten after this many days.
    pub max_age_days: u64,
    /// Safety cap on tracked events (oldest dropped first).
    pub max_tracked: usize,
}

impl Default for OutcomesConfig {
    fn default() -> Self {
        OutcomesConfig {
            enabled: true,
            horizon_hours: 24,
            min_move: 0.01,
            expected_fraction: 0.5,
            max_age_days: 7,
            max_tracked: 5_000,
        }
    }
}

impl OutcomesConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.horizon_hours > 0,
            "platform.outcomes.horizon_hours must be > 0"
        );
        anyhow::ensure!(
            self.min_move.is_finite() && self.min_move > 0.0 && self.min_move < 1.0,
            "platform.outcomes.min_move must be in (0, 1)"
        );
        anyhow::ensure!(
            self.expected_fraction.is_finite() && (0.0..=1.0).contains(&self.expected_fraction),
            "platform.outcomes.expected_fraction must be in [0, 1]"
        );
        anyhow::ensure!(
            self.max_age_days > 0,
            "platform.outcomes.max_age_days must be > 0"
        );
        anyhow::ensure!(
            self.max_tracked > 0,
            "platform.outcomes.max_tracked must be > 0"
        );
        Ok(())
    }
}

/// The verdict on one event.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolution {
    pub event_id: Id,
    pub accurate: bool,
    /// Human-readable reason, journaled with the alert.
    pub reason: String,
}

#[derive(Debug, Clone)]
struct Prediction {
    symbol: String,
    sign: f64,
    reference: f64,
    expected_move: f64,
    at: Timestamp,
}

#[derive(Debug, Clone)]
struct Tracked {
    first_seen: Timestamp,
    state: EventState,
    predictions: Vec<Prediction>,
}

/// In-memory tracker. Not persisted: a restart forgets pending events (learned weights themselves
/// are saved by the application).
#[derive(Debug)]
pub struct OutcomeTracker {
    cfg: OutcomesConfig,
    events: BTreeMap<Id, Tracked>,
    resolved: BTreeMap<Id, Timestamp>,
}

impl OutcomeTracker {
    pub fn new(cfg: OutcomesConfig) -> Self {
        OutcomeTracker {
            cfg,
            events: BTreeMap::new(),
            resolved: BTreeMap::new(),
        }
    }

    /// Number of events awaiting a verdict.
    pub fn pending(&self) -> usize {
        self.events.len()
    }

    pub fn on_update(&mut self, u: &EventUpdate) {
        if !self.cfg.enabled || self.resolved.contains_key(&u.event.id) {
            return;
        }
        let t = self.events.entry(u.event.id).or_insert_with(|| Tracked {
            first_seen: u.event.first_seen,
            state: u.event.state,
            predictions: Vec::new(),
        });
        t.state = u.event.state;
        if self.events.len() > self.cfg.max_tracked {
            if let Some(oldest) = self
                .events
                .iter()
                .min_by_key(|(id, t)| (t.first_seen, **id))
                .map(|(id, _)| *id)
            {
                self.events.remove(&oldest);
            }
        }
    }

    /// Record what a signal predicted. `reference` is the price when the signal was made.
    pub fn on_signal(&mut self, s: &Signal, reference: Option<f64>) {
        let Some(reference) = reference.filter(|p| p.is_finite() && *p > 0.0) else {
            return;
        };
        if let Some(t) = self.events.get_mut(&s.event_id) {
            t.predictions.push(Prediction {
                symbol: s.symbol.clone(),
                sign: s.direction.sign(),
                reference,
                expected_move: s.expected_move,
                at: s.created_at,
            });
        }
    }

    /// Verdicts that became available by `now`. `price_now` returns a current price per symbol.
    pub fn evaluate(
        &mut self,
        now: Timestamp,
        price_now: impl Fn(&str) -> Option<f64>,
    ) -> Vec<Resolution> {
        let mut out = Vec::new();
        let mut done = Vec::new();
        let horizon = Duration::hours(self.cfg.horizon_hours as i64);
        let max_age = Duration::days(self.cfg.max_age_days as i64);
        for (id, t) in &self.events {
            match t.state {
                EventState::Debunked => {
                    out.push(Resolution {
                        event_id: *id,
                        accurate: false,
                        reason: "officially denied".into(),
                    });
                    done.push(*id);
                }
                EventState::Confirmed => {
                    out.push(Resolution {
                        event_id: *id,
                        accurate: true,
                        reason: "confirmed by an official or wire source".into(),
                    });
                    done.push(*id);
                }
                EventState::Rumor | EventState::Developing => {
                    let first_signal = t.predictions.iter().map(|p| p.at).min();
                    match first_signal {
                        Some(at) if now - at >= horizon => {
                            let (votes, detail) = self.market_votes(&t.predictions, &price_now);
                            if votes != 0 {
                                out.push(Resolution {
                                    event_id: *id,
                                    accurate: votes > 0,
                                    reason: format!(
                                        "market {} the prediction after {}h: {detail}",
                                        if votes > 0 {
                                            "confirmed"
                                        } else {
                                            "contradicted"
                                        },
                                        self.cfg.horizon_hours
                                    ),
                                });
                            }
                            done.push(*id);
                        }
                        None if now - t.first_seen >= max_age => done.push(*id),
                        _ => {}
                    }
                }
            }
        }
        for id in done {
            self.events.remove(&id);
            self.resolved.insert(id, now);
        }
        self.resolved.retain(|_, at| now - *at < max_age);
        out
    }

    fn market_votes(
        &self,
        preds: &[Prediction],
        price_now: &impl Fn(&str) -> Option<f64>,
    ) -> (i32, String) {
        let mut votes = 0;
        let mut parts = Vec::new();
        for p in preds {
            let Some(now) = price_now(&p.symbol).filter(|v| v.is_finite() && *v > 0.0) else {
                continue;
            };
            let signed = (now / p.reference - 1.0) * p.sign;
            let threshold = self
                .cfg
                .min_move
                .max(self.cfg.expected_fraction * p.expected_move);
            let vote = if signed >= threshold {
                1
            } else if signed <= -threshold {
                -1
            } else {
                0
            };
            votes += vote;
            parts.push(format!(
                "{} {:+.2}% in the predicted direction (needed {:.2}%)",
                p.symbol,
                signed * 100.0,
                threshold * 100.0
            ));
        }
        (votes, parts.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{raw_item, sample_event, sample_signal, t0};
    use at_core::{new_id, Direction, EventChange, SourceKind};

    fn update(state: EventState, event_id: Id) -> EventUpdate {
        let mut e = sample_event(state, t0());
        e.id = event_id;
        EventUpdate {
            id: new_id(),
            at: t0(),
            event: e,
            change: EventChange::New,
            trigger_item: raw_item("s", SourceKind::News, "t", "b", t0()),
        }
    }

    fn signal(event_id: Id, dir: Direction, expected: f64) -> Signal {
        let mut s = sample_signal("BTCTRY", dir, EventState::Rumor, 0.7, t0());
        s.event_id = event_id;
        s.expected_move = expected;
        s
    }

    #[test]
    fn denial_and_confirmation_resolve_immediately() {
        let mut t = OutcomeTracker::new(OutcomesConfig::default());
        let (a, b) = (new_id(), new_id());
        t.on_update(&update(EventState::Rumor, a));
        t.on_update(&update(EventState::Debunked, a));
        t.on_update(&update(EventState::Confirmed, b));
        let mut r = t.evaluate(t0(), |_| None);
        r.sort_by_key(|x| x.accurate);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].event_id, r[0].accurate), (a, false));
        assert_eq!((r[1].event_id, r[1].accurate), (b, true));
        // Each event is judged once, even if it is updated again.
        t.on_update(&update(EventState::Confirmed, b));
        assert!(t.evaluate(t0(), |_| None).is_empty());
    }

    #[test]
    fn market_judges_unresolved_events_after_the_horizon() {
        let mut t = OutcomeTracker::new(OutcomesConfig::default());
        let (right, wrong, flat) = (new_id(), new_id(), new_id());
        for id in [right, wrong, flat] {
            t.on_update(&update(EventState::Rumor, id));
        }
        t.on_signal(&signal(right, Direction::Bearish, 0.04), Some(100.0));
        t.on_signal(&signal(wrong, Direction::Bullish, 0.04), Some(100.0));
        t.on_signal(&signal(flat, Direction::Bullish, 0.04), Some(100.0));
        // Before the horizon nothing is judged.
        assert!(t
            .evaluate(t0() + Duration::hours(23), |_| Some(97.0))
            .is_empty());
        // Price fell 3%: the bearish call was right, the bullish ones wrong (threshold 2%).
        let r = t.evaluate(t0() + Duration::hours(24), |_| Some(97.0));
        let get = |id| r.iter().find(|x| x.event_id == id).map(|x| x.accurate);
        assert_eq!(get(right), Some(true));
        assert_eq!(get(wrong), Some(false));
        assert_eq!(get(flat), Some(false));
        assert_eq!(t.pending(), 0);
    }

    #[test]
    fn small_moves_teach_nothing() {
        let mut t = OutcomeTracker::new(OutcomesConfig::default());
        let id = new_id();
        t.on_update(&update(EventState::Developing, id));
        t.on_signal(&signal(id, Direction::Bullish, 0.05), Some(100.0));
        // +1.5% is below max(1%, 50% of 5%) = 2.5%: inconclusive, dropped without a verdict.
        assert!(t
            .evaluate(t0() + Duration::hours(25), |_| Some(101.5))
            .is_empty());
        assert_eq!(t.pending(), 0);
    }

    #[test]
    fn quiet_events_expire_without_a_verdict() {
        let mut t = OutcomeTracker::new(OutcomesConfig::default());
        t.on_update(&update(EventState::Rumor, new_id()));
        assert!(t
            .evaluate(t0() + Duration::days(8), |_| Some(1.0))
            .is_empty());
        assert_eq!(t.pending(), 0);
    }

    #[test]
    fn disabled_tracks_nothing() {
        let mut t = OutcomeTracker::new(OutcomesConfig {
            enabled: false,
            ..OutcomesConfig::default()
        });
        t.on_update(&update(EventState::Debunked, new_id()));
        assert!(t.evaluate(t0(), |_| None).is_empty());
    }
}
