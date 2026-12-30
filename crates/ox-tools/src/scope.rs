//! Runtime scope admission for workspace mutations.
//!
//! The gate is deliberately independent of prompts and review text. A caller
//! must install an approved criterion explicitly; missing approval or a
//! non-approved status rejects the mutation.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeStatus {
    Blocked,
    DesignGap,
    Approved { criteria: BTreeSet<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    Blocked,
    DesignGap,
    MissingCriterion,
    CriterionNotApproved(String),
}

impl fmt::Display for ScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked => formatter.write_str("scope is blocked; write approval is unavailable"),
            Self::DesignGap => {
                formatter.write_str("scope has a design gap; write approval is unavailable")
            }
            Self::MissingCriterion => formatter.write_str("write requires an approved criterion"),
            Self::CriterionNotApproved(criterion) => {
                write!(
                    formatter,
                    "criterion `{criterion}` is not approved for writing"
                )
            }
        }
    }
}

impl std::error::Error for ScopeError {}

#[derive(Clone)]
pub struct ScopeGate {
    status: Arc<RwLock<ScopeStatus>>,
}

impl Default for ScopeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopeGate {
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: Arc::new(RwLock::new(ScopeStatus::Blocked)),
        }
    }

    pub fn set_status(&self, status: ScopeStatus) {
        *self
            .status
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status;
    }

    #[must_use]
    pub fn status(&self) -> ScopeStatus {
        self.status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn authorize(&self, criterion: Option<&str>) -> Result<(), ScopeError> {
        let criterion = criterion
            .map(str::trim)
            .filter(|criterion| !criterion.is_empty())
            .ok_or(ScopeError::MissingCriterion)?;
        match &*self
            .status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            ScopeStatus::Blocked => Err(ScopeError::Blocked),
            ScopeStatus::DesignGap => Err(ScopeError::DesignGap),
            ScopeStatus::Approved { criteria } if criteria.contains(criterion) => Ok(()),
            ScopeStatus::Approved { .. } => {
                Err(ScopeError::CriterionNotApproved(criterion.to_owned()))
            }
        }
    }
}

impl fmt::Debug for ScopeGate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScopeGate")
            .field("status", &self.status())
            .finish()
    }
}

pub(crate) fn criterion_error(error: ScopeError) -> String {
    format!("Write denied by ScopeGate: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approved() -> ScopeGate {
        let gate = ScopeGate::new();
        gate.set_status(ScopeStatus::Approved {
            criteria: ["criterion-1".to_owned()].into_iter().collect(),
        });
        gate
    }

    #[test]
    fn default_gate_blocks_without_approval() {
        assert_eq!(
            ScopeGate::new().authorize(Some("criterion-1")),
            Err(ScopeError::Blocked)
        );
    }

    #[test]
    fn design_gap_blocks_without_fallback() {
        let gate = ScopeGate::new();
        gate.set_status(ScopeStatus::DesignGap);
        assert_eq!(
            gate.authorize(Some("criterion-1")),
            Err(ScopeError::DesignGap)
        );
    }

    #[test]
    fn approved_gate_requires_the_exact_criterion() {
        let gate = approved();
        assert_eq!(gate.authorize(None), Err(ScopeError::MissingCriterion));
        assert_eq!(
            gate.authorize(Some("criterion-2")),
            Err(ScopeError::CriterionNotApproved("criterion-2".to_owned()))
        );
        assert_eq!(gate.authorize(Some(" criterion-1 ")), Ok(()));
    }
}
