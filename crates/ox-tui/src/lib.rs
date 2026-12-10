//! ox-tui — fx-style inline/scrollback client for ox's local JSON-RPC.
//!
//! Default rendering is inline: conversation scrolls into the terminal's real
//! scrollback instead of painting an alternate screen. There is a shadow
//! terminal (`vt`) that is the single source of truth for what is on screen;
//! `frame` owns the bottom band layout and `app` is the only module that
//! wires transport, model, input and the tty together. `term` owns the exact
//! emitted mode/OSC bytes (status reporting, resume hints, and the few modal
//! surfaces that need the alternate screen).
//!
//! Module boundaries (dependencies point one way):
//! - `transport`: NDJSON JSON-RPC over the local Unix socket; no display knowledge.
//! - `vt`: shadow grid, ANSI byte parsing, cell diff, owed-bytes queue.
//! - `model`: transcript entries, streaming append, publication floor.
//! - `paint`: raw bytes -> `PaintEvent` (markdown, tool groups).
//! - `frame`: geometry fixed point, footer band, resize state machine.
//! - `input`: key bytes -> actions (ESC disambiguation, paste, epochs).
//! - `ui`: picker / approval / question presentation and readiness logic.
//! - `app`: event loop and the only mutable session state holder.
//! - `term`: emitted bytes, OSC 7501/7577, alternate-screen ownership.
//!
//! Cross-module contracts live in [`contracts`].

pub mod app;
pub mod contracts;
pub mod frame;
pub mod input;
pub mod model;
pub mod paint;
pub mod term;
pub mod transport;
pub mod ui;
pub mod vt;
