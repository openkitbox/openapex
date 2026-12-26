//! Wire-facing automation types.
//!
//! These types mirror upstream `Automation` schema (`automation.ts`) so tools,
//! HTTP and the scheduler share one validation point. Unknown keys are rejected
//! at deserialization: dropping a key such as `to.subagent` would silently
//! change where an unattended prompt runs.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Versioned, bounded authorization receipt persisted with an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UnattendedGrant {
    pub version: u16,
    pub owner_session: String,
    pub owner_agent: String,
    pub shell: bool,
    pub execute: bool,
    pub tools: Vec<String>,
    pub sessions: Vec<String>,
    pub subagents: Vec<String>,
}

impl UnattendedGrant {
    pub const VERSION: u16 = 1;
    const MAX_OWNER_FIELD_BYTES: usize = 256;
    const MAX_LIST_ITEM_BYTES: usize = 256;
    const MAX_TOTAL_STRING_BYTES: usize = 64 * 1024;
    const MAX_TOTAL_ELEMENTS: usize = 256;

    pub fn parse(raw: &str, owner_session: &str, owner_agent: &str) -> Result<Self> {
        let grant: Self = serde_json::from_str(raw)?;
        grant.validate(owner_session, owner_agent)?;
        Ok(grant)
    }

    pub fn validate(&self, owner_session: &str, owner_agent: &str) -> Result<()> {
        ensure!(
            self.version == Self::VERSION,
            "unknown unattended grant version"
        );
        ensure!(
            self.owner_session == owner_session,
            "unattended grant owner mismatch"
        );
        ensure!(
            self.owner_agent == owner_agent,
            "unattended grant agent mismatch"
        );
        ensure!(
            !self.owner_session.trim().is_empty(),
            "unattended grant owner is empty"
        );
        ensure!(
            !self.owner_agent.trim().is_empty(),
            "unattended grant agent is empty"
        );
        ensure!(
            self.owner_session.len() <= Self::MAX_OWNER_FIELD_BYTES,
            "unattended grant owner session is too long"
        );
        ensure!(
            self.owner_agent.len() <= Self::MAX_OWNER_FIELD_BYTES,
            "unattended grant owner agent is too long"
        );
        ensure!(
            self.tools.len() <= 128,
            "unattended grant has too many tools"
        );
        ensure!(
            self.sessions.len() <= 128,
            "unattended grant has too many sessions"
        );
        ensure!(
            self.subagents.len() <= 128,
            "unattended grant has too many subagents"
        );

        let total_elements = self
            .tools
            .len()
            .checked_add(self.sessions.len())
            .and_then(|total| total.checked_add(self.subagents.len()))
            .ok_or_else(|| anyhow::anyhow!("unattended grant element count overflow"))?;
        ensure!(
            total_elements <= Self::MAX_TOTAL_ELEMENTS,
            "unattended grant has too many total elements"
        );

        let mut total_string_bytes = self
            .owner_session
            .len()
            .checked_add(self.owner_agent.len())
            .ok_or_else(|| anyhow::anyhow!("unattended grant string size overflow"))?;
        for (kind, values) in [
            ("tool", &self.tools),
            ("session", &self.sessions),
            ("subagent", &self.subagents),
        ] {
            for value in values {
                ensure!(
                    value.len() <= Self::MAX_LIST_ITEM_BYTES,
                    "unattended grant {kind} is too long"
                );
                total_string_bytes = total_string_bytes
                    .checked_add(value.len())
                    .ok_or_else(|| anyhow::anyhow!("unattended grant string size overflow"))?;
            }
        }
        ensure!(
            total_string_bytes <= Self::MAX_TOTAL_STRING_BYTES,
            "unattended grant has too many total string bytes"
        );
        Ok(())
    }
}

/// When an automation fires. Wall-clock triggers carry an IANA zone; `event`
/// triggers subscribe to a connected MCP server instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Trigger {
    At {
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
    Every {
        every: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
    /// A cron expression without either its own zone or a configured one is
    /// invalid: the next occurrence cannot be computed deterministically.
    Cron {
        cron: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
    Event {
        server: String,
        event: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
    },
}

impl Trigger {
    /// The explicitly configured zone, if the trigger carries one.
    #[must_use]
    pub fn tz(&self) -> Option<&str> {
        match self {
            Self::At { tz, .. } | Self::Every { tz, .. } | Self::Cron { tz, .. } => tz.as_deref(),
            Self::Event { .. } => None,
        }
    }

    /// Validate the trigger before it is persisted. `default_tz` is the
    /// configured fallback (the server's local zone is resolved by the caller).
    pub fn validate(&self, default_tz: Option<&str>) -> Result<()> {
        match self {
            Self::At { at, tz } => {
                ensure!(!at.trim().is_empty(), "trigger.at must not be empty");
                validate_tz(tz.as_deref().or(default_tz))
            }
            Self::Every { every, tz } => {
                ensure!(!every.trim().is_empty(), "trigger.every must not be empty");
                validate_tz(tz.as_deref().or(default_tz))
            }
            Self::Cron { cron, tz } => {
                ensure!(!cron.trim().is_empty(), "trigger.cron must not be empty");
                let Some(zone) = tz.as_deref().or(default_tz) else {
                    bail!("trigger.cron requires a timezone");
                };
                validate_tz(Some(zone))
            }
            Self::Event { server, event, .. } => {
                ensure!(
                    !server.trim().is_empty(),
                    "trigger.server must not be empty"
                );
                ensure!(!event.trim().is_empty(), "trigger.event must not be empty");
                Ok(())
            }
        }
    }
}

fn validate_tz(tz: Option<&str>) -> Result<()> {
    let Some(tz) = tz else { return Ok(()) };
    ensure!(!tz.trim().is_empty(), "timezone must not be empty");
    ensure!(
        jiff::tz::TimeZone::get(tz).is_ok(),
        "unknown IANA timezone: {tz}"
    );
    Ok(())
}

/// Where a prompt action goes. Exactly one field is present: the serde
/// `deny_unknown_fields` on each variant makes `{session, subagent}` fail
/// instead of silently selecting one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "target must have exactly one of session or subagent"
)]
pub enum Target {
    Session { session: String },
    Subagent { subagent: String },
}

