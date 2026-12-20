//! Typed calendar-event records: the operational record Mimir keeps for the
//! structured things a rule needs, together with the Hindsight document the
//! same event is retained as.

use chrono::{DateTime, Utc};
use mimir_calendar::RawVEvent;
use mimir_memory::conventions::{document_id, slug, tag};
use mimir_memory::{RetainDoc, RetainItem};
use serde::{Deserialize, Serialize};

/// Coarse event classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A flight-like travel event.
    Flight,
    /// Everything else.
    Appointment,
}

impl EventKind {
    /// Lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flight => "flight",
            Self::Appointment => "appointment",
        }
    }

    /// Parse a lowercase wire value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "flight" => Some(Self::Flight),
            "appointment" => Some(Self::Appointment),
            _ => None,
        }
    }
}

/// Heuristic classification of a calendar event: flights (and other travel
/// with an airport destination) get the travel domain so travel rules pick
/// them up.
pub fn classify_event(title: &str, location: Option<&str>) -> EventKind {
    let hay = format!("{} {}", title, location.unwrap_or_default()).to_ascii_lowercase();
    const FLIGHT_WORDS: &[&str] = &[
        "flight",
        "airport",
        "airlines",
        "boarding",
        "departure",
        "departs",
        "check-in",
        "terminal",
    ];
    if FLIGHT_WORDS.iter().any(|word| hay.contains(word)) {
        EventKind::Flight
    } else {
        EventKind::Appointment
    }
}

/// A CalDAV resource the server reported as deleted since the last sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDeletion {
    /// Source account (matches [`CalendarEvent::account`]).
    pub account: String,
    /// Resource href reported as deleted.
    pub href: String,
}

/// An override of a single occurrence of a recurring event
/// (`RECURRENCE-ID` VEVENT).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventOverride {
    /// The original occurrence start this override replaces.
    pub recurrence_id: DateTime<Utc>,
    /// The occurrence's new start.
    pub starts_at: DateTime<Utc>,
    /// The occurrence's new end, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<DateTime<Utc>>,
    /// Title for the moved occurrence.
    pub title: String,
    /// Location override, if the override changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Status override (`CANCELLED` removes the occurrence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl EventOverride {
    /// Whether this override cancels the occurrence.
    pub fn is_cancelled(&self) -> bool {
        self.status
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
            .unwrap_or(false)
    }
}

/// The operational record of a calendar event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    /// Stable id: `<source>:<stable-key>`.
    pub id: String,
    /// The source account name (e.g. `default`, `work`).
    pub account: String,
    /// The source label: `calendar:<account>`.
    pub source: String,
    /// The source item's stable key (VEVENT UID, else a derived key).
    pub key: String,
    /// CalDAV resource href, when the event came from a CalDAV sync.
    ///
    /// The href is how a server reports deletions, so it is kept alongside
    /// the VEVENT-derived identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// The VEVENT UID, if the source had one.
    #[serde(default)]
    pub uid: Option<String>,
    /// Event title.
    pub title: String,
    /// Start time (UTC).
    pub starts_at: DateTime<Utc>,
    /// End time (UTC), if known.
    #[serde(default)]
    pub ends_at: Option<DateTime<Utc>>,
    /// Location, if known.
    #[serde(default)]
    pub location: Option<String>,
    /// Description, if known.
    #[serde(default)]
    pub description: Option<String>,
    /// Status (`CONFIRMED` / `CANCELLED` / …), if known.
    #[serde(default)]
    pub status: Option<String>,
    /// Raw RRULE, if recurring.
    #[serde(default)]
    pub recurrence_rule: Option<String>,
    /// IANA timezone of `DTSTART` (`TZID`), when the calendar provided one.
    /// Used to expand recurrences in local wall time across DST changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Occurrence instants excluded from the series (`EXDATE`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exdates: Vec<DateTime<Utc>>,
    /// Per-occurrence overrides (`RECURRENCE-ID`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<EventOverride>,
    /// Attendee display names.
    #[serde(default)]
    pub attendees: Vec<String>,
    /// Organizer display name.
    #[serde(default)]
    pub organizer: Option<String>,
    /// Event classification.
    pub event_kind: EventKind,
    /// The document id the event is retained under in memory.
    pub document_id: String,
}

