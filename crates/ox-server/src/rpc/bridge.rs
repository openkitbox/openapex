//! In-process Salvo dispatch and `Depot` injection.
//!
//! The bridge starts from a request description and returns the very same
//! `Response` the HTTP listener would produce. `Service::hyper_handler(...).handle`
//! runs the verified production chain: `Router::detect`, the service hoops,
//! matched hoops and goal through `FlowCtrl`, `call_next`, then the configured
//! catcher. The test-feature-only `Service::handle` is deliberately unused.

use std::fmt::Write as _;
use std::future::poll_fn;
use std::pin::Pin;

use salvo::conn::SocketAddr;
use salvo::http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use salvo::http::uri::{Scheme, Uri};
use salvo::http::{Body as _, Method, ReqBody, Request, Response, StatusCode};
use salvo::{ConnCtrl, Service};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::api::{AppState, catalog_view};

use super::methods;
use super::protocol::{ErrorCode, RpcError, reject_unknown_params};

const DIRECTORY_HEADER: HeaderName = HeaderName::from_static("x-opencode-directory");

/// Request-extension marker for in-process dispatch. The bridge has no transport
/// address to report (`SocketAddr::Unknown`), and the API's service-auth gate
/// fails unknown addresses closed, so the bridge marks its own requests as
/// local instead of fabricating an address. Only server-side code can write
/// request extensions, so a network client cannot forge this marker.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InProcessRequest;

/// A parsed HTTP request description. `uri` is supplied pre-parsed so a bad
/// target fails at the boundary that built it, not inside the dispatcher.
#[derive(Debug, Clone)]
pub(crate) struct Call<'a> {
    pub(crate) method: Method,
    pub(crate) uri: Uri,
    /// Echoed to handlers through the same header the HTTP compat path uses.
    pub(crate) directory: Option<&'a str>,
    /// JSON request body, copied once at this request boundary.
    pub(crate) body: Option<&'a [u8]>,
}

/// A directory string that cannot be represented as an HTTP header value.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InvalidDirectory;

/// Run one described call through the existing service.
pub(crate) async fn dispatch(
    service: &Service,
    call: Call<'_>,
) -> Result<Response, InvalidDirectory> {
    let mut req = Request::new();
    *req.method_mut() = call.method;
    req.set_uri(call.uri);
    if let Some(directory) = call.directory {
        let value = HeaderValue::from_str(directory).map_err(|_| InvalidDirectory)?;
        req.headers_mut().insert(DIRECTORY_HEADER, value);
    }
    if let Some(body) = call.body {
        req.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        *req.body_mut() = ReqBody::from(body.to_vec());
    }
    req.extensions_mut().insert(InProcessRequest);
    let handler = service.hyper_handler(
        SocketAddr::Unknown,
        SocketAddr::Unknown,
        Scheme::HTTP,
        None,
        ConnCtrl::new(),
        None,
    );
    Ok(handler.handle(req).await)
}

/// A request description that owns the serialized body until dispatch.
pub(crate) struct PreparedCall {
    method: Method,
    uri: Uri,
    body: Option<Vec<u8>>,
}

impl PreparedCall {
    /// Accessors for the request boundary; `directory` is supplied by the
    /// caller so a header value never outlives its encoded buffer.
    pub(crate) fn call<'a>(&'a self, directory: &'a str) -> Call<'a> {
        Call {
            method: self.method.clone(),
            uri: self.uri.clone(),
            directory: Some(directory),
            body: self.body.as_deref(),
        }
    }
}

/// Build one HTTP request from an RPC method name and its validated params.
/// Path parameters are consumed by the URI and never leak into the JSON body.
pub(crate) fn prepare(name: &str, params: &Map<String, Value>) -> Result<PreparedCall, RpcError> {
    let spec = methods::find(name).ok_or_else(|| RpcError::new(ErrorCode::MethodNotFound))?;
    let allowed = allowed_params(name)?;
    reject_unknown_params(params, allowed)?;
    let method = match spec.http {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => return Err(RpcError::new(ErrorCode::InternalError)),
    };
    let path = substitute_path(spec.path, params)?;
    // GET handlers read their parameters from the query string, not a body;
    // splice every non-path parameter into the URI instead of sending a
    // body those handlers never look at.
    let mut uri_path = path;
    if method == Method::GET {
        let mut keys: Vec<&String> = params.keys().collect();
        keys.sort();
        let mut query = String::new();
        for key in keys {
            if is_path_param(name, key) {
                continue;
            }
            let value = params
                .get(key)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams))?;
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                Value::Bool(flag) => flag.to_string(),
                _ => return Err(RpcError::new(ErrorCode::InvalidParams).with_field(key)),
            };
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str(&percent_encode_query_component(key));
            query.push('=');
            query.push_str(&percent_encode_query_component(&text));
        }
        if !query.is_empty() {
            uri_path = format!("{uri_path}?{query}");
        }
    }
    let uri = uri_path
        .parse::<Uri>()
        .map_err(|_| RpcError::new(ErrorCode::InvalidParams))?;

    let mut body = Map::new();
    if method != Method::GET {
        for (key, value) in params {
            if !is_path_param(name, key) {
                body.insert(key.clone(), value.clone());
            }
        }
    }
    let body = (!body.is_empty())
        .then(|| serde_json::to_vec(&Value::Object(body)))
        .transpose()
        .map_err(|_| RpcError::new(ErrorCode::InvalidParams))?;
    Ok(PreparedCall { method, uri, body })
}

#[derive(Serialize)]
struct CatalogResponse {
    models: Vec<catalog_view::ModelInfo>,
    agents: Vec<catalog_view::AgentInfo>,
    providers: Vec<catalog_view::ProviderInfo>,
}

