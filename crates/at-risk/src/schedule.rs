//! Market-hours logic: when may an order on a venue actually execute?

use at_core::{MarketCalendar, Timestamp, Venue};
use chrono::{Duration, NaiveTime, TimeZone, Utc};

/// Whether a venue accepts orders now and, if not, when it next will.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VenueStatus {
    /// True when an order submitted at `now` can execute immediately.
    pub open: bool,
    /// `now` when open, otherwise the next opening (always >= `now`).
    pub ready_at: Timestamp,
}

/// Combine `is_open`, the order cut-off (TEFAS) and `next_open` into one answer.
///
/// A venue with a cut-off that has passed counts as closed even if the calendar still reports
/// it open. If the calendar then claims it reopens immediately (a naive calendar), the next UTC
/// day is probed instead so that the order is never released before the cut-off logic allows.
pub fn venue_status(cal: &dyn MarketCalendar, venue: Venue, now: Timestamp) -> VenueStatus {
    let mut open = cal.is_open(venue, now);
    let cutoff_passed = cal.order_cutoff(venue, now).is_some_and(|c| now >= c);
    if cutoff_passed {
        open = false;
    }
    if open {
        return VenueStatus {
            open: true,
            ready_at: now,
        };
    }
    let mut ready = cal.next_open(venue, now);
    if ready <= now {
        let next_day = now.date_naive() + Duration::days(1);
        let probe = Utc.from_utc_datetime(&next_day.and_time(NaiveTime::MIN));
        ready = cal.next_open(venue, probe);
    }
    VenueStatus {
        open: false,
        ready_at: ready.max(now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{t0, FixedCalendar};

    #[test]
    fn open_venue_is_ready_now() {
        let cal = FixedCalendar::all_open();
        let s = venue_status(&cal, Venue::Bist, t0());
        assert!(s.open);
        assert_eq!(s.ready_at, t0());
    }

    #[test]
    fn closed_venue_reports_next_open() {
        let cal = FixedCalendar::with_closed(&[Venue::Bist]);
        let s = venue_status(&cal, Venue::Bist, t0());
        assert!(!s.open);
        assert_eq!(s.ready_at, t0() + Duration::hours(12));
    }

    #[test]
    fn tefas_after_cutoff_is_closed_even_if_calendar_says_open() {
        let cal = FixedCalendar::all_open();
        let now = t0() + Duration::hours(2); // 11:00 UTC, cut-off 10:30 UTC
        let s = venue_status(&cal, Venue::Tefas, now);
        assert!(!s.open);
        assert!(s.ready_at > now);
        let before = venue_status(&cal, Venue::Tefas, t0());
        assert!(before.open);
    }
}
