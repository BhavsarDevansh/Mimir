//! Email sense records: structured operational metadata for received mail.
//!
//! The body of an email lives in Apple Mail's local store (and in Hindsight
//! only when selected); the ledger keeps this bounded record so triggers,
//! dedupe and `mimir email list` have a typed view of recent inbox mail.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Maximum characters stored for an email subject.
pub const MAX_EMAIL_SUBJECT_CHARS: usize = 300;
/// Maximum characters stored for the preview snippet.
pub const MAX_EMAIL_SNIPPET_CHARS: usize = 400;

/// A parsed, received email stored as an operational record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmailRecord {
    /// Stable id (`email:<account>:mid:<message-id>` or `path:<relative-path>`).
    pub id: String,
    /// Account label (e.g. `outlook`, `gmail`, or an account directory id).
    pub account: String,
    /// Mailbox name the message was found in (e.g. `Inbox`).
    pub folder: String,
    /// Local `.emlx` file the message was parsed from.
    pub source_path: String,
    /// Source file modification time (Unix seconds), used to skip re-parsing.
    #[serde(default)]
    pub source_mtime: i64,
    /// RFC 822 `Message-ID` header, if present.
    pub message_id: Option<String>,
    /// Subject line.
    pub subject: String,
    /// Sender display name, if any.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// Decoded `To` header value, if any.
    pub to_addrs: Option<String>,
    /// When the message was sent/received (email Date header, else file mtime).
    pub received_at: DateTime<Utc>,
    /// Bounded plain-text preview used in triggers and listings.
    pub snippet: String,
    /// When Mimir first ingested the message.
    pub ingested_at: DateTime<Utc>,
    /// When the scheduler emitted (or deliberately suppressed) its trigger.
    #[serde(default)]
    pub notified_at: Option<DateTime<Utc>>,
}

impl EmailRecord {
    /// Whether the message sits in an inbox mailbox (eligible for
    /// `email_received` triggers).
    pub fn is_inbox(&self) -> bool {
        self.folder.eq_ignore_ascii_case("inbox")
    }

    /// `Name <email>` when a display name exists, otherwise the address.
    pub fn from_display(&self) -> String {
        match &self.from_name {
            Some(name) if !name.trim().is_empty() => format!("{name} <{}>", self.from_email),
            _ => self.from_email.clone(),
        }
    }
}

/// Build a stable id for an email across syncs.
///
/// Prefers the RFC 822 `Message-ID` (the same message can appear in several
/// mailboxes but is still one email); falls back to the mailbox-relative path
/// when the header is missing.
pub fn email_stable_id(account: &str, message_id: Option<&str>, relative_path: &str) -> String {
    let account = mimir_memory::conventions::slug(account);
    let stable = match message_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(message_id) => {
            let trimmed = message_id.trim_matches(|c| c == '<' || c == '>').trim();
            format!("mid:{}", sanitize_id_part(trimmed, 180))
        }
        None => format!("path:{}", sanitize_id_part(relative_path, 180)),
    };
    format!("email:{account}:{stable}")
}

fn sanitize_id_part(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '@' | '+') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_prefer_message_id_and_fall_back_to_path() {
        assert_eq!(
            email_stable_id("Outlook", Some(" <abc@Example.COM> "), "Inbox/1.emlx"),
            "email:outlook:mid:abc@Example.COM"
        );
        let by_path = email_stable_id("outlook", None, "Inbox/Data/Messages/12.emlx");
        assert!(by_path.starts_with("email:outlook:path:Inbox-Data-Messages-12.emlx"));
        assert_eq!(
            email_stable_id("gmail", Some(""), "Inbox/1.emlx"),
            email_stable_id("gmail", None, "Inbox/1.emlx")
        );
        assert!(email_stable_id("a", Some("   "), "").ends_with(":path:unknown"));
    }

    #[test]
    fn display_and_inbox_helpers() {
        let mut email = EmailRecord {
            id: "email:x:mid:1".into(),
            account: "outlook".into(),
            folder: "INBOX".into(),
            source_path: "/tmp/1.emlx".into(),
            source_mtime: 0,
            message_id: Some("<1>".into()),
            subject: "Hello".into(),
            from_name: Some("Alice".into()),
            from_email: "alice@example.com".into(),
            to_addrs: None,
            received_at: DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            snippet: "Body".into(),
            ingested_at: DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            notified_at: None,
        };
        assert!(email.is_inbox());
        assert_eq!(email.from_display(), "Alice <alice@example.com>");
        email.folder = "Archive".into();
        assert!(!email.is_inbox());
        email.from_name = None;
        assert_eq!(email.from_display(), "alice@example.com");
    }
}
