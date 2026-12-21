//! The reasoning engine: orchestrates triage -> graph propagation -> specialist -> devil's
//! advocate -> quantitative priced-in check, and emits [`Signal`]s. Implements [`Reasoner`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use at_core::{
    new_id, AgentNote, AssetUniverse, CatalystType, Clock, EventChange, EventState, EventUpdate,
    Id, MarketData, Reasoner, ReasoningTrace, Signal, Stance, TimeHorizon, Timestamp, Urgency,
};
use chrono::Duration;
use tracing::{debug, info, warn};

use crate::config::ReasonConfig;
use crate::council::{Council, CouncilError};
use crate::graph::{ExposureGraph, Propagation};
use crate::llm::LlmClient;
use crate::priced_in::{self, PricedInParams};
use crate::prompts::Specialist;

#[derive(Debug)]
struct EventMemo {
    analyzed: BTreeSet<EventState>,
    last_credibility: f64,
    last_at: Timestamp,
}

#[derive(Debug, Default)]
struct Memo {
    events: BTreeMap<Id, EventMemo>,
    in_flight: BTreeSet<Id>,
}

/// Layer 3 implementation. Cheap to share behind an `Arc`; `analyze` takes `&self`.
pub struct ReasoningEngine {
    cfg: ReasonConfig,
    council: Council,
    /// The map as loaded (hand-made links plus history-checked pattern rules).
    base_graph: ExposureGraph,
    /// The map in use: `base_graph` with everything learned applied.
    graph: std::sync::RwLock<Arc<ExposureGraph>>,
    learner: crate::learning::MapLearner,
    universe: Arc<AssetUniverse>,
    md: Arc<dyn MarketData>,
    clock: Arc<dyn Clock>,
    memo: Mutex<Memo>,
    /// Past episodes and pattern checks shown to the council (empty until set).
    memory: std::sync::RwLock<Arc<crate::knowledge::EpisodeMemory>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ReasoningEngine {
    /// Build the engine. Call [`ReasonConfig::validate`] first; the engine trusts its config.
    pub fn new(
        cfg: ReasonConfig,
        llm: Arc<dyn LlmClient>,
        graph: ExposureGraph,
        universe: Arc<AssetUniverse>,
        md: Arc<dyn MarketData>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        ReasoningEngine {
            council: Council::new(cfg.clone(), llm, clock.clone()),
            learner: crate::learning::MapLearner::new(cfg.learning.clone()),
            cfg,
            graph: std::sync::RwLock::new(Arc::new(graph.clone())),
            base_graph: graph,
            universe,
            md,
            clock,
            memo: Mutex::new(Memo::default()),
            memory: std::sync::RwLock::new(Arc::new(crate::knowledge::EpisodeMemory::default())),
        }
    }

    /// The map currently in use (with learned changes).
    pub fn current_graph(&self) -> Arc<ExposureGraph> {
        self.graph
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// The continuous map learner.
    pub fn learner(&self) -> &crate::learning::MapLearner {
        &self.learner
    }

    /// Learning pass: measure outcomes whose time has come, move link strengths (at most once a
    /// day), add well-supported new links and swap in the updated map. Returns the report.
    pub fn learn(&self) -> String {
        let now = self.clock.now();
        let finished = self.learner.resolve(now, self.md.as_ref());
        let stepped = self.learner.step(now);
        if stepped || finished > 0 {
            let updated = self.learner.apply(&self.base_graph);
            if let Ok(mut g) = self.graph.write() {
                *g = Arc::new(updated);
            }
        }
        if finished > 0 || stepped {
            tracing::info!(
                stories_checked = finished,
                links_updated = stepped,
                "map learning"
            );
        }
        self.learner.report(&self.base_graph, now)
    }

    /// Restore saved learning and apply it to the map right away.
    pub fn restore_learning(&self, state: crate::learning::LearnerState) {
        self.learner.restore(state);
        let updated = self.learner.apply(&self.base_graph);
        if let Ok(mut g) = self.graph.write() {
            *g = Arc::new(updated);
        }
    }

    /// Replace the episode memory (e.g. after the daily history refresh).
    pub fn set_memory(&self, memory: crate::knowledge::EpisodeMemory) {
        if let Ok(mut m) = self.memory.write() {
            *m = Arc::new(memory);
        }
    }

    /// Decide whether this update should be analysed and claim it (single-flight per event).
    fn admit(&self, update: &EventUpdate, now: Timestamp) -> bool {
        let ev = &update.event;
        let mut m = lock(&self.memo);
        let retention = Duration::hours(i64::from(self.cfg.memo_retention_hours));
        m.events.retain(|_, e| now - e.last_at <= retention);
        if m.in_flight.contains(&ev.id) {
            debug!(event = %ev.id, "analysis already in flight, skipping");
            return false;
        }
        let memo = m.events.get(&ev.id);
        let admit = match &update.change {
            EventChange::Corroborated => {
                let last = memo.map_or(0.0, |e| e.last_credibility);
                ev.credibility - last >= self.cfg.reanalysis_credibility_delta
            }
            EventChange::New | EventChange::StateChanged { .. } => {
                memo.is_none_or(|e| !e.analyzed.contains(&ev.state))
            }
        };
        if admit {
            m.in_flight.insert(ev.id);
        } else {
            debug!(event = %ev.id, state = ?ev.state, "update skipped (already analysed or credibility unchanged)");
        }
        admit
    }

    fn finish(&self, update: &EventUpdate, now: Timestamp, completed: bool) {
        let ev = &update.event;
        let mut m = lock(&self.memo);
        m.in_flight.remove(&ev.id);
        if completed {
            let memo = m.events.entry(ev.id).or_insert_with(|| EventMemo {
                analyzed: BTreeSet::new(),
                last_credibility: ev.credibility,
                last_at: now,
            });
            memo.analyzed.insert(ev.state);
            memo.last_credibility = ev.credibility;
            memo.last_at = now;
        }
    }

    fn candidates(&self, props: Vec<Propagation>) -> Vec<Propagation> {
        props
            .into_iter()
            .filter(|p| p.impact.abs() >= self.cfg.min_impact)
            .filter(|p| self.universe.get(&p.symbol).is_some_and(|a| a.tradeable))
            .take(self.cfg.max_candidates)
            .collect()
    }

    async fn run(&self, update: &EventUpdate, now: Timestamp) -> Result<Vec<Signal>, CouncilError> {
        let ev = &update.event;

        let graph = self.current_graph();

        // a. triage
        let (triage, triage_model) = self.council.triage(update, &graph).await?;
        if !triage.relevant || triage.seeds.is_empty() {
            debug!(event = %ev.id, relevant = triage.relevant, "triage: nothing to trade");
            return Ok(vec![]);
        }

        // Learning: remember what this story predicts for every asset, checked against prices
        // later (whether or not anything gets traded).
        self.learner.record(
            ev.id,
            &ev.title,
            now,
            &triage.seeds,
            &graph,
            self.md.as_ref(),
            &self.universe,
            self.cfg.max_depth,
            self.cfg.decay,
        );

        // b. propagate
        let props = graph.propagate(&triage.seeds, self.cfg.max_depth, self.cfg.decay);
        let candidates = self.candidates(props);
        if candidates.is_empty() {
            debug!(event = %ev.id, "no candidate above min_impact");
            return Ok(vec![]);
        }

        // Past episodes that moved the same map points, with what really happened afterwards.
        let symbols: Vec<String> = candidates.iter().map(|c| c.symbol.clone()).collect();
        let context = self
            .memory
            .read()
            .map(|m| m.prompt_block(&triage.seeds, &symbols, 3))
            .unwrap_or_default();

        // c. specialist
        let specialist = Specialist::for_catalyst(triage.catalyst);
        let (assessments, specialist_model) = self
            .council
            .specialist(specialist, update, &triage, &candidates, &context)
            .await?;
        let agreeing: Vec<_> = assessments.into_iter().filter(|a| a.agree).collect();
        if agreeing.is_empty() {
            debug!(event = %ev.id, "specialist agreed with no candidate");
            return Ok(vec![]);
        }
        let agreeing_syms: BTreeSet<&str> = agreeing.iter().map(|a| a.symbol.as_str()).collect();
        let reviewed: Vec<Propagation> = candidates
            .iter()
            .filter(|c| agreeing_syms.contains(c.symbol.as_str()))
            .cloned()
            .collect();

        // d. devil's advocate
        let (critique, devil_model) = self
            .council
            .critique(update, &triage, &reviewed, &agreeing, &context)
            .await?;

        let mut models: Vec<String> = Vec::new();
        for m in [triage_model, specialist_model, devil_model] {
            if !models.contains(&m) {
                models.push(m);
            }
        }
        let model = models.join(",");

        // e + f. priced-in and confidence
        let mut signals = Vec::new();
        for a in &agreeing {
            let Some(cand) = reviewed.iter().find(|c| c.symbol == a.symbol) else {
                continue;
            };
            let direction = cand.direction();
            let scale = (cand.impact.abs() / 0.5).min(1.0);
            let raw = (a.confidence * scale).clamp(0.0, 1.0);
            let (penalty, penalty_reason) = critique
                .penalties
                .get(&a.symbol)
                .cloned()
                .unwrap_or((0.0, String::new()));
            let after_penalty = (raw - penalty).clamp(0.0, 1.0);
            let priced = priced_in::check(&PricedInParams {
                md: self.md.as_ref(),
                symbol: &a.symbol,
                direction,
                expected_move: a.expected_move,
                first_seen: ev.first_seen,
                now,
                default_daily_vol: self.cfg.default_daily_vol,
                vol_lookback_days: self.cfg.vol_lookback_days,
            });
            let confidence = (after_penalty * (1.0 - priced.priced_in_fraction)).clamp(0.0, 1.0);
            if confidence < self.cfg.min_confidence {
                debug!(symbol = %a.symbol, confidence, "below min_confidence, no signal");
                continue;
            }
            let urgency = if a.horizon == TimeHorizon::Intraday
                && ev.state.at_least(EventState::Developing)
                && matches!(
                    triage.catalyst,
                    CatalystType::Geopolitical | CatalystType::Technology
                ) {
                Urgency::Urgent
            } else {
                Urgency::Normal
            };
            let notes = vec![
                AgentNote {
                    agent: "triage".into(),
                    stance: Stance::Neutral,
                    text: triage.summary.clone(),
                    confidence_delta: 0.0,
                },
                AgentNote {
                    agent: specialist.name().into(),
                    stance: Stance::Support,
                    text: a.rationale.clone(),
                    confidence_delta: 0.0,
                },
                AgentNote {
                    agent: "devils_advocate".into(),
                    stance: if penalty > 0.0 {
                        Stance::Oppose
                    } else {
                        Stance::Neutral
                    },
                    text: if penalty_reason.is_empty() {
                        critique.counter_argument.clone()
                    } else {
                        penalty_reason
                    },
                    confidence_delta: -(raw - after_penalty),
                },
                AgentNote {
                    agent: "priced_in".into(),
                    stance: if priced.priced_in_fraction > 0.0 {
                        Stance::Oppose
                    } else {
                        Stance::Neutral
                    },
                    text: format!(
                        "{:.0}% of the expected {:.1}% move already realised",
                        priced.priced_in_fraction * 100.0,
                        a.expected_move * 100.0
                    ),
                    confidence_delta: -(after_penalty - confidence),
                },
            ];
            signals.push(Signal {
                id: new_id(),
                event_id: ev.id,
                created_at: now,
                symbol: a.symbol.clone(),
                direction,
                confidence,
                expected_move: a.expected_move,
                event_state: ev.state,
                event_credibility: ev.credibility,
                independent_sources: ev.independent_sources,
                catalyst: triage.catalyst,
                horizon: a.horizon,
                urgency,
                reasoning: ReasoningTrace {
                    graph_paths: cand.paths.clone(),
                    notes,
                    counter_argument: Some(critique.counter_argument.clone()),
                    priced_in: Some(priced),
                    model: model.clone(),
                    raw_confidence: raw,
                },
            });
        }
        signals.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
        Ok(signals)
    }
}

#[async_trait]
impl Reasoner for ReasoningEngine {
    /// Analyse one verified event update.
    ///
    /// Returns `Ok(vec![])` (no trade) for debunked events, repeats, irrelevant events, invalid
    /// model output and exhausted budget. Returns `Err` only for backend failures, in which case
    /// the update is not marked analysed and may be retried by a later update.
    async fn analyze(&self, update: &EventUpdate) -> anyhow::Result<Vec<Signal>> {
        if update.event.state == EventState::Debunked {
            debug!(event = %update.event.id, "debunked event: left to the risk layer");
            return Ok(vec![]);
        }
        let now = self.clock.now();
        if !self.admit(update, now) {
            return Ok(vec![]);
        }
        let result = self.run(update, now).await;
        match result {
            Ok(signals) => {
                self.finish(update, now, true);
                info!(event = %update.event.id, signals = signals.len(), "reasoning complete");
                Ok(signals)
            }
            Err(CouncilError::Budget) => {
                self.finish(update, now, false);
                warn!(event = %update.event.id, "LLM budget exhausted: skipping event (fail closed)");
                Ok(vec![])
            }
            Err(CouncilError::Invalid(why)) => {
                self.finish(update, now, true);
                warn!(event = %update.event.id, %why, "invalid model output: no signal (fail closed)");
                Ok(vec![])
            }
            Err(CouncilError::Transport(e)) => {
                self.finish(update, now, false);
                Err(e.context("reasoning: LLM call failed"))
            }
        }
    }
}
