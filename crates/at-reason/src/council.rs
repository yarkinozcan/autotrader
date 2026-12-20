//! The LLM agent council: triage, specialist and devil's advocate stages, with strict
//! validation of every model response and a rolling call budget.
//!
//! Model output is untrusted. Each stage deserializes into a `deny_unknown_fields` struct,
//! then validates against the closed vocabulary (graph node ids, candidate symbols) and numeric
//! ranges. Anything structurally wrong yields [`CouncilError::Invalid`] (no signal); individual
//! out-of-vocabulary items are dropped.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use at_core::{CatalystType, Clock, EventUpdate, TimeHorizon, Timestamp};
use chrono::Duration;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::config::ReasonConfig;
use crate::graph::{ExposureGraph, Move, Propagation, Seed};
use crate::llm::{LlmClient, LlmRequest, LlmTier};
use crate::prompts::{self, Specialist, MAX_SEEDS};

/// Why a council stage produced nothing.
#[derive(Debug, thiserror::Error)]
pub enum CouncilError {
    /// Rolling hourly LLM call budget used up.
    #[error("LLM call budget exhausted")]
    Budget,
    /// The backend call failed (network, HTTP status, truncation, no structured output).
    #[error("LLM call failed: {0}")]
    Transport(anyhow::Error),
    /// The model answered but the answer failed validation.
    #[error("invalid model output: {0}")]
    Invalid(String),
}

/// Validated triage output.
#[derive(Debug, Clone, PartialEq)]
pub struct TriageResult {
    /// Whether the event can move any market.
    pub relevant: bool,
    /// Catalyst class.
    pub catalyst: CatalystType,
    /// Expected horizon of the market reaction.
    pub horizon: TimeHorizon,
    /// One-line summary (single line, length-capped).
    pub summary: String,
    /// Seeds restricted to existing non-asset graph nodes, at most one direction per node.
    pub seeds: Vec<Seed>,
}

/// Validated specialist view of one candidate asset.
#[derive(Debug, Clone, PartialEq)]
pub struct Assessment {
    /// Candidate symbol.
    pub symbol: String,
    /// Whether the specialist agrees with the graph-implied direction.
    pub agree: bool,
    /// Confidence in [0, 1].
    pub confidence: f64,
    /// Expected absolute move in (0, 0.5].
    pub expected_move: f64,
    /// Horizon of the move.
    pub horizon: TimeHorizon,
    /// Short rationale.
    pub rationale: String,
}

/// Validated devil's advocate output.
#[derive(Debug, Clone, PartialEq)]
pub struct Critique {
    /// The counter-argument.
    pub counter_argument: String,
    /// Penalty in [0, 0.5] and reason, per candidate symbol (absent = no penalty).
    pub penalties: BTreeMap<String, (f64, String)>,
}