/// Read-only synthetic catalog for local RPC clients. A single config snapshot
/// feeds all three lists so models and providers cannot disagree; the projection
/// mirrors the HTTP catalog envelopes minus their `location` wrapper.
pub(crate) async fn catalog_list(
    state: &AppState,
    params: Option<&Map<String, Value>>,
) -> Result<Value, RpcError> {
    let empty = Map::new();
    reject_unknown_params(params.unwrap_or(&empty), &[])?;
    let services = state.services();
    let entries = services.model_catalog.entries().await;
    let models = entries
        .iter()
        .filter(|entry| catalog_view::model_type_matches(entry, None))
        .map(|entry| catalog_view::model_info(entry, &services.model_catalog))
        .collect();
    let providers = catalog_view::provider_infos(&entries);
    let agents = catalog_view::agent_infos();
    serde_json::to_value(CatalogResponse {
        models,
        agents,
        providers,
    })
    .map_err(|_| RpcError::new(ErrorCode::InternalError))
}

/// Unwrap the HTTP envelope: RPC results carry `data`, not the catalog-shaped
/// `{"location": ..., "data": ...}` response. 204 replies have no body.
pub(crate) async fn response_result(
    response: &mut Response,
    name: &str,
) -> Result<Value, RpcError> {
    let status = response.status_code.unwrap_or(StatusCode::OK);
    let bytes = collect_body(response).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).map_err(|_| RpcError::new(ErrorCode::InternalError))?
    };
    if status.is_success() {
        return Ok(match value {
            // Paged envelopes carry sibling fields callers need (message
            // lists keep their cursor alongside `data`); unwrapping would
            // drop the page itself.
            Value::Object(object) if object.contains_key("cursor") => Value::Object(object),
            Value::Object(mut object) => object.remove("data").unwrap_or(Value::Object(object)),
            Value::Null => json!({}),
            value => value,
        });
    }

    let code = match status {
        StatusCode::BAD_REQUEST => ErrorCode::InvalidParams,
        StatusCode::NOT_FOUND => {
            if name.starts_with("permission.") || name.starts_with("form.") {
                ErrorCode::PermissionNotFound
            } else {
                ErrorCode::SessionNotFound
            }
        }
        StatusCode::CONFLICT => ErrorCode::Conflict,
        _ => ErrorCode::InternalError,
    };
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("request failed"))
        .to_owned();
    Err(RpcError {
        code,
        data: Some(json!({ "message": message })),
    })
}

async fn collect_body(response: &mut Response) -> Vec<u8> {
    let body = response.body_mut();
    let mut bytes = Vec::new();
    loop {
        let next = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await;
        let Some(frame) = next else {
            break;
        };
        match frame {
            Ok(frame) => match frame.into_data() {
                Ok(data) => bytes.extend_from_slice(&data),
                Err(_) => break,
            },
            Err(_) => break,
        }
    }
    bytes
}

fn allowed_params(name: &str) -> Result<&'static [&'static str], RpcError> {
    const NONE: &[&str] = &[];
    const SESSION: &[&str] = &["sessionID"];
    let allowed = match name {
        "session.create" => &[
            "id",
            "parentID",
            "title",
            "agent",
            "model",
            "metadata",
            "permissions",
        ],
        "session.list" | "form.list" | "permission.list" | "permission.saved.list" => NONE,
        "session.get" | "session.delete" => SESSION,
        "session.update" => &["sessionID", "title", "metadata", "permissions", "archived"],
        "session.agent" => &["sessionID", "agent"],
        "session.model" => &["sessionID", "model"],
        "session.generate" => &["sessionID", "prompt"],
        "session.submit" => &[
            "sessionID",
            "id",
            "text",
            "files",
            "agents",
            "skills",
            "metadata",
            "delivery",
            "resume",
        ],
        "session.inbox.list" => SESSION,
        "session.inbox.cancel" => &["sessionID", "inboxID"],
        "session.interrupt" => SESSION,
        "session.fork" => &["sessionID", "before"],
        "session.compact" => &["sessionID", "id", "delivery"],
        "skill.list" | "mcp.list" | "provider.list" => NONE,
        "mcp.connect" | "mcp.disconnect" => &["server"],
        "session.stats" => &["from", "to", "project", "timezone", "tools"],
        "session.message.list" => &["sessionID", "cursor", "order", "limit", "type"],
        "session.message.get" => &["sessionID", "messageID"],
        "session.revert.stage" => &["sessionID", "messageID"],
        "session.revert.commit" | "session.revert.clear" => SESSION,
        "session.shell" => &["sessionID", "id", "command"],
        "permission.reply" => &["sessionID", "requestID", "decision", "message"],
        "form.reply" => &["sessionID", "formID", "answer"],
        "permission.saved.clear" => &["id"],
        _ => return Err(RpcError::new(ErrorCode::MethodNotFound)),
    };
    Ok(allowed)
}

fn is_path_param(name: &str, field: &str) -> bool {
    let Some(spec) = methods::find(name) else {
        return false;
    };
    spec.path.contains(&format!("{{{field}}}"))
}

fn substitute_path(path: &str, params: &Map<String, Value>) -> Result<String, RpcError> {
    let mut result = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| RpcError::new(ErrorCode::InternalError))?;
        let name = &after[..end];
        let value = params
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams).with_field(name))?;
        if value.is_empty()
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(RpcError::new(ErrorCode::InvalidParams).with_field(name));
        }
        result.push_str(value);
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

/// Percent-encode one query component so separators in a value cannot
/// smuggle extra parameters into the URI.
fn percent_encode_query_component(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// The compat layer percent-decodes this header; encode before sending so a
/// directory containing `%` survives the hop verbatim.
pub(crate) fn percent_encode_header(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}
