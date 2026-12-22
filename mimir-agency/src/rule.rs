//! Rules: versioned TOML declarations of proactive behaviour.
//!
//! A rule is data, never prompt logic: it names a trigger it subscribes to,
//! optional evidence to gather from memory, a policy (notify automatically,
//! suggest for approval, or ignore), and an action (a typed notify or a
//! bounded agent run). Each rule lives in its own `.toml` file under the
//! rules directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::AgencyError;
use crate::policy::QuietHours;
use crate::schedule::Schedule;
use crate::trigger::{Trigger, TriggerPayload};

fn default_true() -> bool {
    true
}

fn default_version() -> u32 {
    1
}

/// Which trigger family a rule subscribes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleTriggerKind {
    /// Upcoming calendar events.
    EventUpcoming,
    /// Hindsight memory-change webhooks.
    MemoryChanged,
    /// A scheduled time (standing rules such as a morning brief).
    Timer,
    /// An internal reminder coming due.
    ReminderDue,
    /// A new email arriving in an inbox mailbox.
    EmailReceived,
}

/// The trigger half of a rule.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RuleTrigger {
    /// Trigger family.
    pub kind: RuleTriggerKind,
    /// For `event_upcoming`: only this event kind (`flight` / `appointment`).
    #[serde(default)]
    pub event_kind: Option<String>,
    /// For `event_upcoming`: only when the event starts within this duration
    /// (e.g. `24h`).
    #[serde(default)]
    pub within: Option<String>,
    /// For `memory_changed`: subscribe to triggers carrying any of these tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// For `timer`: when to fire — `HH:MM` (daily local time),
    /// `weekdays HH:MM`, `weekends HH:MM`, `mon,thu HH:MM`, or
    /// `every <duration>` (UTC-aligned interval).
    #[serde(default)]
    pub schedule: Option<String>,
    /// For `email_received`: only mail whose sender name/address contains
    /// this text (case-insensitive).
    #[serde(default)]
    pub from: Option<String>,
    /// For `email_received`: only mail whose subject contains this text
    /// (case-insensitive).
    #[serde(default)]
    pub subject: Option<String>,
}

impl RuleTrigger {
    /// Whether this trigger selector matches the trigger for rule `rule_name`
    /// at time `now`.
    pub fn matches(&self, rule_name: &str, trigger: &Trigger, now: DateTime<Utc>) -> bool {
        match (self.kind, &trigger.payload) {
            (RuleTriggerKind::EventUpcoming, TriggerPayload::EventUpcoming(payload)) => {
                if let Some(kind) = &self.event_kind {
                    if !kind.eq_ignore_ascii_case(&payload.event_kind) {
                        return false;
                    }
                }
                if let Some(within) = &self.within {
                    let Ok(window) = parse_duration(within) else {
                        return false;
                    };
                    let until = payload.starts_at - now;
                    let window =
                        chrono::Duration::from_std(window).unwrap_or(chrono::Duration::zero());
                    if until > window {
                        return false;
                    }
                }
                true
            }
            (RuleTriggerKind::MemoryChanged, TriggerPayload::MemoryChanged(payload)) => {
                if self.tags.is_empty() {
                    true
                } else {
                    self.tags.iter().any(|t| payload.tags.contains(t))
                }
            }
            // Each timer rule gets its own trigger, named after the rule.
            (RuleTriggerKind::Timer, TriggerPayload::Timer(payload)) => payload.rule == rule_name,
            (RuleTriggerKind::ReminderDue, TriggerPayload::ReminderDue(_)) => true,
            (RuleTriggerKind::EmailReceived, TriggerPayload::EmailReceived(email)) => {
                if let Some(from) = &self.from {
                    let needle = from.trim().to_lowercase();
                    if !needle.is_empty() {
                        let haystack = match &email.from_name {
                            Some(name) if !name.trim().is_empty() => {
                                format!("{name} <{}>", email.from_email).to_lowercase()
                            }
                            _ => email.from_email.to_lowercase(),
                        };
                        if !haystack.contains(&needle) {
                            return false;
                        }
                    }
                }
                if let Some(subject) = &self.subject {
                    let needle = subject.trim().to_lowercase();
                    if !needle.is_empty() && !email.subject.to_lowercase().contains(&needle) {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }
}

/// Evidence a rule asks the engine to gather before scoring.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct RuleEvidence {
    /// Recall query template (supports `{{title}}`, `{{location}}`, …).
    pub recall_query: Option<String>,
    /// Tags to scope the recall to.
    pub recall_tags: Vec<String>,
    /// Mental-model id to read (cheap; precomputed by Hindsight).
    pub mental_model: Option<String>,
    /// Recall token budget (default 1000).
    pub max_tokens: Option<u32>,
    /// Recall thoroughness: `low` (default, fastest), `mid`, or `high`.
    /// Hindsight's reranker dominates recall latency, so `low` is the default.
    pub budget: Option<String>,
}

/// What the policy is allowed to do.
///
/// Legacy names from earlier versions (`ignore`, `notify`, `suggest`) are
/// still accepted when parsing rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    /// Mimir never acts on this rule; the decision is still audited.
    #[serde(alias = "ignore")]
    Prohibited,
    /// Mimir may proceed without asking for safe outcomes (notifications,
    /// email drafts, internal reminders). Consequential deliveries are still
    /// routed through the inbox unless autonomous side effects are enabled.
    #[serde(alias = "notify")]
    Autonomous,
    /// Mimir prepares the outcome and waits for the user's approval.
    #[default]
    #[serde(alias = "suggest")]
    Managed,
}

impl PolicyMode {
    /// Lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prohibited => "prohibited",
            Self::Autonomous => "autonomous",
            Self::Managed => "managed",
        }
    }
}

