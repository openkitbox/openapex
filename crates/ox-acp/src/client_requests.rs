//! Negotiated ACP client capabilities and owned client interactions.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    BooleanPropertySchema, ClientCapabilities, CreateElicitationRequest, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationFormMode, ElicitationPropertySchema,
    ElicitationSchema, ElicitationSessionScope, EnumOption, MultiSelectPropertySchema,
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SessionId, SessionUpdate, StringPropertySchema, ToolCallId, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{Client, Error};
use ox_schema::permission::Asked;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::backend::CONTROL_REQUEST_TIMEOUT;
use super::internal;

pub(crate) struct PermissionCall<'a> {
    pub(crate) asked: &'a Asked,
    pub(crate) client_session: &'a str,
    pub(crate) connection: &'a ConnectionTo<Client>,
    pub(crate) cancellation: &'a CancellationToken,
    pub(crate) directory: &'a str,
    pub(crate) settled: &'a CancellationToken,
}

#[derive(Clone, Default)]
pub(crate) struct ClientRequests {
    capabilities: Arc<Mutex<ClientCapabilities>>,
    pending_permissions: Arc<Mutex<HashMap<String, CancellationToken>>>,
    pending_forms: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl ClientRequests {
    pub(crate) fn set_capabilities(&self, capabilities: ClientCapabilities) {
        let mut stored = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *stored = capabilities;
    }

    pub(crate) fn supports_form_elicitation(&self) -> bool {
        self.capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elicitation
            .as_ref()
            .is_some_and(|capabilities| capabilities.supports_form())
    }

    pub(crate) fn supports_compaction_updates(&self) -> bool {
        self.capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session
            .as_ref()
            .and_then(|session| session.compaction.as_ref())
            .is_some()
    }

    pub(crate) fn supports_notices(&self) -> bool {
        self.capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session
            .as_ref()
            .and_then(|session| session.notices.as_ref())
            .is_some()
    }

    pub(crate) fn allows_update(&self, update: &SessionUpdate) -> bool {
        if matches!(
            update,
            SessionUpdate::CompactionUpdate(_) | SessionUpdate::CompactionSummaryChunk(_)
        ) {
            return self.supports_compaction_updates();
        }
        if matches!(update, SessionUpdate::Notice(_)) {
            return self.supports_notices();
        }
        true
    }

    pub(crate) fn request_token(&self) -> CancellationToken {
        CancellationToken::new()
    }

    pub(crate) fn begin_permission(&self, request_id: &str) -> Option<CancellationToken> {
        let mut pending = self
            .pending_permissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.contains_key(request_id) {
            return None;
        }
        let token = CancellationToken::new();
        pending.insert(request_id.to_owned(), token.clone());
        Some(token)
    }

    pub(crate) fn finish_permission(&self, request_id: &str) {
        self.pending_permissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id);
    }

