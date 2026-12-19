//! Document-id and tag conventions for Mimir's slice of the personal bank.
//!
//! One bank is shared by every writer (Mimir's daemon, the goose agent
//! sessions, research passes), so the naming scheme is the contract that keeps
//! it navigable:
//!
//! * **Document ids** are `mimir:<source>:<stable-id>` — stable across
//!   re-syncs, so retaining a document again replaces it instead of
//!   duplicating it.
//! * **Tags** are namespaced and lowercase: `src:` (where it came from),
//!   `dom:` (life domain), `kind:` (what it is), `ent:` (an entity),
//!   `outcome:` (feedback), `rule:` (which rule acted), `feedback:` (feedback
//!   kind).
//!
//! [`slug`] normalises a raw segment into a safe tag segment. Everything that
//! writes to the bank should build its tags through this module.

/// Document id for a Mimir-authored document.
///
/// `source` is the producing subsystem (`calendar`, `feedback`, `session`,
/// …) and `stable_id` is the source item's own stable identity (a VEVENT
/// UID, an approval id, a session id).
pub fn document_id(source: &str, stable_id: &str) -> String {
    format!("mimir:{}:{}", slug(source), sanitize_id(stable_id))
}

/// Normalise a raw string into a tag slug: lowercase ASCII alphanumerics, with
/// runs of anything else collapsed to a single `-`. Returns `None` when
/// nothing usable remains.
pub fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() {
            pending_dash = true;
        }
    }
    out
}

/// Sanitise the stable-id part of a document id: whitespace and control
/// characters become `-`, everything else is kept (document ids may be
/// case-sensitive source identifiers such as CalDAV UIDs).
pub fn sanitize_id(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || ch.is_control() {
                '-'
            } else {
                ch
            }
        })
        .collect()
}

/// Namespaced tag constructors.
pub mod tag {
    use super::slug;

    /// Where the memory came from, e.g. `src:calendar`, `src:mimir`.
    pub fn source(raw: &str) -> String {
        format!("src:{}", slug(raw))
    }

    /// The life domain, e.g. `dom:travel`, `dom:schedule`.
    pub fn domain(raw: &str) -> String {
        format!("dom:{}", slug(raw))
    }

    /// What kind of thing is described, e.g. `kind:flight`, `kind:event`.
    pub fn kind(raw: &str) -> String {
        format!("kind:{}", slug(raw))
    }

    /// An entity the memory is about, e.g. `ent:alice`.
    pub fn entity(raw: &str) -> String {
        format!("ent:{}", slug(raw))
    }

    /// The outcome of a proactive decision or suggestion.
    pub fn outcome(raw: &str) -> String {
        format!("outcome:{}", slug(raw))
    }

    /// The rule that produced a decision or feedback record.
    pub fn rule(raw: &str) -> String {
        format!("rule:{}", slug(raw))
    }

    /// The kind of feedback record, e.g. `feedback:approval`.
    pub fn feedback(raw: &str) -> String {
        format!("feedback:{}", slug(raw))
    }

    /// A recurring source: Mimir's own records.
    pub const SOURCE_MIMIR: &str = "src:mimir";
    /// A connector/calendar source.
    pub const SOURCE_CALENDAR: &str = "src:calendar";
    /// Travel domain.
    pub const DOMAIN_TRAVEL: &str = "dom:travel";
    /// Schedule/calendar domain.
    pub const DOMAIN_SCHEDULE: &str = "dom:schedule";
    /// A calendar event.
    pub const KIND_EVENT: &str = "kind:event";
    /// A flight-like travel event.
    pub const KIND_FLIGHT: &str = "kind:flight";
    /// Approval feedback.
    pub const FEEDBACK_APPROVAL: &str = "feedback:approval";
    /// The outcome recorded when the user approved a suggestion.
    pub const OUTCOME_ACCEPTED: &str = "outcome:accepted";
    /// The outcome recorded when the user rejected a suggestion.
    pub const OUTCOME_REJECTED: &str = "outcome:rejected";
    /// The outcome recorded when a notification was delivered without asking.
    pub const OUTCOME_DELIVERED: &str = "outcome:delivered";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_id_is_namespaced_and_keeps_case() {
        assert_eq!(
            document_id("calendar", "uid-ABC_123@host"),
            "mimir:calendar:uid-ABC_123@host"
        );
    }

    #[test]
    fn document_id_replaces_whitespace() {
        assert_eq!(
            document_id("calendar", "Flight NZ 123"),
            "mimir:calendar:Flight-NZ-123"
        );
    }

    #[test]
    fn slug_lowercases_and_collapses_punctuation() {
        assert_eq!(slug("  Alice Smith! "), "alice-smith");
        assert_eq!(slug("New Zealand"), "new-zealand");
        assert_eq!(slug("!!!"), "");
    }

    #[test]
    fn tags_are_namespaced() {
        assert_eq!(tag::source("Calendar"), "src:calendar");
        assert_eq!(tag::domain("Travel"), "dom:travel");
        assert_eq!(tag::kind("flight"), "kind:flight");
        assert_eq!(tag::entity("Alice Smith"), "ent:alice-smith");
        assert_eq!(tag::outcome("accepted"), "outcome:accepted");
        assert_eq!(tag::rule("flight.prep"), "rule:flight-prep");
        assert_eq!(tag::feedback("approval"), "feedback:approval");
    }

    #[test]
    fn slug_of_non_ascii_only_is_empty() {
        assert_eq!(slug("✈️"), "");
    }
}
