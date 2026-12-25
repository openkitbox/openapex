//! Session lifecycle endpoints (Task 4).
//!
//! Ports `packages/server/src/handlers/session.ts` (`session.*`) and
//! `packages/server/src/handlers/message.ts` (`session.messages`).
//!
//! Every mutation is published through [`ox_core::event_bus::EventBus`]; the
//! projector — never these handlers — writes `session_v2` / `session_message`.
//! Reads go straight to SQLite. Response shapes follow
//! `packages/protocol/openapi.json` field-for-field (the TUI deserializes
//! strictly).
//!
//! Deliberate scope limits (documented inline at each site):
//! - `session.update` with an empty title triggers upstream title generation
//!   (a whole model-backed subsystem) — not implemented here.
//! - `session.fork` does not snapshot instruction state.
//! - `session.compact` skips upstream's `SessionRevert.commit` (no revert).

mod compaction;
mod control;
mod cursor;
mod environment;
mod fork_notice;
mod inbox;
mod lifecycle;
mod listing;
mod memory;
mod message;
mod prompting;
mod response;
mod revert;
mod session_row;
mod switch;
mod transfer;
mod user_shell;

pub(crate) use compaction::compact;
pub use compaction::{CompactionAdmitError, admit_and_dispatch_compaction};
pub(crate) use control::{
    background, command, generate, interrupt, move_session, permission_get, permission_list,
    permission_reply, synthetic, wait_idle,
};
pub(crate) use environment::set as set_environment;
pub use inbox::{AdmitError, admit_user_prompt};
pub(crate) use inbox::{inbox_cancel, inbox_list, inbox_update};
pub use lifecycle::{
    CreatedRootSession, ForkSessionError, RootSessionSpec, create_root_session,
    delete_session_tree, fork_session,
};
pub(crate) use lifecycle::{create, fork, get, remove, update};
pub(crate) use listing::list;
pub(crate) use memory::{memory_clear, memory_get, memory_set};
pub use message::load_message_with_overlays;
pub(crate) use message::{load_message_row, message_get, message_list};
pub(crate) use prompting::prompt;
pub(crate) use response::{invalid_request, message_not_found, session_not_found, unknown_error};
pub(crate) use revert::{clear as revert_clear, commit as revert_commit, stage as revert_stage};
pub(crate) use switch::{active, switch_agent, switch_model, view};
pub(crate) use transfer::{export, import};
pub(crate) use user_shell::shell;
