//! Tool approval and user-question handoff REST endpoints wired directly to
//! `ox`'s authoritative `PermissionService` and `ox_tools::form::shared()`.

use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use ox_engine::permission::ReplyError;
use ox_schema::permission::Reply;
use ox_tools::form::{self, SettleError};

use super::{render_error, state};
use crate::store;
use crate::types::{
    ApprovalResponse, UserQuestionDialogResponse, approval_from_asked, form_answer_from_alma,
    user_question_from_form,
};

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

/// `GET /api/handoff/tool-approvals/grants` -> `{ "threadIds": [...] }`
#[handler]
pub async fn list_approval_grants(depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let saved = match alma.app.permissions.saved().list_all().await {
        Ok(rows) => rows,
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    };
    let mut project_ids: Vec<String> = saved.into_iter().map(|info| info.project_id).collect();
    project_ids.sort();
    project_ids.dedup();
    match store::root_session_ids_for_projects(&alma.app.db, &project_ids).await {
        Ok(thread_ids) => res.render(Json(json!({ "threadIds": thread_ids }))),
        Err(error) => render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `DELETE /api/handoff/tool-approvals/grants?threadId=<id>` -> `{ "ok": true }`
#[handler]
pub async fn revoke_approval_grants(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let Some(alma) = state(depot, res) else {
        return;
    };
    let thread_id = req.query::<String>("threadId").unwrap_or_default();
    let thread_id = thread_id.trim();
    if thread_id.is_empty() {
        render_error(res, StatusCode::BAD_REQUEST, "threadId is required");
        return;
    }
    match store::load_session(&alma.app.db, thread_id).await {
        Ok(Some(session)) => {
            if let Err(error) = alma
                .app
                .permissions
                .saved()
                .delete_for_project(&session.project_id)
                .await
            {
                render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
                return;
            }
        }
        Ok(None) => {}
        Err(error) => {
            render_error(res, StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            return;
        }
    }
    res.render(Json(json!({ "ok": true })));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RespondQuestionBody {
    request_id: String,
    response: UserQuestionDialogResponse,
}

/// `GET /api/handoff/user-questions` -> `UserQuestionDialogRequest[]`
#[handler]
pub async fn list_questions(res: &mut Response) {
    let pending = form::shared().list_all();
    let out: Vec<_> = pending.iter().map(user_question_from_form).collect();
    res.render(Json(out));
}

/// `POST /api/handoff/user-questions` -> forwards reply/cancel to `ox_tools::form::shared()`
#[handler]
pub async fn respond_question(req: &mut Request, res: &mut Response) {
    let Ok(body) = req.parse_json::<RespondQuestionBody>().await else {
        render_error(res, StatusCode::BAD_REQUEST, "invalid question response");
        return;
    };
    let request_id = body.request_id.trim();
    if request_id.is_empty() {
        render_error(res, StatusCode::BAD_REQUEST, "requestId is required");
        return;
    }
    let action = body.response.action.as_str();
    match action {
        "accept" => {
            if body.response.answers.is_none() {
                render_error(res, StatusCode::BAD_REQUEST, "answers required");
                return;
            }
        }
        "decline" | "cancel" => {}
        other => {
            render_error(
                res,
                StatusCode::BAD_REQUEST,
                format!("unsupported question action `{other}`"),
            );
            return;
        }
    }

    let forms = form::shared();
    let Some(info) = forms.list_all().into_iter().find(|f| f.id == request_id) else {
        res.status_code(StatusCode::CONFLICT);
        res.render(Json(json!({ "ok": false })));
        return;
    };

    let result = match action {
        "accept" => {
            let answer = form_answer_from_alma(
                &info.fields,
                body.response.answers.as_deref().unwrap_or(&[]),
            );
            forms.reply(&info.session_id, request_id, answer)
        }
        "decline" => forms.cancel(&info.session_id, request_id, Some("declined".to_owned())),
        _ => forms.cancel(&info.session_id, request_id, Some("cancelled".to_owned())),
    };

    match result {
        Ok(()) => res.render(Json(json!({ "ok": true }))),
        Err(SettleError::NotFound | SettleError::AlreadySettled) => {
            res.status_code(StatusCode::CONFLICT);
            res.render(Json(json!({ "ok": false })));
        }
    }
}