// ---- raw wire types -------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTriage {
    relevant: bool,
    catalyst: CatalystType,
    horizon: TimeHorizon,
    summary: String,
    seeds: Vec<RawSeed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeed {
    node_id: String,
    direction: Move,
    strength: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpecialist {
    assessments: Vec<RawAssessment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAssessment {
    symbol: String,
    agree: bool,
    confidence: f64,
    expected_move: f64,
    horizon: TimeHorizon,
    rationale: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCritique {
    counter_argument: String,
    penalties: Vec<RawPenalty>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPenalty {
    symbol: String,
    penalty: f64,
    reason: String,
}

// ---- validation -----------------------------------------------------------

/// Confidence in [0, 1]. Small models sometimes answer in percent: [10, 100] is read as percent.
/// Values in (1, 10) are ambiguous (1.4 could be a typo or 1.4%) and are rejected.
pub(crate) fn normalize_confidence(v: f64) -> Option<f64> {
    if !v.is_finite() || v < 0.0 {
        None
    } else if v <= 1.0 {
        Some(v)
    } else if (10.0..=100.0).contains(&v) {
        Some(v / 100.0)
    } else {
        None
    }
}

/// Expected absolute move as a fraction in (0, 0.5]. Values in (0.5, 50] are read as percent
/// (a 60% move is implausible for this universe, a 0.6% move is not); 0 and anything else is unusable.
pub(crate) fn normalize_move(v: f64) -> Option<f64> {
    if !v.is_finite() || v <= 0.0 {
        None
    } else if v <= 0.5 {
        Some(v)
    } else if v <= 50.0 {
        Some(v / 100.0)
    } else {
        None
    }
}

fn in_unit(v: f64) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

fn validate_triage(raw: RawTriage, graph: &ExposureGraph) -> Result<TriageResult, CouncilError> {
    let mut per_node: BTreeMap<String, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for s in raw.seeds {
        if !in_unit(s.strength) {
            return Err(CouncilError::Invalid(format!(
                "seed strength {} outside [0,1]",
                s.strength
            )));
        }
        let allowed = graph.seed_nodes().any(|n| n.id == s.node_id);
        if !allowed {
            warn!(node = %s.node_id, "triage seed outside the closed vocabulary dropped");
            continue;
        }
        if s.strength == 0.0 {
            continue;
        }
        let slot = per_node.entry(s.node_id).or_default();
        let target = match s.direction {
            Move::Up => &mut slot.0,
            Move::Down => &mut slot.1,
        };
        *target = Some(target.map_or(s.strength, |t| t.max(s.strength)));
    }
    let mut seeds = Vec::new();
    for (node_id, (up, down)) in per_node {
        match (up, down) {
            (Some(strength), None) => seeds.push(Seed {
                node_id,
                direction: Move::Up,
                strength,
            }),
            (None, Some(strength)) => seeds.push(Seed {
                node_id,
                direction: Move::Down,
                strength,
            }),
            _ => warn!(node = %node_id, "contradictory seed directions dropped"),
        }
    }
    seeds.sort_by(|a, b| {
        b.strength
            .total_cmp(&a.strength)
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    seeds.truncate(MAX_SEEDS);
    Ok(TriageResult {
        relevant: raw.relevant,
        catalyst: raw.catalyst,
        horizon: raw.horizon,
        summary: prompts::clean_line(&raw.summary, 300),
        seeds,
    })
}

fn validate_specialist(raw: RawSpecialist, candidates: &BTreeSet<String>) -> Vec<Assessment> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for a in &raw.assessments {
        *counts.entry(a.symbol.as_str()).or_default() += 1;
    }
    let mut out = BTreeMap::new();
    for a in &raw.assessments {
        if !candidates.contains(&a.symbol) {
            warn!(symbol = %a.symbol, "specialist assessment outside the candidate set dropped");
            continue;
        }
        if counts.get(a.symbol.as_str()).copied().unwrap_or(0) > 1 {
            warn!(symbol = %a.symbol, "duplicate specialist assessment dropped");
            continue;
        }
        let confidence = normalize_confidence(a.confidence);
        let expected_move = normalize_move(a.expected_move);
        let (Some(confidence), Some(expected_move)) = (confidence, expected_move) else {
            if !a.agree {
                // A disagreement can never become a signal, so odd numbers on it are harmless.
                debug!(symbol = %a.symbol, confidence = a.confidence, expected_move = a.expected_move,
                    "disagreeing assessment with unusable numbers ignored");
            } else {
                warn!(symbol = %a.symbol, confidence = a.confidence, expected_move = a.expected_move,
                    "specialist assessment with out-of-range numbers dropped");
            }
            continue;
        };
        out.insert(
            a.symbol.clone(),
            Assessment {
                symbol: a.symbol.clone(),
                agree: a.agree,
                confidence,
                expected_move,
                horizon: a.horizon,
                rationale: prompts::clean_line(&a.rationale, 400),
            },
        );
    }
    out.into_values().collect()
}

fn validate_critique(
    raw: RawCritique,
    candidates: &BTreeSet<String>,
) -> Result<Critique, CouncilError> {
    let mut penalties: BTreeMap<String, (f64, String)> = BTreeMap::new();
    for p in raw.penalties {
        // A negative or non-finite penalty would raise confidence: treat the whole answer as invalid.
        if !p.penalty.is_finite() || p.penalty < 0.0 {
            return Err(CouncilError::Invalid(format!(
                "penalty {} is negative or not finite",
                p.penalty
            )));
        }
        if !candidates.contains(&p.symbol) {
            warn!(symbol = %p.symbol, "penalty for non-candidate dropped");
            continue;
        }
        let entry = penalties.entry(p.symbol).or_insert((0.0, String::new()));
        entry.0 = (entry.0 + p.penalty).min(0.5);
        if entry.1.is_empty() {
            entry.1 = prompts::clean_line(&p.reason, 300);
        }
    }
    Ok(Critique {
        counter_argument: prompts::clean_line(&raw.counter_argument, 600),
        penalties,
    })
}

// ---- budget ---------------------------------------------------------------

/// Rolling one-hour call limiter driven by the injected clock.
#[derive(Debug)]
pub struct CallBudget {
    max: u32,
    calls: Mutex<VecDeque<Timestamp>>,
}

impl CallBudget {
    /// Allow at most `max` calls in any rolling hour (`0` denies everything).
    pub fn new(max: u32) -> Self {
        CallBudget {
            max,
            calls: Mutex::new(VecDeque::new()),
        }
    }

    /// Reserve one call at `now`. Returns false when the hour's budget is spent.
    pub fn try_acquire(&self, now: Timestamp) -> bool {
        let mut q = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        let cutoff = now - Duration::hours(1);
        while q.front().is_some_and(|t| *t <= cutoff) {
            q.pop_front();
        }
        if q.len() >= self.max as usize {
            return false;
        }
        q.push_back(now);
        true
    }
}

// ---- council --------------------------------------------------------------

/// Runs the LLM stages. Holds the client, the budget and the settings.
pub struct Council {
    llm: Arc<dyn LlmClient>,
    budget: CallBudget,
    clock: Arc<dyn Clock>,
    cfg: ReasonConfig,
}

impl Council {
    /// Create a council with a budget taken from `cfg.llm.max_calls_per_hour`.
    pub fn new(cfg: ReasonConfig, llm: Arc<dyn LlmClient>, clock: Arc<dyn Clock>) -> Self {
        Council {
            budget: CallBudget::new(cfg.llm.max_calls_per_hour),
            llm,
            clock,
            cfg,
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        req: LlmRequest,
    ) -> Result<(T, String), CouncilError> {
        if !self.budget.try_acquire(self.clock.now()) {
            return Err(CouncilError::Budget);
        }
        let resp = self
            .llm
            .complete_json(req)
            .await
            .map_err(CouncilError::Transport)?;
        let parsed =
            serde_json::from_value(resp.json).map_err(|e| CouncilError::Invalid(e.to_string()))?;
        Ok((parsed, resp.model))
    }

    /// Stage a: triage with the fast model. Returns the validated result and the model id.
    pub async fn triage(
        &self,
        update: &EventUpdate,
        graph: &ExposureGraph,
    ) -> Result<(TriageResult, String), CouncilError> {
        let ids: Vec<String> = graph.seed_nodes().map(|n| n.id.clone()).collect();
        let req = LlmRequest {
            tier: LlmTier::Fast,
            system: prompts::triage_system(),
            user: prompts::triage_user(update, graph, self.cfg.max_source_chars),
            schema_name: prompts::SCHEMA_TRIAGE.into(),
            schema: prompts::triage_schema(&ids),
            max_tokens: self.cfg.llm.max_tokens_fast,
        };
        let (raw, model): (RawTriage, String) = self.call(req).await?;
        Ok((validate_triage(raw, graph)?, model))
    }

    /// Stage c: specialist assessment of the candidates with the deep model.
    pub async fn specialist(
        &self,
        kind: Specialist,
        update: &EventUpdate,
        triage: &TriageResult,
        candidates: &[Propagation],
        context: &str,
    ) -> Result<(Vec<Assessment>, String), CouncilError> {
        let symbols: Vec<String> = candidates.iter().map(|c| c.symbol.clone()).collect();
        let req = LlmRequest {
            tier: LlmTier::Deep,
            system: prompts::specialist_system(kind),
            user: prompts::specialist_user(
                update,
                triage,
                candidates,
                context,
                self.cfg.max_source_chars,
            ),
            schema_name: prompts::SCHEMA_SPECIALIST.into(),
            schema: prompts::specialist_schema(&symbols),
            max_tokens: self.cfg.llm.max_tokens_deep,
        };
        let (raw, model): (RawSpecialist, String) = self.call(req).await?;
        let set: BTreeSet<String> = symbols.into_iter().collect();
        Ok((validate_specialist(raw, &set), model))
    }

    /// Stage d: devil's advocate with the deep model.
    pub async fn critique(
        &self,
        update: &EventUpdate,
        triage: &TriageResult,
        candidates: &[Propagation],
        assessments: &[Assessment],
        context: &str,
    ) -> Result<(Critique, String), CouncilError> {
        let symbols: Vec<String> = candidates.iter().map(|c| c.symbol.clone()).collect();
        let req = LlmRequest {
            tier: LlmTier::Deep,
            system: prompts::devil_system(),
            user: prompts::devil_user(
                update,
                triage,
                candidates,
                assessments,
                context,
                self.cfg.max_source_chars,
            ),
            schema_name: prompts::SCHEMA_DEVIL.into(),
            schema: prompts::devil_schema(&symbols),
            max_tokens: self.cfg.llm.max_tokens_deep,
        };
        let (raw, model): (RawCritique, String) = self.call(req).await?;
        let set: BTreeSet<String> = symbols.into_iter().collect();
        Ok((validate_critique(raw, &set)?, model))
    }
}

#[cfg(test)]
mod tests {
    use at_core::testkit::{sample_universe, t0};
    use serde_json::json;

    use super::*;

    fn graph() -> ExposureGraph {
        ExposureGraph::from_toml_str(
            r#"
[[nodes]]
id = "a"
kind = "factor"
label = "A"
[[nodes]]
id = "b"
kind = "factor"
label = "B"
[[nodes]]
id = "asset_btc"
kind = "asset"
label = "BTC"
symbol = "BTCTRY"
[[edges]]
from = "a"
to = "asset_btc"
sign = 1
weight = 0.5
"#,
            &sample_universe(),
        )
        .unwrap()
    }

    fn raw_triage(seeds: serde_json::Value) -> RawTriage {
        serde_json::from_value(json!({
            "relevant": true, "catalyst": "macro", "horizon": "days", "summary": "line1\nline2", "seeds": seeds
        }))
        .unwrap()
    }

    #[test]
    fn triage_drops_unknown_and_asset_nodes_and_cleans_summary() {
        let t = validate_triage(
            raw_triage(json!([
                {"node_id": "a", "direction": "up", "strength": 0.7},
                {"node_id": "asset_btc", "direction": "up", "strength": 1.0},
                {"node_id": "BTCTRY", "direction": "up", "strength": 1.0},
                {"node_id": "zzz", "direction": "down", "strength": 0.9}
            ])),
            &graph(),
        )
        .unwrap();
        assert_eq!(
            t.seeds,
            vec![Seed {
                node_id: "a".into(),
                direction: Move::Up,
                strength: 0.7
            }]
        );
        assert_eq!(t.summary, "line1 line2");
    }

    #[test]
    fn triage_contradictory_and_duplicate_seeds() {
        let t = validate_triage(
            raw_triage(json!([
                {"node_id": "a", "direction": "up", "strength": 0.4},
                {"node_id": "a", "direction": "up", "strength": 0.9},
                {"node_id": "b", "direction": "up", "strength": 0.5},
                {"node_id": "b", "direction": "down", "strength": 0.5}
            ])),
            &graph(),
        )
        .unwrap();
        assert_eq!(t.seeds.len(), 1);
        assert_eq!(t.seeds[0].strength, 0.9);
    }

    #[test]
    fn triage_rejects_out_of_range_strength() {
        for s in [json!(1.5), json!(-0.1)] {
            let r = validate_triage(
                raw_triage(json!([{"node_id": "a", "direction": "up", "strength": s}])),
                &graph(),
            );
            assert!(matches!(r, Err(CouncilError::Invalid(_))));
        }
    }

    #[test]
    fn wire_types_reject_unknown_fields_and_bad_enums() {
        let extra = json!({"relevant": true, "catalyst": "macro", "horizon": "days", "summary": "", "seeds": [], "also_buy": "ETHTRY"});
        assert!(serde_json::from_value::<RawTriage>(extra).is_err());
        let bad_enum = json!({"relevant": true, "catalyst": "vibes", "horizon": "days", "summary": "", "seeds": []});
        assert!(serde_json::from_value::<RawTriage>(bad_enum).is_err());
        let bad_dir = json!({"node_id": "a", "direction": "sideways", "strength": 0.5});
        assert!(serde_json::from_value::<RawSeed>(bad_dir).is_err());
    }

    fn cands(syms: &[&str]) -> BTreeSet<String> {
        syms.iter().map(|s| s.to_string()).collect()
    }

    fn assessment(sym: &str, conf: f64, mv: f64) -> serde_json::Value {
        json!({"symbol": sym, "agree": true, "confidence": conf, "expected_move": mv, "horizon": "days", "rationale": "r"})
    }

    #[test]
    fn specialist_validation() {
        let raw: RawSpecialist = serde_json::from_value(json!({"assessments": [
            assessment("BTCTRY", 0.8, 0.05),
            assessment("DOGETRY", 0.9, 0.1),          // outside candidates
            assessment("ETHTRY", 0.7, 0.05),
            assessment("ETHTRY", 0.7, 0.05),          // duplicate: both dropped
            assessment("ASELS", 1.4, 0.05),           // confidence out of range
            assessment("XAUTRY_G", 0.5, 0.0),         // zero expected move
        ]}))
        .unwrap();
        let out = validate_specialist(raw, &cands(&["BTCTRY", "ETHTRY", "ASELS", "XAUTRY_G"]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].symbol, "BTCTRY");
    }

    #[test]
    fn critique_validation() {
        let raw: RawCritique =
            serde_json::from_value(json!({"counter_argument": "c", "penalties": [
                {"symbol": "BTCTRY", "penalty": 0.3, "reason": "x"},
                {"symbol": "BTCTRY", "penalty": 0.4, "reason": "y"},
                {"symbol": "ASELS", "penalty": 0.2, "reason": "not a candidate"},
            ]}))
            .unwrap();
        let c = validate_critique(raw, &cands(&["BTCTRY"])).unwrap();
        assert_eq!(c.penalties.len(), 1);
        assert_eq!(c.penalties["BTCTRY"].0, 0.5, "summed and capped");

        let neg: RawCritique =
            serde_json::from_value(json!({"counter_argument": "c", "penalties": [
            {"symbol": "BTCTRY", "penalty": -0.2, "reason": "x"}]}))
            .unwrap();
        assert!(matches!(
            validate_critique(neg, &cands(&["BTCTRY"])),
            Err(CouncilError::Invalid(_))
        ));
    }

    #[test]
    fn budget_is_a_rolling_hour() {
        let b = CallBudget::new(2);
        let t = t0();
        assert!(b.try_acquire(t));
        assert!(b.try_acquire(t + Duration::minutes(10)));
        assert!(!b.try_acquire(t + Duration::minutes(20)));
        assert!(
            b.try_acquire(t + Duration::minutes(61)),
            "first call aged out"
        );
        assert!(!b.try_acquire(t + Duration::minutes(62)));
        assert!(!CallBudget::new(0).try_acquire(t));
    }
}

#[cfg(test)]
mod unit_normalization_tests {
    use super::{normalize_confidence, normalize_move};

    #[test]
    fn confidence_accepts_fraction_or_percent() {
        assert_eq!(normalize_confidence(0.7), Some(0.7));
        assert_eq!(normalize_confidence(70.0), Some(0.7));
        assert_eq!(normalize_confidence(1.0), Some(1.0));
        assert_eq!(normalize_confidence(1.4), None);
        assert_eq!(normalize_confidence(-0.1), None);
        assert_eq!(normalize_confidence(150.0), None);
        assert_eq!(normalize_confidence(f64::NAN), None);
    }

    #[test]
    fn move_accepts_fraction_or_percent() {
        assert_eq!(normalize_move(0.05), Some(0.05));
        assert_eq!(normalize_move(5.0), Some(0.05));
        assert_eq!(normalize_move(0.6), Some(0.006));
        assert_eq!(normalize_move(0.0), None);
        assert_eq!(normalize_move(75.0), None);
        assert_eq!(normalize_move(f64::INFINITY), None);
    }
}
