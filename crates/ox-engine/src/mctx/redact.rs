//! Secret redaction for text that is about to become a project memory.
//!
//! The memory store functions call it on every write, so no caller can skip
//! it; the dedup paths that compare a candidate against stored rows
//! ([`crate::mctx::promotion`], the dreamer's retrospective) apply it first
//! too, because what they compare against is already redacted. Rows already
//! in the database are not backfilled: text stored before this module existed
//! keeps whatever it contained, and read, render and search paths never
//! redact.

pub(crate) use ox_context::redact::redact_secrets;
