//! Feedback documents: the outcome of a proactive decision, retained back
//! into the memory bank so consolidation can learn preferences from it.
//!
//! Retention hygiene applies here too: the content is plain prose about what
//! the user did; ids and rule names live in tags and metadata.

use chrono::{DateTime, Utc};
use mimir_memory::conventions::{document_id, tag};
use mimir_memory::{RetainDoc, RetainItem};

use crate::ledger::Approval;

/// Maximum characters of a suggestion body quoted in the feedback prose.
const MAX_BODY_CHARS: usize = 800;

fn cap(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Build the feedback document for an approval that was accepted or
/// rejected.
pub fn approval_feedback_doc(approval: &Approval, accepted: bool, now: DateTime<Utc>) -> RetainDoc {
    let verdict = if accepted { "approved" } else { "rejected" };
    let content = format!(
        "The user {verdict} the suggestion \"{}\" from the \"{}\" rule. The suggestion was: {}",
        approval.title,
        approval.rule_name,
        cap(&approval.body, MAX_BODY_CHARS)
    );
    let outcome_tag = if accepted {
        tag::OUTCOME_ACCEPTED
    } else {
        tag::OUTCOME_REJECTED
    };
    let item = RetainItem::new(content)
        .with_context("Feedback on a Mimir proactive suggestion")
        .with_timestamp(now)
        .with_metadata("approval_id", approval.id.clone())
        .with_metadata("rule", approval.rule_name.clone())
        .with_metadata("outcome", if accepted { "accepted" } else { "rejected" });

    RetainDoc::new(document_id("feedback", &approval.id))
        .tag(tag::SOURCE_MIMIR)
        .tag(tag::feedback("approval"))
        .tag(outcome_tag)
        .tag(tag::rule(&approval.rule_name))
        .item(item)
}

/// Build the feedback document for a delivery made automatically.
pub fn delivered_feedback_doc(
    rule_name: &str,
    trigger_id: &str,
    kind: &str,
    title: &str,
    body: &str,
    now: DateTime<Utc>,
) -> RetainDoc {
    let content = format!(
        "Mimir delivered \"{title}\" (via {kind}) from the \"{rule_name}\" rule: {}",
        cap(body, MAX_BODY_CHARS)
    );
    let item = RetainItem::new(content)
        .with_context("Record of an automatic Mimir delivery")
        .with_timestamp(now)
        .with_metadata("rule", rule_name.to_string())
        .with_metadata("trigger_id", trigger_id.to_string());
    RetainDoc::new(document_id("feedback", &format!("auto-{trigger_id}")))
        .tag(tag::SOURCE_MIMIR)
        .tag(tag::feedback("notification"))
        .tag(tag::OUTCOME_DELIVERED)
        .tag(tag::rule(rule_name))
        .item(item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::ApprovalStatus;
    use mimir_memory::conventions::tag;

    fn approval() -> Approval {
        Approval {
            id: "approval-1".into(),
            decision_id: "decision-1".into(),
            rule_name: "flight.prep".into(),
            trigger_id: "trigger-1".into(),
            title: "Upcoming flight: Flight NZ123".into(),
            body: "Bring a jacket; it is 12°C in Wellington.".into(),
            status: ApprovalStatus::Pending,
            deliver: crate::actions::DeliverAction::Notify {
                title: "Upcoming flight: Flight NZ123".into(),
                body: "Bring a jacket; it is 12°C in Wellington.".into(),
            },
            evidence: vec![],
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            decided_at: None,
        }
    }

    #[test]
    fn accepted_feedback_document_has_prose_tags_and_metadata() {
        let now = approval().created_at;
        let doc = approval_feedback_doc(&approval(), true, now);
        assert_eq!(doc.document_id, "mimir:feedback:approval-1");
        assert!(doc.tags.contains(&tag::OUTCOME_ACCEPTED.to_string()));
        assert!(doc.tags.contains(&"rule:flight-prep".to_string()));
        assert!(doc.tags.contains(&tag::SOURCE_MIMIR.to_string()));
        let item = &doc.items[0];
        assert!(item.content.contains("approved"));
        assert!(item.content.contains("Flight NZ123"));
        assert_eq!(
            item.metadata.get("outcome").map(String::as_str),
            Some("accepted")
        );
        assert!(doc.validate().is_ok());
    }

    #[test]
    fn rejected_feedback_document_records_rejection() {
        let now = approval().created_at;
        let doc = approval_feedback_doc(&approval(), false, now);
        assert!(doc.tags.contains(&tag::OUTCOME_REJECTED.to_string()));
        assert!(doc.items[0].content.contains("rejected"));
    }

    #[test]
    fn long_bodies_are_capped() {
        let now = approval().created_at;
        let mut a = approval();
        a.body = "x".repeat(5000);
        let doc = approval_feedback_doc(&a, true, now);
        assert!(doc.items[0].content.chars().count() < 1100);
    }

    #[test]
    fn delivered_feedback_document_is_unique_per_trigger() {
        let now = approval().created_at;
        let doc =
            delivered_feedback_doc("flight.prep", "trigger-1", "notify", "Title", "Body", now);
        assert_eq!(doc.document_id, "mimir:feedback:auto-trigger-1");
        assert!(doc.tags.contains(&tag::OUTCOME_DELIVERED.to_string()));
    }
}
