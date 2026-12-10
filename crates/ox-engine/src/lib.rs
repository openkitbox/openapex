//! The engine: per-session actor runner, magic-context (mctx), the system
//! prompt. The chat transport lives in `ox-llm`.
//!
//! Kept as one crate on purpose: runner ↔ mctx share the session/transcript
//! model so tightly that splitting them would buy a crate boundary and pay
//! for it with a cycle.

mod completion;
pub mod mctx;
pub mod permission;
pub mod prompt;
pub mod runner;
pub mod snapshot;
