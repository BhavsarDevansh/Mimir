//! An in-memory [`Memory`] implementation for deterministic tests.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::memory::Memory;
use crate::types::{
    Evidence, MemoryError, MentalModel, RecallQuery, ReflectQuery, Reflection, RetainDoc,
    RetainReceipt, TagMatch,
};

#[derive(Debug, Clone)]
struct StoredDoc {
    items: Vec<crate::types::RetainItem>,
    tags: Vec<String>,
}

/// In-memory memory double.
///
/// Retain replaces by document id; recall applies the tag filter and ranks by
/// simple word overlap; reflect concatenates the matching evidence into a
/// deterministic text. Good enough to exercise the agency layer without a
/// network or LLM.
#[derive(Debug, Default)]
pub struct FakeMemory {
    docs: Mutex<BTreeMap<String, StoredDoc>>,
    models: Mutex<BTreeMap<String, MentalModel>>,
    retain_count: Mutex<usize>,
    recall_count: Mutex<usize>,
}

impl FakeMemory {
    /// Create an empty fake memory.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a mental model that [`Memory::mental_model`] will return.
    pub fn insert_mental_model(&self, model: MentalModel) {
        self.models
            .lock()
            .expect("fake memory lock poisoned")
            .insert(model.id.clone(), model);
    }

    /// Number of retained documents currently stored.
    pub fn document_count(&self) -> usize {
        self.docs.lock().expect("fake memory lock poisoned").len()
    }

    /// Number of retain calls received (including replacements).
    pub fn retain_calls(&self) -> usize {
        *self.retain_count.lock().expect("fake memory lock poisoned")
    }

    /// Number of recall calls received.
    pub fn recall_calls(&self) -> usize {
        *self.recall_count.lock().expect("fake memory lock poisoned")
    }