    pub(crate) fn cancel_permission(&self, request_id: &str) -> bool {
        let token = self
            .pending_permissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request_id)
            .cloned();
        let Some(token) = token else {
            return false;
        };
        token.cancel();
        true
    }

    pub(crate) fn begin_form(&self, form_id: &str) -> bool {
        let mut pending = self
            .pending_forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.contains_key(form_id) {
            return false;
        }
        pending.insert(form_id.to_owned(), CancellationToken::new());
        true
    }

    pub(crate) fn cancel_form(&self, form_id: &str) -> bool {
        let token = self
            .pending_forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(form_id)
            .cloned();
        let Some(token) = token else {
            return false;
        };
        token.cancel();
        true
    }

    pub(crate) fn finish_form(&self, form_id: &str) {
        self.pending_forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(form_id);
    }

    fn form_token(&self, form_id: &str) -> CancellationToken {
        self.pending_forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(form_id)
            .cloned()
            .unwrap_or_else(CancellationToken::new)
    }

    pub(crate) async fn request_permission(
        &self,
        http: &reqwest::Client,
        base: &str,
        call: PermissionCall<'_>,
    ) -> Result<PermissionResult, Error> {
        let PermissionCall {
            asked,
            client_session,
            connection,
            cancellation,
            directory,
            settled,
        } = call;
        if settled.is_cancelled() {
            return Ok(PermissionResult::Cancelled);
        }
        let tool_call_id = asked
            .source
            .as_ref()
            .and_then(|source| serde_json::to_value(source).ok())
            .and_then(|source| source.get("id").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| asked.id.clone());
        let mut fields = ToolCallUpdateFields::new()
            .title(asked.message.as_deref().unwrap_or(&asked.action))
            .status(ToolCallStatus::Pending)
            .locations(permission_locations(&asked.resources));
        if let Some(metadata) = &asked.metadata {
            fields = fields.raw_input(Value::Object(metadata.clone()));
        }
        let request = RequestPermissionRequest::new(
            SessionId::new(client_session),
            ToolCallUpdate::new(ToolCallId::new(tool_call_id), fields),
            permission_options(asked.save.as_deref()),
        );
        let sent = connection.send_request(request);
        let cancellation_handle = sent.cancellation_handle();
        let response = tokio::select! {
            biased;
            () = settled.cancelled() => {
                let _ = cancellation_handle.cancel();
                return Ok(PermissionResult::Cancelled);
            }
            result = sent.block_task() => {
                match result {
                    Ok(response) => response,
                    Err(error) => {
                        let _ = cancellation_handle.cancel();
                        reply_permission(http, base, asked, directory, "reject", None).await?;
                        return Err(error);
                    }
                }
            }
            () = cancellation.cancelled() => {
                let _ = cancellation_handle.cancel();
                reply_permission(http, base, asked, directory, "reject", None).await?;
                return Ok(PermissionResult::Cancelled);
            }
        };
        match response.outcome {
            RequestPermissionOutcome::Cancelled => {
                reply_permission(http, base, asked, directory, "reject", None).await?;
                Ok(PermissionResult::Cancelled)
            }
            RequestPermissionOutcome::Selected(selected) => {
                let option = selected.option_id.0.as_ref();
                let decision = match option {
                    "once" => "once",
                    "always" => "always",
                    _ => "reject",
                };
                let message = if decision == "reject" {
                    selected
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                } else {
                    None
                };
                reply_permission(http, base, asked, directory, decision, message.as_deref())
                    .await?;
                Ok(PermissionResult::Selected(decision.to_owned()))
            }
            _ => {
                reply_permission(http, base, asked, directory, "reject", None).await?;
                Err(internal("unsupported permission response"))
            }
        }
    }

    pub(crate) async fn request_elicitation(
        &self,
        http: &reqwest::Client,
        base: &str,
        form: &Value,
        connection: &ConnectionTo<Client>,
        cancellation: &CancellationToken,
        directory: &str,
    ) -> Result<ElicitationResult, Error> {
        let (session_id, form_id) = form_identity(form)?;
        let settled = self.form_token(&form_id);
        if settled.is_cancelled() {
            return Ok(ElicitationResult::Cancelled);
        }
        if !self.supports_form_elicitation() {
            settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
            return Err(internal("client does not support elicitation"));
        }
        let scope = ElicitationSessionScope::new(SessionId::new(session_id.clone()));
        let schema = build_elicitation_schema(form);
        let request = CreateElicitationRequest::new(
            ElicitationFormMode::new(scope, schema),
            form.pointer("/title")
                .and_then(Value::as_str)
                .unwrap_or("Input required"),
        );
        let sent = connection.send_request(request);
        let cancellation_handle = sent.cancellation_handle();
        let response = tokio::select! {
            biased;
            () = settled.cancelled() => {
                let _ = cancellation_handle.cancel();
                return Ok(ElicitationResult::Cancelled);
            }
            result = sent.block_task() => {
                match result {
                    Ok(response) => response,
                    Err(error) => {
                        let _ = cancellation_handle.cancel();
                        settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
                        return Err(error);
                    }
                }
            }
            () = cancellation.cancelled() => {
                let _ = cancellation_handle.cancel();
                settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
                return Ok(ElicitationResult::Cancelled);
            }
        };
        match response.action {
            ElicitationAction::Accept(ElicitationAcceptAction {
                content: Some(content),
                ..
            }) => {
                let answer = elicitation_answer(&content)?;
                settle_form_answer(http, base, &session_id, &form_id, directory, answer).await?;
                Ok(ElicitationResult::Accepted(content))
            }
            ElicitationAction::Accept(ElicitationAcceptAction { content: None, .. })
            | ElicitationAction::Decline => {
                settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
                Ok(ElicitationResult::Declined)
            }
            ElicitationAction::Cancel => {
                settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
                Ok(ElicitationResult::Cancelled)
            }
            _ => {
                settle_form_cancel(http, base, &session_id, &form_id, directory).await?;
                Err(internal("unsupported elicitation response"))
            }
        }
    }

    pub(crate) async fn settle_form_for_task(
        http: &reqwest::Client,
        base: &str,
        form: &Value,
        directory: &str,
    ) -> Result<(), Error> {
        let (session_id, form_id) = form_identity(form)?;
        settle_form_cancel(http, base, &session_id, &form_id, directory).await
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PermissionResult {
    Selected(String),
    Cancelled,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ElicitationResult {
    Accepted(BTreeMap<String, ElicitationContentValue>),
    Declined,
    Cancelled,
}

struct FormOption<'a> {
    value: &'a str,
    label: &'a str,
    description: Option<&'a str>,
}

fn default_elicitation_schema() -> ElicitationSchema {
    ElicitationSchema::new().property("answer", StringPropertySchema::new(), true)
}

fn build_elicitation_schema(form: &Value) -> ElicitationSchema {
    let Some(fields) = form.get("fields").and_then(Value::as_array) else {
        return default_elicitation_schema();
    };
    let mut schema = ElicitationSchema::new();
    for field in fields {
        let Some(key) = field
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        let required = field
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        schema = schema.property(key, field_property(field), required);
    }
    if schema.properties.is_empty() {
        return default_elicitation_schema();
    }
    schema
}

fn field_property(field: &Value) -> ElicitationPropertySchema {
    let title = field.get("title").and_then(Value::as_str);
    let description = field.get("description").and_then(Value::as_str);
    let custom = field
        .get("custom")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options = parse_form_options(field);

    match field.get("type").and_then(Value::as_str) {
        Some("string") => {
            if !options.is_empty() && !custom {
                string_property(
                    title,
                    description.map(str::to_owned),
                    Some(to_enum_options(&options)),
                )
            } else {
                let full_description = if custom {
                    description_with_option_hints(description, &options)
                } else {
                    description.map(str::to_owned)
                };
                string_property(title, full_description, None)
            }
        }
        Some("multiselect") => {
            if !options.is_empty() && !custom {
                let mut property = MultiSelectPropertySchema::titled(to_enum_options(&options));
                if let Some(title) = title {
                    property = property.title(title);
                }
                if let Some(description) = description {
                    property = property.description(description);
                }
                ElicitationPropertySchema::Array(property)
            } else {
                let full_description = description_with_option_hints(description, &options);
                string_property(title, full_description, None)
            }
        }
        Some("boolean") => {
            let mut property = BooleanPropertySchema::new();
            if let Some(title) = title {
                property = property.title(title);
            }
            if let Some(description) = description {
                property = property.description(description);
            }
            if let Some(default) = field.get("default").and_then(Value::as_bool) {
                property = property.default_value(default);
            }
            ElicitationPropertySchema::Boolean(property)
        }
        _ => string_property(title, description.map(str::to_owned), None),
    }
}

fn parse_form_options(field: &Value) -> Vec<FormOption<'_>> {
    let Some(options) = field.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };
    options
        .iter()
        .filter_map(|option| {
            let value = option.get("value").and_then(Value::as_str)?;
            let label = option.get("label").and_then(Value::as_str).unwrap_or(value);
            let description = option
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            Some(FormOption {
                value,
                label,
                description,
            })
        })
        .collect()
}

