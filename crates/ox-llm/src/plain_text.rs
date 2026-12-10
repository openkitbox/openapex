//! Independent one-shot text generation. No session or runner dependencies.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{LlmConfig, Protocol, Routes, Targets};

#[derive(Debug, thiserror::Error)]
pub enum PlainTextError {
    #[error("no configured text model")]
    NoModel,
    #[error("unsupported text provider protocol")]
    UnsupportedProtocol,
    #[error("empty text input")]
    EmptyInput,
    #[error("text provider client or request configuration failed")]
    RequestConfiguration,
    #[error("text provider connection failed (TCP, DNS or TLS)")]
    Connection,
    #[error("text provider request timed out")]
    Timeout,
    #[error("text provider request failed")]
    Transport,
    #[error("text provider returned HTTP {0}")]
    HttpStatus(u16),
    #[error("text provider response body read failed")]
    BodyRead,
    #[error("text provider response envelope exceeds limit")]
    EnvelopeTooLarge,
    #[error("text provider response is not valid JSON")]
    InvalidJson,
    #[error("invalid or non-text provider response")]
    InvalidResponse,
    #[error("request blocked by the privacy policy")]
    PrivacyBlocked,
}

impl PlainTextError {
    // Never retain reqwest errors: their URL and source chain may contain secrets.
    fn classify(error: reqwest::Error, body: bool) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else if error.is_builder() {
            Self::RequestConfiguration
        } else if error.is_connect() {
            Self::Connection
        } else if body {
            Self::BodyRead
        } else {
            Self::Transport
        }
    }
}

/// Bound to a trusted configuration snapshot; callers supply only user text.
/// Uses the first configured route, with no retry or automatic fallback.
pub struct PlainTextClient {
    http: reqwest::Client,
    endpoint: String,
    model: String,
    key: Option<String>,
    privacy: Option<Arc<crate::privacy::PrivacyLayer>>,
}

impl PlainTextClient {
    pub fn new(config: &LlmConfig) -> Result<Self, PlainTextError> {
        let selected = config
            .default_model
            .as_deref()
            .ok_or(PlainTextError::NoModel)?;
        let routes = Routes::new(config);
        let target = if config.models.contains_key(selected) {
            routes.resolve(None, selected)
        } else if let Some((provider, model)) = selected.split_once('/') {
            routes.resolve(Some(provider), model)
        } else {
            routes.resolve(None, selected)
        };
        let (provider, model) = match target {
            Targets::Explicit([first, ..]) => (first.provider.as_str(), first.model.as_str()),
            Targets::Endpoint { provider, model } => (provider, model),
            _ => return Err(PlainTextError::NoModel),
        };
        let provider = config.provider(provider).ok_or(PlainTextError::NoModel)?;
        if provider.protocol() != Protocol::ChatCompletions {
            return Err(PlainTextError::UnsupportedProtocol);
        }
        if model.trim().is_empty() || provider.base_url.trim().is_empty() {
            return Err(PlainTextError::NoModel);
        }
        let http = crate::http_client()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|_| PlainTextError::RequestConfiguration)?;
        Ok(Self {
            http,
            endpoint: format!(
                "{}{}",
                provider.base_url.trim_end_matches('/'),
                Protocol::ChatCompletions.chat_path()
            ),
            model: model.to_owned(),
            key: provider.api_key.clone(),
            privacy: config.privacy.clone(),
        })
    }

    pub async fn generate(&self, text: &str) -> Result<String, PlainTextError> {
        if text.trim().is_empty() {
            return Err(PlainTextError::EmptyInput);
        }
        let (sent, redactions) = match &self.privacy {
            Some(layer) => layer
                .mask_text(text)
                .map_err(|error| match error {
                    crate::error::ChatError::PrivacyBlocked => PlainTextError::PrivacyBlocked,
                    _ => PlainTextError::RequestConfiguration,
                })?,
            None => (text.to_owned(), ox_context::privacy::Redactions::new()),
        };
        let mut request = self.http.post(&self.endpoint).json(&json!({
            "model": self.model,
            "messages": [{"role": "user", "content": sent}],
            "stream": false,
        }));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let mut response = request
            .send()
            .await
            .map_err(|error| PlainTextError::classify(error, false))?;
        if !response.status().is_success() {
            return Err(PlainTextError::HttpStatus(response.status().as_u16()));
        }
        // Bound the decoded provider envelope before parsing it.
        const MAX_ENVELOPE: usize = 256 * 1024;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| PlainTextError::classify(error, true))?
        {
            if chunk.len() > MAX_ENVELOPE - body.len() {
                return Err(PlainTextError::EnvelopeTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| PlainTextError::InvalidJson)?;
        let reply = decode_text(&value)?;
        Ok(match &self.privacy {
            Some(layer) => layer.restore_text(&reply, &redactions),
            None => reply,
        })
    }
}

fn decode_text(value: &Value) -> Result<String, PlainTextError> {
    let choices = value["choices"]
        .as_array()
        .ok_or(PlainTextError::InvalidResponse)?;
    let [choice] = choices.as_slice() else {
        return Err(PlainTextError::InvalidResponse);
    };
    let message = &choice["message"];
    if !value["error"].is_null()
        || choice["finish_reason"] != "stop"
        || message["role"] != "assistant"
        || !message["function_call"].is_null()
        || !(message["tool_calls"].is_null()
            || message["tool_calls"].as_array().is_some_and(Vec::is_empty))
    {
        return Err(PlainTextError::InvalidResponse);
    }
    message["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or(PlainTextError::InvalidResponse)
}
