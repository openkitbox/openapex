//! Server-side MCP Events integration: subscription lifecycle, untrusted event
//! publication and the HMAC-authenticated webhook receiver.
//!
//! Each composed server owns its own [`Registry`] inside [`crate::runtime::Runtime`],
//! matching the lifetime of the composition's MCP hubs. It owns only
//! cancellation tokens and task handles; all wire calls stay in `ox-mcp` and
//! every published payload is re-wrapped as untrusted here, so a server that
//! lies about its data cannot enter the local event bus as trusted text.
//!
//! Cursors live with the registry, not with a task: a reconnect or a reload
//! stops every task but keeps the last cursor the publisher acknowledged, so
//! the next delivery resumes at the same wire position.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, KeyInit, Mac};
use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, timeout};
use tokio_util::sync::CancellationToken;

use ox_core::event_bus::EventBus;
use ox_mcp::{
    EventMessage, EventsClient, PollPage, PollRequest, Status as McpStatus, StreamRequest,
    SubscribeRequest, SubscriptionState,
};

use super::AppState;
use super::compat::directory_of;

const EVENT_KIND: &str = "experimental.mcp.event";
const STATE_KIND: &str = "experimental.mcp.subscription.changed";
const SIGNATURE_HEADER: &str = "x-ox-mcp-signature";
const MAX_WEBHOOK_BODY: usize = 1024 * 1024;
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_SEEN_EVENTS: usize = 1024;

/// One wire subscription, identified by its server and event name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SubscriptionKey {
    server: String,
    name: String,
}

impl SubscriptionKey {
    pub(crate) fn new(server: &str, name: &str) -> Self {
        Self {
            server: server.to_owned(),
            name: name.to_owned(),
        }
    }

    fn server(&self) -> &str {
        &self.server
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// How the MCP server delivers one event type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Push,
    Poll,
    Webhook,
}

impl Delivery {
    fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Poll => "poll",
            Self::Webhook => "webhook",
        }
    }
}

/// A subscription the registry should own until the next reload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    key: SubscriptionKey,
    delivery: Delivery,
    cursor: Option<String>,
}

impl Plan {
    pub(crate) fn new(server: &str, name: &str, delivery: Delivery, cursor: Option<&str>) -> Self {
        Self {
            key: SubscriptionKey::new(server, name),
            delivery,
            cursor: cursor.map(str::to_owned),
        }
    }
}

#[derive(Default)]
struct CursorState {
    cursor: Option<String>,
    seen: VecDeque<String>,
    seen_set: HashSet<String>,
}

struct Entry {
    id: u64,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct RegistryState {
    sealed: bool,
    entries: BTreeMap<SubscriptionKey, Entry>,
}

/// Removes a subscription entry on task exit if it still refers to the same
/// task generation, so early exits (wire errors, stream end) never leave stale
/// keys behind and never evict a newer replacement entry.
struct EntryGuard {
    registry: Arc<Registry>,
    key: SubscriptionKey,
    id: u64,
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        self.registry.remove_if_matching(&self.key, self.id);
    }
}

/// Lifecycle and replay state of every MCP event subscription for one
/// composition.
#[derive(Default)]
pub(crate) struct Registry {
    /// Serializes `restart`, `create_webhook`, and `seal_and_stop_all` so
    /// concurrent reloads or late webhook requests cannot race shutdown.
    coord: tokio::sync::Mutex<()>,
    state: Mutex<RegistryState>,
    cursors: Mutex<BTreeMap<SubscriptionKey, CursorState>>,
    next_id: AtomicU64,
}

impl Registry {
    fn state_lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn cursor_map(&self) -> std::sync::MutexGuard<'_, BTreeMap<SubscriptionKey, CursorState>> {
        self.cursors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn is_sealed(&self) -> bool {
        self.state_lock().sealed
    }

    pub(crate) fn len(&self) -> usize {
        self.state_lock().entries.len()
    }

    pub(crate) fn contains(&self, key: &SubscriptionKey) -> bool {
        self.state_lock().entries.contains_key(key)
    }

    pub(crate) fn cursor(&self, key: &SubscriptionKey) -> Option<String> {
        self.cursor_map()
            .get(key)
            .and_then(|state| state.cursor.clone())
    }

    fn set_cursor(&self, key: &SubscriptionKey, cursor: &str) {
        if cursor.is_empty() {
            return;
        }
        let mut cursors = self.cursor_map();
        cursors.entry(key.clone()).or_default().cursor = Some(cursor.to_owned());
    }

