//! Shared pure create/update planning for automations.
//!
//! HTTP and the in-process tools call this module with their existing expiry
//! and interval spellings; it never touches storage, sessions or permissions.

use std::fmt;
use std::str::FromStr;

use anyhow::{Result, bail, ensure};
use ox_automation::cron::Cron;
use ox_automation::decision;
use ox_automation::duration::resolve_timeout;
use ox_automation::types::{Action, Info, Status, TimeInfo, TimeoutChange, Trigger};
use ox_schema::id;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use serde_json::Value;

/// A field whose update may either set a string or clear the stored value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Clearable {
    Set(String),
    Clear,
}

impl Clearable {
    pub(crate) fn timeout_change(self) -> TimeoutChange {
        match self {
            Self::Set(value) => TimeoutChange::Set(value),
            Self::Clear => TimeoutChange::Clear,
        }
    }
}

/// `state` distinguishes an omitted field (keep) from `null` (clear) and any
/// other JSON value (replace).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StateChange {
    Clear,
    Set(Value),
}

/// Deserialize a string or `false`; `true` and `null` are rejected.
pub(crate) fn deserialize_clearable<'de, D>(deserializer: D) -> Result<Option<Clearable>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ClearableVisitor;

    impl<'de> Visitor<'de> for ClearableVisitor {
        type Value = Option<Clearable>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string or false")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            Ok(Some(Clearable::Set(value.to_owned())))
        }

        fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
            Ok(Some(Clearable::Set(value)))
        }

        fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
            if value {
                Err(E::custom("expected a string or false"))
            } else {
                Ok(Some(Clearable::Clear))
            }
        }
    }

    deserializer.deserialize_any(ClearableVisitor)
}

fn deserialize_state<'de, D>(deserializer: D) -> Result<Option<StateChange>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(Some(if value.is_null() {
        StateChange::Clear
    } else {
        StateChange::Set(value)
    }))
}

/// Validated fields for a new automation. The caller resolves project,
/// owner session and directory before planning.
pub(crate) struct CreateFields {
    pub name: String,
    pub trigger: Trigger,
    pub action: Action,
    pub expires: Option<String>,
    pub timeout: Option<TimeoutChange>,
    pub state: Option<Value>,
}

/// Project/session context for a new automation.
pub(crate) struct CreateScope<'a> {
    pub project_id: &'a str,
    pub session_id: Option<&'a str>,
    pub directory: &'a str,
    pub zone: &'a str,
    pub now_ms: i64,
}

/// Partial update as accepted by HTTP and tools. Unknown keys are rejected.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateFields {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub trigger: Option<Trigger>,
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default, deserialize_with = "deserialize_clearable")]
    pub expires: Option<Clearable>,
    #[serde(default, deserialize_with = "deserialize_clearable")]
    pub timeout: Option<Clearable>,
    #[serde(default, deserialize_with = "deserialize_state")]
    pub state: Option<StateChange>,
}

fn parse_duration(input: &str) -> Result<i64> {
    let text = input.trim();
    let split = text
        .find(|character: char| character.is_ascii_alphabetic())
        .ok_or_else(|| anyhow::anyhow!("Invalid duration: {input}"))?;
    let (number, unit) = text.split_at(split);
    let amount: f64 = number
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid duration: {input}"))?;
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "ms" | "millisecond" | "milliseconds" => 1,
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
        "d" | "day" | "days" => 86_400_000,
        "w" | "week" | "weeks" => 604_800_000,
        _ => bail!("Invalid duration: {input}"),
    };
    ensure!(amount > 0.0, "Invalid duration: {input}");
    Ok((amount * factor as f64).round() as i64)
}

/// Upstream `parseTime`: relative `in …`, an offset-bearing RFC 3339 instant,
/// or a civil datetime interpreted in the automation's zone.
pub(crate) fn parse_time(input: &str, zone: &str, now: i64) -> Result<i64> {
    if let Some(relative) = input.trim().strip_prefix("in ") {
        return Ok(now
            .checked_add(parse_duration(relative)?)
            .unwrap_or(i64::MAX));
    }
    if let Ok(timestamp) = jiff::Timestamp::from_str(input.trim()) {
        return Ok(timestamp.as_millisecond());
    }
    let civil = jiff::civil::DateTime::from_str(input.trim())?;
    let zoned = civil.to_zoned_datetime(jiff::tz::TimeZone::get(zone)?)?;
    let timestamp = zoned.timestamp();
    Ok(timestamp.as_millisecond())
}

