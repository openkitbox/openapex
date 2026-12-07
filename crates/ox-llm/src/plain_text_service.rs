//! Fixed one-shot service boundary for an explicitly configured development client.
//! Never constructed from the ordinary session/runner configuration loader.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::{config::LlmConfig, plain_text::PlainTextClient};

pub const MAX_INPUT_BYTES: usize = 16 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEADLINE: Duration = Duration::from_secs(60);

/// Separate, explicit opt-in; no environment or project configuration lookup.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentTextConfig {
    pub enabled: bool,
    pub llm: LlmConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextRequest {
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct TextResponse {
    pub text: String,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextServiceError {
    #[error("development text capability unavailable")]
    Unavailable,
    #[error("text must contain 1 to 16384 bytes and not be blank")]
    InvalidInput,
    #[error("another text request is in progress")]
    Busy,
    #[error("text generation timed out")]
    Timeout,
    #[error("text generation failed")]
    Provider,
    #[error("text response exceeds limit")]
    OutputTooLarge,
}

/// Only exposes text-in/text-out. No session, tools, context or routing arguments.
pub struct DevelopmentTextService {
    client: PlainTextClient,
    active: Semaphore,
    deadline: Duration,
}

impl DevelopmentTextService {
    pub fn new(config: DevelopmentTextConfig) -> Result<Self, TextServiceError> {
        if !config.enabled
            || !config.llm.builtins.is_empty()
            || config.llm.providers.len() != 1
            || !config.llm.models.is_empty()
        {
            return Err(TextServiceError::Unavailable);
        }
        let (provider, model) = config
            .llm
            .default_model
            .as_deref()
            .and_then(|name| name.split_once('/'))
            .ok_or(TextServiceError::Unavailable)?;
        if model.trim().is_empty() || !config.llm.providers.contains_key(provider) {
            return Err(TextServiceError::Unavailable);
        }
        let client =
            PlainTextClient::new(&config.llm).map_err(|_| TextServiceError::Unavailable)?;
        Ok(Self {
            client,
            active: Semaphore::new(1),
            deadline: DEADLINE,
        })
    }

    pub async fn generate(&self, request: TextRequest) -> Result<TextResponse, TextServiceError> {
        if request.text.len() > MAX_INPUT_BYTES || request.text.trim().is_empty() {
            return Err(TextServiceError::InvalidInput);
        }
        let _permit = self
            .active
            .try_acquire()
            .map_err(|_| TextServiceError::Busy)?;
        let text = tokio::time::timeout(self.deadline, self.client.generate(&request.text))
            .await
            .map_err(|_| TextServiceError::Timeout)?
            .map_err(|_| TextServiceError::Provider)?;
        if text.len() > MAX_OUTPUT_BYTES {
            return Err(TextServiceError::OutputTooLarge);
        }
        Ok(TextResponse { text })
    }
}
