//! Time source. No crate may call `Utc::now()` directly: inject a `Clock` so that
//! replay runs are deterministic.

use std::sync::Mutex;

use chrono::{Duration, Utc};

use crate::models::Timestamp;

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

/// Wall clock for live and paper runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Utc::now()
    }
}

/// Manually driven clock for tests and replays.
#[derive(Debug)]
pub struct SimClock {
    now: Mutex<Timestamp>,
}

impl SimClock {
    pub fn new(start: Timestamp) -> Self {
        SimClock {
            now: Mutex::new(start),
        }
    }

    pub fn set(&self, t: Timestamp) {
        *self.now.lock().expect("clock poisoned") = t;
    }

    pub fn advance(&self, d: Duration) -> Timestamp {
        let mut g = self.now.lock().expect("clock poisoned");
        *g += d;
        *g
    }
}

impl Clock for SimClock {
    fn now(&self) -> Timestamp {
        *self.now.lock().expect("clock poisoned")
    }
}
