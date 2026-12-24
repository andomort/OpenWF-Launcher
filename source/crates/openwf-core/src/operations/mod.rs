//! Durable state for mutating installer operations.
//!
//! A journal record records intent and phase, not a promise that filesystem
//! changes are transactional. The executor must write progress here before
//! moving to a new phase and must never report `Ready` for an unverified tree.

mod model;
mod store;

pub use model::{
    OPERATION_SCHEMA_VERSION, OperationError, OperationIdError, OperationJournalError,
    OperationKind, OperationPhase, OperationRecord, OperationTransitionError,
    validate_operation_id,
};
pub use store::OperationJournal;