    fn seen(&self, key: &SubscriptionKey, event_id: &str) -> bool {
        self.cursor_map()
            .get(key)
            .is_some_and(|state| state.seen_set.contains(event_id))
    }

    fn remember(&self, key: &SubscriptionKey, event_id: &str, cursor: Option<&str>) {
        let mut cursors = self.cursor_map();
        let state = cursors.entry(key.clone()).or_default();
        if !state.seen_set.contains(event_id) {
            if state.seen.len() == MAX_SEEN_EVENTS
                && let Some(oldest) = state.seen.pop_front()
            {
                state.seen_set.remove(&oldest);
            }
            state.seen.push_back(event_id.to_owned());
            state.seen_set.insert(event_id.to_owned());
        }
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            state.cursor = Some(cursor.to_owned());
        }
    }

    fn remove_if_matching(&self, key: &SubscriptionKey, id: u64) {
        let mut state = self.state_lock();
        if state.entries.get(key).is_some_and(|entry| entry.id == id) {
            state.entries.remove(key);
        }
    }

    /// Replace one subscription under the coordination lock: cancel and await
    /// any existing task for `key`, then spawn and insert the replacement
    /// unless the registry has been sealed.
    async fn replace_entry_locked(
        &self,
        key: SubscriptionKey,
        launch: impl FnOnce(u64, CancellationToken) -> JoinHandle<()>,
    ) {
        let previous = self.state_lock().entries.remove(&key);
        if let Some(previous) = previous {
            stop_entry(&key, previous).await;
        }
        let mut state = self.state_lock();
        if state.sealed {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let task = launch(id, cancel.clone());
        state.entries.insert(key, Entry { id, cancel, task });
    }

    /// Cancel and join every currently tracked task while holding `self.coord`.
    async fn stop_all_locked(&self) {
        let entries = mem::take(&mut self.state_lock().entries);
        for (key, entry) in entries {
            stop_entry(&key, entry).await;
        }
    }

    /// Seal the registry so no concurrent or late `restart` / `create_webhook`
    /// can spawn new tasks, then cancel and join every running subscription
    /// task. A task that ignores its token is aborted.
    pub(crate) async fn seal_and_stop_all(&self) {
        let _guard = self.coord.lock().await;
        let entries = {
            let mut state = self.state_lock();
            state.sealed = true;
            mem::take(&mut state.entries)
        };
        for (key, entry) in entries {
            stop_entry(&key, entry).await;
        }
    }

    /// Publish one wire event and only then acknowledge its cursor. Returns
    /// whether the event was new; duplicates are silently dropped.
    pub(crate) fn publish(
        &self,
        bus: &EventBus,
        key: &SubscriptionKey,
        message: EventMessage,
        directory: Option<&str>,
    ) -> Result<bool> {
        let EventMessage::Event {
            event_id,
            name,
            timestamp,
            data,
            cursor,
            ..
        } = message
        else {
            return Ok(false);
        };
        if self.seen(key, &event_id) {
            return Ok(false);
        }
        let mut event_data = data.data;
        escape_line_separators(&mut event_data);
        // The marker is set here, not copied from the wire: no server can
        // promote its own payload into trusted local text. Both maps take
        // ownership of their values, so no payload subtree is re-serialized.
        let mut untrusted_data = Map::with_capacity(2);
        untrusted_data.insert("untrusted".to_owned(), Value::Bool(true));
        untrusted_data.insert("data".to_owned(), event_data);
        let mut payload = Map::with_capacity(5);
        payload.insert("server".to_owned(), Value::String(key.server.clone()));
        payload.insert("name".to_owned(), Value::String(name));
        payload.insert("eventId".to_owned(), Value::String(event_id.clone()));
        payload.insert("timestamp".to_owned(), Value::String(timestamp));
        payload.insert("data".to_owned(), Value::Object(untrusted_data));
        bus.broadcast_ephemeral(EVENT_KIND, Value::Object(payload), directory);
        self.remember(key, &event_id, cursor.as_deref());
        Ok(true)
    }

    /// Apply one poll page. The page cursor moves only after all its events
    /// were published; individual event cursors move inside [`Self::publish`].
    pub(crate) fn apply_poll(
        &self,
        bus: &EventBus,
        key: &SubscriptionKey,
        page: PollPage,
        directory: Option<&str>,
    ) -> Result<()> {
        for message in page.events {
            self.publish(bus, key, message, directory)?;
        }
        if let Some(cursor) = page.next_cursor {
            self.set_cursor(key, &cursor);
        }
        Ok(())
    }
}

