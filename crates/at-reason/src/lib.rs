//! Layer 3: exposure graph, LLM agent council and quantitative priced-in check.
//!
//! [`ReasoningEngine`] implements [`at_core::Reasoner`]: for each verified [`at_core::EventUpdate`]
//! it triages the event (fast model), propagates the resulting seeds through the curated
//! [`ExposureGraph`] to candidate assets, has a specialist and a devil's advocate (deep model)
//! review them, discounts what the market already moved, and emits [`at_core::Signal`]s.
//!
//! Safety properties: model output is validated against closed vocabularies and fails closed;
//! assets outside the graph-propagated candidates can never become signals; every stage is
//! deterministic given the injected clock, market data and LLM responses.

pub mod config;
pub mod council;
pub mod engine;
pub mod graph;
pub mod knowledge;
pub mod learning;
pub mod llm;
pub mod priced_in;
pub mod prompts;

pub use config::{LlmConfig, LlmProvider, ReasonConfig};
pub use council::{Assessment, CallBudget, Council, CouncilError, Critique, TriageResult};
pub use engine::ReasoningEngine;
pub use graph::{Edge, ExposureGraph, Move, Node, NodeKind, Propagation, Seed};
pub use llm::{
    build_llm, AnthropicClient, LlmClient, LlmRequest, LlmResponse, LlmTier, OllamaClient,
    RuleBasedLlm, ScriptedLlm,
};
