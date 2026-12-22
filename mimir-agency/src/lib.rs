//! Mimir's agency layer.
//!
//! The memory lives in Hindsight; this crate is the part that decides and
//! acts on it:
//!
//! * [`trigger`] — what wakes the daemon (timer, connector record, memory
//!   change from a Hindsight webhook).
//! * [`rule`] — versioned TOML rules: trigger → evidence → policy → action.
//! * [`scoring`] / [`policy`] — the deterministic score and the single policy
//!   point (mode, min score, cooldown, quiet hours).
//! * [`ledger`] — the small operational SQLite store (events, triggers,
//!   decisions, approvals, rule state, webhook dedupe). Never a knowledge
//!   store.
//! * [`engine`] — processes a trigger end to end, drafts or executes the
//!   action, records the decision with its evidence ids, and retains the
//!   outcome as feedback.
//! * [`actions`] — the typed deliver actions (`notify` for now), the
//!   [`Notifier`] and [`AgentRunner`] boundaries, and the clock.
//! * [`scheduler`] — turns upcoming calendar records into `event.upcoming`
//!   triggers.
//! * [`webhook`] — Hindsight webhook signature verification and event → trigger
//!   mapping.
//! * [`feedback`] — the outcome/feedback documents that close the learning
//!   loop back into the memory bank.

#![deny(unsafe_code)]

pub mod actions;
pub mod clock;
pub mod context;
pub mod email;
pub mod engine;
pub mod error;
pub mod event;
pub mod feedback;
pub mod learning;
pub mod ledger;
pub mod outbox;
pub mod policy;
pub mod reminder;
pub mod rule;
pub mod schedule;
pub mod scheduler;
pub mod scoring;
pub mod trigger;
pub mod webhook;

pub use actions::{
    AgentRunOutput, AgentRunRequest, AgentRunner, DeliverAction, Deliverer, LogNotifier, Notifier,
    NotifyOnly, RecordingDeliverer, RecordingNotifier, SystemNotifier,
};
pub use clock::{Clock, FixedClock, SystemClock};
pub use context::{ContextBlock, ContextProvider, NoopContextProvider};
pub use email::EmailRecord;
pub use engine::{AgencyEngine, DecisionOutcome, DryRunReport};
pub use error::AgencyError;
pub use event::{
    CalendarDeletion, CalendarEvent, EventKind, EventOverride, MAX_EVENT_DESCRIPTION_CHARS,
    MAX_EVENT_DURATION_DAYS, MAX_EVENT_HORIZON_DAYS, MAX_EVENT_LOCATION_CHARS,
    MAX_EVENT_TITLE_CHARS, NewCalendarEvent, classify_event, events_from_vevents,
};
pub use learning::{Adjustment, RuleSignals};
pub use ledger::{Approval, ApprovalStatus, DecisionRecord, Ledger, Pruned, RetentionPolicy};
pub use outbox::{OutboxAttempt, OutboxEntry, OutboxReport, OutboxStatus};
pub use policy::{PolicyDecision, QuietHours};
pub use reminder::{Reminder, ReminderStatus};
pub use rule::{ContextSource, Rule, RuleDeliver, RuleSet, parse_duration};
pub use schedule::Schedule;
pub use scheduler::{
    DueEmailTriggers, due_email_triggers, due_event_triggers, due_reminder_triggers,
    due_timer_triggers, email_received_trigger, reminder_due_trigger, upcoming_event_trigger,
};
pub use scoring::Score;
pub use trigger::{
    EmailReceived, EventUpcoming, MemoryChanged, ReminderDue, TimerFired, Trigger, TriggerKind,
    TriggerPayload,
};
