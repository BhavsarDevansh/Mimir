//! Memory request and response types.
//!
//! These are Mimir's own types, independent of the Hindsight wire format:
//! the adapter in [`crate::hindsight`] translates between the two.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by a [`Memory`](crate::Memory) implementation.
#[derive(Debug, Error)]
pub enum MemoryError {
    /// The backend could not be reached or the request timed out.
    #[error("memory backend request failed: {0}")]
    Http(String),
    /// The backend answered with an error status.
    #[error("memory backend returned HTTP {status}: {body}")]
    Backend {
        /// HTTP status code.
        status: u16,
        /// Short, truncated response body for diagnostics.
        body: String,
    },
    /// The backend answered with something that could not be interpreted.
    #[error("memory backend returned an unexpected response: {0}")]
    Unexpected(String),
    /// The caller supplied an invalid request (caught before any network call).
    #[error("invalid memory request: {0}")]
    Invalid(String),
}

/// The three fact kinds Hindsight stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactType {
    /// A fact about the world extracted from a retained document.
    World,
    /// Something that happened to the user (a session, an event).
    Experience,
    /// A consolidated observation synthesized from raw facts.
    Observation,
}

impl FactType {
    /// The lowercase wire value Hindsight expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Experience => "experience",
            Self::Observation => "observation",
        }
    }
}

/// How a recall tag filter combines multiple tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagMatch {
    /// Any tag matches (includes untagged memories).
    #[default]
    Any,
    /// All tags match (includes untagged memories).
    All,
    /// Any tag matches (excludes untagged memories).
    AnyStrict,
    /// All tags match (excludes untagged memories).
    AllStrict,
    /// Tag set matches exactly.
    Exact,
}

impl TagMatch {
    /// The lowercase wire value Hindsight expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::All => "all",
            Self::AnyStrict => "any_strict",
            Self::AllStrict => "all_strict",
            Self::Exact => "exact",
        }
    }
}

/// How much retrieval work (and LLM budget) a recall or reflect call may spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Budget {
    /// Cheapest retrieval pass.
    Low,
    /// Balanced retrieval pass (Hindsight's recall default).
    Mid,
    /// Most thorough retrieval pass.
    High,
}

impl Budget {
    /// The lowercase wire value Hindsight expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Mid => "mid",
            Self::High => "high",
        }
    }
}

/// One item inside a [`RetainDoc`].
///
/// `content` is human-readable prose only — anything bookkeeping-shaped goes
/// in `context` or `metadata`, never in the content, because Hindsight's
/// extraction treats content text as things to remember about the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetainItem {
    /// The prose to remember.
    pub content: String,
    /// Free-text context explaining what this item is (shown alongside it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// When the described thing occurred (used for temporal recall).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
    /// Item-level tags (the document's tags are merged in before sending).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Structured, non-content bookkeeping.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Entity-name hints for Hindsight's entity graph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<String>,
}

impl RetainItem {
    /// Create an item from its prose content.
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            context: None,
            timestamp: None,
            tags: Vec::new(),
            metadata: BTreeMap::new(),
            entities: Vec::new(),
        }
    }

    /// Set the item's context.
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    /// Set the item's occurrence timestamp.
    pub fn with_timestamp(mut self, timestamp: DateTime<Utc>) -> Self {
        self.timestamp = Some(timestamp);
        self
    }

    /// Add a tag to the item.
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Add a metadata entry to the item.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Add an entity hint to the item.
    pub fn with_entity(mut self, entity: impl Into<String>) -> Self {
        self.entities.push(entity.into());
        self
    }
}

/// A document to retain: a stable identity, its items, and tags shared by all
/// of them.
///
/// Re-retaining the same `document_id` replaces the previous document (the
/// Hindsight `update_mode = "replace"` default), so connector re-syncs are
/// idempotent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetainDoc {
    /// Stable document identity (see [`crate::conventions::document_id`]).
    pub document_id: String,
    /// The items that make up the document.
    pub items: Vec<RetainItem>,
    /// Tags applied to every item in the document.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Wait for Hindsight to finish extraction before returning (`async = false`).
    #[serde(default)]
    pub wait: bool,
}

impl RetainDoc {
    /// Start a document with the given stable identity.
    pub fn new(document_id: impl Into<String>) -> Self {
        Self {
            document_id: document_id.into(),
            items: Vec::new(),
            tags: Vec::new(),
            wait: false,
        }
    }

    /// Append an item.
    pub fn item(mut self, item: RetainItem) -> Self {
        self.items.push(item);
        self
    }

    /// Append a prose item.
    pub fn text(mut self, content: impl Into<String>) -> Self {
        self.items.push(RetainItem::new(content));
        self
    }

    /// Add a document-level tag (deduplicated when merged).
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        let tag = tag.into();
        if !self.tags.contains(&tag) {
            self.tags.push(tag);
        }
        self
    }

    /// Wait for extraction to complete before returning.
    pub fn wait(mut self, wait: bool) -> Self {
        self.wait = wait;
        self
    }

    /// Validate the document before it leaves Mimir.
    ///
    /// Rejects empty content, whitespace in document ids or tags, and
    /// oversized ids — the cheap invariant checks that keep the shared bank
    /// clean.
    pub fn validate(&self) -> Result<(), MemoryError> {
        if self.document_id.is_empty() {
            return Err(MemoryError::Invalid("document_id is empty".into()));
        }
        if self.document_id.len() > 200 {
            return Err(MemoryError::Invalid(format!(
                "document_id is too long ({} chars, max 200)",
                self.document_id.len()
            )));
        }
        if self.document_id.chars().any(char::is_whitespace) {
            return Err(MemoryError::Invalid(format!(
                "document_id `{}` contains whitespace",
                self.document_id
            )));
        }
        if self.items.is_empty() {
            return Err(MemoryError::Invalid(format!(
                "document `{}` has no items",
                self.document_id
            )));
        }
        for tag in &self.tags {
            validate_tag(tag)?;
        }
        for (index, item) in self.items.iter().enumerate() {
            if item.content.trim().is_empty() {
                return Err(MemoryError::Invalid(format!(
                    "document `{}` item {index} has empty content",
                    self.document_id
                )));
            }
            for tag in &item.tags {
                validate_tag(tag)?;
            }
        }
        Ok(())
    }
}

