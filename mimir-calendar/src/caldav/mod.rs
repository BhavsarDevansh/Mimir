//! A small CalDAV transport client.
//!
//! Speaks the two CalDAV verbs the calendar source needs:
//!
//! - **PROPFIND** (Depth 0, `resourcetype`) — calendar verification / health.
//! - **sync-collection REPORT** (RFC 6578) — fetches changed VEVENTs and a new
//!   `sync-token` in one round trip, requesting `<cal:calendar-data/>` inline.
//!
//! plus `PUT`/`DELETE` for write-back. WebDAV XML is parsed with `roxmltree`
//! matching element *local* names, so the varied namespace prefixes servers
//! use are tolerated; iCalendar payloads are parsed with `icalendar` into
//! typed [`RawVEvent`](crate::RawVEvent)s.

mod client;
mod xml;

pub use client::CalDavAuth;
pub use client::CalDavClient;
pub use xml::{
    parse_resourcetype_is_calendar, parse_sync_collection, propfind_method, report_method,
};

use crate::RawVEvent;

/// A CalDAV resource returned by a sync-collection REPORT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDavResource {
    /// The resource href (server-relative or absolute), the CalDAV item id.
    pub href: String,
    /// `ETag` of the resource, if the server returned one.
    pub etag: Option<String>,
    /// The raw iCalendar payload (`VCALENDAR` text), if present.
    pub calendar_data: Option<String>,
}

/// Outcome of a sync-collection REPORT.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncCollectionResult {
    /// The new sync-token to persist as the cursor for the next incremental
    /// sync. `None` if the server did not return one.
    pub new_sync_token: Option<String>,
    /// Changed/new resources with their iCalendar payload.
    pub changed: Vec<CalDavResource>,
    /// Hrefs the server reports as deleted since the prior token.
    pub deleted: Vec<String>,
    /// Whether the server signalled a truncated (RFC 6578 §6.5) response.
    pub truncated: bool,
}

/// A parsed CalDAV VEVENT: the intrinsic event fields plus the resource
/// provenance (`href`, `etag`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCalDavEvent {
    /// The shared intrinsic VEVENT fields.
    pub vevent: RawVEvent,
    /// The CalDAV resource href (the item id).
    pub href: String,
    /// ETag, if known.
    pub etag: Option<String>,
}

/// Result of a CalDAV `PUT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutEventResult {
    /// The resource href written.
    pub href: String,
    /// New `ETag` returned by the server, if any.
    pub etag: Option<String>,
}

/// Parse an iCalendar payload into the CalDAV events it contains.
///
/// Returns one [`RawCalDavEvent`] per `VEVENT`. An empty/invalid payload
/// yields an empty vec.
pub fn parse_icalendar(ical: &str, href: &str, etag: Option<&str>) -> Vec<RawCalDavEvent> {
    crate::parse_ical_to_vevents(ical)
        .into_iter()
        .map(|vevent| RawCalDavEvent {
            vevent,
            href: href.to_string(),
            etag: etag.map(str::to_string),
        })
        .collect()
}
