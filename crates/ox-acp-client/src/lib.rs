//! ACP (Agent Client Protocol) client runtime for ox.
//!
//! Lets ox act as an **ACP Client** driving external stateful ACP agents
//! (such as `agy acp --stdio`) configured under `[providers.<name>]` with
//! `protocol = "acp"`.
//!
//! This crate is intentionally separate from `ox-acp` (which exposes ox *as*
//! an ACP server on top of `ox-server`), keeping the workspace dependency graph
//! strictly acyclic:
//! `ox-acp-client` -> `ox-llm` / `ox-schema`, consumed by `ox-engine` and `ox-server`.

pub(crate) mod codex;
pub mod connection;
pub mod hub;

pub use agent_client_protocol::v1::schema;
pub use connection::{
  AcpConnection, AcpError, DiscoveredConfig, PermissionFuture, PermissionHandler, PromptTurnResponse, SessionSetupResponse,
  UpdateSubscription, discover_from_config_options, discover_from_session_options, select_by_kind,
};
pub use hub::{AcpHub, TurnLease};
