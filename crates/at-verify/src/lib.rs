//! Layer 2: semantic deduplication, source credibility and event state classification.
//!
//! See the crate README for the design. Entry point: [`VerificationEngine`], which implements
//! [`at_core::Verifier`] and is configured through [`VerifyConfig`].

pub mod cluster;
pub mod config;
pub mod credibility;
pub mod embed;
pub mod engine;
pub mod lexicon;
pub mod registry;
pub mod state;
pub mod text;

pub use config::{KindDefaults, SourceEntry, Tier, VerifyConfig};
pub use embed::{Embedder, HashingEmbedder, SparseVec};
pub use engine::{SourceWeight, VerificationEngine, WarmStart};
pub use lexicon::Concept;
