//! Turns scheduled records — upcoming calendar events, timer rules, and
//! internal reminders — into triggers.

use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};

use crate::error::AgencyError;
use crate::event::CalendarEvent;
use crate::ledger::Ledger;
use crate::reminder::Reminder;
use crate::rule::{Rule, RuleTriggerKind};
use crate::schedule::Schedule;
use crate::trigger::{
    EventUpcoming, ReminderDue, TimerFired, Trigger, TriggerKind, TriggerPayload,
};

/// Maximum reminders emitted in one scheduler tick.
pub const MAX_REMINDERS_PER_TICK: u32 = 50;

/// Build the `event.upcoming` trigger for a calendar event.
///
/// The dedupe key is `event.upcoming:<event id>:<starts_at unix seconds>`, so
/// an event produces one upcoming trigger per scheduled start time even if the
/// scheduler ticks repeatedly — and a rescheduled event fires again at its new
/// time.
pub fn upcoming_event_trigger(event: &CalendarEvent, now: DateTime<Utc>) -> Trigger {
    let payload = TriggerPayload::EventUpcoming(EventUpcoming {
        event_id: event.id.clone(),
        title: event.title.clone(),
        starts_at: event.starts_at,
        ends_at: event.ends_at,
        location: event.location.clone(),
        event_kind: event.event_kind.as_str().to_string(),
        attendees: event.attendees.clone(),
        document_id: Some(event.document_id.clone()),
    });
    Trigger::new(
        TriggerKind::Connector,
        format!(
            "event.upcoming:{}:{}",
            event.id,
            event.starts_at.timestamp()
        ),
        now,
        event.tags(),
        payload,
    )
}

/// Upcoming events inside the lookahead window as triggers (not yet marked
/// triggered — the caller marks them once submitted).
pub async fn due_event_triggers(
    ledger: &Ledger,
    now: DateTime<Utc>,
    lookahead: Duration,
) -> Result<Vec<Trigger>, AgencyError> {
    let lookahead =
        chrono::Duration::from_std(lookahead).unwrap_or_else(|_| chrono::Duration::hours(24));
    let until = now + lookahead;
    let events = ledger.due_event_triggers(now, until).await?;
    let mut triggers = Vec::new();
    for event in &events {
        if event.is_recurring() {
            // Recurring series expand into one trigger per occurrence inside
            // the look-ahead window; each occurrence dedupes on its own start.
            for occurrence in event.occurrences_between(now, until) {
                triggers.push(upcoming_event_trigger(&occurrence, now));
            }
        } else {
            triggers.push(upcoming_event_trigger(event, now));
        }
    }
    Ok(triggers)
}

/// Timer triggers that are due at `now` for the enabled timer rules.
///
/// Each timer rule has its own schedule and gets its own trigger, deduped per
/// slot with `timer:<rule name>:<slot unix seconds>`. Wall-clock slots only
/// fire within the schedule's grace window, so a missed time is skipped rather
/// than fired late; interval slots fire on the first tick inside the slot.
pub fn due_timer_triggers(
    rules: &[Rule],
    now: DateTime<Utc>,
    local_offset_secs: i32,
) -> Vec<Trigger> {
    let Some(local_offset) = FixedOffset::east_opt(local_offset_secs) else {
        return Vec::new();
    };
    let mut triggers = Vec::new();
    for rule in rules {
        if !rule.enabled || rule.trigger.kind != RuleTriggerKind::Timer {
            continue;
        }
        let Some(schedule_raw) = &rule.trigger.schedule else {
            continue;
        };
        let Ok(schedule) = Schedule::parse(schedule_raw) else {
            continue;
        };
        let Some(slot) = schedule.due_slot(now, local_offset_secs) else {
            continue;
        };
        triggers.push(Trigger::new(
            TriggerKind::Timer,
            format!("timer:{}:{}", rule.name, slot.timestamp()),
            now,
            Vec::new(),
            TriggerPayload::Timer(TimerFired {
                rule: rule.name.clone(),
                schedule: schedule_raw.clone(),
                scheduled_for: slot.with_timezone(&local_offset),
            }),
        ));
    }
    triggers
}

