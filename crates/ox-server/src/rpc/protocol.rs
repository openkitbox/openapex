//! JSON-RPC envelopes, error codes, and version/cancellation decisions.
//!
//! Usage for later tasks: call [`classify`] once per parsed frame, then use
//! [`Incoming::expects_response`] to decide whether to send [`ok_response`] or
//! [`error_response`]. `hello` parameters are checked by
//! [`validate_hello_params`]; per-method parameters can reuse
//! [`reject_unknown_fields`]. Cancellation notifications carry an id read by
//! [`cancel_id`] and a [`cancel_effect`] decision; terminal event names map to
//! client-visible stop reasons via [`stop_reason`].

use serde_json::{Map, Value, json};

pub(crate) const PROTOCOL: &str = "ox-local-rpc";
pub(crate) const VERSION: i64 = 1;
pub(crate) const CANCEL_METHOD: &str = "request.cancel";

/// Client-callable methods; server-only notifications are not included.
pub(crate) const METHODS: &[&str] = &[
    "hello",
    "session.create",
    "session.list",
    "session.get",
    "session.delete",
    "session.update",
    "session.agent",
    "session.model",
    "session.generate",
    "session.submit",
    "session.inbox.list",
    "session.inbox.cancel",
    "session.interrupt",
    CANCEL_METHOD,
    "event.subscribe",
    "event.unsubscribe",
    "permission.list",
    "permission.saved.list",
    "permission.saved.clear",
    "permission.reply",
    "form.list",
    "form.reply",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    SessionNotFound,
    PermissionNotFound,
    Conflict,
}

impl ErrorCode {
    pub(crate) fn rpc_code(self) -> i64 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::InternalError => -32603,
            Self::SessionNotFound => -32001,
            Self::PermissionNotFound => -32002,
            Self::Conflict => -32003,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::ParseError => "parse error",
            Self::InvalidRequest => "invalid request",
            Self::MethodNotFound => "method not found",
            Self::InvalidParams => "invalid params",
            Self::InternalError => "internal error",
            Self::SessionNotFound => "session not found",
            Self::PermissionNotFound => "permission or form not found",
            Self::Conflict => "conflict",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub(crate) code: ErrorCode,
    pub(crate) data: Option<Value>,
}

impl RpcError {
    pub(crate) fn new(code: ErrorCode) -> Self {
        Self { code, data: None }
    }

    pub(crate) fn with_field(mut self, field: &str) -> Self {
        self.data = Some(json!({ "field": field }));
        self
    }
}

/// Canonical key for matching a cancellation notification to a pending call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RequestId(String);

impl RequestId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&Value> for RequestId {
    fn from(id: &Value) -> Self {
        match id {
            Value::String(text) => Self(format!("s:{text}")),
            Value::Number(number) => Self(format!("n:{number}")),
            _ => Self("!".to_owned()),
        }
    }
}

/// A validated incoming frame, borrowing the parsed JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Incoming<'a> {
    Request {
        id: &'a Value,
        method: &'a str,
        params: Option<&'a Map<String, Value>>,
    },
    Notification {
        method: &'a str,
        params: Option<&'a Map<String, Value>>,
    },
}

impl Incoming<'_> {
    pub(crate) fn method(&self) -> &str {
        match self {
            Self::Request { method, .. } | Self::Notification { method, .. } => method,
        }
    }

    pub(crate) fn id(&self) -> Option<&Value> {
        match self {
            Self::Request { id, .. } => Some(id),
            Self::Notification { .. } => None,
        }
    }

    pub(crate) fn params(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Request { params, .. } | Self::Notification { params, .. } => *params,
        }
    }

    pub(crate) fn expects_response(&self) -> bool {
        matches!(self, Self::Request { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestState {
    Pending,
    Completed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelEffect {
    Cancel,
    Ignore,
}

/// Unknown and already-completed ids are silently ignored, MCP-style.
pub(crate) fn cancel_effect(state: RequestState) -> CancelEffect {
    match state {
        RequestState::Pending => CancelEffect::Cancel,
        RequestState::Completed | RequestState::Unknown => CancelEffect::Ignore,
    }
}

/// Validate one frame's envelope, including method and top-level fields.
pub(crate) fn classify(value: &Value) -> Result<Incoming<'_>, RpcError> {
    let object = value
        .as_object()
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidRequest))?;
    reject_unknown_fields(object, &["jsonrpc", "id", "method", "params"])?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcError::new(ErrorCode::InvalidRequest));
    }
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidRequest))?;
    let params = match object.get("params") {
        None | Some(Value::Null) => None,
        Some(Value::Object(params)) => Some(params),
        Some(_) => return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params")),
    };
    let id = object.get("id").filter(|id| !id.is_null());

    if method == CANCEL_METHOD {
        if id.is_some() {
            return Err(RpcError::new(ErrorCode::InvalidParams).with_field("id"));
        }
        let params =
            params.ok_or_else(|| RpcError::new(ErrorCode::InvalidParams).with_field("params"))?;
        cancel_id(params)?;
        return Ok(Incoming::Notification {
            method,
            params: Some(params),
        });
    }

    let id = id.ok_or_else(|| RpcError::new(ErrorCode::InvalidRequest))?;
    if !id.is_string() && !id.is_number() {
        return Err(RpcError::new(ErrorCode::InvalidRequest));
    }
    if !METHODS.contains(&method) {
        return Err(RpcError::new(ErrorCode::MethodNotFound));
    }
    Ok(Incoming::Request { id, method, params })
}

