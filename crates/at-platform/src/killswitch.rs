//! Kill switch: a sticky "stop all trading" latch.
//!
//! The switch is active when the file `<data_dir>/KILL` exists or [`KillSwitch::activate`] was
//! called in this process. Activation writes the file, so a restart stays halted. There is
//! deliberately **no in-process resume**: the operator deletes the file (see
//! [`KillSwitch::resume_file`], used by the CLI) and restarts the process.
//!
//! This type only holds state. The [`crate::Pipeline`] reacts to it: it sets the risk gate to
//! `Halted`, raises a Critical alert, and refuses every `Executor::submit`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use at_core::Timestamp;
use serde::{Deserialize, Serialize};

/// Name of the sentinel file inside the data directory.
pub const KILL_FILE_NAME: &str = "KILL";

/// Contents of the sentinel file written by [`KillSwitch::activate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct KillRecord {
    reason: String,
    at: Timestamp,
}

/// Process-wide trading latch.
#[derive(Debug)]
pub struct KillSwitch {
    path: PathBuf,
    /// Set by `activate`; stays set even if the file cannot be written or is later removed.
    latched: AtomicBool,
    /// Whether the pipeline has already reacted (set mode, alerted) to the activation.
    announced: AtomicBool,
    reason: Mutex<Option<String>>,
}

impl KillSwitch {
    /// Switch bound to `<data_dir>/KILL`.
    pub fn new(data_dir: &Path) -> Self {
        KillSwitch {
            path: data_dir.join(KILL_FILE_NAME),
            latched: AtomicBool::new(false),
            announced: AtomicBool::new(false),
            reason: Mutex::new(None),
        }
    }

    /// Path of the sentinel file.
    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// True if trading must not proceed. Cheap: one atomic load and one `stat`.
    pub fn is_active(&self) -> bool {
        self.latched.load(Ordering::SeqCst) || self.path.exists()
    }

    /// Why the switch is active, if it is.
    pub fn reason(&self) -> Option<String> {
        if let Some(r) = self.reason.lock().ok().and_then(|g| g.clone()) {
            return Some(r);
        }
        if self.path.exists() {
            let from_file = std::fs::read_to_string(&self.path)
                .ok()
                .and_then(|s| serde_json::from_str::<KillRecord>(&s).ok())
                .map(|r| r.reason);
            return Some(from_file.unwrap_or_else(|| format!("{} present", self.path.display())));
        }
        None
    }

    /// Latch the switch. Returns `true` if this call activated it (first activation in this
    /// process and no sentinel file yet). A failure to write the file is logged but the in-memory
    /// latch still holds, so trading stops regardless.
    pub fn activate(&self, reason: &str, at: Timestamp) -> bool {
        let file_existed = self.path.exists();
        let was_latched = self.latched.swap(true, Ordering::SeqCst);
        if let Ok(mut g) = self.reason.lock() {
            if g.is_none() {
                *g = Some(reason.to_string());
            }
        }
        if !file_existed {
            let record = KillRecord {
                reason: reason.to_string(),
                at,
            };
            let written = serde_json::to_string_pretty(&record)
                .map_err(std::io::Error::other)
                .and_then(|s| std::fs::write(&self.path, s));
            if let Err(e) = written {
                tracing::error!(path = %self.path.display(), error = %e, "could not write KILL file; in-memory latch only");
            }
        }
        !was_latched && !file_existed
    }

    /// Returns the reason exactly once, the first time the switch is observed active. The pipeline
    /// uses this to set `Halted` and alert, whether the trigger was `activate` or an operator
    /// creating the file by hand.
    pub fn take_announcement(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        if self.announced.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(self.reason().unwrap_or_else(|| "kill switch active".into()))
    }

    /// CLI-only resume: remove `<data_dir>/KILL`. Returns whether a file was removed. A running
    /// process that already latched stays halted until it is restarted.
    pub fn resume_file(data_dir: &Path) -> std::io::Result<bool> {
        match std::fs::remove_file(data_dir.join(KILL_FILE_NAME)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::t0;

    #[test]
    fn inactive_until_activated_and_persists_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let ks = KillSwitch::new(dir.path());
        assert!(!ks.is_active());
        assert!(ks.take_announcement().is_none());
        assert!(ks.activate("drawdown", t0()));
        assert!(!ks.activate("again", t0()), "second activation is a no-op");
        assert!(ks.is_active());
        assert_eq!(ks.reason().as_deref(), Some("drawdown"));
        assert_eq!(ks.take_announcement().as_deref(), Some("drawdown"));
        assert!(ks.take_announcement().is_none(), "announced once");

        let restarted = KillSwitch::new(dir.path());
        assert!(restarted.is_active());
        assert_eq!(restarted.reason().as_deref(), Some("drawdown"));
    }

    #[test]
    fn operator_created_file_activates() {
        let dir = tempfile::tempdir().unwrap();
        let ks = KillSwitch::new(dir.path());
        std::fs::write(dir.path().join(KILL_FILE_NAME), b"").unwrap();
        assert!(ks.is_active());
        assert!(ks.take_announcement().unwrap().contains("KILL"));
    }

    #[test]
    fn latch_survives_file_removal_and_unwritable_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ks = KillSwitch::new(dir.path());
        ks.activate("x", t0());
        KillSwitch::resume_file(dir.path()).unwrap();
        assert!(ks.is_active(), "in-process latch has no resume");

        let missing = KillSwitch::new(&dir.path().join("does/not/exist"));
        missing.activate("y", t0());
        assert!(missing.is_active());
    }

    #[test]
    fn resume_file_reports_removal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!KillSwitch::resume_file(dir.path()).unwrap());
        KillSwitch::new(dir.path()).activate("z", t0());
        assert!(KillSwitch::resume_file(dir.path()).unwrap());
        assert!(!KillSwitch::new(dir.path()).is_active());
    }
}
