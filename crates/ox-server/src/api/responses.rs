//! Webhook ingress for the Responses protocol.
//!
//! Verification is fail-closed: a missing secret, missing header, skewed
//! timestamp or bad signature yields 401 and produces no event. Verified
//! events are de-duplicated by `webhook-id` and broadcast as ephemeral bus
//! events; this handler never mutates a session or runs provider work on the
//! HTTP thread.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use ox_llm::responses::webhook::{WebhookDedup, WebhookError, WebhookHeaders, verify_webhook_at};
use salvo::http::StatusCode;
use salvo::prelude::*;
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// Ephemeral bus event emitted for an accepted webhook.
pub(crate) const EVENT_KIND: &str = "response.webhook.received";
/// Upper bound on an inbound webhook body.
const MAX_WEBHOOK_BODY: usize = 256 * 1024;

type HmacSha256 = Hmac<Sha256>;

static DEDUP: OnceLock<WebhookDedup> = OnceLock::new();

fn client_error(res: &mut Response, status: StatusCode, tag: &str, message: &str) {
    res.status_code(status);
    res.render(Json(json!({ "_tag": tag, "message": message })));
}

/// Decode the offered signatures. An unparseable entry is ignored: another
/// candidate may still be valid, and an all-invalid set fails verification.
fn decode_signatures(header: &str) -> Vec<Vec<u8>> {
    header
        .split_whitespace()
        .filter_map(|entry| {
            let encoded = entry
                .strip_prefix("v1,")
                .or_else(|| entry.strip_prefix("s="))
                .unwrap_or(entry);
            BASE64_STANDARD.decode(encoded).ok()
        })
        .collect()
}

fn sign(secret: &str, payload: &[u8]) -> Option<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(payload);
    Some(mac.finalize().into_bytes().into())
}

/// Verify, de-duplicate and hand one event to `sink`. The sink is only called
/// after every check passes, so a rejection cannot leak an event downstream.
fn deliver(
    secret: &str,
    headers: WebhookHeaders<'_>,
    body: &[u8],
    dedup: &WebhookDedup,
    now_secs: i64,
    sink: &mut dyn FnMut(Value),
) -> Result<(), WebhookError> {
    let signatures = decode_signatures(headers.signature);
    let event = verify_webhook_at(headers, body, &signatures, now_secs, |payload| {
        sign(secret, payload).unwrap_or([0u8; 32])
    })?;
    if !dedup.accept(headers.id) {
        return Ok(());
    }
    // Provider data is untrusted by construction: no event can promote its
    // own text into a trusted local instruction.
    let mut untrusted = Map::with_capacity(2);
    untrusted.insert("untrusted".to_owned(), Value::Bool(true));
    untrusted.insert("data".to_owned(), event.data);
    let mut payload = Map::with_capacity(5);
    payload.insert(
        "_tag".to_owned(),
        Value::String("ResponsesWebhookEvent".to_owned()),
    );
    payload.insert("id".to_owned(), Value::String(event.id));
    payload.insert("type".to_owned(), Value::String(event.kind));
    if let Some(created_at) = event.created_at {
        payload.insert("created_at".to_owned(), Value::from(created_at));
    }
    if let Some(response_id) = event.response_id {
        payload.insert("response_id".to_owned(), Value::String(response_id));
    }
    if let Some(conversation_id) = event.conversation_id {
        payload.insert("conversation_id".to_owned(), Value::String(conversation_id));
    }
    payload.insert("data".to_owned(), Value::Object(untrusted));
    sink(Value::Object(payload));
    Ok(())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn secret_for(state: &super::AppState) -> Option<String> {
    std::env::var("OX_RESPONSES_WEBHOOK_SECRET")
        .ok()
        .filter(|secret| !secret.is_empty())
        .or_else(|| {
            state
                .services()
                .config
                .mcp
                .events
                .webhook
                .secret
                .clone()
                .filter(|secret| !secret.is_empty())
        })
}

/// `POST /ox/responses/webhook` — authenticate, de-duplicate and broadcast.
#[handler]
pub(crate) async fn webhook(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(state) = super::state(depot, res) else {
        return;
    };
    let Some(secret) = secret_for(state) else {
        client_error(
            res,
            StatusCode::UNAUTHORIZED,
            "UnauthorizedError",
            "no Responses webhook secret configured",
        );
        return;
    };
    let webhook_id = req
        .header::<&str>("webhook-id")
        .unwrap_or_default()
        .to_owned();
    let webhook_timestamp = req
        .header::<&str>("webhook-timestamp")
        .unwrap_or_default()
        .to_owned();
    let webhook_signature = req
        .header::<&str>("webhook-signature")
        .unwrap_or_default()
        .to_owned();
    let bytes = match req.payload_with_max_size(MAX_WEBHOOK_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            client_error(
                res,
                StatusCode::BAD_REQUEST,
                "InvalidRequestError",
                "invalid webhook body",
            );
            return;
        }
    };
    let headers = WebhookHeaders {
        id: &webhook_id,
        timestamp: &webhook_timestamp,
        signature: &webhook_signature,
    };
    let mut delivered = None;
    let result = deliver(
        &secret,
        headers,
        bytes,
        DEDUP.get_or_init(WebhookDedup::default),
        now_secs(),
        &mut |payload| delivered = Some(payload),
    );
    if let Err(error) = result {
        client_error(
            res,
            StatusCode::UNAUTHORIZED,
            "UnauthorizedError",
            &error.to_string(),
        );
        return;
    }
    if let Some(payload) = delivered {
        let directory = state.directory.to_string_lossy();
        state
            .bus
            .broadcast_ephemeral(EVENT_KIND, payload, Some(directory.as_ref()));
    }
    res.status_code(StatusCode::OK);
    res.render(Json(json!({ "received": true })));
}