/// Validate and borrow the target id of a `request.cancel` notification.
pub(crate) fn cancel_id(params: &Map<String, Value>) -> Result<&Value, RpcError> {
    reject_unknown_fields(params, &["id", "reason"])?;
    let id = params
        .get("id")
        .filter(|id| id.is_string() || id.is_number())
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams).with_field("id"))?;
    if params
        .get("reason")
        .is_some_and(|reason| !reason.is_string())
    {
        return Err(RpcError::new(ErrorCode::InvalidParams).with_field("reason"));
    }
    Ok(id)
}

/// Reject any field outside `allowed`, reporting the first one via `data.field`.
pub(crate) fn reject_unknown_fields(
    fields: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), RpcError> {
    reject_unknown_fields_at(fields, allowed, "")
}

/// Method parameters use `params.<field>` in `data.field`, like `hello` does.
pub(crate) fn reject_unknown_params(
    fields: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), RpcError> {
    reject_unknown_fields_at(fields, allowed, "params")
}

fn reject_unknown_fields_at(
    fields: &Map<String, Value>,
    allowed: &[&str],
    prefix: &str,
) -> Result<(), RpcError> {
    if let Some(name) = fields.keys().find(|name| !allowed.contains(&name.as_str())) {
        let field = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        return Err(RpcError::new(ErrorCode::InvalidParams).with_field(&field));
    }
    Ok(())
}

/// Validate the `hello` params shape; directory resolution stays in `methods`.
pub(crate) fn validate_hello_params(params: &Map<String, Value>) -> Result<(), RpcError> {
    reject_unknown_fields(params, &["protocol", "version", "client", "location"])?;
    if params.get("protocol").and_then(Value::as_str) != Some(PROTOCOL) {
        return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.protocol"));
    }
    match params.get("version").and_then(Value::as_i64) {
        Some(VERSION) => {}
        _ => {
            return Err(RpcError {
                code: ErrorCode::InvalidParams,
                data: Some(json!({"field":"params.version","supported":[VERSION]})),
            });
        }
    }
    if let Some(client) = params.get("client") {
        let client = client
            .as_object()
            .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams).with_field("params.client"))?;
        reject_unknown_fields_at(client, &["name", "version"], "params.client")?;
    }
    let location = params
        .get("location")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams).with_field("params.location"))?;
    reject_unknown_fields_at(location, &["directory"], "params.location")?;
    if location
        .get("directory")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(RpcError::new(ErrorCode::InvalidParams).with_field("params.location.directory"));
    }
    Ok(())
}

/// Map a terminal session event to the client-visible `stopReason`.
pub(crate) fn stop_reason(event: &str) -> Option<&'static str> {
    match event {
        "session.execution.succeeded" => Some("end_turn"),
        "session.execution.failed" => Some("error"),
        "session.execution.interrupted" => Some("cancelled"),
        _ => None,
    }
}