    /// All stored document ids.
    pub fn document_ids(&self) -> Vec<String> {
        self.docs
            .lock()
            .expect("fake memory lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// All tags and content of a stored document, if present.
    pub fn document(&self, document_id: &str) -> Option<(Vec<String>, Vec<String>)> {
        self.docs
            .lock()
            .expect("fake memory lock poisoned")
            .get(document_id)
            .map(|doc| {
                (
                    doc.tags.clone(),
                    doc.items.iter().map(|i| i.content.clone()).collect(),
                )
            })
    }
}

/// Apply the recall tag filter semantics to an item's merged tag set.
pub(crate) fn tags_match(query_tags: &[String], item_tags: &[String], mode: TagMatch) -> bool {
    if query_tags.is_empty() {
        return true;
    }
    match mode {
        TagMatch::Any => item_tags.is_empty() || query_tags.iter().any(|t| item_tags.contains(t)),
        TagMatch::All => item_tags.is_empty() || query_tags.iter().all(|t| item_tags.contains(t)),
        TagMatch::AnyStrict => {
            !item_tags.is_empty() && query_tags.iter().any(|t| item_tags.contains(t))
        }
        TagMatch::AllStrict => {
            !item_tags.is_empty() && query_tags.iter().all(|t| item_tags.contains(t))
        }
        TagMatch::Exact => {
            let mut wanted: Vec<&String> = query_tags.iter().collect();
            wanted.sort();
            wanted.dedup();
            let mut have: Vec<&String> = item_tags.iter().collect();
            have.sort();
            have.dedup();
            wanted == have
        }
    }
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

fn word_overlap_score(query: &str, text: &str) -> f64 {
    let q = words(query);
    if q.is_empty() {
        return 1.0;
    }
    let t = words(text);
    // Prefix matching stands in for stemming: "seat" matches "seats".
    let hits = q
        .iter()
        .filter(|word| {
            t.iter().any(|candidate| {
                candidate == *word
                    || (word.len() >= 3 && candidate.starts_with(word.as_str()))
                    || (candidate.len() >= 3 && word.starts_with(candidate.as_str()))
            })
        })
        .count();
    hits as f64 / q.len() as f64
}

#[async_trait]
impl Memory for FakeMemory {
    async fn retain(&self, doc: RetainDoc) -> Result<RetainReceipt, MemoryError> {
        doc.validate()?;
        let items_count = doc.items.len();
        *self.retain_count.lock().expect("fake memory lock poisoned") += 1;
        self.docs.lock().expect("fake memory lock poisoned").insert(
            doc.document_id.clone(),
            StoredDoc {
                items: doc.items,
                tags: doc.tags,
            },
        );
        Ok(RetainReceipt {
            document_id: doc.document_id,
            operation_id: None,
            items_count,
            accepted_async: false,
        })
    }

    async fn recall(&self, query: RecallQuery) -> Result<Vec<Evidence>, MemoryError> {
        *self.recall_count.lock().expect("fake memory lock poisoned") += 1;
        let docs = self.docs.lock().expect("fake memory lock poisoned");
        let mut scored: Vec<(f64, String, Evidence)> = Vec::new();
        for (doc_id, doc) in docs.iter() {
            for (index, item) in doc.items.iter().enumerate() {
                let mut item_tags = item.tags.clone();
                for t in &doc.tags {
                    if !item_tags.contains(t) {
                        item_tags.push(t.clone());
                    }
                }
                if !tags_match(&query.tags, &item_tags, query.tags_match) {
                    continue;
                }
                let score = word_overlap_score(&query.query, &item.content);
                if score <= 0.0 {
                    continue;
                }
                scored.push((
                    score,
                    format!("{doc_id}#{index}"),
                    Evidence {
                        id: format!("fake-{doc_id}-{index}"),
                        text: item.content.clone(),
                        fact_type: Some("world".into()),
                        context: item.context.clone(),
                        document_id: Some(doc_id.clone()),
                        tags: item_tags,
                        score: Some(score),
                        mentioned_at: item.timestamp.map(|t| t.to_rfc3339()),
                    },
                ));
            }
        }
        drop(docs);
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        Ok(scored.into_iter().take(50).map(|(_, _, ev)| ev).collect())
    }

    async fn reflect(&self, query: ReflectQuery) -> Result<Reflection, MemoryError> {
        let recall = RecallQuery {
            query: query.query.clone(),
            types: Vec::new(),
            tags: query.tags.clone(),
            tags_match: query.tags_match,
            max_tokens: None,
            budget: query.budget,
            query_timestamp: None,
            prefer_observations: None,
        };
        let evidence = self.recall(recall).await?;
        let text = if evidence.is_empty() {
            "No matching memories.".to_string()
        } else {
            evidence
                .iter()
                .map(|e| format!("- {}", e.text))
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(Reflection {
            text,
            structured: None,
            evidence: if query.include_facts {
                evidence
            } else {
                Vec::new()
            },
        })
    }

    async fn mental_model(&self, id: &str) -> Result<Option<MentalModel>, MemoryError> {
        Ok(self
            .models
            .lock()
            .expect("fake memory lock poisoned")
            .get(id)
            .cloned())
    }

    async fn delete_document(&self, document_id: &str) -> Result<(), MemoryError> {
        self.docs
            .lock()
            .expect("fake memory lock poisoned")
            .remove(document_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RetainItem;

    #[tokio::test]
    async fn retain_replaces_by_document_id() {
        let mem = FakeMemory::new();
        mem.retain(
            RetainDoc::new("mimir:test:1")
                .tag("src:test")
                .text("first version"),
        )
        .await
        .unwrap();
        mem.retain(
            RetainDoc::new("mimir:test:1")
                .tag("src:test")
                .text("second version"),
        )
        .await
        .unwrap();
        assert_eq!(mem.document_count(), 1);
        assert_eq!(mem.retain_calls(), 2);
        let (_, content) = mem.document("mimir:test:1").unwrap();
        assert_eq!(content, vec!["second version"]);
    }

    #[tokio::test]
    async fn recall_filters_by_tags_and_ranks_by_overlap() {
        let mem = FakeMemory::new();
        mem.retain(
            RetainDoc::new("mimir:test:flight")
                .tag("dom:travel")
                .text("Flight NZ123 departs at 09:00 from Auckland"),
        )
        .await
        .unwrap();
        mem.retain(
            RetainDoc::new("mimir:test:grocery")
                .tag("dom:errands")
                .text("Buy milk and bread"),
        )
        .await
        .unwrap();
        let results = mem
            .recall(RecallQuery::new("flight").with_tags(["dom:travel"]))
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].text.contains("Flight NZ123"));
        assert_eq!(results[0].document_id.as_deref(), Some("mimir:test:flight"));
    }

    #[tokio::test]
    async fn recall_returns_nothing_when_no_words_overlap() {
        let mem = FakeMemory::new();
        mem.retain(RetainDoc::new("mimir:test:1").text("Buy milk"))
            .await
            .unwrap();
        let results = mem.recall(RecallQuery::new("thermostat")).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn recall_merges_document_and_item_tags() {
        let mem = FakeMemory::new();
        mem.retain(
            RetainDoc::new("mimir:test:1")
                .tag("dom:travel")
                .item(RetainItem::new("Flight NZ123").with_tag("kind:flight")),
        )
        .await
        .unwrap();
        let results = mem
            .recall(RecallQuery::new("flight").with_tags(["kind:flight"]))
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].tags.contains(&"dom:travel".to_string()));
        assert!(results[0].tags.contains(&"kind:flight".to_string()));
    }

    #[tokio::test]
    async fn reflect_includes_evidence_only_when_requested() {
        let mem = FakeMemory::new();
        mem.retain(RetainDoc::new("mimir:test:1").text("Flight NZ123 at 09:00"))
            .await
            .unwrap();
        let without = mem.reflect(ReflectQuery::new("flight")).await.unwrap();
        assert!(without.text.contains("Flight NZ123"));
        assert!(without.evidence.is_empty());
        let with = mem
            .reflect(ReflectQuery::new("flight").include_facts())
            .await
            .unwrap();
        assert_eq!(with.evidence.len(), 1);
    }

    #[tokio::test]
    async fn mental_model_returns_none_when_missing() {
        let mem = FakeMemory::new();
        assert!(mem.mental_model("preferences").await.unwrap().is_none());
        mem.insert_mental_model(MentalModel {
            id: "preferences".into(),
            name: "Preferences".into(),
            content: Some("Prefers morning reminders.".into()),
            last_refreshed_at: None,
        });
        let model = mem.mental_model("preferences").await.unwrap().unwrap();
        assert_eq!(model.content.as_deref(), Some("Prefers morning reminders."));
    }

    #[tokio::test]
    async fn delete_document_removes_it_and_is_idempotent() {
        let mem = FakeMemory::new();
        mem.retain(RetainDoc::new("mimir:test:1").text("remember me"))
            .await
            .unwrap();
        assert_eq!(mem.document_count(), 1);
        mem.delete_document("mimir:test:1").await.unwrap();
        assert_eq!(mem.document_count(), 0);
        assert!(mem.document("mimir:test:1").is_none());
        mem.delete_document("mimir:test:1").await.unwrap();
    }

    #[test]
    fn tag_match_semantics() {
        let have = vec!["a:1".to_string(), "b:2".to_string()];
        let query = vec!["a:1".to_string()];
        assert!(tags_match(&query, &have, TagMatch::Any));
        assert!(tags_match(&query, &have, TagMatch::All));
        assert!(tags_match(&query, &have, TagMatch::AnyStrict));
        assert!(tags_match(&query, &have, TagMatch::AllStrict));
        assert!(!tags_match(&query, &have, TagMatch::Exact));
        assert!(tags_match(&query, &[], TagMatch::Any));
        assert!(tags_match(&query, &[], TagMatch::All));
        assert!(!tags_match(&query, &[], TagMatch::AnyStrict));
        assert!(!tags_match(&query, &[], TagMatch::AllStrict));
    }
}
