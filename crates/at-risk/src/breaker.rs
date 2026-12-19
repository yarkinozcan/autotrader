//! Drawdown circuit breakers. Pure bookkeeping: the engine owns the trading mode and applies
//! the outcome. Days and weeks follow the Istanbul calendar (weeks start on Monday).

use at_core::{Timestamp, TradingMode};
use chrono::{Datelike, Duration, NaiveDate};
use chrono_tz::Europe::Istanbul;

use crate::config::RiskConfig;

/// Istanbul calendar day containing `t`.
pub fn istanbul_day(t: Timestamp) -> NaiveDate {
    t.with_timezone(&Istanbul).date_naive()
}

/// Monday of the Istanbul week containing `t`.
pub fn istanbul_week_start(t: Timestamp) -> NaiveDate {
    let d = istanbul_day(t);
    d - Duration::days(i64::from(d.weekday().num_days_from_monday()))
}

/// Ordering of severity: Normal < ReduceOnly < Halted.
pub fn mode_rank(m: TradingMode) -> u8 {
    match m {
        TradingMode::Normal => 0,
        TradingMode::ReduceOnly => 1,
        TradingMode::Halted => 2,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripKind {
    Daily,
    Weekly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Trip {
    kind: TripKind,
    /// First day (daily) or Monday (weekly) of the period in which it tripped.
    period_start: NaiveDate,
}

#[derive(Debug, Clone, Copy)]
struct Mark {
    start: NaiveDate,
    hwm: f64,
}

/// What happened during one observation.
#[derive(Debug, Clone, PartialEq)]
pub enum BreakerEvent {
    Tripped {
        kind: TripKind,
        drawdown: f64,
        limit: f64,
        hwm: f64,
        equity: f64,
    },
    Resumed {
        kind: TripKind,
    },
}

/// Result of one observation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BreakerOutcome {
    pub events: Vec<BreakerEvent>,
    /// Mode the engine must switch to, if any.
    pub new_mode: Option<TradingMode>,
}

/// High-water marks and latches for the day and week breakers.
#[derive(Debug, Default)]
pub struct BreakerState {
    day: Option<Mark>,
    week: Option<Mark>,
    last_at: Option<Timestamp>,
    daily_latched: Option<NaiveDate>,
    weekly_latched: Option<NaiveDate>,
    trip: Option<Trip>,
    rebaseline: bool,
}

impl BreakerState {
    /// An operator changed the mode by hand. A breaker-owned mode is no longer auto-resumed, and
    /// when trading is re-enabled the high-water marks restart from the next observed equity.
    pub fn manual_override(&mut self, new_mode: TradingMode) {
        self.trip = None;
        if new_mode == TradingMode::Normal {
            self.rebaseline = true;
        }
    }

    /// Current day high-water mark (tests).
    #[cfg(test)]
    pub fn day_hwm(&self) -> Option<f64> {
        self.day.map(|m| m.hwm)
    }

    /// Current week high-water mark (tests).
    #[cfg(test)]
    pub fn week_hwm(&self) -> Option<f64> {
        self.week.map(|m| m.hwm)
    }

    /// Feed one equity observation. `equity` must be finite and > 0 (the caller validates).
    pub fn observe(
        &mut self,
        cfg: &RiskConfig,
        at: Timestamp,
        equity: f64,
        mode: TradingMode,
    ) -> BreakerOutcome {
        let mut out = BreakerOutcome::default();
        // Never let time run backwards: late snapshots count for the latest day seen.
        let eff = self.last_at.map_or(at, |l| l.max(at));
        self.last_at = Some(eff);
        let day = istanbul_day(eff);
        let week = istanbul_week_start(eff);

        if self.rebaseline {
            self.rebaseline = false;
            self.day = None;
            self.week = None;
            self.daily_latched = None;
            self.weekly_latched = None;
        }
        if self.day.map(|m| m.start) != Some(day) {
            self.day = Some(Mark {
                start: day,
                hwm: equity,
            });
        }
        if self.week.map(|m| m.start) != Some(week) {
            self.week = Some(Mark {
                start: week,
                hwm: equity,
            });
        }

        // Auto-resume once the period in which the breaker tripped is over.
        if let (true, Some(trip)) = (cfg.auto_resume, self.trip) {
            let over = match trip.kind {
                TripKind::Daily => day > trip.period_start,
                TripKind::Weekly => week > trip.period_start,
            };
            if over {
                self.trip = None;
                if mode != TradingMode::Normal {
                    out.new_mode = Some(TradingMode::Normal);
                }
                out.events.push(BreakerEvent::Resumed { kind: trip.kind });
            }
        }

        let mut effective_mode = out.new_mode.unwrap_or(mode);
        for kind in [TripKind::Daily, TripKind::Weekly] {
            let (mark, limit, latch, period) = match kind {
                TripKind::Daily => (
                    &mut self.day,
                    cfg.max_daily_drawdown,
                    &mut self.daily_latched,
                    day,
                ),
                TripKind::Weekly => (
                    &mut self.week,
                    cfg.max_weekly_drawdown,
                    &mut self.weekly_latched,
                    week,
                ),
            };
            let Some(m) = mark.as_mut() else { continue };
            if equity > m.hwm {
                m.hwm = equity;
            }
            let dd = (m.hwm - equity) / m.hwm;
            if dd > limit && *latch != Some(period) {
                *latch = Some(period);
                self.trip = Some(Trip {
                    kind,
                    period_start: period,
                });
                out.events.push(BreakerEvent::Tripped {
                    kind,
                    drawdown: dd,
                    limit,
                    hwm: m.hwm,
                    equity,
                });
                if mode_rank(effective_mode) < mode_rank(cfg.breaker_mode) {
                    effective_mode = cfg.breaker_mode;
                    out.new_mode = Some(cfg.breaker_mode);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ist(y: i32, m: u32, d: u32, h: u32) -> Timestamp {
        // Istanbul is UTC+3 year-round
        chrono::Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap() - Duration::hours(3)
    }

    #[test]
    fn istanbul_day_boundary_is_local_midnight() {
        let late = chrono::Utc
            .with_ymd_and_hms(2026, 3, 10, 20, 59, 0)
            .unwrap(); // 23:59 Istanbul
        let after = chrono::Utc.with_ymd_and_hms(2026, 3, 10, 21, 1, 0).unwrap(); // 00:01 next day
        assert_eq!(
            istanbul_day(late),
            NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()
        );
        assert_eq!(
            istanbul_day(after),
            NaiveDate::from_ymd_opt(2026, 3, 11).unwrap()
        );
    }

    #[test]
    fn week_starts_on_monday() {
        // 2026-03-11 is a Wednesday, week starts 2026-03-09
        assert_eq!(
            istanbul_week_start(ist(2026, 3, 11, 12)),
            NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()
        );
        // Sunday 2026-03-15 23:00 Istanbul still belongs to that week; Monday 00:30 starts the next
        assert_eq!(
            istanbul_week_start(ist(2026, 3, 15, 23)),
            NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()
        );
        assert_eq!(
            istanbul_week_start(ist(2026, 3, 16, 1)),
            NaiveDate::from_ymd_opt(2026, 3, 16).unwrap()
        );
    }

    #[test]
    fn daily_trip_latches_and_does_not_repeat() {
        let cfg = RiskConfig::default();
        let mut b = BreakerState::default();
        assert!(b
            .observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal)
            .events
            .is_empty());
        let o = b.observe(&cfg, ist(2026, 3, 11, 11), 960.0, TradingMode::Normal);
        assert_eq!(o.new_mode, Some(TradingMode::ReduceOnly));
        assert!(matches!(
            o.events[0],
            BreakerEvent::Tripped {
                kind: TripKind::Daily,
                ..
            }
        ));
        let o2 = b.observe(&cfg, ist(2026, 3, 11, 12), 940.0, TradingMode::ReduceOnly);
        assert!(o2.events.is_empty() && o2.new_mode.is_none());
    }

    #[test]
    fn drawdown_exactly_at_limit_does_not_trip() {
        let cfg = RiskConfig::default();
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal);
        let o = b.observe(&cfg, ist(2026, 3, 11, 11), 970.0, TradingMode::Normal);
        assert!(o.events.is_empty());
    }

    #[test]
    fn weekly_trip_without_daily() {
        let cfg = RiskConfig::default();
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 9, 10), 1000.0, TradingMode::Normal);
        // lose 2.5% a day: never > 3% within one day but > 7% in the week
        let mut mode = TradingMode::Normal;
        let mut eq = 1000.0;
        let mut tripped = false;
        for day in 10..=13 {
            eq *= 0.975;
            let o = b.observe(&cfg, ist(2026, 3, day, 10), eq, mode);
            if let Some(m) = o.new_mode {
                mode = m;
                tripped = true;
                assert!(matches!(
                    o.events[0],
                    BreakerEvent::Tripped {
                        kind: TripKind::Weekly,
                        ..
                    }
                ));
            }
        }
        assert!(tripped);
    }

    #[test]
    fn halted_breaker_mode_and_no_downgrade() {
        let mut cfg = RiskConfig::default();
        cfg.breaker_mode = TradingMode::Halted;
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal);
        assert_eq!(
            b.observe(&cfg, ist(2026, 3, 11, 11), 900.0, TradingMode::Normal)
                .new_mode,
            Some(TradingMode::Halted)
        );
        // already halted: trip is reported on a fresh day but the mode is not changed
        let mut cfg2 = RiskConfig::default();
        cfg2.breaker_mode = TradingMode::ReduceOnly;
        let mut b2 = BreakerState::default();
        b2.observe(&cfg2, ist(2026, 3, 11, 10), 1000.0, TradingMode::Halted);
        let o = b2.observe(&cfg2, ist(2026, 3, 11, 11), 900.0, TradingMode::Halted);
        assert!(o.new_mode.is_none());
        assert!(!o.events.is_empty());
    }

    #[test]
    fn auto_resume_only_on_new_day_and_only_if_enabled() {
        let mut cfg = RiskConfig::default();
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal);
        b.observe(&cfg, ist(2026, 3, 11, 11), 960.0, TradingMode::Normal);
        // auto_resume off: next day, still no resume
        let o = b.observe(&cfg, ist(2026, 3, 12, 10), 960.0, TradingMode::ReduceOnly);
        assert!(o.new_mode.is_none());

        cfg.auto_resume = true;
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal);
        b.observe(&cfg, ist(2026, 3, 11, 11), 960.0, TradingMode::Normal);
        let same_day = b.observe(&cfg, ist(2026, 3, 11, 20), 960.0, TradingMode::ReduceOnly);
        assert!(same_day.new_mode.is_none());
        let next = b.observe(&cfg, ist(2026, 3, 12, 10), 960.0, TradingMode::ReduceOnly);
        assert_eq!(next.new_mode, Some(TradingMode::Normal));
        assert!(matches!(
            next.events[0],
            BreakerEvent::Resumed {
                kind: TripKind::Daily
            }
        ));
        // hwm was reset to the new day's equity, so no immediate re-trip
        assert_eq!(b.day_hwm(), Some(960.0));
    }

    #[test]
    fn manual_override_disables_auto_resume_and_rebaselines() {
        let mut cfg = RiskConfig::default();
        cfg.auto_resume = true;
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 11, 10), 1000.0, TradingMode::Normal);
        b.observe(&cfg, ist(2026, 3, 11, 11), 900.0, TradingMode::Normal);
        b.manual_override(TradingMode::Halted);
        let o = b.observe(&cfg, ist(2026, 3, 12, 10), 900.0, TradingMode::Halted);
        assert!(o.new_mode.is_none());
        b.manual_override(TradingMode::Normal);
        let o = b.observe(&cfg, ist(2026, 3, 12, 11), 880.0, TradingMode::Normal);
        assert!(o.events.is_empty());
        assert_eq!(b.day_hwm(), Some(880.0));
    }

    #[test]
    fn out_of_order_snapshot_does_not_rewind_the_day() {
        let cfg = RiskConfig::default();
        let mut b = BreakerState::default();
        b.observe(&cfg, ist(2026, 3, 12, 10), 1000.0, TradingMode::Normal);
        // a late snapshot stamped the previous day is counted against the latest day seen
        b.observe(&cfg, ist(2026, 3, 11, 10), 1010.0, TradingMode::Normal);
        assert_eq!(b.day_hwm(), Some(1010.0));
        assert_eq!(b.week_hwm(), Some(1010.0));
    }
}
