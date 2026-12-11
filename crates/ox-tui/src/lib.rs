//! ox-tui — fullscreen terminal client for ox's local JSON-RPC, built on nsh.
//!
//! Module boundaries (dependencies point one way):
//! - `transport`: NDJSON JSON-RPC over the local Unix socket; no display knowledge.
//! - `host`: owns the RPC session and bridges server frames into nsh signals.
//! - `components`: the fullscreen app definition, rendered by nsh's terminal backend.
//!
//! `bin/ox-tui` owns the terminal lifecycle and event loop; it depends on all
//! three but none of them know about the terminal.

pub mod components;
pub mod host;
pub mod transport;
