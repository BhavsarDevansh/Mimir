//! The operational ledger: a small SQLite store for the things the agency
//! needs in order to run safely, never a knowledge store.
//!
//! Tables: calendar events (the minimal typed record a rule can key on),
//! reminders (Mimir's own scheduler items), triggers (deduped inbox),
//! decisions (audit with evidence ids), approvals (the user's inbox), rule
//! state (cooldowns), webhook dedupe, and cursors.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use mimir_memory::Evidence;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use crate::actions::DeliverAction;
use crate::context::ContextBlock;
use crate::email::EmailRecord;
use crate::error::AgencyError;
use crate::event::{CalendarEvent, EventKind};
use crate::outbox::{OutboxEntry, OutboxStatus};
use crate::reminder::{Reminder, ReminderStatus};
use crate::trigger::{Trigger, TriggerKind, TriggerPayload};

fn fmt_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339()
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, AgencyError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| AgencyError::Ledger(format!("invalid stored timestamp `{raw}`: {e}")))
}

fn parse_opt_ts(raw: Option<String>) -> Result<Option<DateTime<Utc>>, AgencyError> {
    match raw {
        Some(s) => Ok(Some(parse_ts(&s)?)),
        None => Ok(None),
    }
}

/// Status of an approval in the user's inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    /// Waiting for the user.
    Pending,
    /// Approved and delivered.
    Executed,
    /// Rejected by the user.
    Rejected,
    /// Approved but delivery failed.
    Failed,
}

impl ApprovalStatus {
    /// Wire value stored in SQLite.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executed => "executed",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
        }
    }

    /// Parse a stored wire value.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "executed" => Some(Self::Executed),
            "rejected" => Some(Self::Rejected),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One decision record: what a rule did for a trigger, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecord {
    /// Decision id.
    pub id: String,
    /// The trigger that caused it.
    pub trigger_id: String,
    /// The rule that matched.
    pub rule_name: String,
    /// The rule version at decision time.
    pub rule_version: u32,
    /// The deterministic score.
    pub score: f64,
    /// Outcome wire value (`suggested`, `notified`, `ignored`, …).
    pub outcome: String,
    /// Human-readable reason.
    pub reason: String,
    /// Evidence the decision was based on.
    pub evidence: Vec<Evidence>,
    /// Deterministic context packs handed to the agent, if any.
    #[serde(default)]
    pub context: Vec<ContextBlock>,
    /// When the decision was made.
    pub created_at: DateTime<Utc>,
}

/// A queued suggestion awaiting the user's approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    /// Approval id.
    pub id: String,
    /// The decision that produced it.
    pub decision_id: String,
    /// The rule that produced it.
    pub rule_name: String,
    /// The trigger that caused it.
    pub trigger_id: String,
    /// Title shown in the inbox.
    pub title: String,
    /// Body (e.g. the agent's brief).
    pub body: String,
    /// Current status.
    pub status: ApprovalStatus,
    /// What will happen if the user approves.
    pub deliver: DeliverAction,
    /// Evidence behind the suggestion.
    pub evidence: Vec<Evidence>,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When the user decided.
    pub decided_at: Option<DateTime<Utc>>,
}

/// How long the ledger keeps operational history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Processed triggers are removed after this age.
    pub processed_triggers: chrono::Duration,
    /// Webhook dedupe rows are removed after this age.
    pub webhook_events: chrono::Duration,
    /// Decisions are removed after this age.
    pub decisions: chrono::Duration,
    /// Done/cancelled reminders are removed after this age.
    pub closed_reminders: chrono::Duration,
    /// Finished (delivered or failed) outbox entries are removed after this age.
    pub outbox: chrono::Duration,
    /// Email index records are removed after this age.
    pub emails: chrono::Duration,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            processed_triggers: chrono::Duration::days(30),
            webhook_events: chrono::Duration::days(30),
            decisions: chrono::Duration::days(180),
            closed_reminders: chrono::Duration::days(180),
            outbox: chrono::Duration::days(180),
            emails: chrono::Duration::days(90),
        }
    }
}

/// Counts removed by one prune pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pruned {
    /// Processed triggers deleted.
    pub triggers: u64,
    /// Webhook dedupe rows deleted.
    pub webhook_events: u64,
    /// Decisions deleted.
    pub decisions: u64,
    /// Closed (done/cancelled) reminders deleted.
    pub reminders: u64,
    /// Finished (delivered or failed) outbox entries deleted.
    pub outbox: u64,
    /// Email index records deleted.
    pub emails: u64,
}

