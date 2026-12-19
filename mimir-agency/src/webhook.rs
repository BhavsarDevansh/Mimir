//! Hindsight webhook verification and event → trigger mapping.
//!
//! Hindsight signs deliveries with `X-Hindsight-Signature` (`sha256=<hex>`
//! over the raw body) and/or `X-Hindsight-Signature-V2`
//! (`t=<unix>,v1=<hex>` over `<timestamp>.<body>`, replay-protected).

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::trigger::{MemoryChanged, Trigger, TriggerKind, TriggerPayload};

type HmacSha256 = Hmac<Sha256>;

/// Maximum accepted age of a v2 timestamp, in seconds.
pub const SIGNATURE_TOLERANCE_SECS: i64 = 300;

/// A Hindsight webhook delivery body.
#[derive(Debug, Clone, Deserialize)]
pub struct HindsightWebhookEvent {
    /// Stable id, shared across retries (the dedupe key).
    pub event_id: String,
    /// Event type: `retain.completed`, `consolidation.completed`,
    /// `memory_defense.triggered`.
    pub event: String,
    /// Bank the event happened in.
    #[serde(default)]
    pub bank_id: String,
    /// Operation id.
    #[serde(default)]
    pub operation_id: String,
    /// Operation status.
    #[serde(default)]
    pub status: String,
    /// When the event fired.
    #[serde(default)]
    pub timestamp: Option<String>,
    /// Event-specific payload.
    #[serde(default)]
    pub data: serde_json::Value,
}

impl HindsightWebhookEvent {
    /// Convert the webhook event into an agency trigger.
    pub fn to_trigger(&self) -> Trigger {
        let mut trigger_tags: Vec<String> = self
            .data
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let document_id = self
            .data
            .get("document_id")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let summary = match self.event.as_str() {
            "retain.completed" => self
                .data
                .get("memory_unit_count")
                .and_then(|v| v.as_u64())
                .map(|n| format!("retained document with {n} memory unit(s)")),
            "consolidation.completed" => {
                let created = self
                    .data
                    .get("observations_created")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let updated = self
                    .data
                    .get("observations_updated")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                Some(format!(
                    "consolidation created {created} and updated {updated} observation(s)"
                ))
            }
            "memory_defense.triggered" => {
                let action = self
                    .data
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                Some(format!("memory defense action: {action}"))
            }
            _ => None,
        };

        if !trigger_tags.iter().any(|t| t == "src:hindsight") {
            trigger_tags.push("src:hindsight".to_string());
        }

        let occurred_at = self
            .timestamp
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        Trigger::new(
            TriggerKind::Memory,
            self.event_id.clone(),
            occurred_at,
            trigger_tags.clone(),
            TriggerPayload::MemoryChanged(MemoryChanged {
                event: self.event.clone(),
                bank_id: self.bank_id.clone(),
                operation_id: Some(self.operation_id.clone()).filter(|s| !s.is_empty()),
                status: Some(self.status.clone()).filter(|s| !s.is_empty()),
                document_id,
                tags: trigger_tags,
                summary,
            }),
        )
    }
}

/// Verify a Hindsight webhook signature.
///
/// Accepts either the body-only `sha256=<hex>` header (v1) or the timestamped
/// `t=<unix>,v1=<hex>` header (v2, replayed deliveries outside the tolerance
/// window are rejected). Returns `false` when neither header is valid.
pub fn verify_signature(
    secret: &str,
    body: &[u8],
    v1_header: Option<&str>,
    v2_header: Option<&str>,
    now_unix: i64,
) -> bool {
    // Prefer the timestamped v2 signature when it is present: it is the only
    // one with replay protection, so a stale v2 must not be rescued by a
    // matching v1 header.
    if let Some(header) = v2_header {
        return verify_v2(secret, body, header, now_unix);
    }
    if let Some(header) = v1_header {
        return verify_v1(secret, body, header);
    }
    false
}

