//! WebDAV XML parsing helpers for CalDAV responses.

use crate::CalendarError;
use crate::caldav::{CalDavResource, SyncCollectionResult};
use tracing::warn;

/// PROPFIND HTTP method (not in reqwest's predefined set).
pub fn propfind_method() -> reqwest::Method {
    reqwest::Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid HTTP method token")
}

/// REPORT HTTP method (not in reqwest's predefined set).
pub fn report_method() -> reqwest::Method {
    reqwest::Method::from_bytes(b"REPORT").expect("REPORT is a valid HTTP method token")
}

/// Whether a `resourcetype` payload declares a CalDAV calendar collection.
pub fn parse_resourcetype_is_calendar(xml: &str) -> bool {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return false;
    };
    doc.descendants()
        .any(|n| n.has_tag_name("resourcetype") && n.children().any(|c| c.has_tag_name("calendar")))
}

/// Parse a multistatus sync-collection response.
pub fn parse_sync_collection(xml: &str) -> Result<SyncCollectionResult, CalendarError> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| CalendarError::Parse(format!("CalDAV XML parse error: {e}")))?;
    let mut result = SyncCollectionResult::default();
    if let Some(tok) = doc.descendants().find(|n| n.has_tag_name("sync-token")) {
        result.new_sync_token = tok.text().map(str::to_string);
    }
    for resp in doc.descendants().filter(|n| n.has_tag_name("response")) {
        let Some(href) = first_child_text(&resp, "href") else {
            continue;
        };
        // RFC 6578 §6.5: a 507 status on a `<response>` marks a truncated
        // result set; the response carries no item to stage.
        let status_code = response_status_code(&resp);
        if status_code == Some(507) {
            result.truncated = true;
            continue;
        }
        // Collection hrefs (trailing `/`) and empty hrefs are skipped.
        if !href_is_resource(&href) {
            continue;
        }
        let caldata = first_child_text(&resp, "calendar-data");
        if let Some(caldata) = caldata {
            result.changed.push(CalDavResource {
                href,
                etag: first_child_text(&resp, "getetag"),
                calendar_data: Some(caldata),
            });
        } else {
            match status_code {
                Some(404) | Some(410) => result.deleted.push(href),
                Some(code) => warn!(
                    href = %href,
                    status = code,
                    "CalDAV response carried no calendar-data with an unexpected status; not tombstoning"
                ),
                None => warn!(
                    href = %href,
                    "CalDAV response carried no calendar-data and no status; not tombstoning"
                ),
            }
        }
    }
    Ok(result)
}

/// First descendant element of `node` matching a local tag name, with all
/// direct text children concatenated and trimmed.
fn first_child_text(node: &roxmltree::Node, tag: &str) -> Option<String> {
    node.descendants()
        .find(|n| n.has_tag_name(tag))
        .map(|n| {
            n.children()
                .filter(|c| c.is_text())
                .map(|c| c.text().unwrap_or_default())
                .collect::<String>()
        })
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// Parse the HTTP status code from a `<response>`'s `<status>` child.
fn response_status_code(node: &roxmltree::Node) -> Option<u16> {
    first_child_text(node, "status")
        .and_then(|s| s.split_whitespace().nth(1).map(str::to_string))
        .and_then(|code| code.parse().ok())
}

/// A href is a resource candidate iff it does not end with `/`.
fn href_is_resource(href: &str) -> bool {
    !href.ends_with('/')
}

/// Minimal XML text escaping for embedding a sync-token in a request body.
pub(crate) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propfind_resourcetype_detects_calendar() {
        let xml = r#"<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
          <d:response><d:propstat><d:prop><d:resourcetype><d:collection/><cal:calendar/></d:resourcetype></d:prop></d:propstat></d:response>
        </d:multistatus>"#;
        assert!(parse_resourcetype_is_calendar(xml));
        assert!(!parse_resourcetype_is_calendar(
            r#"<d:multistatus xmlns:d="DAV:"><d:resourcetype><d:collection/></d:resourcetype></d:multistatus>"#
        ));
    }

    #[test]
    fn sync_collection_parses_changed_deleted_and_token() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/ev1.ics</d:href>
    <d:propstat><d:prop>
      <d:getetag>"etag-1"</d:getetag>
      <cal:calendar-data>BEGIN:VCALENDAR
END:VCALENDAR</cal:calendar-data>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/cal/ev2.ics</d:href>
    <d:status>HTTP/1.1 404 Not Found</d:status>
  </d:response>
  <d:response>
    <d:href>/cal/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:sync-token>token-2</d:sync-token>
</d:multistatus>"#;
        let result = parse_sync_collection(xml).unwrap();
        assert_eq!(result.new_sync_token.as_deref(), Some("token-2"));
        assert_eq!(result.changed.len(), 1);
        assert_eq!(result.changed[0].href, "/cal/ev1.ics");
        assert_eq!(result.changed[0].etag.as_deref(), Some("\"etag-1\""));
        assert!(result.changed[0].calendar_data.is_some());
        assert_eq!(result.deleted, vec!["/cal/ev2.ics".to_string()]);
        assert!(!result.truncated);
    }

    #[test]
    fn sync_collection_handles_truncated_507() {
        let xml = r#"<d:multistatus xmlns:d="DAV:">
  <d:response><d:href>/cal/partial.ics</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status></d:response>
  <d:sync-token>token-partial</d:sync-token>
</d:multistatus>"#;
        let result = parse_sync_collection(xml).unwrap();
        assert!(result.truncated);
        assert_eq!(result.new_sync_token.as_deref(), Some("token-partial"));
        assert!(result.changed.is_empty());
    }

    #[test]
    fn invalid_xml_is_a_parse_error() {
        assert!(matches!(
            parse_sync_collection("<not-xml"),
            Err(CalendarError::Parse(_))
        ));
    }
}
