//! The `Memory` trait: Mimir's only view of the memory backend.

use async_trait::async_trait;

use crate::types::{
    Evidence, MemoryError, MentalModel, RecallQuery, ReflectQuery, Reflection, RetainDoc,
    RetainReceipt,
};

/// Mimir's memory boundary.
///
/// Four verbs, all Mimir-owned types: retain a document, recall evidence,
/// reflect a synthesized answer, and read a precomputed mental model.
/// Implementations translate to and from whatever backend backs the bank.
#[async_trait]
pub trait Memory: Send + Sync {
    /// Retain a document. Retaining the same document id replaces the
    /// previous document.
    async fn retain(&self, doc: RetainDoc) -> Result<RetainReceipt, MemoryError>;

    /// Recall evidence relevant to a query, optionally scoped by tags.
    async fn recall(&self, query: RecallQuery) -> Result<Vec<Evidence>, MemoryError>;

    /// Ask the backend to synthesize an answer over memory.
    async fn reflect(&self, query: ReflectQuery) -> Result<Reflection, MemoryError>;

    /// Read a precomputed mental model by id. Returns `Ok(None)` when the
    /// model does not exist.
    async fn mental_model(&self, id: &str) -> Result<Option<MentalModel>, MemoryError>;

    /// Delete a document and everything derived from it.
    ///
    /// Idempotent: deleting a document that does not exist (anymore) succeeds.
    async fn delete_document(&self, document_id: &str) -> Result<(), MemoryError>;
}