async fn stop_entry(key: &SubscriptionKey, entry: Entry) {
    entry.cancel.cancel();
    let mut task = entry.task;
    if timeout(STOP_TIMEOUT, &mut task).await.is_err() {
        tracing::warn!(
            server = key.server,
            name = key.name,
            "MCP event task did not stop; aborting"
        );
        task.abort();
        let _ = task.await;
    }
}

/// Replace all subscriptions from the current config and hub. Per-server
/// failures are logged and skipped: one broken MCP server must not undo a
/// reload or stop the other subscriptions.
pub(crate) async fn restart(state: &AppState) -> Result<()> {
    let registry = Arc::clone(state.runtime.mcp_events());
    let _guard = registry.coord.lock().await;
    registry.stop_all_locked().await;
    if registry.is_sealed() || state.is_closing() {
        return Ok(());
    }
    let services = state.services();
    let config = &services.config.mcp;
    if !config.events.enabled {
        tracing::debug!(
            enabled = config.events.enabled,
            "MCP events have no subscriptions"
        );
        return Ok(());
    }

    let stop = state.runtime.stop();
    let mut plans = Vec::new();
    let mut sources = BTreeMap::new();
    for server in services.mcp.servers() {
        if !matches!(server.status, McpStatus::Connected) {
            continue;
        }
        let Some(client) = services.mcp.events(&server.name) else {
            continue;
        };
        let types = tokio::select! {
            () = stop.cancelled() => return Ok(()),
            result = client.list() => match result {
                Ok(types) => types,
                Err(error) => {
                    tracing::warn!(server = server.name, %error, "MCP events/list failed");
                    continue;
                }
            },
        };
        for kind in types {
            let delivery = choose_delivery(
                &kind.delivery,
                &config.events.webhook,
                &server.name,
                &kind.name,
            );
            let Some(delivery) = delivery else {
                continue;
            };
            let key = SubscriptionKey::new(&server.name, &kind.name);
            let plan = Plan::new(
                &server.name,
                &kind.name,
                delivery,
                registry.cursor(&key).as_deref(),
            );
            sources.insert(key, client.clone());
            plans.push(plan);
        }
    }

    if registry.is_sealed() || state.is_closing() {
        return Ok(());
    }

    let bus = state.bus.clone();
    let directory = state.directory.to_string_lossy().into_owned();
    let period = Duration::from_millis(config.events.poll_interval);
    let webhook_config = config.events.webhook.clone();
    for plan in plans {
        let key = plan.key;
        let Some(client) = sources.get(&key).cloned() else {
            continue;
        };
        match plan.delivery {
            Delivery::Push => {
                let task_registry = Arc::clone(&registry);
                let task_key = key.clone();
                let cursor = plan.cursor;
                let bus = bus.clone();
                let directory = directory.clone();
                registry
                    .replace_entry_locked(key, move |id, cancel| {
                        spawn_push(PushTask {
                            registry: task_registry,
                            id,
                            client,
                            key: task_key,
                            cursor,
                            bus,
                            directory,
                            cancel,
                        })
                    })
                    .await;
            }
            Delivery::Poll => {
                let task_registry = Arc::clone(&registry);
                let task_key = key.clone();
                let bus = bus.clone();
                let directory = directory.clone();
                registry
                    .replace_entry_locked(key, move |id, cancel| {
                        spawn_poll(PollTask {
                            registry: task_registry,
                            id,
                            client,
                            key: task_key,
                            bus,
                            directory,
                            period,
                            cancel,
                        })
                    })
                    .await;
            }
            Delivery::Webhook => match webhook_config.callback_url(key.server(), key.name()) {
                Ok(url) => {
                    let task_registry = Arc::clone(&registry);
                    let task_key = key.clone();
                    let bus = bus.clone();
                    let directory = directory.clone();
                    registry
                        .replace_entry_locked(key, move |id, cancel| {
                            spawn_webhook(WebhookTask {
                                registry: task_registry,
                                id,
                                client,
                                key: task_key,
                                url,
                                bus,
                                directory,
                                cancel,
                            })
                        })
                        .await;
                }
                Err(error) => {
                    tracing::warn!(%error, server = key.server, "webhook subscription skipped");
                }
            },
        }
    }
    tracing::info!(
        subscriptions = registry.len(),
        "MCP event subscriptions rebuilt"
    );
    Ok(())
}

