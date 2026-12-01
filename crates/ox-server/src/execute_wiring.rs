//! Composition of the nested-tool host used by `execute`.
//!
//! `ox-engine` owns permission checks and tool execution; `ox-server` owns the
//! live event bus and the in-memory overlay for running tool parts. This module
//! is the only place those halves meet: the engine host is never given a bus,
//! and the tool never sees the gate.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ox_core::event_bus::EventBus;
use ox_schema::event::SessionEventData;
use ox_schema::support::Record;
use ox_tools::contract::{ExecuteHost, NestedCallContext, ToolRegistry};
use ox_tools::live_tool_metadata::LiveToolMetadata;

/// The registry's host: permission decisions delegate to `nested`, progress
/// goes to the process-wide bus and live-metadata overlay.
pub(crate) struct ExecuteWiring {
    nested: Arc<dyn ExecuteHost>,
    bus: EventBus,
    live: Arc<LiveToolMetadata>,
    handle: tokio::runtime::Handle,
}

impl ExecuteWiring {
    fn new(
        nested: Arc<dyn ExecuteHost>,
        bus: EventBus,
        live: Arc<LiveToolMetadata>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            nested,
            bus,
            live,
            handle,
        }
    }
}

/// Replace the engine-only host (installed by `Runner::new`) with the composite
/// one, after the runner exists. The shared slot means derived registries used
/// by later service generations inherit this host too.
pub(crate) fn install(tools: &ToolRegistry, nested: Arc<dyn ExecuteHost>, bus: EventBus) {
    let live = Arc::clone(&tools.live_tool_metadata);
    let host = Arc::new(ExecuteWiring::new(
        nested,
        bus,
        live,
        tokio::runtime::Handle::current(),
    ));
    tools.set_execute_host(host);
}

impl ExecuteHost for ExecuteWiring {
    fn run_nested<'a>(
        &'a self,
        ctx: NestedCallContext<'a>,
        path: &'a str,
        input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        // One authority: never re-implement or loosen the runner's gate here.
        self.nested.run_nested(ctx, path, input)
    }

    fn publish_progress(
        &self,
        session_id: &str,
        assistant_message_id: &str,
        call_id: &str,
        metadata: serde_json::Value,
    ) {
        let record = match serde_json::from_value::<Record>(metadata) {
            Ok(record) => {
                self.live
                    .record(assistant_message_id, call_id, record.clone());
                Some(record)
            }
            Err(error) => {
                tracing::warn!(%error, call_id, "execute progress metadata is not an object; skipping live overlay");
                None
            }
        };
        let progress = SessionEventData::ToolProgress {
            session_id: session_id.to_owned(),
            assistant_message_id: assistant_message_id.to_owned(),
            id: call_id.to_owned(),
            metadata: record.unwrap_or_default(),
        };
        let bus = self.bus.clone();
        // Called from the QuickJS spawn_blocking thread: block_on enters the
        // runtime context and drives this future on that thread, so no Tokio
        // worker is blocked and the QuickJS VM is not re-entered.
        if let Err(error) = self.handle.block_on(bus.publish(progress)) {
            tracing::warn!(%error, call_id, "execute progress failed to publish");
        }
    }
}
