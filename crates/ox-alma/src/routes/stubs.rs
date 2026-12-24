//! Minimal compatibility stubs for non-coding Alma startup probes.
//!
//! Alma Desktop and Mobile probe peripheral features (bots, rooms, plugins,
//! trash, thread-labels, remote-hosts, refs, updates, mobile-relay, etc.) on
//! connect. Returning clean empty envelopes keeps the UI error-free without
//! implementing or duplicating unrelated subsystems.

use salvo::prelude::*;
use serde_json::json;

#[handler]
pub async fn empty_array(res: &mut Response) {
    res.render(Json(json!([])));
}

#[handler]
pub async fn empty_object(res: &mut Response) {
    res.render(Json(json!({})));
}

#[handler]
pub async fn ok_true(res: &mut Response) {
    res.render(Json(json!({ "ok": true })));
}

#[handler]
pub async fn update_status(res: &mut Response) {
    res.render(Json(json!({
        "status": "idle",
        "checking": false,
        "available": false,
        "downloading": false,
        "downloaded": false,
    })));
}

#[handler]
pub async fn mobile_relay_status(res: &mut Response) {
    res.render(Json(json!({
        "enabled": false,
        "connected": false,
        "phones": [],
    })));
}

#[handler]
pub async fn ref_kinds(res: &mut Response) {
    res.render(Json(json!({ "kinds": [] })));
}

#[handler]
pub async fn ref_context(res: &mut Response) {
    res.render(Json(json!({ "context": "", "items": [] })));
}

#[handler]
pub async fn bots_list(res: &mut Response) {
    res.render(Json(json!({ "bots": [] })));
}

#[handler]
pub async fn rooms_list(res: &mut Response) {
    res.render(Json(json!({ "rooms": [] })));
}

#[handler]
pub async fn trash_threads(res: &mut Response) {
    res.render(Json(json!({ "threads": [] })));
}

#[handler]
pub async fn personal_state(res: &mut Response) {
    res.render(Json(json!({ "enabled": false })));
}

#[handler]
pub async fn pinned_references(res: &mut Response) {
    res.render(Json(json!({ "own": [], "effective": [] })));
}