/// The policy half of a rule.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RulePolicy {
    /// What may happen without asking.
    pub mode: PolicyMode,
    /// Quiet hours (`HH:MM-HH:MM`, local time) during which `autonomous`
    /// downgrades to `managed`.
    pub quiet_hours: Option<String>,
    /// Minimum deterministic score (0.0–1.0); below it the rule is ignored.
    pub min_score: Option<f64>,
}

/// A deterministic context pack source gathered in Rust before the LLM drafts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContextSource {
    /// Calendar events around the trigger's anchor instant, from Mimir's
    /// ledger (recurring series expanded), with overlapping events flagged.
    CalendarWindow {
        /// How far before the anchor to include (default `6h`).
        #[serde(default)]
        before: Option<String>,
        /// How far after the anchor to include (default `24h`).
        #[serde(default)]
        after: Option<String>,
    },
    /// Current weather at a location (template; defaults to the trigger's
    /// event location). Requires a wired context provider.
    Weather {
        /// Location template (defaults to the trigger's event location).
        #[serde(default)]
        location: Option<String>,
    },
}

/// What a rule does when policy allows.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleAction {
    /// Run a bounded agent and notify with its answer.
    AgentRun {
        /// The goal template given to the harness.
        goal: String,
        /// Tool names the run is allowed to use.
        #[serde(default)]
        tools: Vec<String>,
        /// Override the harness round budget.
        #[serde(default)]
        max_turns: Option<u8>,
        /// Override the harness wall-clock budget.
        #[serde(default)]
        max_seconds: Option<u64>,
        /// Notification title template (defaults to the rendered goal).
        #[serde(default)]
        notify_title: Option<String>,
    },
    /// Deliver a fixed notification.
    Notify {
        /// Title template.
        title: String,
        /// Body template.
        body: String,
    },
}

/// Where a rule's draft is delivered. Defaults to a desktop notification.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleDeliver {
    /// Desktop notification (draft title + body).
    #[default]
    Notify,
    /// Write an `.eml` draft file to the drafts directory.
    EmailDraft {
        /// Optional recipient written as the `To` header.
        #[serde(default)]
        to: Option<String>,
    },
    /// Call a Home Assistant service with templated JSON data.
    HomeAssistant {
        /// Service name `domain.service`, e.g. `notify.mobile_app_phone`.
        service: String,
        /// JSON object sent as the service data; string values render
        /// `{{vars}}` templates.
        #[serde(default)]
        data: Option<serde_json::Value>,
    },
    /// Create a calendar event through CalDAV write-back.
    CalendarEvent {
        /// Event title template (default: the draft title).
        #[serde(default)]
        title: Option<String>,
        /// Explicit start as an RFC 3339 template (e.g. `{{starts_at}}`).
        #[serde(default)]
        start: Option<String>,
        /// Start offset from the trigger's anchor instant (an event's
        /// start, a timer's slot, else now), e.g. `-24h`.
        #[serde(default)]
        offset: Option<String>,
        /// Event duration (default `30m`).
        #[serde(default)]
        duration: Option<String>,
        /// Description template (default: the draft body).
        #[serde(default)]
        description: Option<String>,
        /// Location template (optional).
        #[serde(default)]
        location: Option<String>,
    },
}

/// A proactive rule.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Rule {
    /// Unique rule name (slug).
    pub name: String,
    /// Human description.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether the rule is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Rule version (recorded in every decision for audit).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Trigger selector.
    pub trigger: RuleTrigger,
    /// Evidence to gather.
    #[serde(default)]
    pub evidence: Option<RuleEvidence>,
    /// Deterministic context packs handed to the agent before it drafts.
    #[serde(default)]
    pub context: Vec<ContextSource>,
    /// Policy.
    #[serde(default)]
    pub policy: RulePolicy,
    /// Action.
    pub action: RuleAction,
    /// Where the draft is delivered (default: desktop notification).
    #[serde(default)]
    pub deliver: RuleDeliver,
    /// Per-rule cooldown (`12h`, `30m`, …).
    #[serde(default)]
    pub cooldown: Option<String>,
}