fn to_enum_options(options: &[FormOption<'_>]) -> Vec<EnumOption> {
    options
        .iter()
        .map(|option| {
            let mut item = EnumOption::new(option.value, option.label);
            if let Some(description) = option.description {
                item = item.description(description);
            }
            item
        })
        .collect()
}

fn description_with_option_hints(
    description: Option<&str>,
    options: &[FormOption<'_>],
) -> Option<String> {
    if options.is_empty() {
        return description.map(str::to_owned);
    }
    let formatted: Vec<String> = options
        .iter()
        .map(
            |option| match (option.label == option.value, option.description) {
                (true, Some(desc)) => format!("{} ({desc})", option.label),
                (true, None) => option.label.to_owned(),
                (false, Some(desc)) => format!("{} [{}] ({desc})", option.label, option.value),
                (false, None) => format!("{} [{}]", option.label, option.value),
            },
        )
        .collect();
    let hints = format!("Options: {}", formatted.join(", "));
    match description.filter(|text| !text.is_empty()) {
        Some(existing) => Some(format!("{existing}\n{hints}")),
        None => Some(hints),
    }
}

fn string_property(
    title: Option<&str>,
    description: Option<String>,
    one_of: Option<Vec<EnumOption>>,
) -> ElicitationPropertySchema {
    let mut property = StringPropertySchema::new();
    if let Some(title) = title {
        property = property.title(title);
    }
    if let Some(description) = description {
        property = property.description(description);
    }
    if let Some(options) = one_of {
        property = property.one_of(options);
    }
    ElicitationPropertySchema::String(property)
}

fn permission_locations(resources: &[String]) -> Vec<ToolCallLocation> {
    resources
        .iter()
        .filter(|resource| Path::new(resource).is_absolute())
        .map(ToolCallLocation::new)
        .collect()
}

fn permission_options(save: Option<&[String]>) -> Vec<PermissionOption> {
    let mut options = vec![PermissionOption::new(
        "once",
        "Allow once",
        PermissionOptionKind::AllowOnce,
    )];
    if save.is_some_and(|save| !save.is_empty()) {
        options.push(PermissionOption::new(
            "always",
            "Always allow",
            PermissionOptionKind::AllowAlways,
        ));
    }
    options.push(PermissionOption::new(
        "reject",
        "Reject",
        PermissionOptionKind::RejectOnce,
    ));
    options
}

async fn reply_permission(
    http: &reqwest::Client,
    base: &str,
    asked: &Asked,
    directory: &str,
    decision: &str,
    message: Option<&str>,
) -> Result<(), Error> {
    let mut body = json!({"decision": decision});
    if let Some(message) = message {
        body["message"] = json!(message);
    }
    let response = http
        .post(format!(
            "{base}/api/session/{}/permission/{}/reply",
            asked.session_id, asked.id
        ))
        .header("x-opencode-directory", directory)
        .timeout(CONTROL_REQUEST_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(internal)?;
    if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(());
    }
    Err(internal(format!(
        "permission reply returned {}",
        response.status()
    )))
}

fn form_identity(form: &Value) -> Result<(String, String), Error> {
    let form_id = form
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| internal("form has no id"))?;
    let session_id = form
        .get("sessionID")
        .and_then(Value::as_str)
        .ok_or_else(|| internal("form has no session ID"))?;
    Ok((session_id.to_owned(), form_id.to_owned()))
}

fn elicitation_answer(content: &BTreeMap<String, ElicitationContentValue>) -> Result<Value, Error> {
    let mut answer = serde_json::Map::new();
    for (key, value) in content {
        let value = match value {
            ElicitationContentValue::String(value) => Value::String(value.clone()),
            ElicitationContentValue::Integer(value) => json!(value),
            ElicitationContentValue::Number(value) if value.is_finite() => json!(value),
            ElicitationContentValue::Number(_) => {
                return Err(internal("elicitation answer contains a non-finite number"));
            }
            ElicitationContentValue::Boolean(value) => Value::Bool(*value),
            ElicitationContentValue::StringArray(values) => json!(values),
            _ => return Err(internal("unsupported elicitation answer value")),
        };
        answer.insert(key.clone(), value);
    }
    Ok(Value::Object(answer))
}

async fn settle_form_cancel(
    http: &reqwest::Client,
    base: &str,
    session_id: &str,
    form_id: &str,
    directory: &str,
) -> Result<(), Error> {
    settle_form(http, base, session_id, form_id, directory, None).await
}

async fn settle_form_answer(
    http: &reqwest::Client,
    base: &str,
    session_id: &str,
    form_id: &str,
    directory: &str,
    answer: Value,
) -> Result<(), Error> {
    settle_form(http, base, session_id, form_id, directory, Some(answer)).await
}

async fn settle_form(
    http: &reqwest::Client,
    base: &str,
    session_id: &str,
    form_id: &str,
    directory: &str,
    answer: Option<Value>,
) -> Result<(), Error> {
    let url = format!("{base}/api/session/{session_id}/form/{form_id}");
    let is_cancel = answer.is_none();
    let response = match answer {
        Some(answer) => {
            http.post(format!("{url}/reply"))
                .header("x-opencode-directory", directory)
                .timeout(CONTROL_REQUEST_TIMEOUT)
                .json(&json!({"answer": answer}))
                .send()
                .await
        }
        None => {
            http.delete(format!("{url}?message=cancelled"))
                .header("x-opencode-directory", directory)
                .timeout(CONTROL_REQUEST_TIMEOUT)
                .send()
                .await
        }
    }
    .map_err(internal)?;
    let status = response.status();
    if status.is_success()
        || (is_cancel
            && matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::CONFLICT
            ))
    {
        return Ok(());
    }
    Err(internal(format!("form settlement returned {status}")))
}

#[cfg(test)]
#[path = "client_requests_tests.rs"]
mod tests;