/// The operational ledger.
#[derive(Debug, Clone)]
pub struct Ledger {
    pool: SqlitePool,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS events (
        id TEXT PRIMARY KEY,
        account TEXT NOT NULL,
        source TEXT NOT NULL,
        key TEXT NOT NULL,
        href TEXT,
        uid TEXT,
        title TEXT NOT NULL,
        starts_at TEXT NOT NULL,
        ends_at TEXT,
        location TEXT,
        description TEXT,
        status TEXT,
        recurrence_rule TEXT,
        timezone TEXT,
        exdates_json TEXT NOT NULL DEFAULT '[]',
        overrides_json TEXT NOT NULL DEFAULT '[]',
        attendees_json TEXT NOT NULL DEFAULT '[]',
        organizer TEXT,
        event_kind TEXT NOT NULL,
        document_id TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        triggered_at TEXT
    )",
    "CREATE TABLE IF NOT EXISTS triggers (
        id TEXT PRIMARY KEY,
        dedupe_key TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        occurred_at TEXT NOT NULL,
        tags_json TEXT NOT NULL DEFAULT '[]',
        payload_json TEXT NOT NULL,
        created_at TEXT NOT NULL,
        processed_at TEXT
    )",
    "CREATE TABLE IF NOT EXISTS decisions (
        id TEXT PRIMARY KEY,
        trigger_id TEXT NOT NULL,
        rule_name TEXT NOT NULL,
        rule_version INTEGER NOT NULL,
        score REAL NOT NULL,
        outcome TEXT NOT NULL,
        reason TEXT NOT NULL,
        evidence_json TEXT NOT NULL DEFAULT '[]',
        context_json TEXT NOT NULL DEFAULT '[]',
        created_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS approvals (
        id TEXT PRIMARY KEY,
        decision_id TEXT NOT NULL,
        rule_name TEXT NOT NULL,
        trigger_id TEXT NOT NULL,
        title TEXT NOT NULL,
        body TEXT NOT NULL,
        status TEXT NOT NULL,
        deliver_json TEXT NOT NULL,
        evidence_json TEXT NOT NULL DEFAULT '[]',
        created_at TEXT NOT NULL,
        decided_at TEXT
    )",
    "CREATE TABLE IF NOT EXISTS rule_state (
        rule_name TEXT PRIMARY KEY,
        last_fired_at TEXT,
        fire_count INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE TABLE IF NOT EXISTS webhook_events (
        event_id TEXT PRIMARY KEY,
        event_type TEXT NOT NULL,
        received_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS kv (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS reminders (
        id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        notes TEXT,
        due_at TEXT NOT NULL,
        status TEXT NOT NULL,
        source TEXT NOT NULL,
        source_document TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        fired_at TEXT,
        snooze_count INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE TABLE IF NOT EXISTS outbox (
        id TEXT PRIMARY KEY,
        approval_id TEXT,
        rule_name TEXT NOT NULL,
        trigger_id TEXT NOT NULL,
        title TEXT NOT NULL,
        body TEXT NOT NULL,
        deliver_json TEXT NOT NULL,
        status TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt_at TEXT NOT NULL,
        last_error TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS emails (
        id TEXT PRIMARY KEY,
        account TEXT NOT NULL,
        folder TEXT NOT NULL,
        source_path TEXT NOT NULL,
        source_mtime INTEGER NOT NULL DEFAULT 0,
        message_id TEXT,
        subject TEXT NOT NULL,
        from_name TEXT,
        from_email TEXT NOT NULL,
        to_addrs TEXT,
        received_at TEXT NOT NULL,
        snippet TEXT NOT NULL,
        ingested_at TEXT NOT NULL,
        notified_at TEXT
    )",
];

impl Ledger {
    async fn from_pool(pool: SqlitePool) -> Result<Self, AgencyError> {
        for statement in SCHEMA {
            sqlx::raw_sql(*statement).execute(&pool).await?;
        }
        Self::migrate(&pool).await?;
        Ok(Self { pool })
    }

    /// Add columns introduced after a ledger was first created.
    async fn migrate(pool: &SqlitePool) -> Result<(), AgencyError> {
        const COLUMN_MIGRATIONS: &[(&str, &str, &str)] = &[
            ("events", "href", "ALTER TABLE events ADD COLUMN href TEXT"),
            (
                "events",
                "timezone",
                "ALTER TABLE events ADD COLUMN timezone TEXT",
            ),
            (
                "events",
                "exdates_json",
                "ALTER TABLE events ADD COLUMN exdates_json TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "events",
                "overrides_json",
                "ALTER TABLE events ADD COLUMN overrides_json TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "decisions",
                "context_json",
                "ALTER TABLE decisions ADD COLUMN context_json TEXT NOT NULL DEFAULT '[]'",
            ),
        ];
        for (table, column, ddl) in COLUMN_MIGRATIONS {
            if Self::has_column(pool, table, column).await? {
                continue;
            }
            // Another process (daemon vs CLI) may migrate concurrently; if the
            // column appeared meanwhile, the re-check accepts it.
            let altered = sqlx::raw_sql(*ddl).execute(pool).await;
            if altered.is_err() && !Self::has_column(pool, table, column).await? {
                altered?;
            }
        }
        Ok(())
    }

    async fn has_column(pool: &SqlitePool, table: &str, column: &str) -> Result<bool, AgencyError> {
        let columns = match table {
            "events" => {
                sqlx::query("PRAGMA table_info(events)")
                    .fetch_all(pool)
                    .await?
            }
            "decisions" => {
                sqlx::query("PRAGMA table_info(decisions)")
                    .fetch_all(pool)
                    .await?
            }
            other => {
                return Err(AgencyError::Ledger(format!(
                    "unknown table `{other}` in migration"
                )));
            }
        };
        Ok(columns.iter().any(|row| {
            row.try_get::<String, _>("name")
                .is_ok_and(|name| name == column)
        }))
    }

    /// Open (creating if missing) the ledger at `path`.
    pub async fn open(path: &Path) -> Result<Self, AgencyError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Concurrent trigger workers share the pool; wait for the write
            // lock instead of failing with SQLITE_BUSY.
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    /// Open an ephemeral in-memory ledger (tests).
    pub async fn open_in_memory() -> Result<Self, AgencyError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|e| AgencyError::Ledger(e.to_string()))?
            .journal_mode(SqliteJournalMode::Memory);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    /// Insert or update a calendar event record.
    pub async fn upsert_event(
        &self,
        event: &CalendarEvent,
        now: DateTime<Utc>,
    ) -> Result<(), AgencyError> {
        let attendees = serde_json::to_string(&event.attendees)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let exdates = serde_json::to_string(&event.exdates)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let overrides = serde_json::to_string(&event.overrides)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        sqlx::query(
            "INSERT INTO events (
                id, account, source, key, href, uid, title, starts_at, ends_at, location,
                description, status, recurrence_rule, timezone, exdates_json, overrides_json,
                attendees_json, organizer, event_kind, document_id, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                account=excluded.account, source=excluded.source, key=excluded.key,
                href=excluded.href, uid=excluded.uid, title=excluded.title,
                starts_at=excluded.starts_at,
                ends_at=excluded.ends_at, location=excluded.location,
                description=excluded.description, status=excluded.status,
                recurrence_rule=excluded.recurrence_rule,
                timezone=excluded.timezone,
                exdates_json=excluded.exdates_json,
                overrides_json=excluded.overrides_json,
                attendees_json=excluded.attendees_json, organizer=excluded.organizer,
                event_kind=excluded.event_kind, document_id=excluded.document_id,
                updated_at=excluded.updated_at,
                triggered_at=CASE
                    WHEN events.starts_at = excluded.starts_at THEN events.triggered_at
                    ELSE NULL
                END",
        )
        .bind(&event.id)
        .bind(&event.account)
        .bind(&event.source)
        .bind(&event.key)
        .bind(&event.href)
        .bind(&event.uid)
        .bind(&event.title)
        .bind(fmt_ts(event.starts_at))
        .bind(event.ends_at.map(fmt_ts))
        .bind(&event.location)
        .bind(&event.description)
        .bind(&event.status)
        .bind(&event.recurrence_rule)
        .bind(&event.timezone)
        .bind(exdates)
        .bind(overrides)
        .bind(attendees)
        .bind(&event.organizer)
        .bind(event.event_kind.as_str())
        .bind(&event.document_id)
        .bind(fmt_ts(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn row_to_event(row: &sqlx::sqlite::SqliteRow) -> Result<CalendarEvent, AgencyError> {
        let attendees_json: String = row.try_get("attendees_json")?;
        let attendees: Vec<String> = serde_json::from_str(&attendees_json)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let exdates_json: String = row.try_get("exdates_json")?;
        let exdates: Vec<DateTime<Utc>> =
            serde_json::from_str(&exdates_json).map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let overrides_json: String = row.try_get("overrides_json")?;
        let overrides: Vec<crate::event::EventOverride> = serde_json::from_str(&overrides_json)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let kind_raw: String = row.try_get("event_kind")?;
        let event_kind = EventKind::parse(&kind_raw).unwrap_or(EventKind::Appointment);
        Ok(CalendarEvent {
            id: row.try_get("id")?,
            account: row.try_get("account")?,
            source: row.try_get("source")?,
            key: row.try_get("key")?,
            href: row.try_get("href")?,
            uid: row.try_get("uid")?,
            title: row.try_get("title")?,
            starts_at: parse_ts(&row.try_get::<String, _>("starts_at")?)?,
            ends_at: parse_opt_ts(row.try_get("ends_at")?)?,
            location: row.try_get("location")?,
            description: row.try_get("description")?,
            status: row.try_get("status")?,
            recurrence_rule: row.try_get("recurrence_rule")?,
            timezone: row.try_get("timezone")?,
            exdates,
            overrides,
            attendees,
            organizer: row.try_get("organizer")?,
            event_kind,
            document_id: row.try_get("document_id")?,
        })
    }

    /// Every stored event, ordered by start time.
    pub async fn events(&self) -> Result<Vec<CalendarEvent>, AgencyError> {
        let rows = sqlx::query("SELECT * FROM events ORDER BY starts_at ASC")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(Self::row_to_event).collect()
    }

    /// One stored event by its stable id.
    pub async fn event_by_id(&self, id: &str) -> Result<Option<CalendarEvent>, AgencyError> {
        let row = sqlx::query("SELECT * FROM events WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(Self::row_to_event).transpose()
    }

    /// One stored event by its CalDAV resource href within an account.
    pub async fn event_by_href(
        &self,
        account: &str,
        href: &str,
    ) -> Result<Option<CalendarEvent>, AgencyError> {
        let row = sqlx::query("SELECT * FROM events WHERE account = ? AND href = ?")
            .bind(account)
            .bind(href)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(Self::row_to_event).transpose()
    }

    /// Non-cancelled event occurrences overlapping `[from, to)`.
    ///
    /// Recurring series are expanded into occurrences whose start lies in the
    /// window; one-off events count when they overlap it.
    pub async fn occurrences_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<CalendarEvent>, AgencyError> {
        let rows = sqlx::query(
            "SELECT * FROM events
             WHERE (status IS NULL OR UPPER(status) != 'CANCELLED')
               AND (
                 recurrence_rule IS NOT NULL
                 OR (starts_at < ? AND COALESCE(ends_at, starts_at) > ?)
               )
             ORDER BY starts_at ASC
             LIMIT 500",
        )
        .bind(fmt_ts(to))
        .bind(fmt_ts(from))
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let event = Self::row_to_event(row)?;
            if event.is_recurring() {
                let expand_from = from - chrono::Duration::seconds(1);
                for occurrence in event.occurrences_between(expand_from, to) {
                    if occurrence.starts_at >= from && occurrence.starts_at < to {
                        out.push(occurrence);
                    }
                }
            } else {
                out.push(event);
            }
        }
        out.sort_by_key(|event| event.starts_at);
        Ok(out)
    }

    /// Delete a stored event. Returns `true` when a row was removed.
    pub async fn delete_event(&self, id: &str) -> Result<bool, AgencyError> {
        let result = sqlx::query("DELETE FROM events WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Non-cancelled events the scheduler should look at: not-yet-triggered
    /// one-offs starting inside the window, plus every recurring series (the
    /// caller expands its occurrences inside the window).
    pub async fn due_event_triggers(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<CalendarEvent>, AgencyError> {
        let rows = sqlx::query(
            "SELECT * FROM events
             WHERE (status IS NULL OR UPPER(status) != 'CANCELLED')
               AND (
                 (triggered_at IS NULL AND starts_at > ? AND starts_at <= ?)
                 OR recurrence_rule IS NOT NULL
               )
             ORDER BY starts_at ASC
             LIMIT 200",
        )
        .bind(fmt_ts(now))
        .bind(fmt_ts(until))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_event).collect()
    }

    /// Mark a one-off event's upcoming trigger as emitted.
    ///
    /// Recurring series are left alone: each occurrence is deduped by its
    /// trigger key instead of by a single `triggered_at` flag.
    pub async fn mark_event_triggered(
        &self,
        event_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AgencyError> {
        sqlx::query("UPDATE events SET triggered_at = ? WHERE id = ? AND recurrence_rule IS NULL")
            .bind(fmt_ts(at))
            .bind(event_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Triggers
    // -----------------------------------------------------------------------

    /// Insert a trigger, deduped by `dedupe_key`.
    ///
    /// Returns `true` when the trigger was new and inserted, `false` when a
    /// trigger with the same dedupe key already existed.
    pub async fn insert_trigger(
        &self,
        trigger: &Trigger,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let payload = serde_json::to_string(&trigger.payload)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let tags =
            serde_json::to_string(&trigger.tags).map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO triggers
                (id, dedupe_key, kind, occurred_at, tags_json, payload_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&trigger.id)
        .bind(&trigger.dedupe_key)
        .bind(trigger.kind.as_str())
        .bind(fmt_ts(trigger.occurred_at))
        .bind(tags)
        .bind(payload)
        .bind(fmt_ts(now))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Mark a trigger as processed.
    pub async fn mark_trigger_processed(
        &self,
        trigger_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AgencyError> {
        sqlx::query("UPDATE triggers SET processed_at = ? WHERE id = ?")
            .bind(fmt_ts(at))
            .bind(trigger_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    fn row_to_trigger(row: &sqlx::sqlite::SqliteRow) -> Result<Trigger, AgencyError> {
        let kind_raw: String = row.try_get("kind")?;
        let kind = match kind_raw.as_str() {
            "timer" => TriggerKind::Timer,
            "connector" => TriggerKind::Connector,
            "memory" => TriggerKind::Memory,
            other => {
                return Err(AgencyError::Ledger(format!(
                    "unknown trigger kind `{other}`"
                )));
            }
        };
        let tags_json: String = row.try_get("tags_json")?;
        let tags: Vec<String> =
            serde_json::from_str(&tags_json).map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let payload_json: String = row.try_get("payload_json")?;
        let payload: TriggerPayload = serde_json::from_str(&payload_json)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored trigger payload: {e}")))?;
        Ok(Trigger {
            id: row.try_get("id")?,
            kind,
            occurred_at: parse_ts(&row.try_get::<String, _>("occurred_at")?)?,
            dedupe_key: row.try_get("dedupe_key")?,
            tags,
            payload,
        })
    }

    /// Triggers that were inserted but never processed (recovery on startup).
    pub async fn pending_triggers(&self) -> Result<Vec<Trigger>, AgencyError> {
        let rows = sqlx::query(
            "SELECT * FROM triggers WHERE processed_at IS NULL ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_trigger).collect()
    }

    // -----------------------------------------------------------------------
    // Decisions
    // -----------------------------------------------------------------------

    /// Record a decision.
    pub async fn record_decision(&self, decision: &DecisionRecord) -> Result<(), AgencyError> {
        let evidence = serde_json::to_string(&decision.evidence)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let context = serde_json::to_string(&decision.context)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        sqlx::query(
            "INSERT INTO decisions
                (id, trigger_id, rule_name, rule_version, score, outcome, reason, evidence_json, context_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&decision.id)
        .bind(&decision.trigger_id)
        .bind(&decision.rule_name)
        .bind(i64::from(decision.rule_version))
        .bind(decision.score)
        .bind(&decision.outcome)
        .bind(&decision.reason)
        .bind(evidence)
        .bind(context)
        .bind(fmt_ts(decision.created_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn row_to_decision(row: &sqlx::sqlite::SqliteRow) -> Result<DecisionRecord, AgencyError> {
        let evidence_json: String = row.try_get("evidence_json")?;
        let evidence: Vec<Evidence> = serde_json::from_str(&evidence_json)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored evidence: {e}")))?;
        let context_json: String = row.try_get("context_json")?;
        let context: Vec<ContextBlock> = serde_json::from_str(&context_json)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored context: {e}")))?;
        let rule_version: i64 = row.try_get("rule_version")?;
        Ok(DecisionRecord {
            id: row.try_get("id")?,
            trigger_id: row.try_get("trigger_id")?,
            rule_name: row.try_get("rule_name")?,
            rule_version: u32::try_from(rule_version).unwrap_or(0),
            score: row.try_get("score")?,
            outcome: row.try_get("outcome")?,
            reason: row.try_get("reason")?,
            evidence,
            context,
            created_at: parse_ts(&row.try_get::<String, _>("created_at")?)?,
        })
    }

    /// The most recent decisions, newest first.
    pub async fn decisions(&self, limit: u32) -> Result<Vec<DecisionRecord>, AgencyError> {
        let rows = sqlx::query("SELECT * FROM decisions ORDER BY created_at DESC, id DESC LIMIT ?")
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(Self::row_to_decision).collect()
    }

    // -----------------------------------------------------------------------
    // Approvals
    // -----------------------------------------------------------------------

    fn row_to_approval(row: &sqlx::sqlite::SqliteRow) -> Result<Approval, AgencyError> {
        let status_raw: String = row.try_get("status")?;
        let status = ApprovalStatus::parse(&status_raw).ok_or_else(|| {
            AgencyError::Ledger(format!("unknown approval status `{status_raw}`"))
        })?;
        let deliver_json: String = row.try_get("deliver_json")?;
        let deliver: DeliverAction = serde_json::from_str(&deliver_json)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored deliver action: {e}")))?;
        let evidence_json: String = row.try_get("evidence_json")?;
        let evidence: Vec<Evidence> = serde_json::from_str(&evidence_json)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored evidence: {e}")))?;
        Ok(Approval {
            id: row.try_get("id")?,
            decision_id: row.try_get("decision_id")?,
            rule_name: row.try_get("rule_name")?,
            trigger_id: row.try_get("trigger_id")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            status,
            deliver,
            evidence,
            created_at: parse_ts(&row.try_get::<String, _>("created_at")?)?,
            decided_at: parse_opt_ts(row.try_get("decided_at")?)?,
        })
    }

    /// Insert a new approval.
    pub async fn create_approval(&self, approval: &Approval) -> Result<(), AgencyError> {
        let deliver = serde_json::to_string(&approval.deliver)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        let evidence = serde_json::to_string(&approval.evidence)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        sqlx::query(
            "INSERT INTO approvals
                (id, decision_id, rule_name, trigger_id, title, body, status, deliver_json,
                 evidence_json, created_at, decided_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&approval.id)
        .bind(&approval.decision_id)
        .bind(&approval.rule_name)
        .bind(&approval.trigger_id)
        .bind(&approval.title)
        .bind(&approval.body)
        .bind(approval.status.as_str())
        .bind(deliver)
        .bind(evidence)
        .bind(fmt_ts(approval.created_at))
        .bind(approval.decided_at.map(fmt_ts))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch one approval by id.
    pub async fn approval(&self, id: &str) -> Result<Option<Approval>, AgencyError> {
        let row = sqlx::query("SELECT * FROM approvals WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(Self::row_to_approval).transpose()
    }

    /// Pending approvals, oldest first.
    pub async fn pending_approvals(&self) -> Result<Vec<Approval>, AgencyError> {
        let rows = sqlx::query(
            "SELECT * FROM approvals WHERE status = 'pending' ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_approval).collect()
    }

    /// All approvals, newest first (for history).
    pub async fn approvals(&self, limit: u32) -> Result<Vec<Approval>, AgencyError> {
        let rows = sqlx::query("SELECT * FROM approvals ORDER BY created_at DESC, id DESC LIMIT ?")
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(Self::row_to_approval).collect()
    }

    /// Update an approval's status and decision time.
    pub async fn set_approval_status(
        &self,
        id: &str,
        status: ApprovalStatus,
        decided_at: Option<DateTime<Utc>>,
    ) -> Result<(), AgencyError> {
        sqlx::query("UPDATE approvals SET status = ?, decided_at = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(decided_at.map(fmt_ts))
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Atomically move an approval from one status to another.
    ///
    /// Returns `true` only when the approval was still in `from`; a `false`
    /// means a concurrent decision already moved it.
    pub async fn transition_approval(
        &self,
        id: &str,
        from: ApprovalStatus,
        to: ApprovalStatus,
        decided_at: Option<DateTime<Utc>>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE approvals SET status = ?, decided_at = ? WHERE id = ? AND status = ?",
        )
        .bind(to.as_str())
        .bind(decided_at.map(fmt_ts))
        .bind(id)
        .bind(from.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    // -----------------------------------------------------------------------
    // Rule state
    // -----------------------------------------------------------------------

    /// When a rule last fired (suggested / notified), if ever.
    pub async fn rule_last_fired(
        &self,
        rule_name: &str,
    ) -> Result<Option<DateTime<Utc>>, AgencyError> {
        let row = sqlx::query("SELECT last_fired_at FROM rule_state WHERE rule_name = ?")
            .bind(rule_name)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => parse_opt_ts(row.try_get("last_fired_at")?),
            None => Ok(None),
        }
    }

    /// Record that a rule fired at `at` (updates cooldown state).
    pub async fn touch_rule_fired(
        &self,
        rule_name: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AgencyError> {
        sqlx::query(
            "INSERT INTO rule_state (rule_name, last_fired_at, fire_count)
             VALUES (?, ?, 1)
             ON CONFLICT(rule_name) DO UPDATE SET
                last_fired_at = excluded.last_fired_at,
                fire_count = rule_state.fire_count + 1",
        )
        .bind(rule_name)
        .bind(fmt_ts(at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// How many times a rule has fired.
    pub async fn rule_fire_count(&self, rule_name: &str) -> Result<u32, AgencyError> {
        let row = sqlx::query("SELECT fire_count FROM rule_state WHERE rule_name = ?")
            .bind(rule_name)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => {
                let count: i64 = row.try_get("fire_count")?;
                Ok(u32::try_from(count).unwrap_or(0))
            }
            None => Ok(0),
        }
    }

    // -----------------------------------------------------------------------
    // Email index
    // -----------------------------------------------------------------------

    /// Insert or update an email record. Returns `true` when the record is
    /// new (an existing record keeps its `notified_at` and `ingested_at`).
    pub async fn upsert_email(&self, email: &EmailRecord) -> Result<bool, AgencyError> {
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO emails (id, account, folder, source_path, source_mtime,
                message_id, subject, from_name, from_email, to_addrs, received_at, snippet,
                ingested_at, notified_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&email.id)
        .bind(&email.account)
        .bind(&email.folder)
        .bind(&email.source_path)
        .bind(email.source_mtime)
        .bind(&email.message_id)
        .bind(&email.subject)
        .bind(&email.from_name)
        .bind(&email.from_email)
        .bind(&email.to_addrs)
        .bind(fmt_ts(email.received_at))
        .bind(&email.snippet)
        .bind(fmt_ts(email.ingested_at))
        .bind(email.notified_at.map(fmt_ts))
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if !inserted {
            sqlx::query(
                "UPDATE emails SET account = ?, folder = ?, source_path = ?, source_mtime = ?,
                    message_id = ?, subject = ?, from_name = ?, from_email = ?, to_addrs = ?,
                    received_at = ?, snippet = ?
                 WHERE id = ?",
            )
            .bind(&email.account)
            .bind(&email.folder)
            .bind(&email.source_path)
            .bind(email.source_mtime)
            .bind(&email.message_id)
            .bind(&email.subject)
            .bind(&email.from_name)
            .bind(&email.from_email)
            .bind(&email.to_addrs)
            .bind(fmt_ts(email.received_at))
            .bind(&email.snippet)
            .bind(&email.id)
            .execute(&self.pool)
            .await?;
        }
        Ok(inserted)
    }

    fn row_to_email(row: &sqlx::sqlite::SqliteRow) -> Result<EmailRecord, AgencyError> {
        Ok(EmailRecord {
            id: row.try_get("id")?,
            account: row.try_get("account")?,
            folder: row.try_get("folder")?,
            source_path: row.try_get("source_path")?,
            source_mtime: row.try_get("source_mtime")?,
            message_id: row.try_get("message_id")?,
            subject: row.try_get("subject")?,
            from_name: row.try_get("from_name")?,
            from_email: row.try_get("from_email")?,
            to_addrs: row.try_get("to_addrs")?,
            received_at: parse_ts(row.try_get("received_at")?)?,
            snippet: row.try_get("snippet")?,
            ingested_at: parse_ts(row.try_get("ingested_at")?)?,
            notified_at: parse_opt_ts(row.try_get("notified_at")?)?,
        })
    }

    /// Fetch an email record by id.
    pub async fn email(&self, id: &str) -> Result<Option<EmailRecord>, AgencyError> {
        let row = sqlx::query(
            "SELECT id, account, folder, source_path, source_mtime, message_id, subject,
                from_name, from_email, to_addrs, received_at, snippet, ingested_at, notified_at
             FROM emails WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(Self::row_to_email).transpose()
    }

    /// Recent emails, newest first.
    pub async fn emails(&self, limit: u32) -> Result<Vec<EmailRecord>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = sqlx::query(
            "SELECT id, account, folder, source_path, source_mtime, message_id, subject,
                from_name, from_email, to_addrs, received_at, snippet, ingested_at, notified_at
             FROM emails ORDER BY received_at DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_email).collect()
    }

    /// Number of email records in the index.
    pub async fn email_count(&self) -> Result<u32, AgencyError> {
        let row = sqlx::query("SELECT COUNT(*) AS count FROM emails")
            .fetch_one(&self.pool)
            .await?;
        let count: i64 = row.try_get("count")?;
        Ok(u32::try_from(count).unwrap_or(0))
    }

    /// Known source files and their modification times, so a mail scan can
    /// skip unchanged files.
    pub async fn email_source_mtimes(&self) -> Result<BTreeMap<String, i64>, AgencyError> {
        let rows = sqlx::query("SELECT source_path, source_mtime FROM emails")
            .fetch_all(&self.pool)
            .await?;
        let mut map = BTreeMap::new();
        for row in &rows {
            let path: String = row.try_get("source_path")?;
            let mtime: i64 = row.try_get("source_mtime")?;
            map.insert(path, mtime);
        }
        Ok(map)
    }

    /// Emails whose trigger has not been emitted or suppressed yet.
    pub async fn unnotified_emails(&self, limit: u32) -> Result<Vec<EmailRecord>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = sqlx::query(
            "SELECT id, account, folder, source_path, source_mtime, message_id, subject,
                from_name, from_email, to_addrs, received_at, snippet, ingested_at, notified_at
             FROM emails WHERE notified_at IS NULL ORDER BY received_at ASC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_email).collect()
    }

    /// Mark an email's trigger as emitted (or deliberately suppressed).
    pub async fn mark_email_notified(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result =
            sqlx::query("UPDATE emails SET notified_at = ? WHERE id = ? AND notified_at IS NULL")
                .bind(fmt_ts(now))
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() == 1)
    }

    // -----------------------------------------------------------------------
    // Delivery outbox
    // -----------------------------------------------------------------------

    /// Store a new outbox entry.
    pub async fn create_outbox_entry(&self, entry: &OutboxEntry) -> Result<(), AgencyError> {
        let deliver = serde_json::to_string(&entry.deliver)
            .map_err(|e| AgencyError::Ledger(e.to_string()))?;
        sqlx::query(
            "INSERT INTO outbox (id, approval_id, rule_name, trigger_id, title, body,
                deliver_json, status, attempts, next_attempt_at, last_error, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&entry.id)
        .bind(&entry.approval_id)
        .bind(&entry.rule_name)
        .bind(&entry.trigger_id)
        .bind(&entry.title)
        .bind(&entry.body)
        .bind(deliver)
        .bind(entry.status.as_str())
        .bind(i64::from(entry.attempts))
        .bind(fmt_ts(entry.next_attempt_at))
        .bind(&entry.last_error)
        .bind(fmt_ts(entry.created_at))
        .bind(fmt_ts(entry.updated_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn row_to_outbox(row: &sqlx::sqlite::SqliteRow) -> Result<OutboxEntry, AgencyError> {
        let status_raw: String = row.try_get("status")?;
        let status = OutboxStatus::parse(&status_raw).ok_or_else(|| {
            AgencyError::Ledger(format!("invalid stored outbox status `{status_raw}`"))
        })?;
        let deliver_raw: String = row.try_get("deliver_json")?;
        let deliver = serde_json::from_str(&deliver_raw)
            .map_err(|e| AgencyError::Ledger(format!("invalid stored outbox deliver: {e}")))?;
        let attempts: i64 = row.try_get("attempts")?;
        Ok(OutboxEntry {
            id: row.try_get("id")?,
            approval_id: row.try_get("approval_id")?,
            rule_name: row.try_get("rule_name")?,
            trigger_id: row.try_get("trigger_id")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            deliver,
            status,
            attempts: u32::try_from(attempts).unwrap_or(0),
            next_attempt_at: parse_ts(row.try_get("next_attempt_at")?)?,
            last_error: row.try_get("last_error")?,
            created_at: parse_ts(row.try_get("created_at")?)?,
            updated_at: parse_ts(row.try_get("updated_at")?)?,
        })
    }

    /// Fetch an outbox entry by id.
    pub async fn outbox_entry(&self, id: &str) -> Result<Option<OutboxEntry>, AgencyError> {
        let row = sqlx::query(
            "SELECT id, approval_id, rule_name, trigger_id, title, body, deliver_json,
                status, attempts, next_attempt_at, last_error, created_at, updated_at
             FROM outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(Self::row_to_outbox).transpose()
    }

    /// Latest outbox entry for an approval, if its delivery was ever queued.
    pub async fn outbox_by_approval(
        &self,
        approval_id: &str,
    ) -> Result<Option<OutboxEntry>, AgencyError> {
        let row = sqlx::query(
            "SELECT id, approval_id, rule_name, trigger_id, title, body, deliver_json,
                status, attempts, next_attempt_at, last_error, created_at, updated_at
             FROM outbox WHERE approval_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(approval_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(Self::row_to_outbox).transpose()
    }

    /// List outbox entries, most recently updated first. By default pending
    /// and failed entries; with `include_delivered`, delivered ones too.
    pub async fn outbox_entries(
        &self,
        include_delivered: bool,
        limit: u32,
    ) -> Result<Vec<OutboxEntry>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = if include_delivered {
            sqlx::query(
                "SELECT id, approval_id, rule_name, trigger_id, title, body, deliver_json,
                    status, attempts, next_attempt_at, last_error, created_at, updated_at
                 FROM outbox ORDER BY updated_at DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT id, approval_id, rule_name, trigger_id, title, body, deliver_json,
                    status, attempts, next_attempt_at, last_error, created_at, updated_at
                 FROM outbox WHERE status IN ('pending', 'failed')
                 ORDER BY updated_at DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        };
        rows.iter().map(Self::row_to_outbox).collect()
    }

    /// Pending outbox entries whose next attempt is due at or before `now`.
    pub async fn due_outbox(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<OutboxEntry>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = sqlx::query(
            "SELECT id, approval_id, rule_name, trigger_id, title, body, deliver_json,
                status, attempts, next_attempt_at, last_error, created_at, updated_at
             FROM outbox WHERE status = 'pending' AND next_attempt_at <= ?
             ORDER BY next_attempt_at ASC LIMIT ?",
        )
        .bind(fmt_ts(now))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_outbox).collect()
    }

    /// Mark a pending outbox entry delivered (counts the successful attempt).
    pub async fn mark_outbox_delivered(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE outbox SET status = 'delivered', attempts = attempts + 1,
                last_error = NULL, updated_at = ?
             WHERE id = ? AND status = 'pending'",
        )
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Record a failed attempt and schedule the next retry.
    pub async fn schedule_outbox_retry(
        &self,
        id: &str,
        attempts: u32,
        next_attempt_at: DateTime<Utc>,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE outbox SET attempts = ?, next_attempt_at = ?, last_error = ?, updated_at = ?
             WHERE id = ? AND status = 'pending'",
        )
        .bind(i64::from(attempts))
        .bind(fmt_ts(next_attempt_at))
        .bind(error)
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Mark a pending outbox entry failed after exhausting its attempts.
    pub async fn mark_outbox_failed(
        &self,
        id: &str,
        attempts: u32,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE outbox SET status = 'failed', attempts = ?, last_error = ?, updated_at = ?
             WHERE id = ? AND status = 'pending'",
        )
        .bind(i64::from(attempts))
        .bind(error)
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Reset an outbox entry for an immediate manual attempt.
    pub async fn reopen_outbox(&self, id: &str, now: DateTime<Utc>) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE outbox SET status = 'pending', attempts = 0, next_attempt_at = ?,
                last_error = NULL, updated_at = ?
             WHERE id = ?",
        )
        .bind(fmt_ts(now))
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Outbox entry counts by status.
    pub async fn outbox_status_counts(&self) -> Result<BTreeMap<String, u32>, AgencyError> {
        let rows = sqlx::query("SELECT status, COUNT(*) AS count FROM outbox GROUP BY status")
            .fetch_all(&self.pool)
            .await?;
        let mut counts = BTreeMap::new();
        for row in &rows {
            let status: String = row.try_get("status")?;
            let count: i64 = row.try_get("count")?;
            counts.insert(status, u32::try_from(count).unwrap_or(0));
        }
        Ok(counts)
    }

    // -----------------------------------------------------------------------
    // Learning signals (per-rule outcome history)
    // -----------------------------------------------------------------------

    /// Recent user decisions (executed or rejected) for one rule, most recent
    /// first. Failed approvals are not user decisions and are excluded.
    pub async fn recent_approval_outcomes(
        &self,
        rule_name: &str,
        limit: u32,
    ) -> Result<Vec<ApprovalStatus>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 100));
        let rows = sqlx::query(
            "SELECT status FROM approvals
             WHERE rule_name = ? AND status IN ('executed', 'rejected') AND decided_at IS NOT NULL
             ORDER BY decided_at DESC LIMIT ?",
        )
        .bind(rule_name)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut outcomes = Vec::with_capacity(rows.len());
        for row in &rows {
            let raw: String = row.try_get("status")?;
            if let Some(status) = ApprovalStatus::parse(&raw) {
                outcomes.push(status);
            }
        }
        Ok(outcomes)
    }

    /// Decision counts by outcome for one rule.
    pub async fn decision_outcome_counts(
        &self,
        rule_name: &str,
    ) -> Result<BTreeMap<String, u32>, AgencyError> {
        let rows = sqlx::query(
            "SELECT outcome, COUNT(*) AS count FROM decisions
             WHERE rule_name = ? GROUP BY outcome",
        )
        .bind(rule_name)
        .fetch_all(&self.pool)
        .await?;
        let mut counts = BTreeMap::new();
        for row in &rows {
            let outcome: String = row.try_get("outcome")?;
            let count: i64 = row.try_get("count")?;
            counts.insert(outcome, u32::try_from(count).unwrap_or(0));
        }
        Ok(counts)
    }

    /// Approval counts by status for one rule.
    pub async fn approval_status_counts(
        &self,
        rule_name: &str,
    ) -> Result<BTreeMap<String, u32>, AgencyError> {
        let rows = sqlx::query(
            "SELECT status, COUNT(*) AS count FROM approvals
             WHERE rule_name = ? GROUP BY status",
        )
        .bind(rule_name)
        .fetch_all(&self.pool)
        .await?;
        let mut counts = BTreeMap::new();
        for row in &rows {
            let status: String = row.try_get("status")?;
            let count: i64 = row.try_get("count")?;
            counts.insert(status, u32::try_from(count).unwrap_or(0));
        }
        Ok(counts)
    }

    // -----------------------------------------------------------------------
    // Reminders
    // -----------------------------------------------------------------------

    /// Store a new reminder.
    pub async fn create_reminder(&self, reminder: &Reminder) -> Result<(), AgencyError> {
        sqlx::query(
            "INSERT INTO reminders (id, title, notes, due_at, status, source, source_document,
                created_at, updated_at, fired_at, snooze_count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&reminder.id)
        .bind(&reminder.title)
        .bind(&reminder.notes)
        .bind(fmt_ts(reminder.due_at))
        .bind(reminder.status.as_str())
        .bind(&reminder.source)
        .bind(&reminder.source_document)
        .bind(fmt_ts(reminder.created_at))
        .bind(fmt_ts(reminder.updated_at))
        .bind(reminder.fired_at.map(fmt_ts))
        .bind(i64::from(reminder.snooze_count))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch a reminder by id.
    pub async fn reminder(&self, id: &str) -> Result<Option<Reminder>, AgencyError> {
        let row = sqlx::query(
            "SELECT id, title, notes, due_at, status, source, source_document,
                created_at, updated_at, fired_at, snooze_count
             FROM reminders WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(Self::row_to_reminder).transpose()
    }

    fn row_to_reminder(row: &sqlx::sqlite::SqliteRow) -> Result<Reminder, AgencyError> {
        let status_raw: String = row.try_get("status")?;
        let status = ReminderStatus::parse(&status_raw).ok_or_else(|| {
            AgencyError::Ledger(format!("invalid stored reminder status `{status_raw}`"))
        })?;
        let snooze_count: i64 = row.try_get("snooze_count")?;
        Ok(Reminder {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            notes: row.try_get("notes")?,
            due_at: parse_ts(row.try_get("due_at")?)?,
            status,
            source: row.try_get("source")?,
            source_document: row.try_get("source_document")?,
            created_at: parse_ts(row.try_get("created_at")?)?,
            updated_at: parse_ts(row.try_get("updated_at")?)?,
            fired_at: parse_opt_ts(row.try_get("fired_at")?)?,
            snooze_count: u32::try_from(snooze_count).unwrap_or(0),
        })
    }

    /// List reminders. By default only open ones (pending or fired) by due
    /// time; with `include_closed`, every reminder, most recently updated
    /// first.
    pub async fn reminders(
        &self,
        include_closed: bool,
        limit: u32,
    ) -> Result<Vec<Reminder>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = if include_closed {
            sqlx::query(
                "SELECT id, title, notes, due_at, status, source, source_document,
                    created_at, updated_at, fired_at, snooze_count
                 FROM reminders ORDER BY updated_at DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT id, title, notes, due_at, status, source, source_document,
                    created_at, updated_at, fired_at, snooze_count
                 FROM reminders WHERE status IN ('pending', 'fired')
                 ORDER BY due_at ASC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        };
        rows.iter().map(Self::row_to_reminder).collect()
    }

    /// Pending reminders whose due time is at or before `now`, oldest first.
    pub async fn due_reminders(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Reminder>, AgencyError> {
        let limit = i64::from(limit.clamp(1, 500));
        let rows = sqlx::query(
            "SELECT id, title, notes, due_at, status, source, source_document,
                created_at, updated_at, fired_at, snooze_count
             FROM reminders WHERE status = 'pending' AND due_at <= ?
             ORDER BY due_at ASC LIMIT ?",
        )
        .bind(fmt_ts(now))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::row_to_reminder).collect()
    }

    /// Mark a pending reminder fired if its due time is still `due_at`.
    ///
    /// Returns `true` when this call made the transition, so a concurrent
    /// snooze (which moved `due_at`) is never clobbered.
    pub async fn mark_reminder_fired(
        &self,
        id: &str,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE reminders SET status = 'fired', fired_at = ?, updated_at = ?
             WHERE id = ? AND status = 'pending' AND due_at = ?",
        )
        .bind(fmt_ts(now))
        .bind(fmt_ts(now))
        .bind(id)
        .bind(fmt_ts(due_at))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Re-arm an open reminder at `until`.
    pub async fn snooze_reminder(
        &self,
        id: &str,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE reminders
             SET due_at = ?, status = 'pending', fired_at = NULL, updated_at = ?,
                 snooze_count = snooze_count + 1
             WHERE id = ? AND status IN ('pending', 'fired')",
        )
        .bind(fmt_ts(until))
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Close an open reminder as done.
    pub async fn complete_reminder(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE reminders SET status = 'done', updated_at = ?
             WHERE id = ? AND status IN ('pending', 'fired')",
        )
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Cancel an open reminder.
    pub async fn cancel_reminder(&self, id: &str, now: DateTime<Utc>) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "UPDATE reminders SET status = 'cancelled', updated_at = ?
             WHERE id = ? AND status IN ('pending', 'fired')",
        )
        .bind(fmt_ts(now))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    // -----------------------------------------------------------------------
    // Webhook dedupe
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Key-value cursors
    // -----------------------------------------------------------------------

    /// Read a stored cursor/value by key.
    pub async fn kv_get(&self, key: &str) -> Result<Option<String>, AgencyError> {
        let row = sqlx::query("SELECT value FROM kv WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(row.try_get("value")?)),
            None => Ok(None),
        }
    }

    /// Store a cursor/value under a key.
    pub async fn kv_set(
        &self,
        key: &str,
        value: &str,
        now: DateTime<Utc>,
    ) -> Result<(), AgencyError> {
        sqlx::query(
            "INSERT INTO kv (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(fmt_ts(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a webhook delivery id. Returns `true` when new, `false` when a
    /// delivery with the same event id was already seen.
    pub async fn insert_webhook_event(
        &self,
        event_id: &str,
        event_type: &str,
        received_at: DateTime<Utc>,
    ) -> Result<bool, AgencyError> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO webhook_events (event_id, event_type, received_at) VALUES (?, ?, ?)",
        )
        .bind(event_id)
        .bind(event_type)
        .bind(fmt_ts(received_at))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Delete operational history older than the retention policy.
    ///
    /// Only processed triggers, webhook dedupe rows, and decisions are
    /// pruned; pending triggers, events, approvals, rule state and cursors are
    /// kept. Returns how many rows each table lost.
    pub async fn prune(
        &self,
        now: DateTime<Utc>,
        policy: RetentionPolicy,
    ) -> Result<Pruned, AgencyError> {
        let triggers =
            sqlx::query("DELETE FROM triggers WHERE processed_at IS NOT NULL AND processed_at < ?")
                .bind(fmt_ts(now - policy.processed_triggers))
                .execute(&self.pool)
                .await?
                .rows_affected();
        let webhook_events = sqlx::query("DELETE FROM webhook_events WHERE received_at < ?")
            .bind(fmt_ts(now - policy.webhook_events))
            .execute(&self.pool)
            .await?
            .rows_affected();
        let decisions = sqlx::query("DELETE FROM decisions WHERE created_at < ?")
            .bind(fmt_ts(now - policy.decisions))
            .execute(&self.pool)
            .await?
            .rows_affected();
        let reminders = sqlx::query(
            "DELETE FROM reminders WHERE status IN ('done', 'cancelled') AND updated_at < ?",
        )
        .bind(fmt_ts(now - policy.closed_reminders))
        .execute(&self.pool)
        .await?
        .rows_affected();
        let outbox = sqlx::query(
            "DELETE FROM outbox WHERE status IN ('delivered', 'failed') AND updated_at < ?",
        )
        .bind(fmt_ts(now - policy.outbox))
        .execute(&self.pool)
        .await?
        .rows_affected();
        let emails = sqlx::query("DELETE FROM emails WHERE received_at < ?")
            .bind(fmt_ts(now - policy.emails))
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(Pruned {
            triggers,
            webhook_events,
            decisions,
            reminders,
            outbox,
            emails,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger::{EventUpcoming, MemoryChanged};
    use mimir_calendar::RawVEvent;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample_event(uid: &str, starts: &str) -> CalendarEvent {
        let v = RawVEvent {
            uid: Some(uid.into()),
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
            attendees: vec!["Alice".into()],
            organizer: None,
        };
        CalendarEvent::from_vevent(&v, "default", None).unwrap()
    }

    fn sample_trigger(key: &str) -> Trigger {
        Trigger::new(
            TriggerKind::Connector,
            key,
            at("2026-12-19T12:00:00Z"),
            vec!["src:calendar".into()],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: at("2026-12-20T09:00:00Z"),
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: "flight".into(),
                attendees: vec!["Alice".into()],
                document_id: Some("mimir:calendar:default:uid-1".into()),
            }),
        )
    }

    #[tokio::test]
    async fn open_creates_parent_dirs_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("ledger.sqlite");
        let ledger = Ledger::open(&path).await.unwrap();
        ledger
            .upsert_event(
                &sample_event("uid-1", "2026-12-20T09:00:00Z"),
                at("2026-12-19T12:00:00Z"),
            )
            .await
            .unwrap();
        drop(ledger);
        let reopened = Ledger::open(&path).await.unwrap();
        assert_eq!(reopened.events().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn event_upsert_preserves_triggered_flag_until_start_changes() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let event = sample_event("uid-1", "2026-12-20T09:00:00Z");
        ledger.upsert_event(&event, now).await.unwrap();
        ledger.mark_event_triggered(&event.id, now).await.unwrap();
        assert!(
            ledger
                .due_event_triggers(now, at("2026-12-21T00:00:00Z"))
                .await
                .unwrap()
                .is_empty()
        );
        // Re-importing the unchanged event keeps it triggered.
        ledger.upsert_event(&event, now).await.unwrap();
        assert!(
            ledger
                .due_event_triggers(now, at("2026-12-21T00:00:00Z"))
                .await
                .unwrap()
                .is_empty()
        );
        // Rescheduling clears the flag so the new time triggers again.
        let moved = sample_event("uid-1", "2026-12-20T11:00:00Z");
        ledger.upsert_event(&moved, now).await.unwrap();
        let due = ledger
            .due_event_triggers(now, at("2026-12-21T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].starts_at, at("2026-12-20T11:00:00Z"));
    }

    #[tokio::test]
    async fn event_href_round_trips_and_event_can_be_deleted() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let v = RawVEvent {
            uid: Some("uid-1".into()),
            summary: Some("Flight NZ123".into()),
            starts_at: Some(at("2026-12-20T09:00:00Z")),
            ends_at: None,
            location: None,
            description: None,
            status: None,
            recurrence_rule: None,
            tzid: None,
            recurrence_id: None,
            exdates: vec![],
            attendees: vec![],
            organizer: None,
        };
        let event = CalendarEvent::from_vevent(&v, "default", Some("/cal/e1.ics")).unwrap();
        assert_eq!(event.href.as_deref(), Some("/cal/e1.ics"));
        ledger.upsert_event(&event, now).await.unwrap();

        let found = ledger
            .event_by_href("default", "/cal/e1.ics")
            .await
            .unwrap()
            .expect("event by href");
        assert_eq!(found.id, event.id);
        assert!(ledger.event_by_id(&event.id).await.unwrap().is_some());
        assert!(
            ledger
                .event_by_href("other", "/cal/e1.ics")
                .await
                .unwrap()
                .is_none()
        );
        assert!(ledger.delete_event(&event.id).await.unwrap());
        assert!(!ledger.delete_event(&event.id).await.unwrap());
        assert!(ledger.event_by_id(&event.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn recurring_event_fields_round_trip_and_stay_due() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let mut event = sample_event("series-1", "2026-12-21T09:00:00Z");
        event.recurrence_rule = Some("FREQ=WEEKLY;BYDAY=MO".into());
        event.timezone = Some("Pacific/Auckland".into());
        event.exdates = vec![at("2026-12-28T09:00:00Z")];
        event.overrides = vec![crate::event::EventOverride {
            recurrence_id: at("2027-01-04T09:00:00Z"),
            starts_at: at("2027-01-05T10:00:00Z"),
            ends_at: Some(at("2027-01-05T10:45:00Z")),
            title: "Standup (moved)".into(),
            location: None,
            status: Some("CONFIRMED".into()),
        }];
        ledger.upsert_event(&event, now).await.unwrap();

        let stored = ledger.event_by_id(&event.id).await.unwrap().unwrap();
        assert_eq!(stored, event);
        assert_eq!(stored.timezone.as_deref(), Some("Pacific/Auckland"));
        assert_eq!(stored.exdates.len(), 1);
        assert_eq!(stored.overrides.len(), 1);

        // Marking a recurring master triggered does not stop it being due: its
        // occurrences are deduped per occurrence instead.
        ledger.mark_event_triggered(&event.id, now).await.unwrap();
        let due = ledger
            .due_event_triggers(now, at("2026-12-21T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1);

        // A one-off event in the past stays out of the window after marking.
        let one_off = sample_event("one-off", "2026-12-20T09:00:00Z");
        ledger.upsert_event(&one_off, now).await.unwrap();
        ledger.mark_event_triggered(&one_off.id, now).await.unwrap();
        let due = ledger
            .due_event_triggers(now, at("2026-12-21T00:00:00Z"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1, "only the recurring master remains due");
        assert_eq!(due[0].id, event.id);
    }

    #[tokio::test]
    async fn open_migrates_a_ledger_without_the_href_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE events (
                id TEXT PRIMARY KEY,
                account TEXT NOT NULL,
                source TEXT NOT NULL,
                key TEXT NOT NULL,
                uid TEXT,
                title TEXT NOT NULL,
                starts_at TEXT NOT NULL,
                ends_at TEXT,
                location TEXT,
                description TEXT,
                status TEXT,
                recurrence_rule TEXT,
                attendees_json TEXT NOT NULL DEFAULT '[]',
                organizer TEXT,
                event_kind TEXT NOT NULL,
                document_id TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                triggered_at TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let ledger = Ledger::open(&path).await.unwrap();
        ledger
            .upsert_event(
                &sample_event("uid-1", "2026-12-20T09:00:00Z"),
                at("2026-12-19T12:00:00Z"),
            )
            .await
            .unwrap();
        let events = ledger.events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].href, None);
    }

    #[tokio::test]
    async fn due_event_triggers_respects_window_and_cancel() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        ledger
            .upsert_event(&sample_event("soon", "2026-12-20T09:00:00Z"), now)
            .await
            .unwrap();
        ledger
            .upsert_event(&sample_event("far", "2026-12-25T09:00:00Z"), now)
            .await
            .unwrap();
        ledger
            .upsert_event(&sample_event("past", "2026-12-18T09:00:00Z"), now)
            .await
            .unwrap();
        let mut cancelled = sample_event("cancelled", "2026-12-20T10:00:00Z");
        cancelled.status = Some("CANCELLED".into());
        ledger.upsert_event(&cancelled, now).await.unwrap();

        let due = ledger
            .due_event_triggers(now, at("2026-12-20T12:00:00Z"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].uid.as_deref(), Some("soon"));
    }

    #[tokio::test]
    async fn trigger_insert_dedupes_and_round_trips() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let trigger = sample_trigger("event.upcoming:x");
        assert!(ledger.insert_trigger(&trigger, now).await.unwrap());
        let duplicate = sample_trigger("event.upcoming:x");
        assert!(!ledger.insert_trigger(&duplicate, now).await.unwrap());
        let pending = ledger.pending_triggers().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], trigger);
        ledger
            .mark_trigger_processed(&trigger.id, now)
            .await
            .unwrap();
        assert!(ledger.pending_triggers().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn decisions_round_trip_with_evidence() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let decision = DecisionRecord {
            id: "d1".into(),
            trigger_id: "t1".into(),
            rule_name: "flight.prep".into(),
            rule_version: 3,
            score: 0.72,
            outcome: "suggested".into(),
            reason: "policy mode suggest".into(),
            evidence: vec![Evidence {
                id: "mem-1".into(),
                text: "Prefers aisle seats".into(),
                fact_type: Some("observation".into()),
                context: None,
                document_id: Some("mimir:session:1".into()),
                tags: vec!["dom:travel".into()],
                score: Some(0.9),
                mentioned_at: None,
            }],
            context: vec![],
            created_at: at("2026-12-19T12:00:00Z"),
        };
        ledger.record_decision(&decision).await.unwrap();
        let decisions = ledger.decisions(10).await.unwrap();
        assert_eq!(decisions, vec![decision]);
    }

    #[tokio::test]
    async fn approvals_round_trip_and_filter_pending() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let approval = Approval {
            id: "a1".into(),
            decision_id: "d1".into(),
            rule_name: "flight.prep".into(),
            trigger_id: "t1".into(),
            title: "Upcoming flight".into(),
            body: "Brief".into(),
            status: ApprovalStatus::Pending,
            deliver: DeliverAction::Notify {
                title: "Upcoming flight".into(),
                body: "Brief".into(),
            },
            evidence: vec![],
            created_at: at("2026-12-19T12:00:00Z"),
            decided_at: None,
        };
        ledger.create_approval(&approval).await.unwrap();
        assert_eq!(
            ledger.pending_approvals().await.unwrap(),
            vec![approval.clone()]
        );
        ledger
            .set_approval_status(
                "a1",
                ApprovalStatus::Executed,
                Some(at("2026-12-19T13:00:00Z")),
            )
            .await
            .unwrap();
        assert!(ledger.pending_approvals().await.unwrap().is_empty());
        let stored = ledger.approval("a1").await.unwrap().unwrap();
        assert_eq!(stored.status, ApprovalStatus::Executed);
        assert_eq!(stored.decided_at, Some(at("2026-12-19T13:00:00Z")));
    }

    #[tokio::test]
    async fn transition_approval_only_moves_from_the_expected_status() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let approval = Approval {
            id: "a1".into(),
            decision_id: "d1".into(),
            rule_name: "flight.prep".into(),
            trigger_id: "t1".into(),
            title: "Upcoming flight".into(),
            body: "Brief".into(),
            status: ApprovalStatus::Pending,
            deliver: DeliverAction::Notify {
                title: "Upcoming flight".into(),
                body: "Brief".into(),
            },
            evidence: vec![],
            created_at: at("2026-12-19T12:00:00Z"),
            decided_at: None,
        };
        ledger.create_approval(&approval).await.unwrap();
        assert!(
            ledger
                .transition_approval(
                    "a1",
                    ApprovalStatus::Pending,
                    ApprovalStatus::Executed,
                    Some(at("2026-12-19T13:00:00Z"))
                )
                .await
                .unwrap()
        );
        assert!(
            !ledger
                .transition_approval(
                    "a1",
                    ApprovalStatus::Pending,
                    ApprovalStatus::Rejected,
                    Some(at("2026-12-19T14:00:00Z"))
                )
                .await
                .unwrap()
        );
        let stored = ledger.approval("a1").await.unwrap().unwrap();
        assert_eq!(stored.status, ApprovalStatus::Executed);
        assert_eq!(stored.decided_at, Some(at("2026-12-19T13:00:00Z")));
    }

    #[tokio::test]
    async fn rule_state_tracks_last_fired_and_count() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        assert_eq!(ledger.rule_last_fired("r").await.unwrap(), None);
        ledger
            .touch_rule_fired("r", at("2026-12-19T12:00:00Z"))
            .await
            .unwrap();
        ledger
            .touch_rule_fired("r", at("2026-12-19T14:00:00Z"))
            .await
            .unwrap();
        assert_eq!(
            ledger.rule_last_fired("r").await.unwrap(),
            Some(at("2026-12-19T14:00:00Z"))
        );
        assert_eq!(ledger.rule_fire_count("r").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn kv_round_trip_and_overwrite() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        assert_eq!(ledger.kv_get("cursor").await.unwrap(), None);
        ledger.kv_set("cursor", "tok-1", now).await.unwrap();
        assert_eq!(
            ledger.kv_get("cursor").await.unwrap().as_deref(),
            Some("tok-1")
        );
        ledger.kv_set("cursor", "tok-2", now).await.unwrap();
        assert_eq!(
            ledger.kv_get("cursor").await.unwrap().as_deref(),
            Some("tok-2")
        );
    }

    #[tokio::test]
    async fn prune_removes_old_processed_history_and_keeps_pending_and_fresh() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-20T00:00:00Z");

        // Old processed trigger, fresh processed trigger, old pending trigger.
        let old_proc = sample_trigger("old.processed");
        let fresh_proc = sample_trigger("fresh.processed");
        let old_pending = sample_trigger("old.pending");
        ledger.insert_trigger(&old_proc, now).await.unwrap();
        ledger.insert_trigger(&fresh_proc, now).await.unwrap();
        ledger.insert_trigger(&old_pending, now).await.unwrap();
        ledger
            .mark_trigger_processed(&old_proc.id, at("2026-11-01T00:00:00Z"))
            .await
            .unwrap();
        ledger
            .mark_trigger_processed(&fresh_proc.id, at("2026-12-18T00:00:00Z"))
            .await
            .unwrap();

        // Old and fresh webhook dedupe rows.
        ledger
            .insert_webhook_event("evt-old", "retain.completed", at("2026-11-01T00:00:00Z"))
            .await
            .unwrap();
        ledger
            .insert_webhook_event("evt-fresh", "retain.completed", at("2026-12-18T00:00:00Z"))
            .await
            .unwrap();

        // Old and fresh decisions.
        let old_decision = DecisionRecord {
            id: "d-old".into(),
            trigger_id: "t".into(),
            rule_name: "r".into(),
            rule_version: 1,
            score: 0.5,
            outcome: "ignored".into(),
            reason: "old".into(),
            evidence: vec![],
            context: vec![],
            created_at: at("2026-05-01T00:00:00Z"),
        };
        let fresh_decision = DecisionRecord {
            id: "d-fresh".into(),
            created_at: at("2026-12-18T00:00:00Z"),
            ..old_decision.clone()
        };
        ledger.record_decision(&old_decision).await.unwrap();
        ledger.record_decision(&fresh_decision).await.unwrap();

        // Old closed reminder, old open reminder, and a fresh closed reminder.
        let old_done = Reminder {
            id: "rem-old-done".into(),
            title: "Old done".into(),
            notes: None,
            due_at: at("2026-05-01T09:00:00Z"),
            status: ReminderStatus::Done,
            source: "cli".into(),
            source_document: None,
            created_at: at("2026-05-01T08:00:00Z"),
            updated_at: at("2026-05-01T10:00:00Z"),
            fired_at: None,
            snooze_count: 0,
        };
        let old_pending_reminder = Reminder {
            id: "rem-old-pending".into(),
            title: "Old pending".into(),
            created_at: at("2026-05-01T08:00:00Z"),
            updated_at: at("2026-05-01T08:00:00Z"),
            status: ReminderStatus::Pending,
            ..old_done.clone()
        };
        let fresh_done = Reminder {
            id: "rem-fresh-done".into(),
            title: "Fresh done".into(),
            created_at: at("2026-12-18T08:00:00Z"),
            updated_at: at("2026-12-18T10:00:00Z"),
            status: ReminderStatus::Done,
            ..old_done.clone()
        };
        for reminder in [&old_done, &old_pending_reminder, &fresh_done] {
            ledger.create_reminder(reminder).await.unwrap();
        }

        // Old delivered outbox entry, old pending outbox entry, fresh delivered.
        let mut old_outbox = OutboxEntry::new(
            None,
            "rule",
            "trigger",
            "Title",
            "Body",
            &DeliverAction::Notify {
                title: "Title".into(),
                body: "Body".into(),
            },
            at("2026-05-01T08:00:00Z"),
        );
        old_outbox.id = "outbox-old-delivered".into();
        old_outbox.status = OutboxStatus::Delivered;
        old_outbox.updated_at = at("2026-05-01T09:00:00Z");
        let mut old_outbox_pending = OutboxEntry {
            id: "outbox-old-pending".into(),
            ..old_outbox.clone()
        };
        old_outbox_pending.status = OutboxStatus::Pending;
        let mut fresh_outbox = OutboxEntry {
            id: "outbox-fresh-delivered".into(),
            ..old_outbox.clone()
        };
        fresh_outbox.updated_at = at("2026-12-18T09:00:00Z");
        for entry in [&old_outbox, &old_outbox_pending, &fresh_outbox] {
            ledger.create_outbox_entry(entry).await.unwrap();
        }

        // Old and fresh email index records.
        let mut old_email = EmailRecord {
            id: "email:test:old".into(),
            account: "outlook".into(),
            folder: "Inbox".into(),
            source_path: "/mail/old.emlx".into(),
            source_mtime: 0,
            message_id: Some("<old@example.com>".into()),
            subject: "Old mail".into(),
            from_name: None,
            from_email: "sender@example.com".into(),
            to_addrs: None,
            received_at: at("2026-05-01T08:00:00Z"),
            snippet: "Old".into(),
            ingested_at: at("2026-05-01T08:00:00Z"),
            notified_at: None,
        };
        ledger.upsert_email(&old_email).await.unwrap();
        old_email.id = "email:test:fresh".into();
        old_email.received_at = at("2026-12-18T08:00:00Z");
        ledger.upsert_email(&old_email).await.unwrap();

        let pruned = ledger.prune(now, RetentionPolicy::default()).await.unwrap();
        assert_eq!(
            pruned,
            Pruned {
                triggers: 1,
                webhook_events: 1,
                decisions: 1,
                reminders: 1,
                outbox: 1,
                emails: 1
            }
        );
        assert!(ledger.email("email:test:old").await.unwrap().is_none());
        assert!(ledger.email("email:test:fresh").await.unwrap().is_some());
        let reminder_ids: Vec<String> = ledger
            .reminders(true, 20)
            .await
            .unwrap()
            .into_iter()
            .map(|reminder| reminder.id)
            .collect();
        assert!(!reminder_ids.contains(&"rem-old-done".to_string()));
        assert!(reminder_ids.contains(&"rem-old-pending".to_string()));
        assert!(reminder_ids.contains(&"rem-fresh-done".to_string()));
        assert!(
            ledger
                .outbox_entry("outbox-old-delivered")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            ledger
                .outbox_entry("outbox-old-pending")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            ledger
                .outbox_entry("outbox-fresh-delivered")
                .await
                .unwrap()
                .is_some()
        );

        // Pending triggers survive; the fresh ones survive; old ones are gone.
        let pending = ledger.pending_triggers().await.unwrap();
        assert_eq!(pending, vec![old_pending]);
        assert!(
            !ledger
                .insert_trigger(&sample_trigger("fresh.processed"), now)
                .await
                .unwrap(),
            "fresh processed trigger still dedupes"
        );
        assert!(
            ledger
                .insert_trigger(&sample_trigger("old.processed"), now)
                .await
                .unwrap(),
            "old trigger row was pruned"
        );
        assert!(
            !ledger
                .insert_webhook_event("evt-fresh", "retain.completed", now)
                .await
                .unwrap()
        );
        assert!(
            ledger
                .insert_webhook_event("evt-old", "retain.completed", now)
                .await
                .unwrap()
        );
        let decisions = ledger.decisions(10).await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].id, "d-fresh");
    }

    #[tokio::test]
    async fn webhook_dedupe() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        assert!(
            ledger
                .insert_webhook_event("evt-1", "retain.completed", now)
                .await
                .unwrap()
        );
        assert!(
            !ledger
                .insert_webhook_event("evt-1", "retain.completed", now)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn memory_changed_trigger_round_trips() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-19T12:00:00Z");
        let trigger = Trigger::new(
            TriggerKind::Memory,
            "evt-9",
            now,
            vec!["dom:travel".into()],
            TriggerPayload::MemoryChanged(MemoryChanged {
                event: "retain.completed".into(),
                bank_id: "devansh".into(),
                operation_id: Some("op-1".into()),
                status: Some("completed".into()),
                document_id: Some("mimir:session:1".into()),
                tags: vec!["dom:travel".into()],
                summary: Some("retained".into()),
            }),
        );
        ledger.insert_trigger(&trigger, now).await.unwrap();
        let pending = ledger.pending_triggers().await.unwrap();
        assert_eq!(pending, vec![trigger]);
    }

    fn sample_reminder(id: &str, due: &str, now: DateTime<Utc>) -> Reminder {
        Reminder::new(&format!("Reminder {id}"), at(due), "cli", None, None, now).unwrap()
    }

    #[tokio::test]
    async fn reminders_round_trip_and_filter_by_status_and_due() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-20T12:00:00Z");
        let mut early = sample_reminder("early", "2026-12-20T11:00:00Z", now);
        early.id = "rem-early".into();
        early.notes = Some("Notes".into());
        early.source_document = Some("mimir:email:1".into());
        let mut later = sample_reminder("later", "2026-12-21T09:00:00Z", now);
        later.id = "rem-later".into();
        ledger.create_reminder(&early).await.unwrap();
        ledger.create_reminder(&later).await.unwrap();

        assert_eq!(
            ledger.reminder("rem-early").await.unwrap(),
            Some(early.clone())
        );
        assert_eq!(ledger.reminder("missing").await.unwrap(), None);

        // Open reminders are due-ordered; only due ones are returned by due_reminders.
        let open = ledger.reminders(false, 10).await.unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["rem-early", "rem-later"]
        );
        let due = ledger.due_reminders(now, 10).await.unwrap();
        assert_eq!(
            due.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["rem-early"]
        );

        // Firing is conditional on the due time; a snoozed reminder re-arms.
        assert!(
            ledger
                .mark_reminder_fired("rem-later", later.due_at, now)
                .await
                .unwrap()
        );
        let fired = ledger.reminder("rem-later").await.unwrap().unwrap();
        assert_eq!(fired.status, ReminderStatus::Fired);
        assert_eq!(fired.fired_at, Some(now));

        let snoozed_until = at("2026-12-22T09:00:00Z");
        assert!(
            ledger
                .snooze_reminder("rem-later", snoozed_until, now)
                .await
                .unwrap()
        );
        let rearmed = ledger.reminder("rem-later").await.unwrap().unwrap();
        assert_eq!(rearmed.status, ReminderStatus::Pending);
        assert_eq!(rearmed.due_at, snoozed_until);
        assert_eq!(rearmed.fired_at, None);
        assert_eq!(rearmed.snooze_count, 1);

        // A snooze that moved due_at blocks the stale fired transition.
        assert!(
            !ledger
                .mark_reminder_fired("rem-later", later.due_at, now)
                .await
                .unwrap()
        );
        assert!(
            ledger
                .mark_reminder_fired("rem-later", snoozed_until, now)
                .await
                .unwrap()
        );

        // Closing moves open reminders to done/cancelled; closed ones cannot be closed again.
        assert!(ledger.complete_reminder("rem-early", now).await.unwrap());
        assert!(!ledger.complete_reminder("rem-early", now).await.unwrap());
        assert!(ledger.cancel_reminder("rem-later", now).await.unwrap());
        assert!(!ledger.cancel_reminder("rem-later", now).await.unwrap());
        assert!(ledger.reminders(false, 10).await.unwrap().is_empty());
        assert_eq!(ledger.reminders(true, 10).await.unwrap().len(), 2);
        // Closed reminders no longer fire or snooze.
        assert!(
            ledger
                .due_reminders(at("2027-01-01T00:00:00Z"), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !ledger
                .snooze_reminder("rem-early", snoozed_until, now)
                .await
                .unwrap()
        );
        assert!(
            !ledger
                .mark_reminder_fired("rem-early", early.due_at, now)
                .await
                .unwrap()
        );
    }

    fn sample_approval(
        id: &str,
        rule: &str,
        status: ApprovalStatus,
        decided: Option<&str>,
    ) -> Approval {
        Approval {
            id: id.into(),
            decision_id: "d1".into(),
            rule_name: rule.into(),
            trigger_id: "t1".into(),
            title: "Suggestion".into(),
            body: "Body".into(),
            status,
            deliver: DeliverAction::Notify {
                title: "Suggestion".into(),
                body: "Body".into(),
            },
            evidence: vec![],
            created_at: at("2026-12-19T12:00:00Z"),
            decided_at: decided.map(at),
        }
    }

    fn sample_outbox(id: &str, approval: Option<&str>, now: DateTime<Utc>) -> OutboxEntry {
        let mut entry = OutboxEntry::new(
            approval,
            "flight.prep",
            "trigger-1",
            "Upcoming flight",
            "Brief body",
            &DeliverAction::Notify {
                title: "Upcoming flight".into(),
                body: "Brief body".into(),
            },
            now,
        );
        entry.id = id.into();
        entry
    }

    #[tokio::test]
    async fn outbox_lifecycle_round_trips_and_schedules_retries() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-20T12:00:00Z");
        let entry = sample_outbox("ob-1", Some("approval-1"), now);
        ledger.create_outbox_entry(&entry).await.unwrap();
        assert_eq!(
            ledger.outbox_entry("ob-1").await.unwrap(),
            Some(entry.clone())
        );
        assert_eq!(
            ledger.outbox_by_approval("approval-1").await.unwrap(),
            Some(entry.clone())
        );
        assert_eq!(ledger.outbox_by_approval("missing").await.unwrap(), None);

        // Due now; not due after a future next_attempt_at.
        assert_eq!(ledger.due_outbox(now, 10).await.unwrap().len(), 1);
        let retry_at = at("2026-12-20T12:01:00Z");
        assert!(
            ledger
                .schedule_outbox_retry("ob-1", 1, retry_at, "connection refused", now)
                .await
                .unwrap()
        );
        let retried = ledger.outbox_entry("ob-1").await.unwrap().unwrap();
        assert_eq!(retried.status, OutboxStatus::Pending);
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.next_attempt_at, retry_at);
        assert_eq!(retried.last_error.as_deref(), Some("connection refused"));
        assert!(ledger.due_outbox(now, 10).await.unwrap().is_empty());
        assert_eq!(ledger.due_outbox(retry_at, 10).await.unwrap().len(), 1);

        // Delivered counts the successful attempt and clears the error.
        assert!(
            ledger
                .mark_outbox_delivered("ob-1", retry_at)
                .await
                .unwrap()
        );
        assert!(
            !ledger
                .mark_outbox_delivered("ob-1", retry_at)
                .await
                .unwrap()
        );
        let delivered = ledger.outbox_entry("ob-1").await.unwrap().unwrap();
        assert_eq!(delivered.status, OutboxStatus::Delivered);
        assert_eq!(delivered.attempts, 2);
        assert_eq!(delivered.last_error, None);
        assert!(
            ledger
                .due_outbox(at("2027-01-01T00:00:00Z"), 10)
                .await
                .unwrap()
                .is_empty()
        );

        // A second entry fails after its attempts, is reopened, then succeeds.
        let failing = sample_outbox("ob-2", None, now);
        ledger.create_outbox_entry(&failing).await.unwrap();
        assert!(
            ledger
                .mark_outbox_failed("ob-2", 5, "still down", now)
                .await
                .unwrap()
        );
        let failed = ledger.outbox_entry("ob-2").await.unwrap().unwrap();
        assert_eq!(failed.status, OutboxStatus::Failed);
        assert_eq!(failed.attempts, 5);
        assert_eq!(failed.last_error.as_deref(), Some("still down"));
        assert!(
            !ledger
                .schedule_outbox_retry("ob-2", 6, now, "ignored", now)
                .await
                .unwrap(),
            "a failed entry is not rescheduled automatically"
        );
        assert!(ledger.reopen_outbox("ob-2", now).await.unwrap());
        let reopened = ledger.outbox_entry("ob-2").await.unwrap().unwrap();
        assert_eq!(reopened.status, OutboxStatus::Pending);
        assert_eq!(reopened.attempts, 0);
        assert_eq!(reopened.last_error, None);
        assert!(ledger.mark_outbox_delivered("ob-2", now).await.unwrap());

        // Default listing hides delivered entries; --all shows them.
        assert!(ledger.outbox_entries(false, 10).await.unwrap().is_empty());
        assert_eq!(ledger.outbox_entries(true, 10).await.unwrap().len(), 2);
        let counts = ledger.outbox_status_counts().await.unwrap();
        assert_eq!(counts.get("delivered"), Some(&2));
    }

    fn sample_email_record(id: &str, received: &str) -> EmailRecord {
        EmailRecord {
            id: id.into(),
            account: "outlook".into(),
            folder: "Inbox".into(),
            source_path: format!("/mail/{id}.emlx"),
            source_mtime: 42,
            message_id: Some(format!("<{id}@example.com>")),
            subject: format!("Subject {id}"),
            from_name: Some("Sender".into()),
            from_email: "sender@example.com".into(),
            to_addrs: Some("me@example.com".into()),
            received_at: at(received),
            snippet: "Snippet".into(),
            ingested_at: at("2026-12-20T12:00:00Z"),
            notified_at: None,
        }
    }

    #[tokio::test]
    async fn emails_upsert_and_track_notification_state() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = at("2026-12-20T12:00:00Z");
        let first = sample_email_record("e1", "2026-12-20T10:00:00Z");
        let second = sample_email_record("e2", "2026-12-20T11:00:00Z");
        assert!(ledger.upsert_email(&first).await.unwrap());
        assert!(ledger.upsert_email(&second).await.unwrap());
        assert_eq!(ledger.email("e1").await.unwrap(), Some(first.clone()));
        assert_eq!(ledger.email_count().await.unwrap(), 2);
        assert_eq!(
            ledger
                .emails(10)
                .await
                .unwrap()
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            vec!["e2", "e1"]
        );
        let mtimes = ledger.email_source_mtimes().await.unwrap();
        assert_eq!(mtimes.get("/mail/e1.emlx"), Some(&42));

        assert!(ledger.mark_email_notified("e1", now).await.unwrap());
        assert!(!ledger.mark_email_notified("e1", now).await.unwrap());
        // Re-syncing an existing message updates its fields but keeps state.
        let mut updated = first.clone();
        updated.subject = "Updated subject".into();
        updated.source_mtime = 43;
        assert!(!ledger.upsert_email(&updated).await.unwrap());
        let stored = ledger.email("e1").await.unwrap().unwrap();
        assert_eq!(stored.subject, "Updated subject");
        assert_eq!(stored.source_mtime, 43);
        assert_eq!(stored.notified_at, Some(now));
        assert_eq!(
            ledger
                .unnotified_emails(10)
                .await
                .unwrap()
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            vec!["e2"]
        );
    }

    #[tokio::test]
    async fn learning_queries_count_outcomes_and_order_decisions() {
        let ledger = Ledger::open_in_memory().await.unwrap();
        for (id, rule, status, decided) in [
            (
                "a1",
                "flight.prep",
                ApprovalStatus::Rejected,
                Some("2026-12-19T13:00:00Z"),
            ),
            (
                "a2",
                "flight.prep",
                ApprovalStatus::Executed,
                Some("2026-12-19T14:00:00Z"),
            ),
            (
                "a3",
                "flight.prep",
                ApprovalStatus::Rejected,
                Some("2026-12-19T15:00:00Z"),
            ),
            ("a4", "flight.prep", ApprovalStatus::Pending, None),
            (
                "a5",
                "flight.prep",
                ApprovalStatus::Failed,
                Some("2026-12-19T16:00:00Z"),
            ),
            (
                "a6",
                "other.rule",
                ApprovalStatus::Executed,
                Some("2026-12-19T17:00:00Z"),
            ),
        ] {
            ledger
                .create_approval(&sample_approval(id, rule, status, decided))
                .await
                .unwrap();
        }
        let outcomes = ledger
            .recent_approval_outcomes("flight.prep", 5)
            .await
            .unwrap();
        assert_eq!(
            outcomes,
            vec![
                ApprovalStatus::Rejected,
                ApprovalStatus::Executed,
                ApprovalStatus::Rejected
            ],
            "only decided approvals for this rule, newest first"
        );
        assert_eq!(
            ledger
                .recent_approval_outcomes("flight.prep", 1)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            ledger
                .recent_approval_outcomes("nobody", 5)
                .await
                .unwrap()
                .is_empty()
        );

        let approvals = ledger.approval_status_counts("flight.prep").await.unwrap();
        assert_eq!(approvals.get("rejected"), Some(&2));
        assert_eq!(approvals.get("executed"), Some(&1));
        assert_eq!(approvals.get("pending"), Some(&1));
        assert_eq!(approvals.get("failed"), Some(&1));

        for (id, outcome) in [("d1", "suggested"), ("d2", "suggested"), ("d3", "ignored")] {
            ledger
                .record_decision(&DecisionRecord {
                    id: id.into(),
                    trigger_id: "t".into(),
                    rule_name: "flight.prep".into(),
                    rule_version: 1,
                    score: 0.5,
                    outcome: outcome.into(),
                    reason: "test".into(),
                    evidence: vec![],
                    context: vec![],
                    created_at: at("2026-12-19T12:00:00Z"),
                })
                .await
                .unwrap();
        }
        let decisions = ledger.decision_outcome_counts("flight.prep").await.unwrap();
        assert_eq!(decisions.get("suggested"), Some(&2));
        assert_eq!(decisions.get("ignored"), Some(&1));
        assert!(
            ledger
                .decision_outcome_counts("other.rule")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
