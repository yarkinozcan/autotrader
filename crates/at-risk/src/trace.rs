//! Audit trail builder: every rule appends a [`CheckResult`]; a failing rule also records the
//! reason that ends up in `RiskDecision::reasons`.

use at_core::CheckResult;

/// Marker returned when a rule rejects the whole decision. The reason is already in the [`Trace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop;

/// Accumulates checks and reasons for one decision.
#[derive(Debug, Default)]
pub struct Trace {
    pub checks: Vec<CheckResult>,
    pub reasons: Vec<String>,
}

impl Trace {
    /// Record a passing rule.
    pub fn pass(&mut self, name: impl Into<String>, detail: impl Into<String>) {
        self.checks.push(CheckResult {
            name: name.into(),
            passed: true,
            detail: detail.into(),
        });
    }

    /// Record a rule with an explicit outcome but no decision-level reason.
    pub fn check(&mut self, name: impl Into<String>, passed: bool, detail: impl Into<String>) {
        self.checks.push(CheckResult {
            name: name.into(),
            passed,
            detail: detail.into(),
        });
    }

    /// Record a failing rule and its reason; the caller returns the [`Stop`] to abort.
    pub fn fail(&mut self, name: impl Into<String>, detail: impl Into<String>) -> Stop {
        let (name, detail) = (name.into(), detail.into());
        self.reasons.push(format!("{name}: {detail}"));
        self.checks.push(CheckResult {
            name,
            passed: false,
            detail,
        });
        Stop
    }

    /// Add a decision-level reason without a check (used for clip / drop notes).
    pub fn note(&mut self, reason: impl Into<String>) {
        self.reasons.push(reason.into());
    }
}