impl CalendarEvent {
    /// Build an operational record from a parsed `VEVENT`.
    ///
    /// `href_fallback` is the CalDAV resource href when the event came from a
    /// sync: it is recorded as the event's `href` (so later deletions can be
    /// matched) and used as key fallback when the VEVENT has no UID. Returns
    /// `None` when the event has no start time (nothing to schedule).
    pub fn from_vevent(
        vevent: &RawVEvent,
        account: &str,
        href_fallback: Option<&str>,
    ) -> Option<Self> {
        let starts_at = vevent.starts_at?;
        let account = slug(account);
        let title = vevent
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(untitled event)".to_string());
        let key = vevent
            .uid
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| href_fallback.map(str::to_string))
            .unwrap_or_else(|| format!("{}-{}", slug(&title), starts_at.timestamp()));
        let source = format!("calendar:{account}");
        let id = format!("{source}:{key}");
        let doc_id = document_id("calendar", &format!("{account}:{key}"));
        let event_kind = classify_event(&title, vevent.location.as_deref());
        Some(Self {
            id,
            account,
            source,
            key,
            href: href_fallback.map(str::to_string),
            uid: vevent.uid.clone(),
            title,
            starts_at,
            ends_at: vevent.ends_at,
            location: vevent.location.clone(),
            description: vevent.description.clone(),
            status: vevent.status.clone(),
            recurrence_rule: vevent.recurrence_rule.clone(),
            timezone: vevent.tzid.clone(),
            exdates: vevent.exdates.clone(),
            overrides: Vec::new(),
            attendees: vevent.attendees.clone(),
            organizer: vevent.organizer.clone(),
            event_kind,
            document_id: doc_id,
        })
    }

    /// Whether the event was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.status
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
            .unwrap_or(false)
    }

    /// Whether the event is a recurring series.
    pub fn is_recurring(&self) -> bool {
        self.recurrence_rule.is_some()
    }

    /// Concrete occurrences whose start lies in `(from, to]`.
    ///
    /// A recurring event expands its RRULE in the event's timezone when known,
    /// skips `EXDATE`s and cancelled overrides, and applies `RECURRENCE-ID`
    /// overrides (including moved times). A rule outside the supported RRULE
    /// subset falls back to the single master occurrence when it lies in the
    /// window. Non-recurring events return themselves when within the window.
    pub fn occurrences_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Vec<CalendarEvent> {
        let Some(raw_rule) = &self.recurrence_rule else {
            return if self.starts_at > from && self.starts_at <= to {
                vec![self.clone()]
            } else {
                Vec::new()
            };
        };
        let rule = match mimir_calendar::parse_rrule(raw_rule) {
            Ok(rule) => rule,
            // Unsupported rule: behave like a one-off event.
            Err(_) => {
                return if self.starts_at > from && self.starts_at <= to {
                    vec![self.clone()]
                } else {
                    Vec::new()
                };
            }
        };
        let generated =
            rule.occurrences_between(self.starts_at, self.timezone.as_deref(), from, to);
        let in_window_generated: std::collections::BTreeSet<DateTime<Utc>> =
            generated.iter().copied().collect();
        let duration = self
            .ends_at
            .map(|end| end - self.starts_at)
            .filter(|d| *d >= chrono::Duration::zero());

        let mut starts: Vec<(DateTime<Utc>, Option<&EventOverride>)> = Vec::new();
        for occ in &generated {
            if self.exdates.contains(occ) {
                continue;
            }
            match self.overrides.iter().find(|o| o.recurrence_id == *occ) {
                Some(ov) => {
                    if ov.is_cancelled() || self.exdates.contains(&ov.starts_at) {
                        continue;
                    }
                    if ov.starts_at > from && ov.starts_at <= to {
                        starts.push((ov.starts_at, Some(ov)));
                    }
                }
                None => {
                    if *occ > from && *occ <= to {
                        starts.push((*occ, None));
                    }
                }
            }
        }
        // An override whose original occurrence falls outside this window but
        // whose moved time lands inside it.
        for ov in &self.overrides {
            if in_window_generated.contains(&ov.recurrence_id)
                || ov.is_cancelled()
                || self.exdates.contains(&ov.starts_at)
            {
                continue;
            }
            if ov.starts_at > from && ov.starts_at <= to {
                starts.push((ov.starts_at, Some(ov)));
            }
        }
        starts.sort_by_key(|(start, _)| *start);
        starts
            .into_iter()
            .map(|(start, ov)| {
                let mut occurrence = self.clone();
                occurrence.recurrence_rule = None;
                occurrence.exdates.clear();
                occurrence.overrides.clear();
                occurrence.starts_at = start;
                occurrence.ends_at = match ov {
                    Some(ov) => ov.ends_at.or_else(|| duration.map(|d| start + d)),
                    None => duration.map(|d| start + d),
                };
                if let Some(ov) = ov {
                    occurrence.title = ov.title.clone();
                    if let Some(location) = &ov.location {
                        occurrence.location = Some(location.clone());
                    }
                    occurrence.status = ov.status.clone().or(occurrence.status);
                    occurrence.event_kind =
                        classify_event(&occurrence.title, occurrence.location.as_deref());
                }
                occurrence
            })
            .collect()
    }

    /// The tags this event's documents and triggers carry.
    pub fn tags(&self) -> Vec<String> {
        let mut tags = vec![
            tag::SOURCE_CALENDAR.to_string(),
            match self.event_kind {
                EventKind::Flight => tag::DOMAIN_TRAVEL.to_string(),
                EventKind::Appointment => tag::DOMAIN_SCHEDULE.to_string(),
            },
            match self.event_kind {
                EventKind::Flight => tag::KIND_FLIGHT.to_string(),
                EventKind::Appointment => tag::KIND_EVENT.to_string(),
            },
        ];
        for attendee in &self.attendees {
            let entity = tag::entity(attendee);
            if entity != "ent:" && !tags.contains(&entity) {
                tags.push(entity);
            }
        }
        tags
    }

    /// The Hindsight document this event is retained as.
    ///
    /// Content is plain prose about the event only — bookkeeping (ids, kind,
    /// account) lives in metadata, per the retention-hygiene rule.
    pub fn to_retain_doc(&self) -> RetainDoc {
        let mut lines = vec![format!(
            "\"{}\" is scheduled for {}",
            self.title,
            self.starts_at.to_rfc3339()
        )];
        if let Some(ends_at) = self.ends_at {
            lines.push(format!("It ends at {}.", ends_at.to_rfc3339()));
        }
        if let Some(location) = &self.location {
            lines.push(format!("Location: {location}."));
        }
        if !self.attendees.is_empty() {
            lines.push(format!("Attendees: {}.", self.attendees.join(", ")));
        }
        if let Some(organizer) = &self.organizer {
            lines.push(format!("Organizer: {organizer}."));
        }
        if let Some(rule) = &self.recurrence_rule {
            lines.push(format!("Recurrence: {rule}."));
        }
        if let Some(description) = &self.description {
            let trimmed: String = description.trim().chars().take(600).collect();
            if !trimmed.is_empty() {
                lines.push(trimmed);
            }
        }
        let content = lines.join(" ");

        let mut item = RetainItem::new(content)
            .with_context(format!("Calendar event ({})", self.source))
            .with_timestamp(self.starts_at)
            .with_metadata("event_id", self.id.clone())
            .with_metadata("event_kind", self.event_kind.as_str())
            .with_metadata("account", self.account.clone())
            .with_metadata("document_id", self.document_id.clone());
        if let Some(uid) = &self.uid {
            item = item.with_metadata("uid", uid.clone());
        }
        for attendee in &self.attendees {
            item = item.with_entity(attendee.clone());
        }

        let mut doc = RetainDoc::new(self.document_id.clone());
        for t in self.tags() {
            doc = doc.tag(t);
        }
        doc.item(item)
    }
}