impl Rule {
    /// Validate the rule's fields and parse its durations.
    pub fn validate(&self) -> Result<(), AgencyError> {
        if self.name.trim().is_empty() {
            return Err(AgencyError::Rule("rule name is empty".into()));
        }
        if self.name.chars().any(char::is_whitespace) {
            return Err(AgencyError::Rule(format!(
                "rule name `{}` contains whitespace",
                self.name
            )));
        }
        if let Some(within) = &self.trigger.within {
            parse_duration(within).map_err(|e| {
                AgencyError::Rule(format!(
                    "rule `{}` has invalid trigger.within: {e}",
                    self.name
                ))
            })?;
        }
        match self.trigger.kind {
            RuleTriggerKind::Timer => {
                let Some(schedule) = &self.trigger.schedule else {
                    return Err(AgencyError::Rule(format!(
                        "rule `{}` has trigger.kind = \"timer\" but no trigger.schedule",
                        self.name
                    )));
                };
                Schedule::parse(schedule).map_err(|e| {
                    AgencyError::Rule(format!(
                        "rule `{}` has invalid trigger.schedule: {e}",
                        self.name
                    ))
                })?;
            }
            _ => {
                if self.trigger.schedule.is_some() {
                    return Err(AgencyError::Rule(format!(
                        "rule `{}` sets trigger.schedule, which is only valid for kind = \"timer\"",
                        self.name
                    )));
                }
            }
        }
        if let Some(cooldown) = &self.cooldown {
            parse_duration(cooldown).map_err(|e| {
                AgencyError::Rule(format!("rule `{}` has invalid cooldown: {e}", self.name))
            })?;
        }
        if let Some(evidence) = &self.evidence {
            if let Some(budget) = &evidence.budget {
                if mimir_memory::hindsight::parse_budget(budget).is_none() {
                    return Err(AgencyError::Rule(format!(
                        "rule `{}` has invalid evidence.budget `{budget}` (use low, mid, or high)",
                        self.name
                    )));
                }
            }
        }
        for source in &self.context {
            match source {
                ContextSource::CalendarWindow { before, after } => {
                    if let Some(before) = before {
                        parse_duration(before).map_err(|e| {
                            AgencyError::Rule(format!(
                                "rule `{}` has invalid context.before: {e}",
                                self.name
                            ))
                        })?;
                    }
                    if let Some(after) = after {
                        parse_duration(after).map_err(|e| {
                            AgencyError::Rule(format!(
                                "rule `{}` has invalid context.after: {e}",
                                self.name
                            ))
                        })?;
                    }
                }
                ContextSource::Weather { .. } => {}
            }
        }
        if let Some(quiet) = &self.policy.quiet_hours {
            QuietHours::parse(quiet).map_err(|e| {
                AgencyError::Rule(format!("rule `{}` has invalid quiet_hours: {e}", self.name))
            })?;
        }
        if let Some(min) = self.policy.min_score {
            if !(0.0..=1.0).contains(&min) {
                return Err(AgencyError::Rule(format!(
                    "rule `{}` min_score must be within 0.0..=1.0",
                    self.name
                )));
            }
        }
        match &self.action {
            RuleAction::AgentRun { goal, .. } if goal.trim().is_empty() => {
                return Err(AgencyError::Rule(format!(
                    "rule `{}` agent_run goal is empty",
                    self.name
                )));
            }
            RuleAction::Notify { title, .. } if title.trim().is_empty() => {
                return Err(AgencyError::Rule(format!(
                    "rule `{}` notify title is empty",
                    self.name
                )));
            }
            _ => {}
        }
        match &self.deliver {
            RuleDeliver::Notify => {}
            RuleDeliver::EmailDraft { to } => {
                if let Some(to) = to {
                    if to.trim().is_empty() || to.contains(['\n', '\r']) {
                        return Err(AgencyError::Rule(format!(
                            "rule `{}` deliver.to must be a single non-empty line",
                            self.name
                        )));
                    }
                }
            }
            RuleDeliver::HomeAssistant { service, data } => {
                let valid = service.split_once('.').is_some_and(|(domain, name)| {
                    !domain.is_empty()
                        && !name.is_empty()
                        && !domain.contains(['/', ' '])
                        && !name.contains(['/', ' '])
                });
                if !valid {
                    return Err(AgencyError::Rule(format!(
                        "rule `{}` deliver.service must be `domain.service` (e.g. notify.mobile_app_phone)",
                        self.name
                    )));
                }
                if let Some(data) = data {
                    if !data.is_object() {
                        return Err(AgencyError::Rule(format!(
                            "rule `{}` deliver.data must be a table",
                            self.name
                        )));
                    }
                }
            }
            RuleDeliver::CalendarEvent {
                start,
                offset,
                duration,
                ..
            } => {
                if start.is_some() && offset.is_some() {
                    return Err(AgencyError::Rule(format!(
                        "rule `{}` must set either deliver.start or deliver.offset, not both",
                        self.name
                    )));
                }
                if let Some(offset) = offset {
                    parse_offset_duration(offset).map_err(|e| {
                        AgencyError::Rule(format!(
                            "rule `{}` has invalid deliver.offset: {e}",
                            self.name
                        ))
                    })?;
                }
                if let Some(duration) = duration {
                    parse_duration(duration).map_err(|e| {
                        AgencyError::Rule(format!(
                            "rule `{}` has invalid deliver.duration: {e}",
                            self.name
                        ))
                    })?;
                }
            }
        }
        Ok(())
    }