impl Target {
    /// Resolve an omitted prompt destination to the session that created the
    /// automation. Upstream stores the resolved target on every prompt action.
    #[must_use]
    pub fn or_owner(target: Option<Self>, owner_session: Option<&str>) -> Option<Self> {
        target.or_else(|| {
            owner_session.map(|session| Self::Session {
                session: session.to_owned(),
            })
        })
    }
}

/// What an automation does when it fires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    Prompt {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<Target>,
    },
    Code {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
    },
    Shell {
        command: String,
    },
}

impl Action {
    /// Materialize an omitted prompt target as its creating session before an
    /// action is persisted or returned, matching upstream `Automation.Action`.
    #[must_use]
    pub fn with_default_target(self, owner_session: Option<&str>) -> Self {
        match self {
            Self::Prompt { prompt, to } => Self::Prompt {
                prompt,
                to: Target::or_owner(to, owner_session),
            },
            other => other,
        }
    }

    /// Reject empty programs and commands before they reach an executor.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Prompt { prompt, to } => {
                ensure!(!prompt.trim().is_empty(), "action.prompt must not be empty");
                if let Some(Target::Session { session }) = to {
                    ensure!(
                        !session.trim().is_empty(),
                        "target.session must not be empty"
                    );
                }
                if let Some(Target::Subagent { subagent }) = to {
                    ensure!(
                        !subagent.trim().is_empty(),
                        "target.subagent must not be empty"
                    );
                }
                Ok(())
            }
            Self::Code { code, .. } => {
                ensure!(!code.trim().is_empty(), "action.code must not be empty");
                Ok(())
            }
            Self::Shell { command } => {
                ensure!(
                    !command.trim().is_empty(),
                    "action.command must not be empty"
                );
                Ok(())
            }
        }
    }
}

/// Lifecycle of an automation, persisted on the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Paused,
    Done,
}

impl Status {
    /// Stable database/wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
        }
    }

    /// Parse a persisted status, failing closed on an unknown value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// Result of the most recent run, persisted on the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Fired,
    Late,
    Skipped,
    Disabled,
    Failed,
    Expired,
}

impl Outcome {
    /// Stable database/wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fired => "fired",
            Self::Late => "late",
            Self::Skipped => "skipped",
            Self::Disabled => "disabled",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }

    /// Parse a persisted outcome, failing closed on an unknown value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "fired" => Some(Self::Fired),
            "late" => Some(Self::Late),
            "skipped" => Some(Self::Skipped),
            "disabled" => Some(Self::Disabled),
            "failed" => Some(Self::Failed),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// One optional hand-off from a `code` action. A code program cannot choose a
/// session by id; it may only name a permitted subagent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeSend {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<CodeSendTarget>,
    pub prompt: String,
}

/// The only target a code action may address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeSendTarget {
    pub subagent: String,
}

/// The strict return shape of a `code` action. `null` means "do nothing".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<CodeSend>,
}

impl CodeResult {
    /// Decode a runtime return value, rejecting unknown keys and empty sends.
    /// A rejected send must commit neither state nor `done`, so validation is
    /// all-or-nothing.
    pub fn decode(value: &Value) -> Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        let result: Self = serde_json::from_value(value.clone())?;
        if let Some(send) = &result.send {
            ensure!(
                !send.prompt.trim().is_empty(),
                "send.prompt must not be empty"
            );
            if let Some(to) = &send.to {
                ensure!(
                    !to.subagent.trim().is_empty(),
                    "send.to.subagent must not be empty"
                );
            }
        }
        Ok(Some(result))
    }
}

/// Creation and update timestamps in epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeInfo {
    pub created: i64,
    pub updated: i64,
}

/// A requested timeout change on create or update. Updates that omit the
/// field keep the previous value; `false` on the wire clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeoutChange {
    Set(String),
    Clear,
}

fn running_is_skipped(running: &Option<bool>) -> bool {
    !matches!(running, Some(true))
}

/// Public automation snapshot, shared by HTTP, tools and the scheduler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Info {
    pub id: String,
    pub name: String,
    #[serde(rename = "projectID")]
    pub project_id: String,
    #[serde(rename = "sessionID", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub directory: String,
    pub trigger: Trigger,
    pub tz: String,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_due_at: Option<i64>,
    pub run_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// Server-side run indicator; never persisted in the database.
    #[serde(default, skip_serializing_if = "running_is_skipped")]
    pub running: Option<bool>,
    /// Durable authorization receipt loaded with the row; never exposed on the wire.
    #[serde(skip)]
    pub grant: Option<UnattendedGrant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    pub time: TimeInfo,
}
