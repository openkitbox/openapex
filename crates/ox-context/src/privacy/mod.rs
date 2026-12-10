//! Sensitive information filtering primitives.
//!
//! Boundaries:
//! - `types`: shared data and policy semantics; no detection logic.
//! - `detect`: produces findings only; never carries plaintext outward.
//! - `allocate`: owns placeholder derivation and collision bookkeeping.
//! - `engine`: orchestration and rewriting only.
//!
//! Protocol parsing, config loading and network restoration live in other
//! crates; this module knows nothing about TOML or HTTP.

mod allocate;
mod detect;
mod engine;
mod types;

pub(crate) use detect::SECRET_PATTERNS;
pub use engine::Engine;
pub use types::{
    CustomRule, Decision, Finding, FindingKind, Inspection, PlaceholderStyle, Policy, Redaction,
    Redactions, Segment,
};

/// Errors that make the engine fail closed.
#[derive(Debug, thiserror::Error)]
pub enum PrivacyError {
    #[error("privacy policy rejected: {0}")]
    InvalidPolicy(String),
}