pub(crate) fn ok_response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub(crate) fn error_response(id: Option<&Value>, error: RpcError) -> Value {
    let mut body = json!({"code":error.code.rpc_code(),"message":error.code.message()});
    if let Some(data) = error.data {
        body["data"] = data;
    }
    json!({"jsonrpc":"2.0","id":id.unwrap_or(&Value::Null),"error":body})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: Value, method: &str, params: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    }

    #[test]
    fn interrupt_is_a_request_and_cancel_is_a_notification() {
        let raw = request(json!(7), "session.interrupt", json!({"sessionID":"s"}));
        let message = classify(&raw).expect("interrupt is a known request");
        assert!(message.expects_response());
        assert_eq!(message.method(), "session.interrupt");
        assert_eq!(message.id(), Some(&json!(7)));

        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "request.cancel",
            "params": {"id": 7, "reason": "user"},
        });
        let message = classify(&cancel).expect("cancel is a notification");
        assert!(!message.expects_response());
        assert_eq!(message.method(), CANCEL_METHOD);
        let Incoming::Notification { params, .. } = message else {
            panic!("request.cancel must classify as a notification");
        };
        let params = params.expect("cancel has params");
        assert_eq!(cancel_id(params).expect("cancel targets an id"), &json!(7));
        assert_eq!(reject_unknown_fields(params, &["id", "reason"]), Ok(()));
    }

    #[test]
    fn cancel_decision_ignores_unknown_and_completed_ids() {
        assert_eq!(cancel_effect(RequestState::Pending), CancelEffect::Cancel);
        assert_eq!(cancel_effect(RequestState::Completed), CancelEffect::Ignore);
        assert_eq!(cancel_effect(RequestState::Unknown), CancelEffect::Ignore);
        assert_eq!(RequestId::from(&json!(7)).as_str(), "n:7");
        assert_eq!(RequestId::from(&json!("7")).as_str(), "s:7");
    }

    #[test]
    fn unknown_method_and_fields_are_errors() {
        let raw = request(json!(1), "session.nope", json!({}));
        let error = classify(&raw).expect_err("unknown method");
        assert_eq!(error.code, ErrorCode::MethodNotFound);
        assert_eq!(error.code.rpc_code(), -32601);

        let raw = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{},"bogus":true});
        let error = classify(&raw).expect_err("unknown field");
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert_eq!(error.code.rpc_code(), -32602);
        assert_eq!(
            error.data.as_ref().and_then(|data| data.get("field")),
            Some(&json!("bogus"))
        );
    }

    #[test]
    fn version_other_than_one_is_rejected_with_supported_list() {
        let mut params = Map::new();
        params.insert("protocol".into(), Value::from(PROTOCOL));
        params.insert("version".into(), Value::from(2));
        params.insert("client".into(), json!({"name":"test","version":"1"}));
        params.insert("location".into(), json!({"directory":"/some/dir"}));
        let error = validate_hello_params(&params).expect_err("v2 is unsupported");
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert_eq!(
            error.data,
            Some(json!({"field":"params.version","supported":[1]}))
        );

        params.insert("version".into(), Value::from(1));
        validate_hello_params(&params).expect("v1 is accepted");
    }

    #[test]
    fn terminal_events_map_to_stop_reasons() {
        assert_eq!(stop_reason("session.execution.succeeded"), Some("end_turn"));
        assert_eq!(stop_reason("session.execution.failed"), Some("error"));
        assert_eq!(
            stop_reason("session.execution.interrupted"),
            Some("cancelled")
        );
        assert_eq!(stop_reason("session.step.ended"), None);
    }

    #[test]
    fn responses_have_wire_shape() {
        assert_eq!(
            ok_response(&json!(3), json!({"ok":true})),
            json!({"jsonrpc":"2.0","id":3,"result":{"ok":true}})
        );
        assert_eq!(
            error_response(Some(&json!(3)), RpcError::new(ErrorCode::ParseError)),
            json!({"jsonrpc":"2.0","id":3,"error":{"code":-32700,"message":"parse error"}})
        );
        let parse_error = error_response(None, RpcError::new(ErrorCode::ParseError));
        assert_eq!(parse_error["id"], Value::Null);
    }

    #[test]
    fn malformed_envelopes_are_invalid_requests() {
        let raw = json!({"jsonrpc":"1.0","id":1,"method":"hello"});
        assert_eq!(
            classify(&raw).expect_err("wrong jsonrpc").code,
            ErrorCode::InvalidRequest
        );
        let raw = json!({"jsonrpc":"2.0","method":"hello"});
        assert_eq!(
            classify(&raw).expect_err("missing id").code,
            ErrorCode::InvalidRequest
        );
        let raw = json!({"jsonrpc":"2.0","id":1});
        assert_eq!(
            classify(&raw).expect_err("missing method").code,
            ErrorCode::InvalidRequest
        );
    }
}