/// HTTP expiry/trigger spelling.
pub(crate) fn parse_http_time(input: &str, zone: &str, now: i64) -> Result<i64> {
    parse_time(input, zone, now)
}

/// Tool expiry spelling: compact relative durations or an absolute timestamp.
pub(crate) fn parse_tool_expiry(input: &str, _zone: &str, now_ms: i64) -> Result<i64> {
    let raw = input.trim();
    let (amount, unit_ms) = match raw.chars().last() {
        Some('m') => (&raw[..raw.len() - 1], 60_000),
        Some('h') => (&raw[..raw.len() - 1], 3_600_000),
        Some('d') => (&raw[..raw.len() - 1], 86_400_000),
        _ => {
            let stamp: jiff::Timestamp = raw.parse()?;
            return Ok(stamp.as_millisecond());
        }
    };
    let count: i64 = amount.parse()?;
    ensure!(count > 0, "expiry must be in the future");
    Ok(now_ms.saturating_add(count.saturating_mul(unit_ms)))
}

/// HTTP `every` spelling with the existing prompt/non-prompt minimums.
pub(crate) fn http_interval(every: &str, action: &Action) -> Result<i64> {
    let interval = parse_duration(every)?;
    let minimum = if matches!(action, Action::Prompt { .. }) {
        60_000
    } else {
        15_000
    };
    ensure!(
        interval >= minimum,
        "trigger.every is below the {minimum}ms minimum"
    );
    Ok(interval)
}

/// Tool `every` spelling: upstream duration parser without HTTP's minimums.
pub(crate) fn tool_interval(every: &str, _action: &Action) -> Result<i64> {
    decision::parse_every(every)
}

fn due_for(
    trigger: &Trigger,
    zone: &str,
    now: i64,
    action: &Action,
    interval: impl FnOnce(&str, &Action) -> Result<i64>,
) -> Result<Option<i64>> {
    Ok(match trigger {
        Trigger::At { at, .. } => Some(parse_time(at, zone, now)?),
        Trigger::Every { every, .. } => Some(now.saturating_add(interval(every, action)?)),
        Trigger::Cron { cron, .. } => Cron::parse(cron)?.next_after(now, zone)?,
        Trigger::Event { .. } => None,
    })
}

fn expires_first(expires_at: Option<i64>, now: i64, next_due_at: Option<i64>) -> bool {
    expires_at.is_some_and(|expiry| next_due_at.unwrap_or(now) > expiry)
}

pub(crate) fn create_info(
    fields: CreateFields,
    scope: CreateScope<'_>,
    parse_expires: impl FnOnce(&str, &str, i64) -> Result<i64>,
    interval: impl FnOnce(&str, &Action) -> Result<i64>,
) -> Result<Info> {
    ensure!(!fields.name.trim().is_empty(), "name must not be empty");
    fields.trigger.validate(Some(scope.zone))?;
    fields.action.validate()?;
    let timeout = resolve_timeout(&fields.action, fields.timeout.as_ref(), None)?;
    let expires_at = fields
        .expires
        .as_deref()
        .map(|expires| parse_expires(expires, scope.zone, scope.now_ms))
        .transpose()?;
    let next_due_at = due_for(
        &fields.trigger,
        scope.zone,
        scope.now_ms,
        &fields.action,
        interval,
    )?;
    ensure!(
        !expires_first(expires_at, scope.now_ms, next_due_at),
        "The automation expires before it first runs"
    );
    Ok(Info {
        id: id::id("aut"),
        name: fields.name,
        project_id: scope.project_id.to_owned(),
        session_id: scope.session_id.map(str::to_owned),
        directory: scope.directory.to_owned(),
        trigger: fields.trigger,
        tz: scope.zone.to_owned(),
        action: fields.action,
        expires_at,
        status: Status::Active,
        next_due_at,
        run_count: 0,
        last_run_at: None,
        last_outcome: None,
        last_output: None,
        timeout,
        running: None,
        state: fields.state.filter(|value| !value.is_null()),
        time: TimeInfo {
            created: scope.now_ms,
            updated: scope.now_ms,
        },
    })
}