    /// The rule's cooldown (zero when unset).
    pub fn cooldown_duration(&self) -> Duration {
        self.cooldown
            .as_deref()
            .and_then(|s| parse_duration(s).ok())
            .unwrap_or(Duration::ZERO)
    }
}

/// Parse a human duration such as `24h`, `30m`, `12h 30m`.
pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    humantime::parse_duration(raw.trim()).map_err(|e| format!("`{raw}`: {e}"))
}

/// Parse a signed duration such as `-24h`, `+15m`, or `30m` (for offsets).
pub fn parse_offset_duration(raw: &str) -> Result<chrono::Duration, String> {
    let trimmed = raw.trim();
    let (negative, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest.trim()),
        None => (
            false,
            trimmed.strip_prefix('+').map(str::trim).unwrap_or(trimmed),
        ),
    };
    let duration = humantime::parse_duration(body).map_err(|e| format!("`{raw}`: {e}"))?;
    let parsed = chrono::Duration::from_std(duration).map_err(|e| format!("`{raw}`: {e}"))?;
    Ok(if negative { -parsed } else { parsed })
}

/// The loaded rule set.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
}

impl RuleSet {
    /// Build a rule set from rules, validating names and fields.
    pub fn new(rules: Vec<Rule>) -> Result<Self, AgencyError> {
        let mut seen = std::collections::BTreeSet::new();
        for rule in &rules {
            rule.validate()?;
            if !seen.insert(rule.name.clone()) {
                return Err(AgencyError::Rule(format!(
                    "duplicate rule name `{}`",
                    rule.name
                )));
            }
        }
        Ok(Self { rules })
    }

    /// Parse one rule from TOML text.
    pub fn parse_rule(toml_text: &str) -> Result<Rule, AgencyError> {
        let rule: Rule = toml::from_str(toml_text)
            .map_err(|e| AgencyError::Rule(format!("invalid rule TOML: {e}")))?;
        rule.validate()?;
        Ok(rule)
    }

    /// Load every `*.toml` rule file in a directory (sorted by filename).
    ///
    /// A missing directory yields an empty rule set.
    pub fn from_dir(dir: &Path) -> Result<Self, AgencyError> {
        if !dir.exists() {
            return Ok(Self::default());
        }
        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        paths.sort();
        let mut rules = Vec::new();
        for path in paths {
            let text = std::fs::read_to_string(&path)?;
            let rule = Self::parse_rule(&text)
                .map_err(|e| AgencyError::Rule(format!("rule file {}: {e}", path.display())))?;
            rules.push(rule);
        }
        Self::new(rules)
    }

    /// All rules.
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Look up a rule by name.
    pub fn get(&self, name: &str) -> Option<&Rule> {
        self.rules.iter().find(|r| r.name == name)
    }

    /// Number of rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Enabled rules whose trigger selector matches `trigger`.
    pub fn matching(&self, trigger: &Trigger, now: DateTime<Utc>) -> Vec<&Rule> {
        self.rules
            .iter()
            .filter(|rule| rule.enabled && rule.trigger.matches(&rule.name, trigger, now))
            .collect()
    }
}

