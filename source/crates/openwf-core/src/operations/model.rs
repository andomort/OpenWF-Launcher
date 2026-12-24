use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::file_names::is_windows_reserved_device_name;

/// Format version for journal records written by this crate.
pub const OPERATION_SCHEMA_VERSION: u32 = 1;

/// Mutating operation classes. Read-only checks do not create operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OperationKind {
    Install,
    Repair,
}

/// Ordered phases of an install or repair. Terminal phases never transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OperationPhase {
    Planned,
    Acquiring,
    Inspecting,
    Staging,
    Verifying,
    Ready,
    Failed,
    Cancelled,
}

impl OperationPhase {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Ready | Self::Failed | Self::Cancelled)
    }

    /// Strict forward flow; any active phase may fail or be cancelled.
    pub const fn can_transition_to(self, next: Self) -> bool {
        use OperationPhase::*;
        match self {
            Planned => matches!(next, Acquiring | Failed | Cancelled),
            Acquiring => matches!(next, Inspecting | Failed | Cancelled),
            Inspecting => matches!(next, Staging | Failed | Cancelled),
            Staging => matches!(next, Verifying | Failed | Cancelled),
            Verifying => matches!(next, Ready | Failed | Cancelled),
            Ready | Failed | Cancelled => false,
        }
    }
}

/// Stable operation identifier errors, including traversal prevention.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OperationIdError {
    #[error("operation ID must be 1 to 128 ASCII letters, digits, hyphens, or underscores")]
    Invalid,
}

/// Validate an operation ID before it can become a journal file name.
pub fn validate_operation_id(id: &str) -> Result<(), OperationIdError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || is_windows_reserved_device_name(id)
    {
        return Err(OperationIdError::Invalid);
    }
    Ok(())
}

/// Typed failure captured with an operation. Detail is local diagnostic text;
/// callers must not put passwords or authentication tokens in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
}

/// One durable operation record. Updates replace this whole value atomically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationRecord {
    pub schema_version: u32,
    pub id: String,
    pub kind: OperationKind,
    pub catalog_id: Option<String>,
    pub target: String,
    pub phase: OperationPhase,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub message: Option<String>,
    pub error: Option<OperationError>,
}

impl OperationRecord {
    /// Create a `Planned` record. The caller supplies a fresh validated ID.
    pub fn new(
        id: impl Into<String>,
        kind: OperationKind,
        catalog_id: Option<String>,
        target: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<Self, OperationIdError> {
        let id = id.into();
        validate_operation_id(&id)?;
        Ok(Self {
            schema_version: OPERATION_SCHEMA_VERSION,
            id,
            kind,
            catalog_id,
            target: target.into(),
            phase: OperationPhase::Planned,
            created_at: now,
            updated_at: now,
            message: None,
            error: None,
        })
    }

    /// Advance the phase, appending a human-readable status line without
    /// mutating the record if the transition is invalid.
    pub fn transition(
        &mut self,
        next: OperationPhase,
        message: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<(), OperationTransitionError> {
        if !self.phase.can_transition_to(next) {
            return Err(OperationTransitionError {
                from: self.phase,
                to: next,
            });
        }
        self.phase = next;
        self.updated_at = now;
        self.message = message;
        Ok(())
    }

    /// Record a failure from any active phase. Terminal records stay immutable.
    pub fn fail(
        &mut self,
        error: OperationError,
        now: DateTime<Utc>,
    ) -> Result<(), OperationTransitionError> {
        let next = OperationPhase::Failed;
        if !self.phase.can_transition_to(next) {
            return Err(OperationTransitionError {
                from: self.phase,
                to: next,
            });
        }
        self.phase = next;
        self.updated_at = now;
        self.error = Some(error);
        Ok(())
    }
}

/// Rejected out-of-order operation phase change.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("operation cannot change from {from:?} to {to:?}")]
pub struct OperationTransitionError {
    pub from: OperationPhase,
    pub to: OperationPhase,
}

/// Journal persistence failures. File contents and IDs are untrusted input.
#[derive(Debug, Error)]
pub enum OperationJournalError {
    #[error("invalid operation ID: {0}")]
    InvalidId(#[from] OperationIdError),
    #[error("operation already exists: {0}")]
    AlreadyExists(String),
    #[error("operation was not found: {0}")]
    NotFound(String),
    #[error("operation journal schema {0} is newer than this application")]
    UnsupportedSchema(u32),
    #[error("operation journal I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("operation journal record is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::validate_operation_id;

    #[test]
    fn operation_ids_reject_windows_reserved_device_names() {
        assert!(validate_operation_id("install-44_20261221").is_ok());
        for reserved in ["CON", "con", "NUL", "COM1", "lpt9"] {
            assert!(
                validate_operation_id(reserved).is_err(),
                "accepted {reserved}"
            );
        }
    }
}
