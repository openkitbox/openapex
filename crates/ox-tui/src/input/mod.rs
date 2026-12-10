//! Input: raw tty bytes -> semantic actions. Three responsibilities that
//! must not be confused: ESC disambiguation (30 ms), delivery-epoch
//! fencing (probe replies never leak into the composer), and double-tap
//! gestures (Esc x2, Ctrl-C x2). Pure logic; `app` owns the poll loop.

pub mod decoder;
pub mod gestures;

pub use decoder::{Action, Decoder};
pub use gestures::GestureState;

/// Terminal capability reply (CPR / DA1 / OSC 10-11 answers), recognised and
/// consumed so it can be routed to the resize probe or discarded — never
/// typed into the composer.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalReply {
    /// 1-indexed row reported, if any.
    pub row: Option<u16>,
    /// 1-indexed column reported, if any.
    pub col: Option<u16>,
}