fn choose_delivery(
    offered: &[String],
    webhook_config: &ox_core::config::McpWebhookConfig,
    server: &str,
    name: &str,
) -> Option<Delivery> {
    let offers = |delivery: &str| offered.iter().any(|offered| offered == delivery);
    if offers("push") {
        Some(Delivery::Push)
    } else if offers("poll") {
        Some(Delivery::Poll)
    } else if offers("webhook") && webhook_config.callback_url(server, name).is_ok() {
        Some(Delivery::Webhook)
    } else {
        None
    }
}

fn publish_state(
    registry: &Registry,
    bus: &EventBus,
    key: &SubscriptionKey,
    delivery: Delivery,
    status: &str,
    directory: Option<&str>,
) {
    bus.broadcast_ephemeral(
        STATE_KIND,
        json!({
            "server": key.server,
            "name": key.name,
            "delivery": delivery.as_str(),
            "status": status,
            "cursor": registry.cursor(key),
        }),
        directory,
    );
}

struct PushTask {
    registry: Arc<Registry>,
    id: u64,
    client: EventsClient,
    key: SubscriptionKey,
    cursor: Option<String>,
    bus: EventBus,
    directory: String,
    cancel: CancellationToken,
}

fn spawn_push(task: PushTask) -> JoinHandle<()> {
    let PushTask {
        registry,
        id,
        client,
        key,
        cursor,
        bus,
        directory,
        cancel,
    } = task;
    tokio::spawn(async move {
        let _entry_guard = EntryGuard {
            registry: Arc::clone(&registry),
            key: key.clone(),
            id,
        };
        let mut stream = match client
            .stream(StreamRequest {
                name: key.name(),
                cursor: cursor.as_deref(),
                arguments: None,
            })
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(server = key.server(), name = key.name(), %error, "events/stream refused");
                publish_state(
                    &registry,
                    &bus,
                    &key,
                    Delivery::Push,
                    "failed",
                    Some(&directory),
                );
                return;
            }
        };
        let mut states = stream.state();
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Push,
            "active",
            Some(&directory),
        );
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                state = states.recv() => {
                    if let Ok(SubscriptionState::Terminated { .. }) = state {
                        publish_state(&registry, &bus, &key, Delivery::Push, "terminated", Some(&directory));
                        break;
                    }
                }
                message = stream.recv() => {
                    let Some(message) = message else { break; };
                    let cursor = match &message {
                        EventMessage::Event { cursor, .. } => cursor.clone(),
                        _ => None,
                    };
                    match registry.publish(&bus, &key, message, Some(&directory)) {
                        Ok(true) => {
                            if let Some(cursor) = cursor {
                                stream.ack(&cursor);
                            }
                        }
                        Ok(false) => {}
                        Err(error) => tracing::warn!(%error, "MCP event publish failed"),
                    }
                }
            }
        }
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Push,
            "stopped",
            Some(&directory),
        );
    })
}

struct PollTask {
    registry: Arc<Registry>,
    id: u64,
    client: EventsClient,
    key: SubscriptionKey,
    bus: EventBus,
    directory: String,
    period: Duration,
    cancel: CancellationToken,
}

fn spawn_poll(task: PollTask) -> JoinHandle<()> {
    let PollTask {
        registry,
        id,
        client,
        key,
        bus,
        directory,
        period,
        cancel,
    } = task;
    tokio::spawn(async move {
        let _entry_guard = EntryGuard {
            registry: Arc::clone(&registry),
            key: key.clone(),
            id,
        };
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Poll,
            "active",
            Some(&directory),
        );
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let cursor = registry.cursor(&key);
                    match client.poll(PollRequest {
                        name: key.name(),
                        cursor: cursor.as_deref(),
                        limit: None,
                    }).await {
                        Ok(page) => {
                            if let Err(error) = registry.apply_poll(&bus, &key, page, Some(&directory)) {
                                tracing::warn!(%error, "MCP poll page publish failed");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(server = key.server(), %error, "events/poll failed");
                            publish_state(&registry, &bus, &key, Delivery::Poll, "failed", Some(&directory));
                        }
                    }
                }
            }
        }
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Poll,
            "stopped",
            Some(&directory),
        );
    })
}

struct WebhookTask {
    registry: Arc<Registry>,
    id: u64,
    client: EventsClient,
    key: SubscriptionKey,
    url: String,
    bus: EventBus,
    directory: String,
    cancel: CancellationToken,
}