fn verify_v1(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(hex_sig) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = hex::decode(hex_sig.trim()) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn verify_v2(secret: &str, body: &[u8], header: &str, now_unix: i64) -> bool {
    let mut timestamp: Option<i64> = None;
    let mut signature: Option<&str> = None;
    for part in header.split(',') {
        let part = part.trim();
        if let Some(t) = part.strip_prefix("t=") {
            timestamp = t.parse().ok();
        } else if let Some(v) = part.strip_prefix("v1=") {
            signature = Some(v);
        }
    }
    let (Some(timestamp), Some(signature)) = (timestamp, signature) else {
        return false;
    };
    if (now_unix - timestamp).abs() > SIGNATURE_TOLERANCE_SECS {
        return false;
    }
    let Ok(expected) = hex::decode(signature.trim()) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// Compute the v1 signature for a body (exposed for tests and local tools).
pub fn sign_v1(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// Compute the v2 signature header for a body at a timestamp.
pub fn sign_v2(secret: &str, body: &[u8], unix_secs: i64) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(format!("{unix_secs}.").as_bytes());
    mac.update(body);
    format!(
        "t={unix_secs},v1={}",
        hex::encode(mac.finalize().into_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &[u8] = br#"{"event_id":"evt-1","event":"retain.completed","bank_id":"devansh","operation_id":"op-1","status":"completed","data":{"document_id":"mimir:calendar:default:uid-1","tags":["src:calendar","dom:travel"],"memory_unit_count":3}}"#;

    #[test]
    fn v1_signature_round_trips() {
        let header = sign_v1("s3cret", BODY);
        assert!(header.starts_with("sha256="));
        assert!(verify_signature("s3cret", BODY, Some(&header), None, 0));
        assert!(!verify_signature("wrong", BODY, Some(&header), None, 0));
        assert!(!verify_signature(
            "s3cret",
            b"other",
            Some(&header),
            None,
            0
        ));
    }

    #[test]
    fn v2_signature_checks_the_timestamp_window() {
        let now = 1_800_000_000_i64;
        let header = sign_v2("s3cret", BODY, now);
        assert!(verify_signature("s3cret", BODY, None, Some(&header), now));
        assert!(verify_signature(
            "s3cret",
            BODY,
            None,
            Some(&header),
            now + SIGNATURE_TOLERANCE_SECS - 1
        ));
        assert!(!verify_signature(
            "s3cret",
            BODY,
            None,
            Some(&header),
            now + SIGNATURE_TOLERANCE_SECS + 1
        ));
        assert!(!verify_signature("wrong", BODY, None, Some(&header), now));
    }

    #[test]
    fn stale_v2_is_not_rescued_by_a_valid_v1() {
        let now = 1_800_000_000_i64;
        let v1 = sign_v1("s3cret", BODY);
        let stale_v2 = sign_v2("s3cret", BODY, now - SIGNATURE_TOLERANCE_SECS - 10);
        assert!(!verify_signature(
            "s3cret",
            BODY,
            Some(&v1),
            Some(&stale_v2),
            now
        ));
        // Without a v2 header the v1 body-only signature still works.
        assert!(verify_signature("s3cret", BODY, Some(&v1), None, now));
    }

    #[test]
    fn missing_or_malformed_headers_fail() {
        assert!(!verify_signature("s3cret", BODY, None, None, 0));
        assert!(!verify_signature("s3cret", BODY, Some("deadbeef"), None, 0));
        assert!(!verify_signature(
            "s3cret",
            BODY,
            None,
            Some("t=abc,v1=zz"),
            0
        ));
        assert!(!verify_signature(
            "s3cret",
            BODY,
            Some("sha256=zzzz"),
            None,
            0
        ));
    }

    #[test]
    fn webhook_event_maps_to_memory_trigger() {
        let event: HindsightWebhookEvent = serde_json::from_slice(BODY).unwrap();
        let trigger = event.to_trigger();
        assert_eq!(trigger.kind, TriggerKind::Memory);
        assert_eq!(trigger.dedupe_key, "evt-1");
        assert!(trigger.tags.contains(&"dom:travel".to_string()));
        assert!(trigger.tags.contains(&"src:hindsight".to_string()));
        match trigger.payload {
            TriggerPayload::MemoryChanged(m) => {
                assert_eq!(m.event, "retain.completed");
                assert_eq!(
                    m.document_id.as_deref(),
                    Some("mimir:calendar:default:uid-1")
                );
                assert!(m.summary.unwrap().contains("3 memory unit"));
            }
            other => panic!("expected memory_changed, got {other:?}"),
        }
    }

    #[test]
    fn consolidation_event_summarises_observation_counts() {
        let body = br#"{"event_id":"evt-2","event":"consolidation.completed","bank_id":"devansh","operation_id":"op-2","status":"completed","data":{"observations_created":4,"observations_updated":1}}"#;
        let event: HindsightWebhookEvent = serde_json::from_slice(body).unwrap();
        match event.to_trigger().payload {
            TriggerPayload::MemoryChanged(m) => {
                assert!(m.summary.unwrap().contains("created 4"));
            }
            other => panic!("expected memory_changed, got {other:?}"),
        }
    }
}