/// Apply a partial update to an existing automation, mirroring upstream
/// `AutomationLifecycle.edit` and `expiresFirst`.
pub(crate) fn apply_update(
    current: &Info,
    fields: UpdateFields,
    default_zone: &str,
    now_ms: i64,
    parse_expires: impl FnOnce(&str, &str, i64) -> Result<i64>,
    interval: impl FnOnce(&str, &Action) -> Result<i64>,
) -> Result<Info> {
    let name = match fields.name {
        Some(name) => {
            ensure!(!name.trim().is_empty(), "name must not be empty");
            name
        }
        None => current.name.clone(),
    };
    let replaced = fields
        .trigger
        .as_ref()
        .is_some_and(|trigger| *trigger != current.trigger);
    let trigger = fields.trigger.unwrap_or_else(|| current.trigger.clone());
    let action = fields.action.unwrap_or_else(|| current.action.clone());
    let zone = if replaced {
        trigger.tz().unwrap_or(default_zone).to_owned()
    } else {
        current.tz.clone()
    };
    trigger.validate(Some(&zone))?;
    action.validate()?;

    let expires_set = matches!(fields.expires, Some(Clearable::Set(_)));
    let expires_present = fields.expires.is_some();
    let expires_at = match fields.expires {
        None => current.expires_at,
        Some(Clearable::Clear) => None,
        Some(Clearable::Set(expires)) => Some(parse_expires(&expires, &zone, now_ms)?),
    };

    let (status, next_due_at) = if replaced {
        let due = due_for(&trigger, &zone, now_ms, &action, interval)?;
        let status = if current.status == Status::Paused {
            Status::Paused
        } else {
            Status::Active
        };
        (status, due)
    } else {
        match current.status {
            Status::Active | Status::Paused => (current.status, current.next_due_at),
            Status::Done => match &trigger {
                Trigger::Event { .. } => {
                    if expires_present {
                        (Status::Active, None)
                    } else {
                        (Status::Done, current.next_due_at)
                    }
                }
                Trigger::At { .. } => (Status::Done, current.next_due_at),
                Trigger::Every { .. } | Trigger::Cron { .. } => {
                    if expires_present {
                        let due = due_for(&trigger, &zone, now_ms, &action, interval)?;
                        (Status::Active, due)
                    } else {
                        (Status::Done, current.next_due_at)
                    }
                }
            },
        }
    };

    if (replaced || expires_set) && expires_first(expires_at, now_ms, next_due_at) {
        bail!("The automation expires before it first runs");
    }

    let timeout = match fields.timeout {
        None => resolve_timeout(&action, None, current.timeout.as_deref())?,
        Some(Clearable::Clear) => resolve_timeout(
            &action,
            Some(&TimeoutChange::Clear),
            current.timeout.as_deref(),
        )?,
        Some(Clearable::Set(value)) => resolve_timeout(
            &action,
            Some(&TimeoutChange::Set(value)),
            current.timeout.as_deref(),
        )?,
    };

    let state = match fields.state {
        None => current.state.clone(),
        Some(StateChange::Clear) => None,
        Some(StateChange::Set(value)) => Some(value),
    };

    Ok(Info {
        id: current.id.clone(),
        name,
        project_id: current.project_id.clone(),
        session_id: current.session_id.clone(),
        directory: current.directory.clone(),
        trigger,
        tz: zone,
        action,
        expires_at,
        status,
        next_due_at,
        run_count: current.run_count,
        last_run_at: current.last_run_at,
        last_outcome: current.last_outcome,
        last_output: current.last_output.clone(),
        timeout,
        running: None,
        state,
        time: TimeInfo {
            created: current.time.created,
            updated: now_ms,
        },
    })
}
