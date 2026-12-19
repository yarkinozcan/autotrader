//! [`StandardCalendar`]: trading hours for every venue in the universe.
//!
//! Known limits: no CME holiday calendar, US stock holidays only as configured (`us_holidays`),
//! no US pre/after-market session, no BIST opening/closing auctions (treated as closed),
//! TEFAS cut-off is not shortened on BIST half days, and religious holidays must be supplied via
//! config.

use std::collections::BTreeSet;

use at_core::{MarketCalendar, Timestamp, Venue};
use chrono::{Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::{America::Chicago, America::New_York, Europe::Istanbul, Tz};

use crate::config::CalendarConfig;

/// How far ahead `next_open` searches before giving up (days).
const MAX_SEARCH_DAYS: i64 = 400;

fn hm(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).unwrap_or(NaiveTime::MIN)
}

/// Local wall-clock time to UTC. Skipped (DST gap) times move forward one hour; ambiguous times
/// take the earlier instant.
fn local_to_utc(tz: Tz, date: NaiveDate, time: NaiveTime) -> Option<Timestamp> {
    let naive = date.and_time(time);
    let local = tz.from_local_datetime(&naive).earliest().or_else(|| {
        tz.from_local_datetime(&(naive + Duration::hours(1)))
            .earliest()
    })?;
    Some(local.with_timezone(&Utc))
}

/// Calendar for BIST, TEFAS, crypto, spot gold/FX and CME Globex.
#[derive(Debug, Clone)]
pub struct StandardCalendar {
    holidays: BTreeSet<NaiveDate>,
    half_days: BTreeSet<NaiveDate>,
    tefas_cutoff: NaiveTime,
    us_holidays: BTreeSet<NaiveDate>,
}

impl StandardCalendar {
    /// Build from config. Fails on an unparsable or out-of-range TEFAS cut-off.
    pub fn new(cfg: CalendarConfig) -> anyhow::Result<Self> {
        let tefas_cutoff =
            NaiveTime::parse_from_str(cfg.tefas_cutoff.trim(), "%H:%M").map_err(|e| {
                anyhow::anyhow!(
                    "execution.calendar.tefas_cutoff {:?} is not HH:MM: {e}",
                    cfg.tefas_cutoff
                )
            })?;
        if tefas_cutoff <= hm(9, 0) || tefas_cutoff > hm(18, 0) {
            anyhow::bail!(
                "execution.calendar.tefas_cutoff must be after 09:00 and no later than 18:00"
            );
        }
        Ok(StandardCalendar {
            holidays: cfg.bist_holidays.into_iter().collect(),
            half_days: cfg.half_days.into_iter().collect(),
            tefas_cutoff,
            us_holidays: cfg.us_holidays.into_iter().collect(),
        })
    }

