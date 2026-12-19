//! The live-trading lock. Real-money adapters are refused unless the operator both sets
//! `mode = "live"` in config and exports `AUTOTRADER_LIVE_ACK=I_ACCEPT_REAL_MONEY_RISK`.

use crate::config::ExecMode;

/// Environment variable carrying the acknowledgement.
pub const LIVE_ACK_ENV: &str = "AUTOTRADER_LIVE_ACK";
/// Exact acknowledgement value.
pub const LIVE_ACK_VALUE: &str = "I_ACCEPT_REAL_MONEY_RISK";

/// Why the live lock refused construction.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LiveLockError {
    /// A live adapter was supplied while config mode is `paper`.
    #[error("live adapter(s) {adapters:?} refused: execution.mode is \"paper\" (set mode = \"live\" and {LIVE_ACK_ENV} to enable)")]
    ModeIsPaper {
        /// Names of the offending adapters.
        adapters: Vec<String>,
    },
    /// Mode is live but the environment acknowledgement is missing or wrong.
    #[error("live adapter(s) {adapters:?} refused: environment variable {LIVE_ACK_ENV} is not set to the required acknowledgement")]
    MissingAck {
        /// Names of the offending adapters.
        adapters: Vec<String>,
    },
}

/// Check the lock. `live_adapters` are the names of adapters reporting `is_live()`; `env` looks up
/// an environment variable (injectable so tests never mutate the process environment).
pub fn check_live_lock(
    mode: ExecMode,
    live_adapters: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), LiveLockError> {
    if live_adapters.is_empty() {
        return Ok(());
    }
    if mode != ExecMode::Live {
        return Err(LiveLockError::ModeIsPaper {
            adapters: live_adapters.to_vec(),
        });
    }
    match env(LIVE_ACK_ENV) {
        Some(v) if v == LIVE_ACK_VALUE => Ok(()),
        _ => Err(LiveLockError::MissingAck {
            adapters: live_adapters.to_vec(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["real".to_string()]
    }

    #[test]
    fn no_live_adapters_always_ok() {
        assert!(check_live_lock(ExecMode::Paper, &[], &|_| None).is_ok());
    }

    #[test]
    fn paper_mode_refuses_even_with_ack() {
        let env = |_: &str| Some(LIVE_ACK_VALUE.to_string());
        assert!(matches!(
            check_live_lock(ExecMode::Paper, &names(), &env),
            Err(LiveLockError::ModeIsPaper { .. })
        ));
    }

    #[test]
    fn live_mode_without_or_with_wrong_ack_refuses() {
        assert!(matches!(
            check_live_lock(ExecMode::Live, &names(), &|_| None),
            Err(LiveLockError::MissingAck { .. })
        ));
        let wrong = |_: &str| Some("yes".to_string());
        assert!(matches!(
            check_live_lock(ExecMode::Live, &names(), &wrong),
            Err(LiveLockError::MissingAck { .. })
        ));
        let padded = |_: &str| Some(format!("{LIVE_ACK_VALUE} "));
        assert!(check_live_lock(ExecMode::Live, &names(), &padded).is_err());
    }

    #[test]
    fn live_mode_with_exact_ack_opens() {
        let env = |k: &str| (k == LIVE_ACK_ENV).then(|| LIVE_ACK_VALUE.to_string());
        assert!(check_live_lock(ExecMode::Live, &names(), &env).is_ok());
    }
}
