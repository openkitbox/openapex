//! Tool approval and user-question handoff REST endpoints wired directly to
//! `ox`'s authoritative `PermissionService`.

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use ox_engine::permission::ReplyError;
use ox_schema::permission::Reply;

use super::{render_error, state};
use crate::types::{ApprovalResponse, approval_from_asked};

/// `GET /api/handoff/tool-approvals` -> `ApprovalRequest[]`
#[handler]
pub async fn list_approvals(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let pending = alma.app.permissions.pending();
    let out: Vec<_> = pending.iter().map(|a| approval_from_asked(a)).collect();
    res.render(Json(out));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RespondApprovalBody {
    request_id: String,
    response: ApprovalResponse,
}

/// `POST /api/handoff/tool-approvals` -> forwards reply to `PermissionService::reply`
#[handler]
pub async fn respond_approval(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let Ok(body) = req.parse_json::<RespondApprovalBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid approval response");
        return;
    };
    let Some(asked) = alma.app.permissions.pending_one(&body.request_id) else {
        render_error(
            res,
            StatusCode::CONFLICT,
            "approval request already resolved",
        );
        return;
    };
    let reply = match body.response.action.as_str() {
        "allow_once" => Reply::Once,
        "allow_always" => Reply::Always,
        "deny" | "deny_with_reason" => Reply::Reject,
        other => {
            render_error(
                res,
                StatusCode::BAD_REQUEST,
                format!("unsupported approval action `{other}`"),
            );
            return;
        }
    };
    match alma
        .app
        .permissions
        .reply(
            &asked.session_id,
            &body.request_id,
            reply,
            body.response.reason,
        )
        .await
    {
        Ok(()) => res.render(Json(json!({ "ok": true }))),
        Err(ReplyError::NotFound) => {
            render_error(res, StatusCode::CONFLICT, "approval request not found");
        }
        Err(ReplyError::Invalid(msg)) => render_error(res, StatusCode::BAD_REQUEST, msg),
    }
}

/// `GET /api/handoff/tool-approvals/grants`
#[handler]
pub async fn list_approval_grants(res: &mut Response) {
    res.render(Json(json!({ "threadIds": [] })));
}

/// `DELETE /api/handoff/tool-approvals/grants`
#[handler]
pub async fn revoke_approval_grants(res: &mut Response) {
    res.status_code(StatusCode::NO_CONTENT);
}

/// `GET /api/handoff/user-questions`
#[handler]
pub async fn list_questions(res: &mut Response) {
    res.render(Json(json!([])));
}

/// `POST /api/handoff/user-questions`
#[handler]
pub async fn respond_question(res: &mut Response) {
    res.render(Json(json!({ "ok": true })));
}