/// Build the `reminder.due` trigger for a reminder coming due.
///
/// The dedupe key is `reminder.due:<reminder id>:<due_at unix seconds>`, so a
/// reminder fires once per due time — and snoozing it (which moves `due_at`)
/// lets it fire again at the new time.
pub fn reminder_due_trigger(reminder: &Reminder, now: DateTime<Utc>) -> Trigger {
    Trigger::new(
        TriggerKind::Reminder,
        format!(
            "reminder.due:{}:{}",
            reminder.id,
            reminder.due_at.timestamp()
        ),
        now,
        vec!["src:mimir".into(), "kind:reminder".into()],
        TriggerPayload::ReminderDue(ReminderDue {
            reminder_id: reminder.id.clone(),
            title: reminder.title.clone(),
            due_at: reminder.due_at,
            notes: reminder.notes.clone(),
            source: reminder.source.clone(),
            source_document: reminder.source_document.clone(),
            snooze_count: reminder.snooze_count,
        }),
    )
}

/// Reminder triggers that are due at `now`.
///
/// Reminders are only emitted when at least one enabled `reminder_due` rule
/// exists, so a due reminder is never consumed silently while no rule can act
/// on it (the caller marks each emitted reminder fired via
/// [`Ledger::mark_reminder_fired`]).
pub async fn due_reminder_triggers(
    ledger: &Ledger,
    rules: &[Rule],
    now: DateTime<Utc>,
) -> Result<Vec<Trigger>, AgencyError> {
    let has_rule = rules
        .iter()
        .any(|rule| rule.enabled && rule.trigger.kind == RuleTriggerKind::ReminderDue);
    if !has_rule {
        return Ok(Vec::new());
    }
    let due = ledger.due_reminders(now, MAX_REMINDERS_PER_TICK).await?;
    Ok(due
        .iter()
        .map(|reminder| reminder_due_trigger(reminder, now))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CalendarEvent;
    use mimir_calendar::RawVEvent;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event(starts: &str) -> CalendarEvent {
        let v = RawVEvent {
            uid: Some("uid-1".into()),
            summary: Some("Flight NZ123".into()),
            starts_at: Some(at(starts)),
            ends_at: None,
            location: Some("Auckland Airport".into()),
            description: None,
            status: None,
            recurrence_rule: None,
            tzid: None,
            recurrence_id: None,
            exdates: vec![],
            attendees: vec![],
            organizer: None,
        };
        CalendarEvent::from_vevent(&v, "default", None).unwrap()
    }

    #[tokio::test]
    async fn due_event_triggers_returns_events_inside_the_window() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        ledger
            .upsert_event(&event("2026-12-20T09:00:00Z"), now)
            .await
            .unwrap();
        let triggers = due_event_triggers(&ledger, now, Duration::from_secs(24 * 3600))
            .await
            .unwrap();
        assert_eq!(triggers.len(), 1);
        let trigger = &triggers[0];
        let expected_start = at("2026-12-20T09:00:00Z").timestamp();
        assert_eq!(
            trigger.dedupe_key,
            format!("event.upcoming:calendar:default:uid-1:{expected_start}")
        );
        assert!(trigger.tags.contains(&"kind:flight".to_string()));
        match &trigger.payload {
            TriggerPayload::EventUpcoming(p) => {
                assert_eq!(p.title, "Flight NZ123");
                assert_eq!(p.event_kind, "flight");
                assert_eq!(p.starts_at, at("2026-12-20T09:00:00Z"));
            }
            other => panic!("expected event_upcoming, got {other:?}"),
        }
    }

    const TIMER_RULE: &str = r#"
name = "timer.brief"
[trigger]
kind = "timer"
schedule = "weekdays 08:00"
[policy]
mode = "notify"
[action]
type = "notify"
title = "Brief for {{date}}"
body = "Scheduled {{schedule}} at {{time}}"
"#;

    fn timer_rule(toml: &str) -> Rule {
        crate::rule::RuleSet::parse_rule(toml).unwrap()
    }

    #[test]
    fn due_timer_triggers_fires_a_clock_rule_within_grace() {
        let rule = timer_rule(TIMER_RULE);
        // Monday 21 December 2026, 08:01 UTC.
        let now = at("2026-12-21T08:01:00Z");
        let triggers = due_timer_triggers(std::slice::from_ref(&rule), now, 0);
        assert_eq!(triggers.len(), 1);
        let trigger = &triggers[0];
        assert_eq!(trigger.kind, TriggerKind::Timer);
        let slot = at("2026-12-21T08:00:00Z");
        assert_eq!(
            trigger.dedupe_key,
            format!("timer:timer.brief:{}", slot.timestamp())
        );
        match &trigger.payload {
            TriggerPayload::Timer(p) => {
                assert_eq!(p.rule, "timer.brief");
                assert_eq!(p.schedule, "weekdays 08:00");
                assert_eq!(
                    p.scheduled_for,
                    slot.with_timezone(&FixedOffset::east_opt(0).unwrap())
                );
            }
            other => panic!("expected timer payload, got {other:?}"),
        }
        // Later than the grace window: skipped, not fired late.
        let late = at("2026-12-21T08:30:00Z");
        assert!(due_timer_triggers(std::slice::from_ref(&rule), late, 0).is_empty());
        // Not a weekday.
        let sunday = at("2026-12-20T08:01:00Z");
        assert!(due_timer_triggers(std::slice::from_ref(&rule), sunday, 0).is_empty());
    }

    #[test]
    fn each_timer_rule_gets_its_own_trigger_and_disabled_is_skipped() {
        let first = timer_rule(TIMER_RULE);
        let second = timer_rule(&TIMER_RULE.replace("timer.brief", "timer.second"));
        let mut disabled = timer_rule(&TIMER_RULE.replace("timer.brief", "timer.off"));
        disabled.enabled = false;
        let now = at("2026-12-21T08:01:00Z");
        let triggers = due_timer_triggers(&[first, second, disabled], now, 0);
        assert_eq!(triggers.len(), 2);
        assert_ne!(triggers[0].dedupe_key, triggers[1].dedupe_key);
        assert!(triggers[0].dedupe_key.starts_with("timer:timer."));
    }

    #[test]
    fn interval_timer_fires_once_per_slot() {
        let rule = timer_rule(
            r#"
name = "timer.ping"
[trigger]
kind = "timer"
schedule = "every 6h"
[action]
type = "notify"
title = "Ping"
body = "{{time}}"
"#,
        );
        let early = due_timer_triggers(std::slice::from_ref(&rule), at("2026-12-19T07:30:00Z"), 0);
        let later = due_timer_triggers(std::slice::from_ref(&rule), at("2026-12-19T07:45:00Z"), 0);
        assert_eq!(early.len(), 1);
        assert_eq!(later.len(), 1);
        assert_eq!(early[0].dedupe_key, later[0].dedupe_key);
        assert_eq!(
            early[0].dedupe_key,
            format!(
                "timer:timer.ping:{}",
                at("2026-12-19T06:00:00Z").timestamp()
            )
        );
        let next_slot =
            due_timer_triggers(std::slice::from_ref(&rule), at("2026-12-19T12:10:00Z"), 0);
        assert_ne!(next_slot[0].dedupe_key, early[0].dedupe_key);
    }

    #[test]
    fn timer_trigger_uses_the_local_offset() {
        let rule = timer_rule(TIMER_RULE.replace("weekdays 08:00", "08:00").as_str());
        // 19:01 UTC is 08:01 the next day in UTC+13.
        let triggers = due_timer_triggers(&[rule], at("2026-12-19T19:01:00Z"), 13 * 3600);
        assert_eq!(triggers.len(), 1);
        match &triggers[0].payload {
            TriggerPayload::Timer(p) => {
                assert_eq!(p.scheduled_for.to_rfc3339(), "2026-12-20T08:00:00+13:00");
            }
            other => panic!("expected timer payload, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recurring_event_expands_into_occurrence_triggers() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let mut master = event("2026-12-21T09:00:00Z");
        master.recurrence_rule = Some("FREQ=DAILY".into());
        master.exdates = vec![at("2026-12-22T09:00:00Z")];
        ledger.upsert_event(&master, now).await.unwrap();

        let lookahead = Duration::from_secs(3 * 24 * 3600);
        let triggers = due_event_triggers(&ledger, now, lookahead).await.unwrap();
        // Daily from 21 Dec 09:00; the 22nd is excluded; window ends 22 Dec
        // 12:00, so only the 21st is inside. Widen the window for two more.
        assert_eq!(triggers.len(), 1);
        assert_eq!(
            triggers[0].dedupe_key,
            format!(
                "event.upcoming:calendar:default:uid-1:{}",
                at("2026-12-21T09:00:00Z").timestamp()
            )
        );

        let wide = Duration::from_secs(5 * 24 * 3600);
        let triggers = due_event_triggers(&ledger, now, wide).await.unwrap();
        let starts: Vec<String> = triggers
            .iter()
            .map(|trigger| match &trigger.payload {
                TriggerPayload::EventUpcoming(p) => p.starts_at.to_rfc3339(),
                other => panic!("expected event_upcoming, got {other:?}"),
            })
            .collect();
        assert_eq!(
            starts,
            vec![
                "2026-12-21T09:00:00+00:00".to_string(),
                "2026-12-23T09:00:00+00:00".to_string(),
                "2026-12-24T09:00:00+00:00".to_string(),
            ]
        );
        assert_ne!(triggers[0].dedupe_key, triggers[1].dedupe_key);
    }

    #[tokio::test]
    async fn rescheduled_event_produces_a_new_dedupe_key() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let first = upcoming_event_trigger(&event("2026-12-20T09:00:00Z"), now);
        let second = upcoming_event_trigger(&event("2026-12-20T11:00:00Z"), now);
        assert_ne!(first.dedupe_key, second.dedupe_key);
        assert!(ledger.insert_trigger(&first, now).await.unwrap());
        assert!(
            ledger.insert_trigger(&second, now).await.unwrap(),
            "a rescheduled event must be able to trigger again"
        );
    }

    const REMINDER_RULE: &str = r#"
name = "reminder.due"
[trigger]
kind = "reminder_due"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "{{reminder_notes}}"
"#;

    #[tokio::test]
    async fn due_reminder_triggers_only_fire_when_a_rule_exists() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let created = at("2026-12-20T11:00:00Z");
        let now = at("2026-12-20T12:00:00Z");
        let reminder = Reminder::new(
            "Check visa",
            at("2026-12-20T11:30:00Z"),
            "tool",
            Some("For the trip"),
            Some("mimir:email:1"),
            created,
        )
        .unwrap();
        ledger.create_reminder(&reminder).await.unwrap();

        // No reminder rule: nothing is emitted, so the reminder is not consumed.
        assert!(
            due_reminder_triggers(&ledger, &[], now)
                .await
                .unwrap()
                .is_empty()
        );

        let rule = timer_rule(REMINDER_RULE);
        let triggers = due_reminder_triggers(&ledger, std::slice::from_ref(&rule), now)
            .await
            .unwrap();
        assert_eq!(triggers.len(), 1);
        let trigger = &triggers[0];
        assert_eq!(trigger.kind, TriggerKind::Reminder);
        assert_eq!(
            trigger.dedupe_key,
            format!(
                "reminder.due:{}:{}",
                reminder.id,
                reminder.due_at.timestamp()
            )
        );
        assert!(trigger.tags.contains(&"kind:reminder".to_string()));
        match &trigger.payload {
            TriggerPayload::ReminderDue(payload) => {
                assert_eq!(payload.reminder_id, reminder.id);
                assert_eq!(payload.title, "Check visa");
                assert_eq!(payload.due_at, reminder.due_at);
                assert_eq!(payload.notes.as_deref(), Some("For the trip"));
                assert_eq!(payload.source, "tool");
                assert_eq!(payload.source_document.as_deref(), Some("mimir:email:1"));
                assert_eq!(payload.snooze_count, 0);
            }
            other => panic!("expected reminder payload, got {other:?}"),
        }
        assert_eq!(trigger.anchor(), Some(reminder.due_at));

        // Before its due time: no trigger.
        let earlier = at("2026-12-20T11:00:00Z");
        assert!(
            due_reminder_triggers(&ledger, std::slice::from_ref(&rule), earlier)
                .await
                .unwrap()
                .is_empty()
        );

        // After firing and snoozing, the reminder fires again with a new key.
        assert!(
            ledger
                .mark_reminder_fired(&reminder.id, reminder.due_at, now)
                .await
                .unwrap()
        );
        let snoozed_until = at("2026-12-20T13:00:00Z");
        assert!(
            ledger
                .snooze_reminder(&reminder.id, snoozed_until, now)
                .await
                .unwrap()
        );
        let after_snooze = at("2026-12-20T13:01:00Z");
        let triggers = due_reminder_triggers(&ledger, std::slice::from_ref(&rule), after_snooze)
            .await
            .unwrap();
        assert_eq!(triggers.len(), 1);
        assert_ne!(triggers[0].dedupe_key, trigger.dedupe_key);
        match &triggers[0].payload {
            TriggerPayload::ReminderDue(payload) => {
                assert_eq!(payload.due_at, snoozed_until);
                assert_eq!(payload.snooze_count, 1);
            }
            other => panic!("expected reminder payload, got {other:?}"),
        }
        assert!(
            ledger.insert_trigger(trigger, now).await.unwrap(),
            "first slot is new"
        );
        assert!(
            ledger
                .insert_trigger(&triggers[0], after_snooze)
                .await
                .unwrap(),
            "snoozed slot is a distinct dedupe key"
        );
    }
}