/// The template variables derived from a trigger.
pub fn template_vars(trigger: &Trigger, rule_name: &str) -> BTreeMap<&'static str, String> {
    let mut vars: BTreeMap<&'static str, String> = BTreeMap::new();
    vars.insert("trigger_id", trigger.id.clone());
    vars.insert("rule_name", rule_name.to_string());
    vars.insert("dedupe_key", trigger.dedupe_key.clone());
    match &trigger.payload {
        TriggerPayload::EventUpcoming(e) => {
            vars.insert("event_id", e.event_id.clone());
            vars.insert("title", e.title.clone());
            vars.insert("starts_at", e.starts_at.to_rfc3339());
            vars.insert("date", e.starts_at.format("%A %-d %B %Y").to_string());
            vars.insert("time", e.starts_at.format("%H:%M UTC").to_string());
            vars.insert("location", e.location.clone().unwrap_or_default());
            vars.insert("event_kind", e.event_kind.clone());
            vars.insert("attendees", e.attendees.join(", "));
            vars.insert("document_id", e.document_id.clone().unwrap_or_default());
            vars.insert(
                "ends_at",
                e.ends_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
            );
        }
        TriggerPayload::MemoryChanged(m) => {
            vars.insert("event", m.event.clone());
            vars.insert("document_id", m.document_id.clone().unwrap_or_default());
            vars.insert("summary", m.summary.clone().unwrap_or_default());
        }
        TriggerPayload::Timer(t) => {
            vars.insert("scheduled_for", t.scheduled_for.to_rfc3339());
            vars.insert("date", t.scheduled_for.format("%A %-d %B %Y").to_string());
            vars.insert("time", t.scheduled_for.format("%H:%M").to_string());
            vars.insert("schedule", t.schedule.clone());
            vars.insert("rule", t.rule.clone());
        }
        TriggerPayload::ReminderDue(r) => {
            vars.insert("reminder_id", r.reminder_id.clone());
            vars.insert("reminder_title", r.title.clone());
            vars.insert("reminder_due", r.due_at.to_rfc3339());
            vars.insert("reminder_notes", r.notes.clone().unwrap_or_default());
            vars.insert("reminder_source", r.source.clone());
            vars.insert(
                "reminder_document",
                r.source_document.clone().unwrap_or_default(),
            );
            // Aliases so reminder rules can share `{{title}}`, `{{date}}`,
            // `{{time}}`, and `{{document_id}}` with event rules.
            vars.insert("title", r.title.clone());
            vars.insert("date", r.due_at.format("%A %-d %B %Y").to_string());
            vars.insert("time", r.due_at.format("%H:%M UTC").to_string());
            vars.insert("document_id", r.source_document.clone().unwrap_or_default());
        }
        TriggerPayload::EmailReceived(e) => {
            vars.insert("email_id", e.email_id.clone());
            vars.insert("account", e.account.clone());
            vars.insert("folder", e.folder.clone());
            vars.insert("subject", e.subject.clone());
            vars.insert("title", e.subject.clone());
            vars.insert("from_email", e.from_email.clone());
            vars.insert("from_name", e.from_name.clone().unwrap_or_default());
            let from_display = match &e.from_name {
                Some(name) if !name.trim().is_empty() => {
                    format!("{name} <{}>", e.from_email)
                }
                _ => e.from_email.clone(),
            };
            vars.insert("from", from_display);
            vars.insert("received_at", e.received_at.to_rfc3339());
            vars.insert("date", e.received_at.format("%A %-d %B %Y").to_string());
            vars.insert("time", e.received_at.format("%H:%M UTC").to_string());
            vars.insert("snippet", e.snippet.clone());
            vars.insert("email_snippet", e.snippet.clone());
        }
    }
    vars
}

