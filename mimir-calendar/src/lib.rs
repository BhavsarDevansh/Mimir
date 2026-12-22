//! iCalendar VEVENT parsing and a small CalDAV transport client.
//!
//! Two entry points:
//!
//! * [`parse_ical_to_vevents`] — parse raw `VCALENDAR` text into typed
//!   [`RawVEvent`]s (UTC-resolved dates, resolved attendee display names,
//!   raw `RRULE`). Pure, no network.
//! * [`CalDavClient`] — PROPFIND/sync-collection/PUT/DELETE over the CalDAV
//!   verbs the calendar source needs, built on the workspace `reqwest` client.
//!
//! The parser tolerates malformed payloads by returning an empty list, so one
//! bad event never aborts a whole sync.

#![deny(unsafe_code)]

pub mod caldav;
pub mod ical;
pub mod rrule;

pub use caldav::{
    CalDavAuth, CalDavClient, CalDavResource, PutEventResult, SyncCollectionResult, parse_icalendar,
};
pub use ical::{RawVEvent, format_vevent, parse_ical_to_vevents};
pub use rrule::{RRule, parse_rrule};

use thiserror::Error;

/// Errors returned by the calendar parser/transport.
#[derive(Debug, Error)]
pub enum CalendarError {
    /// Configuration problem (bad URL, missing credentials).
    #[error("calendar configuration error: {0}")]
    Config(String),
    /// Network or HTTP transport failure.
    #[error("calendar network error: {0}")]
    Network(String),
    /// Response could not be parsed (e.g. malformed WebDAV XML).
    #[error("calendar parse error: {0}")]
    Parse(String),
    /// The server rejected the credentials (HTTP 401).
    #[error("calendar authentication failed")]
    NotAuthenticated,
    /// The server refused a conditional write (HTTP 412). For a create with
    /// `If-None-Match: *` this means a resource already exists at that href.
    #[error("calendar precondition failed (resource already exists or changed)")]
    PreconditionFailed,
    /// Any other server or protocol failure.
    #[error("calendar request failed: {0}")]
    Other(String),
}