/// Tags must be non-empty and carry no whitespace.
pub(crate) fn validate_tag(tag: &str) -> Result<(), MemoryError> {
    if tag.is_empty() {
        return Err(MemoryError::Invalid("tag is empty".into()));
    }
    if tag.chars().any(char::is_whitespace) {
        return Err(MemoryError::Invalid(format!(
            "tag `{tag}` contains whitespace"
        )));
    }
    Ok(())
}

/// Receipt returned by a successful retain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetainReceipt {
    /// The document identity that was retained.
    pub document_id: String,
    /// Backend operation id when the retain ran asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// Number of items accepted.
    pub items_count: usize,
    /// Whether the backend accepted the retain asynchronously.
    pub accepted_async: bool,
}

/// A recall request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallQuery {
    /// Natural-language query.
    pub query: String,
    /// Restrict to fact types (empty = all).
    #[serde(default)]
    pub types: Vec<FactType>,
    /// Restrict by tags (empty = all).
    #[serde(default)]
    pub tags: Vec<String>,
    /// How the tags combine.
    #[serde(default)]
    pub tags_match: TagMatch,
    /// Maximum tokens of results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Retrieval budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// Anchor for relative temporal expressions in the query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_timestamp: Option<DateTime<Utc>>,
    /// Prefer consolidated observations over their source facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_observations: Option<bool>,
}

impl RecallQuery {
    /// Create a query for the given text.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            types: Vec::new(),
            tags: Vec::new(),
            tags_match: TagMatch::default(),
            max_tokens: None,
            budget: None,
            query_timestamp: None,
            prefer_observations: None,
        }
    }

    /// Restrict the query to a set of tags (ANY match).
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Set how tags combine.
    pub fn with_tag_match(mut self, tag_match: TagMatch) -> Self {
        self.tags_match = tag_match;
        self
    }

    /// Set the result token budget.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Set the retrieval budget.
    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = Some(budget);
        self
    }
}

/// One recalled memory, reduced to what Mimir needs: text, an opaque id for
/// citation/audit, and provenance hints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// Opaque backend memory id (used in decisions and audit).
    pub id: String,
    /// The fact text.
    pub text: String,
    /// Fact type (`world` / `experience` / `observation`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_type: Option<String>,
    /// The memory's context, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The document this memory came from, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    /// Tags attached to the memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Backend relevance score, if returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// When the memory was mentioned, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned_at: Option<String>,
}

/// A reflect request: an LLM-synthesized answer over the bank's memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectQuery {
    /// The question to reflect on.
    pub query: String,
    /// Scope reflection by tags (empty = whole bank).
    #[serde(default)]
    pub tags: Vec<String>,
    /// How the tags combine.
    #[serde(default)]
    pub tags_match: TagMatch,
    /// Retrieval budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// Maximum tokens of generated answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional JSON Schema; when set, Hindsight also returns a parsed object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<serde_json::Value>,
    /// Ask Hindsight to return the facts the answer was based on.
    #[serde(default)]
    pub include_facts: bool,
}

impl ReflectQuery {
    /// Create a reflect query from its question text.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            tags: Vec::new(),
            tags_match: TagMatch::default(),
            budget: None,
            max_tokens: None,
            response_schema: None,
            include_facts: false,
        }
    }

    /// Scope the reflection by tags.
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Set the retrieval budget.
    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = Some(budget);
        self
    }

    /// Request fact citations alongside the answer.
    pub fn include_facts(mut self) -> Self {
        self.include_facts = true;
        self
    }
}

/// A reflect response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reflection {
    /// The synthesized markdown answer.
    pub text: String,
    /// Parsed structured output when a `response_schema` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<serde_json::Value>,
    /// The memories the answer was based on (empty unless requested).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

/// A precomputed living document Hindsight maintains for the bank.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MentalModel {
    /// The model's id.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// The model's content, if it has been generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// When the model last refreshed, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refreshed_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_a_well_formed_document() {
        let doc = RetainDoc::new("mimir:calendar:caldav1:event-1")
            .tag("src:calendar")
            .tag("dom:travel")
            .item(RetainItem::new("Flight NZ123 leaves at 09:00").with_tag("kind:flight"));
        assert!(doc.validate().is_ok());
    }

    #[test]
    fn validate_rejects_empty_content() {
        let doc = RetainDoc::new("mimir:test:1").text("   ");
        assert!(matches!(doc.validate(), Err(MemoryError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_whitespace_in_document_id() {
        let doc = RetainDoc::new("mimir:test:has space").text("hello");
        assert!(matches!(doc.validate(), Err(MemoryError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_whitespace_in_tags() {
        let doc = RetainDoc::new("mimir:test:1").tag("bad tag").text("hello");
        assert!(matches!(doc.validate(), Err(MemoryError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_a_document_with_no_items() {
        let doc = RetainDoc::new("mimir:test:empty");
        assert!(matches!(doc.validate(), Err(MemoryError::Invalid(_))));
    }

    #[test]
    fn doc_tags_are_deduplicated() {
        let doc = RetainDoc::new("mimir:test:1")
            .tag("src:calendar")
            .tag("src:calendar");
        assert_eq!(doc.tags, vec!["src:calendar"]);
    }
}
