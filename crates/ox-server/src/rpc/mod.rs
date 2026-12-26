//! Local NDJSON JSON-RPC skeleton.
//!
//! Each submodule owns one boundary of the future protocol; T0 only establishes
//! the module layout and leaves the implementation to later tasks.

pub(crate) mod bridge;
pub(crate) mod frame;
pub(crate) mod methods;
pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod stream;
pub(crate) mod transport;
