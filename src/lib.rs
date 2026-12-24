//! One import path for the whole workspace: `ox::runner`, `ox::api`, …
//!
//! The implementation lives in the member crates (`ox-core`, `ox-tools`,
//! `ox-engine`, `ox-server`, …); this façade exists so integration tests and
//! the binary can keep naming the assembled system the way they always have.

pub use ox_acp as acp;
pub use ox_alma as alma;
pub use ox_core::{USER_AGENT, config, event_bus, projector};
pub use ox_db as db;
pub use ox_engine::{mctx, prompt, runner};
pub use ox_llm as llm;
pub use ox_llm::chat_completions;
pub use ox_llm::model_catalog;
pub use ox_mcp as mcp;
pub use ox_schema as schema;
pub use ox_schema::{id, slug};
pub use ox_server::{
    CompanionFinish, CompanionStarter, ServeOptions, api, build_router, build_state,
    build_state_on_with_bus, build_state_with, build_state_with_home, compose,
    compose_with_service_password, run, run_service, run_service_with_companion, run_with,
    run_with_companion, serve_on,
};
pub use ox_tools as tool;