fn spawn_webhook(task: WebhookTask) -> JoinHandle<()> {
    let WebhookTask {
        registry,
        id,
        client,
        key,
        url,
        bus,
        directory,
        cancel,
    } = task;
    tokio::spawn(async move {
        let _entry_guard = EntryGuard {
            registry: Arc::clone(&registry),
            key: key.clone(),
            id,
        };
        let cursor = registry.cursor(&key);
        let subscription = match client
            .subscribe_webhook(SubscribeRequest {
                name: key.name(),
                webhook_url: &url,
                cursor: cursor.as_deref(),
            })
            .await
        {
            Ok(subscription) => subscription,
            Err(error) => {
                tracing::warn!(server = key.server(), %error, "events/subscribe failed");
                publish_state(
                    &registry,
                    &bus,
                    &key,
                    Delivery::Webhook,
                    "failed",
                    Some(&directory),
                );
                return;
            }
        };
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Webhook,
            "active",
            Some(&directory),
        );
        cancel.cancelled().await;
        if timeout(UNSUBSCRIBE_TIMEOUT, client.unsubscribe(&subscription))
            .await
            .is_err()
        {
            tracing::warn!(server = key.server(), "MCP webhook unsubscribe timed out");
        }
        publish_state(
            &registry,
            &bus,
            &key,
            Delivery::Webhook,
            "stopped",
            Some(&directory),
        );
    })
}

/// Create one webhook subscription from an HTTP request. Missing public URL
/// or secret is refused here, before any wire call is sent.
pub(crate) async fn create_webhook(state: &AppState, server: &str, name: &str) -> Result<()> {
    let registry = Arc::clone(state.runtime.mcp_events());
    let _guard = registry.coord.lock().await;
    ensure!(
        !state.is_closing() && !registry.is_sealed(),
        "MCP events registry is shutting down"
    );
    let services = state.services();
    let config = &services.config.mcp;
    ensure!(config.events.enabled, "MCP events are disabled");
    let url = config.events.webhook.callback_url(server, name)?;
    let client = services
        .mcp
        .events(server)
        .ok_or_else(|| anyhow::anyhow!("MCP server {server} has no events extension"))?;
    let stop = state.runtime.stop();
    let types = tokio::select! {
        () = stop.cancelled() => bail!("MCP events registry is shutting down"),
        result = client.list() => result?,
    };
    ensure!(
        types
            .iter()
            .any(|kind| kind.name == name
                && kind.delivery.iter().any(|delivery| delivery == "webhook")),
        "event {name} does not support webhook delivery"
    );
    ensure!(
        !state.is_closing() && !registry.is_sealed(),
        "MCP events registry is shutting down"
    );
    let key = SubscriptionKey::new(server, name);
    let task_registry = Arc::clone(&registry);
    let task_key = key.clone();
    let bus = state.bus.clone();
    let directory = state.directory.to_string_lossy().into_owned();
    registry
        .replace_entry_locked(key, move |id, cancel| {
            spawn_webhook(WebhookTask {
                registry: task_registry,
                id,
                client,
                key: task_key,
                url,
                bus,
                directory,
                cancel,
            })
        })
        .await;
    Ok(())
}

fn escape_line_separators(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.contains('\u{2028}') || text.contains('\u{2029}') {
                let mut escaped = String::with_capacity(text.len());
                for character in text.chars() {
                    match character {
                        '\u{2028}' => escaped.push_str("\\u2028"),
                        '\u{2029}' => escaped.push_str("\\u2029"),
                        other => escaped.push(other),
                    }
                }
                *text = escaped;
            }
        }
        Value::Array(items) => {
            for item in items {
                escape_line_separators(item);
            }
        }
        Value::Object(items) => {
            for item in items.values_mut() {
                escape_line_separators(item);
            }
        }
        _ => {}
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    ensure!(
        !hex.is_empty() && hex.len().is_multiple_of(2),
        "invalid hex signature"
    );
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let high = hex_digit(pair[0]).context("invalid hex signature")?;
        let low = hex_digit(pair[1]).context("invalid hex signature")?;
        bytes.push(high << 4 | low);
    }
    Ok(bytes)
}

fn verify_signature(secret: &str, header: &str, body: &[u8]) -> bool {
    let Some(hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = decode_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn required_field<'a>(object: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    object
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("webhook payload has no {name}"))
}