    /// Mon-Fri and not a configured holiday (Istanbul calendar date).
    fn is_business_day(&self, d: NaiveDate) -> bool {
        !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) && !self.holidays.contains(&d)
    }

    /// `[open, close)` in UTC for window venues (BIST, TEFAS) on an Istanbul date.
    fn window(&self, venue: Venue, date: NaiveDate) -> Option<(Timestamp, Timestamp)> {
        if !self.is_business_day(date) {
            return None;
        }
        let (open, close) = match venue {
            Venue::Bist => {
                let close = if self.half_days.contains(&date) {
                    hm(13, 0)
                } else {
                    hm(18, 0)
                };
                (hm(10, 0), close)
            }
            Venue::Tefas => (hm(9, 0), self.tefas_cutoff),
            _ => return None,
        };
        Some((
            local_to_utc(Istanbul, date, open)?,
            local_to_utc(Istanbul, date, close)?,
        ))
    }

    fn window_is_open(&self, venue: Venue, at: Timestamp) -> bool {
        let date = at.with_timezone(&Istanbul).date_naive();
        self.window(venue, date)
            .is_some_and(|(o, c)| o <= at && at < c)
    }

    fn window_next_open(&self, venue: Venue, at: Timestamp) -> Timestamp {
        let start = at.with_timezone(&Istanbul).date_naive();
        for offset in 0..MAX_SEARCH_DAYS {
            if let Some((open, _)) = self.window(venue, start + Duration::days(offset)) {
                if open > at {
                    return open;
                }
            }
        }
        tracing::warn!(
            ?venue,
            "no trading day found within {MAX_SEARCH_DAYS} days; check calendar holidays"
        );
        at + Duration::days(1)
    }

    /// Spot gold/FX: closed from Friday 22:00 UTC to Sunday 22:00 UTC.
    fn weekend_closed(at: Timestamp) -> bool {
        let t = at.time();
        match at.weekday() {
            Weekday::Sat => true,
            Weekday::Fri => t >= hm(22, 0),
            Weekday::Sun => t < hm(22, 0),
            _ => false,
        }
    }

    fn weekend_next_open(at: Timestamp) -> Timestamp {
        if !Self::weekend_closed(at) {
            return at;
        }
        let days_to_sunday = i64::from(7 - at.weekday().number_from_monday());
        let sunday = at.date_naive() + Duration::days(days_to_sunday);
        Utc.from_utc_datetime(&sunday.and_time(hm(22, 0)))
    }

    /// CME Globex: Sunday 17:00 to Friday 16:00 Chicago, daily break 16:00-17:00 Monday-Thursday.
    fn cme_is_open(at: Timestamp) -> bool {
        let local = at.with_timezone(&Chicago);
        let t = local.time();
        match local.weekday() {
            Weekday::Sat => false,
            Weekday::Sun => t >= hm(17, 0),
            Weekday::Fri => t < hm(16, 0),
            _ => !(t >= hm(16, 0) && t < hm(17, 0)),
        }
    }

    fn cme_next_open(at: Timestamp) -> Timestamp {
        if Self::cme_is_open(at) {
            return at;
        }
        let local = at.with_timezone(&Chicago);
        let days = match local.weekday() {
            Weekday::Fri => 2,
            Weekday::Sat => 1,
            _ => 0, // Sunday before 17:00, or the Monday-Thursday daily break
        };
        local_to_utc(
            Chicago,
            local.date_naive() + Duration::days(days),
            hm(17, 0),
        )
        .unwrap_or(at + Duration::hours(1))
    }
}

impl StandardCalendar {
    /// US regular session: 09:30-16:00 New York, Monday-Friday, minus configured holidays.
    fn us_session(&self, date: NaiveDate) -> Option<(Timestamp, Timestamp)> {
        if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) || self.us_holidays.contains(&date)
        {
            return None;
        }
        Some((
            local_to_utc(New_York, date, hm(9, 30))?,
            local_to_utc(New_York, date, hm(16, 0))?,
        ))
    }

    fn us_is_open(&self, at: Timestamp) -> bool {
        let date = at.with_timezone(&New_York).date_naive();
        self.us_session(date)
            .is_some_and(|(o, c)| at >= o && at < c)
    }

    fn us_next_open(&self, at: Timestamp) -> Timestamp {
        let mut date = at.with_timezone(&New_York).date_naive();
        for _ in 0..MAX_SEARCH_DAYS {
            if let Some((open, close)) = self.us_session(date) {
                if at < close {
                    return open.max(at);
                }
            }
            date += Duration::days(1);
        }
        at + Duration::days(1)
    }
}

impl MarketCalendar for StandardCalendar {
    fn is_open(&self, venue: Venue, at: Timestamp) -> bool {
        match venue {
            Venue::Bist | Venue::Tefas => self.window_is_open(venue, at),
            Venue::Crypto => true,
            Venue::GoldSpot | Venue::Fx => !Self::weekend_closed(at),
            Venue::CmeGlobex => Self::cme_is_open(at),
            Venue::UsEquity => self.us_is_open(at),
        }
    }

    fn next_open(&self, venue: Venue, at: Timestamp) -> Timestamp {
        if self.is_open(venue, at) {
            return at;
        }
        match venue {
            Venue::Bist | Venue::Tefas => self.window_next_open(venue, at),
            Venue::Crypto => at,
            Venue::GoldSpot | Venue::Fx => Self::weekend_next_open(at),
            Venue::CmeGlobex => Self::cme_next_open(at),
            Venue::UsEquity => self.us_next_open(at),
        }
    }