/// Build operational events from parsed `VEVENT`s, folding recurrences.
///
/// VEVENTs sharing a UID are grouped: the master (no `RECURRENCE-ID`) keeps
/// the recurrence rule, `EXDATE`s and any `RECURRENCE-ID` overrides attached
/// to it. An override without a master becomes a standalone event at its own
/// time with an occurrence-specific id.
pub fn events_from_vevents(
    vevents: &[RawVEvent],
    account: &str,
    href: Option<&str>,
) -> Vec<CalendarEvent> {
    let mut events: Vec<CalendarEvent> = Vec::new();
    let mut overrides: Vec<&RawVEvent> = Vec::new();
    for vevent in vevents {
        if vevent.recurrence_id.is_some() {
            overrides.push(vevent);
            continue;
        }
        let Some(event) = CalendarEvent::from_vevent(vevent, account, href) else {
            continue;
        };
        // Duplicate masters for one UID: keep the first.
        if event.uid.is_some() && events.iter().any(|e| e.uid == event.uid) {
            continue;
        }
        events.push(event);
    }
    let mut orphans: Vec<CalendarEvent> = Vec::new();
    for raw in overrides {
        let Some(recurrence_id) = raw.recurrence_id else {
            continue;
        };
        let title = raw
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(untitled event)".to_string());
        let starts_at = raw.starts_at.unwrap_or(recurrence_id);
        let uid = raw.uid.clone().filter(|s| !s.trim().is_empty());
        let master = uid.as_ref().and_then(|uid| {
            events
                .iter_mut()
                .find(|e| e.uid.as_deref() == Some(uid.as_str()))
        });
        if let Some(master) = master {
            master.overrides.push(EventOverride {
                recurrence_id,
                starts_at,
                ends_at: raw.ends_at,
                title,
                location: raw.location.clone(),
                status: raw.status.clone(),
            });
            master.overrides.sort_by_key(|o| o.recurrence_id);
        } else if let Some(mut event) = CalendarEvent::from_vevent(raw, account, href) {
            // No master to attach to: make the id occurrence-specific so
            // multiple orphan overrides cannot collide.
            event.key = format!("{}@{}", event.key, recurrence_id.timestamp());
            event.id = format!("{}:{}", event.source, event.key);
            event.document_id =
                document_id("calendar", &format!("{}:{}", event.account, event.key));
            orphans.push(event);
        }
    }
    events.extend(orphans);
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vevent() -> RawVEvent {
        RawVEvent {
            uid: Some("uid-1".into()),
            summary: Some("Flight NZ123 to Wellington".into()),
            starts_at: Some(
                DateTime::parse_from_rfc3339("2026-12-20T09:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            ends_at: Some(
                DateTime::parse_from_rfc3339("2026-12-20T10:30:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            location: Some("Auckland Airport".into()),
            description: Some("Check in online".into()),
            status: Some("CONFIRMED".into()),
            recurrence_rule: None,
            tzid: None,
            recurrence_id: None,
            exdates: vec![],
            attendees: vec!["Alice Smith".into()],
            organizer: Some("Air New Zealand".into()),
        }
    }

    #[test]
    fn flight_event_is_classified_and_documented() {
        let event = CalendarEvent::from_vevent(&vevent(), "default", None).unwrap();
        assert_eq!(event.event_kind, EventKind::Flight);
        assert_eq!(event.id, "calendar:default:uid-1");
        assert_eq!(event.document_id, "mimir:calendar:default:uid-1");
        let tags = event.tags();
        assert!(tags.contains(&"src:calendar".to_string()));
        assert!(tags.contains(&"dom:travel".to_string()));
        assert!(tags.contains(&"kind:flight".to_string()));
        assert!(tags.contains(&"ent:alice-smith".to_string()));

        let doc = event.to_retain_doc();
        assert_eq!(doc.document_id, "mimir:calendar:default:uid-1");
        assert_eq!(doc.items.len(), 1);
        let content = &doc.items[0].content;
        assert!(content.contains("Flight NZ123 to Wellington"));
        assert!(content.contains("Location: Auckland Airport"));
        assert!(content.contains("Attendees: Alice Smith"));
        assert!(
            !content.contains("event_kind"),
            "bookkeeping must not be in content"
        );
        assert_eq!(
            doc.items[0].metadata.get("event_kind").map(String::as_str),
            Some("flight")
        );
        assert!(doc.validate().is_ok());
    }

    #[test]
    fn missing_start_yields_none() {
        let mut v = vevent();
        v.starts_at = None;
        assert!(CalendarEvent::from_vevent(&v, "default", None).is_none());
    }

    #[test]
    fn missing_uid_falls_back_to_href_then_derived_key() {
        let mut v = vevent();
        v.uid = None;
        let event = CalendarEvent::from_vevent(&v, "default", Some("/cal/ev1.ics")).unwrap();
        assert_eq!(event.key, "/cal/ev1.ics");
        let derived = CalendarEvent::from_vevent(&v, "default", None).unwrap();
        assert!(derived.key.contains("flight-nz123"));
    }

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn recurring_vevent() -> RawVEvent {
        let mut v = vevent();
        v.uid = Some("series-1".into());
        v.summary = Some("Team standup".into());
        v.starts_at = Some(at("2026-12-21T09:00:00Z")); // Monday
        v.ends_at = Some(at("2026-12-21T09:30:00Z"));
        v.recurrence_rule = Some("FREQ=WEEKLY;BYDAY=MO".into());
        v.exdates = vec![at("2026-12-28T09:00:00Z")];
        v
    }

    fn moved_override(source: &RawVEvent) -> RawVEvent {
        let mut v = source.clone();
        v.recurrence_rule = None;
        v.exdates = vec![];
        v.recurrence_id = Some(at("2027-01-04T09:00:00Z"));
        v.starts_at = Some(at("2027-01-05T10:00:00Z"));
        v.ends_at = Some(at("2027-01-05T10:45:00Z"));
        v.summary = Some("Standup (moved)".into());
        v
    }

    #[test]
    fn recurring_occurrences_respect_exdates_and_overrides() {
        let moved = moved_override(&recurring_vevent());
        let mut cancelled = recurring_vevent();
        cancelled.recurrence_rule = None;
        cancelled.exdates = vec![];
        cancelled.recurrence_id = Some(at("2027-01-11T09:00:00Z"));
        cancelled.starts_at = Some(at("2027-01-11T09:00:00Z"));
        cancelled.status = Some("CANCELLED".into());

        let events = events_from_vevents(
            &[recurring_vevent(), moved, cancelled],
            "default",
            Some("/cal/s.ics"),
        );
        assert_eq!(events.len(), 1, "one master, overrides folded in");
        let master = events.into_iter().next().unwrap();
        assert_eq!(master.overrides.len(), 2);
        assert_eq!(master.exdates, vec![at("2026-12-28T09:00:00Z")]);

        let occurrences =
            master.occurrences_between(at("2026-12-20T00:00:00Z"), at("2027-01-20T00:00:00Z"));
        let summary: Vec<(String, String)> = occurrences
            .iter()
            .map(|o| (o.starts_at.to_rfc3339(), o.title.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "2026-12-21T09:00:00+00:00".to_string(),
                    "Team standup".to_string()
                ),
                (
                    "2027-01-05T10:00:00+00:00".to_string(),
                    "Standup (moved)".to_string()
                ),
                (
                    "2027-01-18T09:00:00+00:00".to_string(),
                    "Team standup".to_string()
                ),
            ]
        );
        // Normal occurrences keep the series' 30-minute duration; the moved
        // override uses its own end.
        assert_eq!(occurrences[0].ends_at, Some(at("2026-12-21T09:30:00Z")));
        assert_eq!(occurrences[1].ends_at, Some(at("2027-01-05T10:45:00Z")));
        assert_eq!(occurrences[2].ends_at, Some(at("2027-01-18T09:30:00Z")));
        assert_eq!(occurrences[0].id, master.id);
        assert!(occurrences[0].recurrence_rule.is_none());
        assert!(occurrences[0].overrides.is_empty());

        // A moved override lands inside the window even when its original
        // recurrence-id was outside it.
        let moved_in =
            master.occurrences_between(at("2027-01-05T00:00:00Z"), at("2027-01-06T00:00:00Z"));
        assert_eq!(moved_in.len(), 1);
        assert_eq!(moved_in[0].starts_at, at("2027-01-05T10:00:00Z"));
    }

    #[test]
    fn unsupported_rrule_falls_back_to_the_master_occurrence() {
        let mut raw = recurring_vevent();
        raw.recurrence_rule = Some("FREQ=HOURLY".into());
        let event = CalendarEvent::from_vevent(&raw, "default", None).unwrap();
        let occurrences =
            event.occurrences_between(at("2026-12-20T00:00:00Z"), at("2026-12-22T00:00:00Z"));
        assert_eq!(occurrences.len(), 1);
        assert_eq!(occurrences[0].starts_at, at("2026-12-21T09:00:00Z"));
        assert!(
            event
                .occurrences_between(at("2026-12-22T00:00:00Z"), at("2026-12-23T00:00:00Z"))
                .is_empty()
        );
    }

    #[test]
    fn orphan_override_becomes_a_standalone_occurrence_event() {
        let orphan = moved_override(&recurring_vevent());
        let events = events_from_vevents(&[orphan], "default", Some("/cal/s.ics"));
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.starts_at, at("2027-01-05T10:00:00Z"));
        assert_eq!(
            event.id,
            format!(
                "calendar:default:series-1@{}",
                at("2027-01-04T09:00:00Z").timestamp()
            )
        );
        assert!(event.document_id.contains('@'));
    }

    #[test]
    fn cancelled_event_is_detected() {
        let mut v = vevent();
        v.status = Some("CANCELLED".into());
        let event = CalendarEvent::from_vevent(&v, "default", None).unwrap();
        assert!(event.is_cancelled());
    }

    #[test]
    fn appointment_classification() {
        assert_eq!(
            classify_event("Dentist", Some("Main Street")),
            EventKind::Appointment
        );
        assert_eq!(
            classify_event("Team offsite", Some("Wellington Airport")),
            EventKind::Flight
        );
    }
}