fn parse_webhook(mut payload: Value) -> Result<EventMessage> {
    let Some(object) = payload.as_object_mut() else {
        bail!("webhook payload must be an object");
    };
    let event_id = required_field(object, "eventId")?.to_owned();
    let name = required_field(object, "name")?.to_owned();
    let timestamp = required_field(object, "timestamp")?.to_owned();
    let data = object.remove("data").unwrap_or(Value::Null);
    let cursor = object
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned);
    Ok(EventMessage::Event {
        event_id,
        name,
        timestamp,
        data: ox_mcp::UntrustedData {
            untrusted: true,
            data,
        },
        cursor,
    })
}

/// Verify and publish one webhook body into the event bus.
pub(crate) fn handle_webhook_payload(
    registry: &Registry,
    bus: &EventBus,
    key: &SubscriptionKey,
    secret: &str,
    header: &str,
    body: &[u8],
    directory: Option<&str>,
) -> Result<()> {
    ensure!(
        verify_signature(secret, header, body),
        "invalid webhook signature"
    );
    let payload: Value = serde_json::from_slice(body).context("invalid webhook payload")?;
    registry.publish(bus, key, parse_webhook(payload)?, directory)?;
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
struct SubscribeBody {
    server: Option<String>,
    name: Option<String>,
}

fn client_error(res: &mut Response, status: StatusCode, tag: &str, message: &str) {
    res.status_code(status);
    res.render(Json(json!({ "_tag": tag, "message": message })));
}

/// `POST /api/experimental/mcp/events` — only webhook delivery is created
/// explicitly; push and poll follow the server's advertised catalog.
#[handler]
pub(crate) async fn subscribe(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    if !state.services().config.mcp.events.enabled {
        client_error(
            res,
            StatusCode::NOT_FOUND,
            "McpEventsDisabledError",
            "MCP events are disabled",
        );
        return;
    }
    let bytes = match req.payload_with_max_size(MAX_WEBHOOK_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            client_error(
                res,
                StatusCode::BAD_REQUEST,
                "InvalidRequestError",
                "Invalid request body",
            );
            return;
        }
    };
    let Ok(body) = serde_json::from_slice::<SubscribeBody>(bytes) else {
        client_error(
            res,
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "Invalid request body",
        );
        return;
    };
    let (Some(server), Some(name)) = (body.server, body.name) else {
        client_error(
            res,
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "server and name are required",
        );
        return;
    };
    match create_webhook(state, &server, &name).await {
        Ok(()) => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(error) => {
            tracing::warn!(%error, %server, %name, "webhook subscription refused");
            client_error(
                res,
                StatusCode::BAD_REQUEST,
                "McpWebhookSubscriptionError",
                &error.to_string(),
            );
        }
    }
}

/// `POST /api/experimental/mcp/events/webhook?server=...&name=...` — HMAC-
/// authenticated callback from an MCP server. The raw bytes are signed; JSON
/// is parsed only after the tag verifies.
#[handler]
pub(crate) async fn webhook(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    let directory = directory_of(req);
    let secret = state.services().config.mcp.events.webhook.secret.clone();
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        client_error(
            res,
            StatusCode::BAD_REQUEST,
            "McpWebhookSecretError",
            "webhook secret is not configured",
        );
        return;
    };
    let (Some(server), Some(name)) = (req.query::<String>("server"), req.query::<String>("name"))
    else {
        client_error(
            res,
            StatusCode::BAD_REQUEST,
            "InvalidRequestError",
            "server and name are required",
        );
        return;
    };
    let key = SubscriptionKey::new(&server, &name);
    let registry = state.runtime.mcp_events();
    if !registry.contains(&key) {
        client_error(
            res,
            StatusCode::NOT_FOUND,
            "McpSubscriptionNotFoundError",
            "no such webhook subscription",
        );
        return;
    }
    let signature = req
        .headers()
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = match req.payload_with_max_size(MAX_WEBHOOK_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            client_error(
                res,
                StatusCode::BAD_REQUEST,
                "InvalidRequestError",
                "Invalid request body",
            );
            return;
        }
    };
    match handle_webhook_payload(
        registry,
        &state.bus,
        &key,
        &secret,
        &signature,
        bytes,
        Some(&directory),
    ) {
        Ok(()) => {
            res.status_code(StatusCode::NO_CONTENT);
        }
        Err(error) => {
            tracing::warn!(%error, %server, %name, "MCP webhook rejected");
            client_error(
                res,
                StatusCode::BAD_REQUEST,
                "McpWebhookRejectedError",
                &error.to_string(),
            );
        }
    }
}