    /// TEFAS cut-off on the Istanbul calendar day containing `at`; `None` on non-business days and
    /// for venues without a cut-off.
    fn order_cutoff(&self, venue: Venue, at: Timestamp) -> Option<Timestamp> {
        if venue != Venue::Tefas {
            return None;
        }
        let date = at.with_timezone(&Istanbul).date_naive();
        self.window(Venue::Tefas, date).map(|(_, close)| close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cal() -> StandardCalendar {
        StandardCalendar::new(CalendarConfig::default()).unwrap()
    }
    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> Timestamp {
        Utc.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap()
    }
    /// Istanbul wall clock (UTC+3, no DST) to UTC.
    fn ist(y: i32, m: u32, d: u32, h: u32, mi: u32) -> Timestamp {
        utc(y, m, d, h, mi) - Duration::hours(3)
    }

    #[test]
    fn bist_weekday_session() {
        let c = cal();
        assert!(!c.is_open(Venue::Bist, ist(2026, 3, 11, 9, 59)));
        assert!(c.is_open(Venue::Bist, ist(2026, 3, 11, 10, 0)));
        assert!(c.is_open(Venue::Bist, ist(2026, 3, 11, 17, 59)));
        assert!(!c.is_open(Venue::Bist, ist(2026, 3, 11, 18, 0)));
    }

    #[test]
    fn bist_weekend_and_next_open() {
        let c = cal();
        let sat = ist(2026, 3, 14, 12, 0);
        assert!(!c.is_open(Venue::Bist, sat));
        assert_eq!(c.next_open(Venue::Bist, sat), ist(2026, 3, 16, 10, 0));
        // Friday evening -> Monday morning.
        assert_eq!(
            c.next_open(Venue::Bist, ist(2026, 3, 13, 19, 0)),
            ist(2026, 3, 16, 10, 0)
        );
        // Before the open on a business day -> same day.
        assert_eq!(
            c.next_open(Venue::Bist, ist(2026, 3, 11, 7, 0)),
            ist(2026, 3, 11, 10, 0)
        );
        // Open: returns `at`.
        let t = ist(2026, 3, 11, 12, 0);
        assert_eq!(c.next_open(Venue::Bist, t), t);
    }

    #[test]
    fn bist_fixed_holiday_closed_and_skipped() {
        let c = cal();
        // 2026-04-23 is a Thursday (National Sovereignty Day).
        assert!(!c.is_open(Venue::Bist, ist(2026, 4, 23, 12, 0)));
        assert_eq!(
            c.next_open(Venue::Bist, ist(2026, 4, 23, 12, 0)),
            ist(2026, 4, 24, 10, 0)
        );
        // Thursday 2026-05-14 is a normal day.
        assert!(c.is_open(Venue::Bist, ist(2026, 5, 14, 12, 0)));
    }

    #[test]
    fn bist_half_day_closes_at_1300() {
        let day = NaiveDate::from_ymd_opt(2026, 3, 12).unwrap();
        let c = StandardCalendar::new(CalendarConfig {
            half_days: vec![day],
            ..Default::default()
        })
        .unwrap();
        assert!(c.is_open(Venue::Bist, ist(2026, 3, 12, 12, 59)));
        assert!(!c.is_open(Venue::Bist, ist(2026, 3, 12, 13, 0)));
        assert_eq!(
            c.next_open(Venue::Bist, ist(2026, 3, 12, 14, 0)),
            ist(2026, 3, 13, 10, 0)
        );
    }

    #[test]
    fn holiday_beats_half_day() {
        let day = NaiveDate::from_ymd_opt(2026, 4, 23).unwrap();
        let c = StandardCalendar::new(CalendarConfig {
            half_days: vec![day],
            ..Default::default()
        })
        .unwrap();
        assert!(!c.is_open(Venue::Bist, ist(2026, 4, 23, 11, 0)));
    }

    #[test]
    fn tefas_cutoff_behaviour() {
        let c = cal();
        assert!(c.is_open(Venue::Tefas, ist(2026, 3, 11, 9, 0)));
        assert!(c.is_open(Venue::Tefas, ist(2026, 3, 11, 13, 29)));
        assert!(!c.is_open(Venue::Tefas, ist(2026, 3, 11, 13, 30)));
        assert!(!c.is_open(Venue::Tefas, ist(2026, 3, 11, 8, 59)));
        assert_eq!(
            c.order_cutoff(Venue::Tefas, ist(2026, 3, 11, 12, 0)),
            Some(ist(2026, 3, 11, 13, 30))
        );
        // After cut-off Wednesday -> Thursday 09:00; after cut-off Friday -> Monday 09:00.
        assert_eq!(
            c.next_open(Venue::Tefas, ist(2026, 3, 11, 14, 0)),
            ist(2026, 3, 12, 9, 0)
        );
        assert_eq!(
            c.next_open(Venue::Tefas, ist(2026, 3, 13, 14, 0)),
            ist(2026, 3, 16, 9, 0)
        );
        assert_eq!(c.order_cutoff(Venue::Tefas, ist(2026, 3, 14, 12, 0)), None);
        assert_eq!(c.order_cutoff(Venue::Bist, ist(2026, 3, 11, 12, 0)), None);
    }

    #[test]
    fn tefas_closed_on_holidays() {
        let c = cal();
        assert!(!c.is_open(Venue::Tefas, ist(2026, 5, 1, 10, 0)));
        assert_eq!(
            c.next_open(Venue::Tefas, ist(2026, 5, 1, 10, 0)),
            ist(2026, 5, 4, 9, 0)
        );
    }

    #[test]
    fn crypto_always_open() {
        let c = cal();
        assert!(c.is_open(Venue::Crypto, utc(2026, 3, 14, 3, 0)));
        let t = utc(2026, 3, 15, 3, 0);
        assert_eq!(c.next_open(Venue::Crypto, t), t);
    }

    #[test]
    fn gold_and_fx_weekend() {
        let c = cal();
        for v in [Venue::GoldSpot, Venue::Fx] {
            assert!(c.is_open(v, utc(2026, 3, 13, 21, 59)));
            assert!(!c.is_open(v, utc(2026, 3, 13, 22, 0)));
            assert!(!c.is_open(v, utc(2026, 3, 14, 12, 0)));
            assert!(!c.is_open(v, utc(2026, 3, 15, 21, 59)));
            assert!(c.is_open(v, utc(2026, 3, 15, 22, 0)));
            assert!(c.is_open(v, utc(2026, 3, 16, 0, 0)));
            assert_eq!(
                c.next_open(v, utc(2026, 3, 14, 12, 0)),
                utc(2026, 3, 15, 22, 0)
            );
            assert_eq!(
                c.next_open(v, utc(2026, 3, 13, 23, 0)),
                utc(2026, 3, 15, 22, 0)
            );
            assert_eq!(
                c.next_open(v, utc(2026, 3, 15, 10, 0)),
                utc(2026, 3, 15, 22, 0)
            );
        }
    }

    #[test]
    fn cme_winter_standard_time() {
        let c = cal();
        // Sunday 2026-03-01 (CST, UTC-6): opens 17:00 CST = 23:00 UTC.
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 3, 1, 22, 59)));
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 3, 1, 23, 0)));
        assert_eq!(
            c.next_open(Venue::CmeGlobex, utc(2026, 3, 1, 12, 0)),
            utc(2026, 3, 1, 23, 0)
        );
    }

    #[test]
    fn cme_dst_start_week_shifts_open_by_one_hour_utc() {
        let c = cal();
        // Sunday 2026-03-08: clocks jump at 02:00; 17:00 CDT (UTC-5) = 22:00 UTC.
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 3, 8, 21, 59)));
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 3, 8, 22, 0)));
        assert_eq!(
            c.next_open(Venue::CmeGlobex, utc(2026, 3, 7, 12, 0)),
            utc(2026, 3, 8, 22, 0)
        );
    }

    #[test]
    fn cme_dst_end_week() {
        let c = cal();
        // Sunday 2026-11-01: 17:00 CST = 23:00 UTC. Friday 2026-10-30 still CDT: close 16:00 CDT = 21:00 UTC.
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 10, 30, 20, 59)));
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 10, 30, 21, 0)));
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 11, 1, 22, 59)));
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 11, 1, 23, 0)));
        assert_eq!(
            c.next_open(Venue::CmeGlobex, utc(2026, 10, 30, 22, 0)),
            utc(2026, 11, 1, 23, 0)
        );
    }

    #[test]
    fn cme_daily_break_and_friday_close() {
        let c = cal();
        // Wednesday 2026-07-08 (CDT): break 16:00-17:00 CDT = 21:00-22:00 UTC.
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 7, 8, 20, 59)));
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 7, 8, 21, 30)));
        assert!(c.is_open(Venue::CmeGlobex, utc(2026, 7, 8, 22, 0)));
        assert_eq!(
            c.next_open(Venue::CmeGlobex, utc(2026, 7, 8, 21, 30)),
            utc(2026, 7, 8, 22, 0)
        );
        // Friday 2026-07-10 16:00 CDT closes for the weekend; reopens Sunday 17:00 CDT.
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 7, 10, 21, 0)));
        assert_eq!(
            c.next_open(Venue::CmeGlobex, utc(2026, 7, 10, 21, 30)),
            utc(2026, 7, 12, 22, 0)
        );
        assert!(!c.is_open(Venue::CmeGlobex, utc(2026, 7, 11, 15, 0)));
    }

    #[test]
    fn default_holidays_are_fixed_dates_only() {
        let cfg = CalendarConfig::default();
        assert_eq!(cfg.bist_holidays.len(), 14);
        let md: BTreeSet<(u32, u32)> = cfg
            .bist_holidays
            .iter()
            .map(|d| (d.month(), d.day()))
            .collect();
        assert_eq!(md.len(), 7);
    }

    #[test]
    fn bad_cutoff_is_an_error() {
        for bad in ["noon", "25:00", "08:00", "19:00"] {
            let r = StandardCalendar::new(CalendarConfig {
                tefas_cutoff: bad.into(),
                ..Default::default()
            });
            assert!(r.is_err(), "{bad}");
        }
    }

    #[test]
    fn next_open_gives_up_gracefully_when_every_day_is_a_holiday() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let all: Vec<NaiveDate> = (0..500).map(|i| start + Duration::days(i)).collect();
        let c = StandardCalendar::new(CalendarConfig {
            bist_holidays: all,
            ..Default::default()
        })
        .unwrap();
        let t = utc(2026, 3, 11, 9, 0);
        assert_eq!(c.next_open(Venue::Bist, t), t + Duration::days(1));
    }

    #[test]
    fn us_equity_session_follows_new_york_time_and_holidays() {
        let cfg = CalendarConfig {
            us_holidays: vec![NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()],
            ..Default::default()
        };
        let c = StandardCalendar::new(cfg).unwrap();
        // Winter (EST, UTC-5): 09:30-16:00 New York = 14:30-21:00 UTC.
        assert!(!c.is_open(Venue::UsEquity, utc(2026, 12, 18, 14, 29)));
        assert!(c.is_open(Venue::UsEquity, utc(2026, 12, 18, 14, 30)));
        assert!(!c.is_open(Venue::UsEquity, utc(2026, 12, 18, 21, 0)));
        // Summer (EDT, UTC-4): 13:30 UTC.
        assert!(c.is_open(Venue::UsEquity, utc(2026, 7, 8, 13, 30)));
        // Saturday -> Monday; Christmas skipped.
        assert_eq!(
            c.next_open(Venue::UsEquity, utc(2026, 12, 19, 18, 0)),
            utc(2026, 12, 21, 14, 30)
        );
        assert!(!c.is_open(Venue::UsEquity, utc(2026, 12, 25, 15, 0)));
        assert_eq!(
            c.next_open(Venue::UsEquity, utc(2026, 12, 24, 21, 30)),
            utc(2026, 12, 28, 14, 30)
        );
    }
}