/// Render `{{var}}` templates inside every string value of a JSON value.
pub fn render_value_templates(
    value: &serde_json::Value,
    vars: &BTreeMap<&'static str, String>,
) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(render_template(text, vars)),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| render_value_templates(item, vars))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), render_value_templates(value, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Render a `{{var}}` template; unknown placeholders are left as-is.
pub fn render_template(template: &str, vars: &BTreeMap<&'static str, String>) -> String {
    let mut out = template.to_string();
    for (key, value) in vars {
        out = out.replace(&format!("{{{{{key}}}}}"), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger::{EventUpcoming, MemoryChanged, TriggerKind};
    use chrono::Utc;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event_trigger(hours_from_now: i64, kind: &str) -> Trigger {
        let starts_at = now() + chrono::Duration::hours(hours_from_now);
        Trigger::new(
            TriggerKind::Connector,
            "event.upcoming:test",
            now(),
            vec!["src:calendar".into()],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at,
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: kind.into(),
                attendees: vec!["Alice".into()],
                document_id: Some("mimir:calendar:default:uid-1".into()),
            }),
        )
    }

    const SAMPLE_RULE: &str = r#"
name = "flight.prep"
description = "Suggest a brief before a flight"
version = 2
cooldown = "12h"

[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"

[evidence]
recall_query = "What do I know about {{title}} and travel preferences?"
recall_tags = ["dom:travel"]
mental_model = "preferences"
budget = "low"

[policy]
mode = "suggest"
quiet_hours = "22:00-07:00"

[action]
type = "agent_run"
goal = "Prepare a concise brief for {{title}} on {{date}} at {{time}} ({{location}})."
tools = ["memory_recall", "get_weather"]
max_turns = 4
max_seconds = 60
notify_title = "Upcoming flight: {{title}}"
"#;

    #[test]
    fn parses_and_validates_a_rule() {
        let rule = RuleSet::parse_rule(SAMPLE_RULE).unwrap();
        assert_eq!(rule.name, "flight.prep");
        assert_eq!(rule.version, 2);
        assert!(rule.enabled);
        assert_eq!(rule.trigger.event_kind.as_deref(), Some("flight"));
        assert_eq!(rule.trigger.within.as_deref(), Some("24h"));
        assert_eq!(rule.cooldown_duration(), Duration::from_secs(12 * 3600));
        assert_eq!(
            rule.evidence.as_ref().unwrap().budget.as_deref(),
            Some("low")
        );
        assert_eq!(rule.policy.mode, PolicyMode::Managed);
        assert_eq!(
            rule.evidence.as_ref().unwrap().mental_model.as_deref(),
            Some("preferences")
        );
    }

    #[test]
    fn rule_parsing_rejects_bad_durations() {
        let bad = SAMPLE_RULE.replace("within = \"24h\"", "within = \"bananas\"");
        assert!(matches!(
            RuleSet::parse_rule(&bad),
            Err(AgencyError::Rule(_))
        ));
    }

    #[test]
    fn rule_parsing_rejects_bad_evidence_budget() {
        let bad = SAMPLE_RULE.replace("budget = \"low\"", "budget = \"ultra\"");
        assert!(matches!(
            RuleSet::parse_rule(&bad),
            Err(AgencyError::Rule(_))
        ));
    }

    #[test]
    fn rule_parsing_rejects_bad_quiet_hours() {
        let bad = SAMPLE_RULE.replace("22:00-07:00", "25:99-99:00");
        assert!(matches!(
            RuleSet::parse_rule(&bad),
            Err(AgencyError::Rule(_))
        ));
    }

    #[test]
    fn rule_parsing_rejects_empty_goal() {
        let bad = SAMPLE_RULE.replace(
            "goal = \"Prepare a concise brief for {{title}} on {{date}} at {{time}} ({{location}}).\"",
            "goal = \" \"",
        );
        assert!(matches!(
            RuleSet::parse_rule(&bad),
            Err(AgencyError::Rule(_))
        ));
    }

    #[test]
    fn trigger_matching_respects_kind_and_window() {
        let rule = RuleSet::parse_rule(SAMPLE_RULE).unwrap();
        let in_window = event_trigger(5, "flight");
        let out_of_window = event_trigger(48, "flight");
        let wrong_kind = event_trigger(5, "appointment");
        assert!(rule.trigger.matches(&rule.name, &in_window, now()));
        assert!(!rule.trigger.matches(&rule.name, &out_of_window, now()));
        assert!(!rule.trigger.matches(&rule.name, &wrong_kind, now()));
    }

    #[test]
    fn memory_changed_matches_subscribed_tags() {
        let rule = RuleSet::parse_rule(
            r#"
name = "memory.watch"
[trigger]
kind = "memory_changed"
tags = ["dom:travel"]
[action]
type = "notify"
title = "Memory changed"
body = "{{summary}}"
"#,
        )
        .unwrap();
        let matching = Trigger::new(
            TriggerKind::Memory,
            "evt-1",
            now(),
            vec!["dom:travel".into()],
            TriggerPayload::MemoryChanged(MemoryChanged {
                event: "retain.completed".into(),
                bank_id: "devansh".into(),
                operation_id: None,
                status: Some("completed".into()),
                document_id: Some("mimir:session:1".into()),
                tags: vec!["dom:travel".into()],
                summary: None,
            }),
        );
        assert!(rule.trigger.matches(&rule.name, &matching, now()));
        let other = Trigger::new(
            TriggerKind::Memory,
            "evt-2",
            now(),
            vec!["dom:errands".into()],
            TriggerPayload::MemoryChanged(MemoryChanged {
                event: "retain.completed".into(),
                bank_id: "devansh".into(),
                operation_id: None,
                status: None,
                document_id: None,
                tags: vec!["dom:errands".into()],
                summary: None,
            }),
        );
        assert!(!rule.trigger.matches(&rule.name, &other, now()));
    }

    const TIMER_RULE: &str = r#"
name = "timer.brief"
[trigger]
kind = "timer"
schedule = "weekdays 08:00"
[evidence]
recall_query = "What should I know today?"
recall_tags = ["dom:schedule"]
mental_model = "preferences"
[policy]
mode = "suggest"
[action]
type = "agent_run"
goal = "Write a brief for {{date}}."
tools = ["memory_recall", "get_current_time"]
notify_title = "Morning brief — {{date}}"
"#;

    #[test]
    fn timer_rule_parses_and_validates_its_schedule() {
        let rule = RuleSet::parse_rule(TIMER_RULE).unwrap();
        assert_eq!(rule.trigger.kind, RuleTriggerKind::Timer);
        assert_eq!(rule.trigger.schedule.as_deref(), Some("weekdays 08:00"));
        assert_eq!(
            Schedule::parse(rule.trigger.schedule.as_deref().unwrap()).unwrap(),
            Schedule::parse("weekdays 08:00").unwrap()
        );

        let missing = TIMER_RULE.replace("schedule = \"weekdays 08:00\"\n", "");
        assert!(matches!(
            RuleSet::parse_rule(&missing),
            Err(AgencyError::Rule(_))
        ));
        let bad = TIMER_RULE.replace("weekdays 08:00", "someday 08:00");
        assert!(matches!(
            RuleSet::parse_rule(&bad),
            Err(AgencyError::Rule(_))
        ));
        let misplaced = SAMPLE_RULE.replace(
            "kind = \"event_upcoming\"",
            "kind = \"event_upcoming\"\nschedule = \"08:00\"",
        );
        assert!(matches!(
            RuleSet::parse_rule(&misplaced),
            Err(AgencyError::Rule(_))
        ));
    }

    #[test]
    fn timer_trigger_matches_only_its_own_rule() {
        let rule = RuleSet::parse_rule(TIMER_RULE).unwrap();
        let trigger = Trigger::new(
            TriggerKind::Timer,
            "timer:timer.brief:1766217600",
            now(),
            vec![],
            TriggerPayload::Timer(crate::trigger::TimerFired {
                rule: "timer.brief".into(),
                schedule: "weekdays 08:00".into(),
                scheduled_for: DateTime::parse_from_rfc3339("2026-12-21T08:00:00+13:00").unwrap(),
            }),
        );
        assert!(rule.trigger.matches(&rule.name, &trigger, now()));
        let other = RuleSet::parse_rule(&TIMER_RULE.replace("timer.brief", "timer.other")).unwrap();
        assert!(!other.trigger.matches(&other.name, &trigger, now()));
        assert!(
            !rule
                .trigger
                .matches(&rule.name, &event_trigger(5, "flight"), now())
        );
    }

    #[test]
    fn reminder_due_rule_matches_reminder_triggers_and_renders_vars() {
        let rule = RuleSet::parse_rule(
            r#"
name = "reminder.due"
[trigger]
kind = "reminder_due"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "{{date}} {{time}} {{reminder_notes}}"
"#,
        )
        .unwrap();
        assert_eq!(rule.trigger.kind, RuleTriggerKind::ReminderDue);
        let due_at = DateTime::parse_from_rfc3339("2026-12-23T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let trigger = Trigger::new(
            TriggerKind::Reminder,
            "reminder.due:r1:1",
            now(),
            vec!["src:mimir".into(), "kind:reminder".into()],
            TriggerPayload::ReminderDue(crate::trigger::ReminderDue {
                reminder_id: "r1".into(),
                title: "Check visa".into(),
                due_at,
                notes: Some("Bring passport".into()),
                source: "tool".into(),
                source_document: Some("mimir:email:1".into()),
                snooze_count: 1,
            }),
        );
        assert!(rule.trigger.matches(&rule.name, &trigger, now()));
        assert!(
            !rule
                .trigger
                .matches(&rule.name, &event_trigger(5, "flight"), now())
        );

        let vars = template_vars(&trigger, "reminder.due");
        assert_eq!(vars["reminder_id"], "r1");
        assert_eq!(vars["reminder_title"], "Check visa");
        assert_eq!(vars["reminder_due"], "2026-12-23T09:00:00+00:00");
        assert_eq!(vars["reminder_notes"], "Bring passport");
        assert_eq!(vars["reminder_source"], "tool");
        assert_eq!(vars["reminder_document"], "mimir:email:1");
        assert_eq!(vars["title"], "Check visa");
        assert_eq!(vars["date"], "Wednesday 23 December 2026");
        assert_eq!(vars["time"], "09:00 UTC");
        assert_eq!(
            render_template("Reminder: {{reminder_title}}", &vars),
            "Reminder: Check visa"
        );
    }

    #[test]
    fn email_received_rule_filters_and_renders_vars() {
        let rule = RuleSet::parse_rule(
            r#"
name = "email.tickets"
[trigger]
kind = "email_received"
from = "ticketmaster"
subject = "on sale"
[action]
type = "notify"
title = "{{subject}}"
body = "{{from}} said {{snippet}} at {{time}}"
"#,
        )
        .unwrap();
        let received_at = DateTime::parse_from_rfc3339("2026-12-20T09:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let make = |from_name: Option<&str>, from_email: &str, subject: &str| {
            Trigger::new(
                TriggerKind::Connector,
                "email.received:email:outlook:mid:1",
                received_at,
                vec!["src:email".into()],
                TriggerPayload::EmailReceived(crate::trigger::EmailReceived {
                    email_id: "email:outlook:mid:1".into(),
                    account: "outlook".into(),
                    folder: "Inbox".into(),
                    subject: subject.into(),
                    from_email: from_email.into(),
                    from_name: from_name.map(str::to_string),
                    received_at,
                    snippet: "Tickets go on sale Friday".into(),
                }),
            )
        };
        let matching = make(
            Some("Ticketmaster"),
            "news@ticketmaster.com",
            "Tickets ON SALE Friday",
        );
        assert!(
            rule.trigger
                .matches("email.tickets", &matching, received_at)
        );
        assert!(!rule.trigger.matches(
            "email.tickets",
            &make(Some("Ticketmaster"), "news@ticketmaster.com", "Newsletter"),
            received_at
        ));
        assert!(!rule.trigger.matches(
            "email.tickets",
            &make(Some("Sam"), "sam@example.com", "Tickets on sale"),
            received_at
        ));
        // The sender filter also matches the display name.
        assert!(rule.trigger.matches(
            "email.tickets",
            &make(
                Some("Ticketmaster UK"),
                "other@example.com",
                "Tickets on sale"
            ),
            received_at
        ));

        let vars = template_vars(&matching, "email.tickets");
        assert_eq!(vars["email_id"], "email:outlook:mid:1");
        assert_eq!(vars["account"], "outlook");
        assert_eq!(vars["folder"], "Inbox");
        assert_eq!(vars["subject"], "Tickets ON SALE Friday");
        assert_eq!(vars["title"], "Tickets ON SALE Friday");
        assert_eq!(vars["from_email"], "news@ticketmaster.com");
        assert_eq!(vars["from_name"], "Ticketmaster");
        assert_eq!(vars["from"], "Ticketmaster <news@ticketmaster.com>");
        assert_eq!(vars["snippet"], "Tickets go on sale Friday");
        assert_eq!(vars["date"], "Sunday 20 December 2026");
        assert_eq!(vars["time"], "09:30 UTC");
        assert_eq!(vars["received_at"], "2026-12-20T09:30:00+00:00");
    }

    #[test]
    fn timer_template_vars_use_local_time() {
        let trigger = Trigger::new(
            TriggerKind::Timer,
            "timer:timer.brief:1766209200",
            now(),
            vec![],
            TriggerPayload::Timer(crate::trigger::TimerFired {
                rule: "timer.brief".into(),
                schedule: "weekdays 08:00".into(),
                scheduled_for: DateTime::parse_from_rfc3339("2026-12-21T08:00:00+13:00").unwrap(),
            }),
        );
        let vars = template_vars(&trigger, "timer.brief");
        assert_eq!(vars.get("time").map(String::as_str), Some("08:00"));
        assert_eq!(
            vars.get("date").map(String::as_str),
            Some("Monday 21 December 2026")
        );
        assert_eq!(
            vars.get("schedule").map(String::as_str),
            Some("weekdays 08:00")
        );
        assert_eq!(vars.get("rule").map(String::as_str), Some("timer.brief"));
        assert!(vars["scheduled_for"].starts_with("2026-12-21T08:00:00+13:00"));
    }

    #[test]
    fn rules_render_back_to_toml_including_delivery_targets() {
        let deliveries = [
            "",
            "\n[deliver]\ntype = \"email_draft\"\nto = \"me@example.com\"\n",
            "\n[deliver]\ntype = \"home_assistant\"\nservice = \"notify.phone\"\n",
            "\n[deliver]\ntype = \"home_assistant\"\nservice = \"notify.phone\"\ndata = { message = \"{{draft_body}}\" }\n",
            "\n[deliver]\ntype = \"calendar_event\"\ntitle = \"Check {{title}}\"\noffset = \"-24h\"\nduration = \"30m\"\n",
            "\n[[context]]\ntype = \"calendar_window\"\nbefore = \"2h\"\nafter = \"8h\"\n",
            "\n[[context]]\ntype = \"weather\"\nlocation = \"{{location}}\"\n",
        ];
        for extra in deliveries {
            let rule = RuleSet::parse_rule(&format!("{SAMPLE_RULE}{extra}")).unwrap();
            let rendered = toml::to_string_pretty(&rule).unwrap();
            let reparsed = RuleSet::parse_rule(&rendered).unwrap();
            assert_eq!(reparsed, rule, "rendered TOML was:\n{rendered}");
        }
    }

    #[test]
    fn template_rendering_substitutes_known_vars_only() {
        let trigger = event_trigger(5, "flight");
        let vars = template_vars(&trigger, "flight.prep");
        let rendered = render_template(
            "Brief for {{title}} on {{date}} at {{time}} in {{location}} ({{unknown}})",
            &vars,
        );
        assert!(rendered.contains("Brief for Flight NZ123 on "));
        assert!(rendered.contains("December 2026"));
        assert!(rendered.contains("Auckland Airport"));
        assert!(rendered.contains("{{unknown}}"));
    }

    #[test]
    fn rule_set_rejects_duplicate_names() {
        let rule = RuleSet::parse_rule(SAMPLE_RULE).unwrap();
        let err = RuleSet::new(vec![rule.clone(), rule]).unwrap_err();
        assert!(matches!(err, AgencyError::Rule(_)));
    }

    #[test]
    fn from_dir_loads_sorted_rules_and_missing_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            RuleSet::from_dir(&dir.path().join("missing"))
                .unwrap()
                .is_empty()
        );
        std::fs::write(
            dir.path().join("a.toml"),
            SAMPLE_RULE.replace("flight.prep", "b.rule"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.toml"),
            SAMPLE_RULE.replace("flight.prep", "a.rule"),
        )
        .unwrap();
        let set = RuleSet::from_dir(dir.path()).unwrap();
        let names: Vec<&str> = set.rules().iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["b.rule", "a.rule"]);
    }
}
