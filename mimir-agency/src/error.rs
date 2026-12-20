//! Agency error type.

use thiserror::Error;

/// Errors returned by the agency layer.
#[derive(Debug, Error)]
pub enum AgencyError {
    /// A SQLite / ledger failure.
    #[error("ledger error: {0}")]
    Ledger(String),
    /// A memory backend failure.
    #[error(transparent)]
    Memory(#[from] mimir_memory::MemoryError),
    /// A rule was invalid or a rule set could not be loaded.
    #[error("rule error: {0}")]
    Rule(String),
    /// The requested record does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The requested operation is not valid in the record's current state.
    #[error("invalid state: {0}")]
    InvalidState(String),
    /// The caller supplied an invalid value.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A bounded agent run failed.
    #[error("agent run failed: {0}")]
    Agent(String),
    /// Delivering a notification failed.
    #[error("notification failed: {0}")]
    Notify(String),
    /// Executing a delivery action (email draft, Home Assistant, calendar)
    /// failed.
    #[error("delivery failed: {0}")]
    Delivery(String),
    /// A filesystem operation failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<sqlx::Error> for AgencyError {
    fn from(err: sqlx::Error) -> Self {
        Self::Ledger(err.to_string())
    }
}
