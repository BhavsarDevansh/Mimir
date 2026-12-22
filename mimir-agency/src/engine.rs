//! The agency engine: turns a trigger into decisions, suggestions, and
//! outcomes.
//!
//! For each enabled rule that matches a trigger the engine gathers evidence
//! from memory, scores the opportunity deterministically, applies policy, and
//! then either queues a suggestion (the inbox), notifies automatically, or
//! records why it did nothing. Every decision is persisted with its evidence
//! ids; approval/rejection is retained back into memory as feedback.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Utc};
use mimir_memory::{Budget, Evidence, Memory, MentalModel, RecallQuery};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::actions::{AgentRunRequest, AgentRunner, DeliverAction, Deliverer};
use crate::clock::Clock;
use crate::context::{ContextBlock, ContextProvider, NoopContextProvider, gather_context};
use crate::error::AgencyError;
use crate::feedback::{approval_feedback_doc, delivered_feedback_doc};
use crate::learning::{self, Adjustment, RuleSignals, STREAK_LOOKBACK};
use crate::ledger::{Approval, ApprovalStatus, DecisionRecord, Ledger};
use crate::outbox::{
    OUTBOX_MAX_ATTEMPTS, OutboxAttempt, OutboxEntry, OutboxReport, OutboxStatus, backoff,
    truncate_error,
};
use crate::policy::{self, PolicyDecision};
use crate::rule::{
    PolicyMode, Rule, RuleAction, RuleDeliver, RuleSet, parse_duration, parse_offset_duration,
    render_template, render_value_templates, template_vars,
};
use crate::scoring::{self, Score};
use crate::trigger::Trigger;

/// The outcome of evaluating one rule against one trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DecisionOutcome {
    /// Policy said do nothing.
    Ignored {
        /// Why.
        reason: String,
    },
    /// The rule is still in cooldown.
    SkippedCooldown,
    /// A suggestion was queued in the inbox.
    Suggested {
        /// The queued approval id.
        approval_id: String,
        /// Why it was queued.
        reason: String,
    },
    /// The notification was delivered automatically.
    Notified {
        /// Notification title.
        title: String,
    },
    /// Something failed; the reason is recorded.
    Failed {
        /// What failed and why.
        reason: String,
    },
}

impl DecisionOutcome {
    /// Wire/storage value.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ignored { .. } => "ignored",
            Self::SkippedCooldown => "skipped_cooldown",
            Self::Suggested { .. } => "suggested",
            Self::Notified { .. } => "notified",
            Self::Failed { .. } => "failed",
        }
    }

    /// Human-readable reason stored alongside the outcome.
    pub fn reason(&self) -> String {
        match self {
            Self::Ignored { reason } => reason.clone(),
            Self::SkippedCooldown => "rule is in cooldown".to_string(),
            Self::Suggested {
                approval_id,
                reason,
            } => {
                format!("{reason}; approval {approval_id}")
            }
            Self::Notified { title } => format!("auto-notified: {title}"),
            Self::Failed { reason } => reason.clone(),
        }
    }
}

/// A no-side-effects preview of what a rule would do for a trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DryRunReport {
    /// Rule name.
    pub rule_name: String,
    /// Whether the trigger matched the rule's selector.
    pub matched: bool,
    /// Outcome: `disabled`, `not_matched`, `skipped_cooldown`, `ignored`,
    /// `prohibited`, `would_manage`, `would_autonomous`, or `failed`.
    pub outcome: String,
    /// Human-readable explanation.
    pub reason: String,
    /// Deterministic score (zero when not computed).
    pub score: f64,
    /// Evidence gathered from memory.
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// Whether a mental model was available.
    pub has_mental_model: bool,
    /// Deterministic context packs gathered for the rule.
    #[serde(default)]
    pub context: Vec<ContextBlock>,
    /// Draft title, when a draft was produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Draft body, when a draft was produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The delivery that would run, when a draft was produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver: Option<DeliverAction>,
    /// Typed proposals the agent produced. For an `autonomous` rule safe
    /// proposals would apply automatically and consequential ones would queue
    /// for approval; for a `managed` rule every proposal queues for approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<DeliverAction>,
    /// Rendered agent goal when the agent run was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
}

/// The engine wiring: memory, ledger, rules, the agent runner, the deliverer,
/// and the clock.
pub struct AgencyEngine {
    memory: Arc<dyn Memory>,
    ledger: Ledger,
    rules: RwLock<RuleSet>,
    agent: Arc<dyn AgentRunner>,
    deliverer: Arc<dyn Deliverer>,
    clock: Arc<dyn Clock>,
    /// One async lock per rule name: triggers that match the same rule are
    /// evaluated one at a time, so cooldown reads and firing stay consistent
    /// even when several triggers are processed concurrently.
    rule_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Approval ids currently being approved or rejected by this process.
    approvals_in_flight: Mutex<HashSet<String>>,
    /// Whether `autonomous` rules may run consequential deliveries without
    /// approval (default false; set from `actions.allow_autonomous_side_effects`).
    allow_autonomous_side_effects: bool,
    /// Consequential outcome kinds (`calendar_event`, …) that `autonomous`
    /// rules may still execute without approval (set from
    /// `actions.autonomous_outcomes`).
    autonomous_outcomes: HashSet<String>,
    /// External context providers (weather, …).
    context_provider: Arc<dyn ContextProvider>,
}

impl AgencyEngine {
    /// Build an engine from its parts.
    pub fn new(
        memory: Arc<dyn Memory>,
        ledger: Ledger,
        rules: RuleSet,
        agent: Arc<dyn AgentRunner>,
        deliverer: Arc<dyn Deliverer>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            memory,
            ledger,
            rules: RwLock::new(rules),
            agent,
            deliverer,
            clock,
            rule_locks: Mutex::new(HashMap::new()),
            approvals_in_flight: Mutex::new(HashSet::new()),
            allow_autonomous_side_effects: false,
            autonomous_outcomes: HashSet::new(),
            context_provider: Arc::new(NoopContextProvider),
        }
    }

    /// Install an external context provider (weather, …) for `[context]`
    /// sources that need it.
    pub fn with_context_provider(mut self, provider: Arc<dyn ContextProvider>) -> Self {
        self.context_provider = provider;
        self
    }

    /// Configure whether `autonomous` rules may execute consequential
    /// deliveries without approval (default false).
    pub fn with_autonomous_side_effects(mut self, allow: bool) -> Self {
        self.allow_autonomous_side_effects = allow;
        self
    }

    /// Configure which consequential outcome kinds (e.g. `calendar_event`)
    /// `autonomous` rules may execute without approval.
    pub fn with_autonomous_outcomes<I, S>(mut self, outcomes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.autonomous_outcomes = outcomes.into_iter().map(Into::into).collect();
        self
    }

    /// Whether an `autonomous` rule may execute `action` without approval:
    /// safe outcomes always run; consequential ones only when all autonomous
    /// side effects or that outcome kind specifically are allowed.
    fn may_run_autonomously(&self, action: &DeliverAction) -> bool {
        !action.is_consequential()
            || self.allow_autonomous_side_effects
            || self.autonomous_outcomes.contains(action.kind())
    }

    /// The operational ledger.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Run `f` over the current rule set (brief read lock, never held across
    /// an await).
    fn with_rules<T>(&self, f: impl FnOnce(&RuleSet) -> T) -> T {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// Number of rules currently loaded.
    pub fn rule_count(&self) -> usize {
        self.with_rules(|rules| rules.len())
    }

    /// Replace the loaded rule set (used by rule reload).
    pub fn replace_rules(&self, rules: RuleSet) {
        *self.rules.write().unwrap_or_else(|e| e.into_inner()) = rules;
    }

    /// A clone of the currently loaded rules (used by the scheduler for timer
    /// schedules and by diagnostics).
    pub fn rules_snapshot(&self) -> Vec<Rule> {
        self.with_rules(|rules| rules.rules().to_vec())
    }

    /// The memory backend.
    pub fn memory(&self) -> &Arc<dyn Memory> {
        &self.memory
    }

    /// Insert a trigger into the dedupe ledger. Returns `true` when new.
    pub async fn submit_trigger(&self, trigger: &Trigger) -> Result<bool, AgencyError> {
        self.ledger.insert_trigger(trigger, self.clock.now()).await
    }

    /// Read the rule's recent user decisions and derive the learning
    /// adjustment for this evaluation.
    async fn learning_adjustment(&self, rule: &Rule) -> Result<Adjustment, AgencyError> {
        let recent = self
            .ledger
            .recent_approval_outcomes(&rule.name, STREAK_LOOKBACK)
            .await?;
        let signals: RuleSignals = RuleSignals::from_outcomes(&recent);
        Ok(learning::adjust(rule, &signals))
    }

    fn rule_lock(&self, rule_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.rule_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(rule_name.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Process a trigger through every matching rule.
    ///
    /// Records a decision per matching rule and marks the trigger processed.
    /// Individual rule failures become `failed` decisions rather than aborting
    /// the other rules. Evaluations of the same rule are serialized so the
    /// cooldown check and firing stay consistent across concurrent triggers.
    pub async fn process_trigger(
        &self,
        trigger: &Trigger,
    ) -> Result<Vec<DecisionRecord>, AgencyError> {
        let now = self.clock.now();
        let matching: Vec<Rule> =
            self.with_rules(|rules| rules.matching(trigger, now).into_iter().cloned().collect());
        let mut records = Vec::with_capacity(matching.len());
        for rule in &matching {
            let lock = self.rule_lock(&rule.name);
            let _guard = lock.lock().await;
            let record = self.evaluate_rule(rule, trigger, now).await?;
            self.ledger.record_decision(&record).await?;
            info!(
                rule = %record.rule_name,
                outcome = %record.outcome,
                score = record.score,
                "decision recorded"
            );
            records.push(record);
        }
        self.ledger.mark_trigger_processed(&trigger.id, now).await?;
        Ok(records)
    }

    /// Preview what `rule` would do for `trigger` without writing the ledger,
    /// queueing an approval, running the deliverer, or retaining feedback.
    ///
    /// When `run_agent` is false, an `agent_run` action is not executed; the
    /// rendered goal is reported instead.
    pub async fn dry_run(
        &self,
        rule: &Rule,
        trigger: &Trigger,
        run_agent: bool,
    ) -> Result<DryRunReport, AgencyError> {
        let now = self.clock.now();
        let mut report = DryRunReport {
            rule_name: rule.name.clone(),
            matched: false,
            outcome: "not_matched".to_string(),
            reason: String::new(),
            score: 0.0,
            evidence: Vec::new(),
            has_mental_model: false,
            context: Vec::new(),
            title: None,
            body: None,
            deliver: None,
            proposals: Vec::new(),
            goal: None,
        };
        if !rule.enabled {
            report.outcome = "disabled".into();
            report.reason = "rule is disabled".into();
            return Ok(report);
        }
        if !rule.trigger.matches(&rule.name, trigger, now) {
            report.reason = "trigger does not match the rule's selector".into();
            return Ok(report);
        }
        report.matched = true;

        let last_fired = self.ledger.rule_last_fired(&rule.name).await?;
        let adjustment = self.learning_adjustment(rule).await?;
        let cooldown = adjustment.cooldown;
        if policy::in_cooldown(last_fired, now, cooldown) {
            report.outcome = "skipped_cooldown".into();
            report.reason = "rule is in cooldown".into();
            return Ok(report);
        }

        let (evidence, mental_model) = match self.gather_evidence(rule, trigger, now).await {
            Ok(gathered) => gathered,
            Err(e) => {
                report.outcome = "failed".into();
                report.reason = format!("evidence gathering failed: {e}");
                return Ok(report);
            }
        };
        let context = gather_context(
            &self.ledger,
            &rule.context,
            trigger,
            &rule.name,
            now,
            self.context_provider.as_ref(),
        )
        .await;
        report.context = context.clone();
        let score = scoring::score(trigger, now, evidence.len(), mental_model.is_some());
        report.score = score.total;
        report.evidence = evidence.clone();
        report.has_mental_model = mental_model.is_some();

        let local_time = self.clock.local_time();
        let policy_rule = effective_rule(rule, &adjustment);
        let policy_decision =
            policy::decide(&policy_rule, &score, local_time, last_fired, now, cooldown);
        let learning_suffix = learning_suffix(adjustment.note.as_deref());
        let wants_autonomous = match policy_decision {
            PolicyDecision::SkipCooldown => {
                report.outcome = "skipped_cooldown".into();
                report.reason = "rule is in cooldown".into();
                return Ok(report);
            }
            PolicyDecision::Prohibited { reason } => {
                report.outcome = "prohibited".into();
                report.reason = reason;
                return Ok(report);
            }
            PolicyDecision::Managed { reason } => {
                report.outcome = "would_manage".into();
                report.reason = format!("{reason}{learning_suffix}");
                false
            }
            PolicyDecision::Autonomous => {
                report.outcome = "would_autonomous".into();
                report.reason = "policy mode autonomous".into();
                true
            }
        };

        if let RuleAction::AgentRun {
            goal, notify_title, ..
        } = &rule.action
        {
            if !run_agent {
                let vars = template_vars(trigger, &rule.name);
                let rendered_goal = render_template(goal, &vars);
                report.title = Some(match notify_title {
                    Some(template) => render_template(template, &vars),
                    None => title_from_goal(&rendered_goal),
                });
                report.goal = Some(rendered_goal);
                report.reason.push_str(" (agent not run)");
                return Ok(report);
            }
        }

        match self
            .draft(rule, trigger, &evidence, mental_model.as_ref(), &context)
            .await
        {
            Ok(draft) => match build_delivery(rule, trigger, &draft.title, &draft.body, now) {
                Ok(deliver) => {
                    if wants_autonomous && !self.may_run_autonomously(&deliver) {
                        report.outcome = "would_manage".into();
                        report
                            .reason
                            .push_str(&format!("; {} delivery requires approval", deliver.kind()));
                    }
                    if wants_autonomous {
                        let gated = draft
                            .proposals
                            .iter()
                            .filter(|proposal| !self.may_run_autonomously(proposal))
                            .count();
                        if gated > 0 {
                            report.outcome = "would_manage".into();
                            report
                                .reason
                                .push_str(&format!("; {gated} proposal(s) require approval"));
                        }
                    }
                    let queued_proposals = draft.proposals.len();
                    report.title = Some(draft.title);
                    report.body = Some(draft.body);
                    report.deliver = Some(deliver);
                    report.proposals = draft.proposals;
                    if queued_proposals > 0
                        && report.outcome == "would_manage"
                        && !report.reason.contains("proposal(s)")
                    {
                        report.reason.push_str(&format!(
                            "; {queued_proposals} proposal(s) queued for approval"
                        ));
                    }
                }
                Err(e) => {
                    report.outcome = "failed".into();
                    report.reason = format!("preparing delivery failed: {e}");
                }
            },
            Err(e) => {
                report.outcome = "failed".into();
                report.reason = format!("drafting failed: {e}");
            }
        }
        Ok(report)
    }

    async fn evaluate_rule(
        &self,
        rule: &Rule,
        trigger: &Trigger,
        now: DateTime<Utc>,
    ) -> Result<DecisionRecord, AgencyError> {
        let decision_id = Uuid::new_v4().to_string();
        let last_fired = self.ledger.rule_last_fired(&rule.name).await?;
        let adjustment = self.learning_adjustment(rule).await?;
        let cooldown = adjustment.cooldown;
        if policy::in_cooldown(last_fired, now, cooldown) {
            return Ok(decision_record(
                decision_id,
                rule,
                trigger,
                now,
                0.0,
                DecisionOutcome::SkippedCooldown,
                Vec::new(),
                Vec::new(),
            ));
        }

        let (evidence, mental_model) = match self.gather_evidence(rule, trigger, now).await {
            Ok(gathered) => gathered,
            Err(e) => {
                let outcome = DecisionOutcome::Failed {
                    reason: format!("evidence gathering failed: {e}"),
                };
                return Ok(decision_record(
                    decision_id,
                    rule,
                    trigger,
                    now,
                    0.0,
                    outcome,
                    Vec::new(),
                    Vec::new(),
                ));
            }
        };

        let context = gather_context(
            &self.ledger,
            &rule.context,
            trigger,
            &rule.name,
            now,
            self.context_provider.as_ref(),
        )
        .await;
        let score = scoring::score(trigger, now, evidence.len(), mental_model.is_some());
        let local_time = self.clock.local_time();
        let policy_rule = effective_rule(rule, &adjustment);
        let policy_decision =
            policy::decide(&policy_rule, &score, local_time, last_fired, now, cooldown);
        let learning_suffix = learning_suffix(adjustment.note.as_deref());

        let outcome = match policy_decision {
            PolicyDecision::SkipCooldown => DecisionOutcome::SkippedCooldown,
            PolicyDecision::Prohibited { reason } => DecisionOutcome::Ignored { reason },
            decision => {
                let (wants_autonomous, reason) = match decision {
                    PolicyDecision::Managed { reason } => {
                        (false, format!("{reason}{learning_suffix}"))
                    }
                    PolicyDecision::Autonomous => (true, "policy mode autonomous".to_string()),
                    PolicyDecision::SkipCooldown | PolicyDecision::Prohibited { .. } => {
                        unreachable!("handled above")
                    }
                };
                match self
                    .draft(rule, trigger, &evidence, mental_model.as_ref(), &context)
                    .await
                {
                    Ok(draft) => {
                        match build_delivery(rule, trigger, &draft.title, &draft.body, now) {
                            Ok(deliver) => {
                                if wants_autonomous {
                                    self.run_autonomous_draft(
                                        &decision_id,
                                        rule,
                                        trigger,
                                        &draft,
                                        deliver,
                                        &evidence,
                                        now,
                                        reason,
                                    )
                                    .await?
                                } else {
                                    self.run_managed_draft(
                                        &decision_id,
                                        rule,
                                        trigger,
                                        &draft,
                                        deliver,
                                        &evidence,
                                        now,
                                        reason,
                                    )
                                    .await?
                                }
                            }
                            Err(e) => DecisionOutcome::Failed {
                                reason: format!("preparing delivery failed: {e}"),
                            },
                        }
                    }
                    Err(e) => DecisionOutcome::Failed {
                        reason: format!("drafting failed: {e}"),
                    },
                }
            }
        };

        Ok(decision_record(
            decision_id,
            rule,
            trigger,
            now,
            score.total,
            outcome,
            evidence,
            context,
        ))
    }

    async fn gather_evidence(
        &self,
        rule: &Rule,
        trigger: &Trigger,
        now: DateTime<Utc>,
    ) -> Result<(Vec<Evidence>, Option<MentalModel>), AgencyError> {
        let Some(evidence_cfg) = &rule.evidence else {
            return Ok((Vec::new(), None));
        };
        let vars = template_vars(trigger, &rule.name);
        let mut evidence = Vec::new();
        if evidence_cfg.recall_query.is_some() || !evidence_cfg.recall_tags.is_empty() {
            let query_text = match &evidence_cfg.recall_query {
                Some(template) => render_template(template, &vars),
                None => trigger.summary(),
            };
            let budget = evidence_cfg
                .budget
                .as_deref()
                .and_then(mimir_memory::hindsight::parse_budget)
                .unwrap_or(Budget::Low);
            let mut recall = RecallQuery::new(query_text)
                .with_tags(evidence_cfg.recall_tags.clone())
                .with_max_tokens(evidence_cfg.max_tokens.unwrap_or(1000))
                .with_budget(budget);
            recall.query_timestamp = Some(now);
            evidence = self.memory.recall(recall).await?;
        }
        let mental_model = match &evidence_cfg.mental_model {
            Some(id) => self.memory.mental_model(id).await?,
            None => None,
        };
        Ok((evidence, mental_model))
    }

    async fn draft(
        &self,
        rule: &Rule,
        trigger: &Trigger,
        evidence: &[Evidence],
        mental_model: Option<&MentalModel>,
        context: &[ContextBlock],
    ) -> Result<Draft, AgencyError> {
        let vars = template_vars(trigger, &rule.name);
        match &rule.action {
            RuleAction::AgentRun {
                goal,
                tools,
                max_turns,
                max_seconds,
                notify_title,
            } => {
                let rendered_goal = render_template(goal, &vars);
                let title = match notify_title {
                    Some(template) => render_template(template, &vars),
                    None => title_from_goal(&rendered_goal),
                };
                let request = AgentRunRequest {
                    rule_name: rule.name.clone(),
                    goal: rendered_goal,
                    trigger: trigger.clone(),
                    evidence: evidence.to_vec(),
                    mental_model: mental_model.cloned(),
                    context: context.to_vec(),
                    tools: tools.clone(),
                    max_turns: *max_turns,
                    max_seconds: *max_seconds,
                };
                let output = self.agent.run(request).await?;
                let body = output.text.trim().to_string();
                if body.is_empty() {
                    return Err(AgencyError::Agent("agent returned an empty answer".into()));
                }
                Ok(Draft {
                    title,
                    body,
                    proposals: output.proposals,
                })
            }
            RuleAction::Notify { title, body } => Ok(Draft {
                title: render_template(title, &vars),
                body: render_template(body, &vars),
                proposals: Vec::new(),
            }),
        }
    }

    /// Finish an `autonomous` rule's draft: safe proposals and safe deliveries
    /// run immediately through the outbox; consequential ones (unless
    /// autonomous side effects are enabled) are queued for approval.
    #[allow(clippy::too_many_arguments)]
    async fn run_autonomous_draft(
        &self,
        decision_id: &str,
        rule: &Rule,
        trigger: &Trigger,
        draft: &Draft,
        deliver: DeliverAction,
        evidence: &[Evidence],
        now: DateTime<Utc>,
        reason: String,
    ) -> Result<DecisionOutcome, AgencyError> {
        self.ledger.touch_rule_fired(&rule.name, now).await?;
        let mut queued_proposals = 0usize;
        for proposal in &draft.proposals {
            if self.may_run_autonomously(proposal) {
                let entry = self
                    .queue_outbox(
                        None,
                        &rule.name,
                        &trigger.id,
                        &draft.title,
                        &draft.body,
                        proposal,
                        now,
                    )
                    .await?;
                if let OutboxAttempt::Failed {
                    error,
                    retry_scheduled_for,
                } = self.attempt_outbox(&entry, now).await?
                {
                    return Ok(DecisionOutcome::Failed {
                        reason: format!(
                            "proposal ({}) failed: {}",
                            proposal.kind(),
                            outbox_failure_reason(&error, retry_scheduled_for)
                        ),
                    });
                }
            } else {
                let (title, body) = proposal_approval_copy(proposal, &rule.name);
                self.queue_suggestion(
                    decision_id,
                    rule,
                    trigger,
                    title,
                    body,
                    proposal.clone(),
                    evidence,
                    now,
                )
                .await?;
                queued_proposals += 1;
            }
        }
        let proposal_suffix = if queued_proposals > 0 {
            format!("; {queued_proposals} proposal(s) queued for approval")
        } else {
            String::new()
        };
        if !self.may_run_autonomously(&deliver) {
            let approval = self
                .queue_suggestion(
                    decision_id,
                    rule,
                    trigger,
                    draft.title.clone(),
                    draft.body.clone(),
                    deliver.clone(),
                    evidence,
                    now,
                )
                .await?;
            return Ok(DecisionOutcome::Suggested {
                approval_id: approval.id,
                reason: format!(
                    "{reason}; {} delivery requires approval{proposal_suffix}",
                    deliver.kind()
                ),
            });
        }
        let kind = deliver.kind();
        let entry = self
            .queue_outbox(
                None,
                &rule.name,
                &trigger.id,
                &draft.title,
                &draft.body,
                &deliver,
                now,
            )
            .await?;
        // The cooldown already started when the draft was accepted, so a
        // failed attempt's outbox retry does not race a duplicate trigger.
        match self.attempt_outbox(&entry, now).await? {
            OutboxAttempt::Delivered => {
                let doc = delivered_feedback_doc(
                    &rule.name,
                    &trigger.id,
                    kind,
                    &draft.title,
                    &draft.body,
                    now,
                );
                if let Err(e) = self.memory.retain(doc).await {
                    warn!(error = %e, "failed to retain delivery feedback");
                }
                Ok(DecisionOutcome::Notified {
                    title: draft.title.clone(),
                })
            }
            OutboxAttempt::Failed {
                error,
                retry_scheduled_for,
            } => Ok(DecisionOutcome::Failed {
                reason: outbox_failure_reason(&error, retry_scheduled_for),
            }),
        }
    }

    /// Queue a `managed` rule's draft and every proposal it produced as inbox
    /// approvals.
    #[allow(clippy::too_many_arguments)]
    async fn run_managed_draft(
        &self,
        decision_id: &str,
        rule: &Rule,
        trigger: &Trigger,
        draft: &Draft,
        deliver: DeliverAction,
        evidence: &[Evidence],
        now: DateTime<Utc>,
        reason: String,
    ) -> Result<DecisionOutcome, AgencyError> {
        let approval = self
            .queue_suggestion(
                decision_id,
                rule,
                trigger,
                draft.title.clone(),
                draft.body.clone(),
                deliver,
                evidence,
                now,
            )
            .await?;
        let mut queued = 0usize;
        for proposal in &draft.proposals {
            let (title, body) = proposal_approval_copy(proposal, &rule.name);
            self.queue_suggestion(
                decision_id,
                rule,
                trigger,
                title,
                body,
                proposal.clone(),
                evidence,
                now,
            )
            .await?;
            queued += 1;
        }
        self.ledger.touch_rule_fired(&rule.name, now).await?;
        let reason = if queued > 0 {
            format!("{reason}; {queued} proposal(s) queued for approval")
        } else {
            reason
        };
        Ok(DecisionOutcome::Suggested {
            approval_id: approval.id,
            reason,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn queue_suggestion(
        &self,
        decision_id: &str,
        rule: &Rule,
        trigger: &Trigger,
        title: String,
        body: String,
        deliver: DeliverAction,
        evidence: &[Evidence],
        now: DateTime<Utc>,
    ) -> Result<Approval, AgencyError> {
        let approval = Approval {
            id: Uuid::new_v4().to_string(),
            decision_id: decision_id.to_string(),
            rule_name: rule.name.clone(),
            trigger_id: trigger.id.clone(),
            title: title.clone(),
            body: body.clone(),
            status: ApprovalStatus::Pending,
            deliver,
            evidence: evidence.to_vec(),
            created_at: now,
            decided_at: None,
        };
        self.ledger.create_approval(&approval).await?;
        Ok(approval)
    }

    /// The user's pending inbox.
    pub async fn pending_approvals(&self) -> Result<Vec<Approval>, AgencyError> {
        self.ledger.pending_approvals().await
    }

    /// Persist a delivery attempt in the outbox before calling the transport.
    #[allow(clippy::too_many_arguments)]
    async fn queue_outbox(
        &self,
        approval_id: Option<&str>,
        rule_name: &str,
        trigger_id: &str,
        title: &str,
        body: &str,
        deliver: &DeliverAction,
        now: DateTime<Utc>,
    ) -> Result<OutboxEntry, AgencyError> {
        let entry = OutboxEntry::new(
            approval_id,
            rule_name,
            trigger_id,
            title,
            body,
            deliver,
            now,
        );
        self.ledger.create_outbox_entry(&entry).await?;
        Ok(entry)
    }

    /// Attempt one outbox delivery, recording success or scheduling a retry
    /// with exponential backoff (or giving up after `OUTBOX_MAX_ATTEMPTS`).
    async fn attempt_outbox(
        &self,
        entry: &OutboxEntry,
        now: DateTime<Utc>,
    ) -> Result<OutboxAttempt, AgencyError> {
        match self.deliverer.deliver(&entry.deliver).await {
            Ok(()) => {
                self.ledger.mark_outbox_delivered(&entry.id, now).await?;
                Ok(OutboxAttempt::Delivered)
            }
            Err(e) => {
                let error = truncate_error(&e.to_string());
                let attempts = entry.attempts.saturating_add(1);
                if attempts >= OUTBOX_MAX_ATTEMPTS {
                    self.ledger
                        .mark_outbox_failed(&entry.id, attempts, &error, now)
                        .await?;
                    Ok(OutboxAttempt::Failed {
                        error,
                        retry_scheduled_for: None,
                    })
                } else {
                    let next = now + backoff(attempts);
                    self.ledger
                        .schedule_outbox_retry(&entry.id, attempts, next, &error, now)
                        .await?;
                    Ok(OutboxAttempt::Failed {
                        error,
                        retry_scheduled_for: Some(next),
                    })
                }
            }
        }
    }

    /// Retry a failed approval's delivery immediately, bypassing the outbox
    /// backoff. On success the approval becomes `executed` and acceptance
    /// feedback is retained.
    pub async fn retry_approval(&self, approval_id: &str) -> Result<Approval, AgencyError> {
        let _claim = self.claim_approval(approval_id)?;
        let Some(mut approval) = self.ledger.approval(approval_id).await? else {
            return Err(AgencyError::NotFound(format!("approval `{approval_id}`")));
        };
        if approval.status != ApprovalStatus::Failed {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` is {} (only failed deliveries can be retried)",
                approval.status.as_str()
            )));
        }
        let now = self.clock.now();
        let entry = match self.ledger.outbox_by_approval(approval_id).await? {
            Some(entry) => {
                if entry.status != OutboxStatus::Pending {
                    self.ledger.reopen_outbox(&entry.id, now).await?;
                }
                entry
            }
            None => {
                self.queue_outbox(
                    Some(approval_id),
                    &approval.rule_name,
                    &approval.trigger_id,
                    &approval.title,
                    &approval.body,
                    &approval.deliver,
                    now,
                )
                .await?
            }
        };
        match self.attempt_outbox(&entry, now).await? {
            OutboxAttempt::Delivered => {}
            OutboxAttempt::Failed { error, .. } => {
                return Err(AgencyError::Delivery(strip_delivery_prefix(&error)));
            }
        }
        if !self
            .ledger
            .transition_approval(
                approval_id,
                ApprovalStatus::Failed,
                ApprovalStatus::Executed,
                Some(now),
            )
            .await?
        {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` changed state while being retried"
            )));
        }
        self.retain_approval_feedback(&approval, true, now).await;
        approval.status = ApprovalStatus::Executed;
        approval.decided_at = Some(now);
        Ok(approval)
    }

    /// Run the due outbox retries (called from the daemon scheduler tick).
    pub async fn retry_due_outbox(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<OutboxReport, AgencyError> {
        let due = self.ledger.due_outbox(now, limit).await?;
        let mut report = OutboxReport::default();
        for entry in due {
            // Approval-linked retries share the in-flight claim with manual
            // approve/reject/retry so a delivery is never attempted twice.
            let _claim = match &entry.approval_id {
                Some(approval_id) => match self.claim_approval(approval_id) {
                    Ok(claim) => Some(claim),
                    Err(_) => continue,
                },
                None => None,
            };
            report.attempted += 1;
            match self.attempt_outbox(&entry, now).await? {
                OutboxAttempt::Delivered => {
                    report.delivered += 1;
                    let mut approval_completed = false;
                    if let Some(approval_id) = &entry.approval_id {
                        if let Some(mut approval) = self.ledger.approval(approval_id).await? {
                            // Normally `failed`; a crash between queueing the
                            // outbox row and marking the approval failed leaves
                            // it `pending` even though the user approved it.
                            let from = match approval.status {
                                ApprovalStatus::Failed => Some(ApprovalStatus::Failed),
                                ApprovalStatus::Pending => Some(ApprovalStatus::Pending),
                                _ => None,
                            };
                            let transitioned = match from {
                                Some(from) => {
                                    self.ledger
                                        .transition_approval(
                                            approval_id,
                                            from,
                                            ApprovalStatus::Executed,
                                            Some(now),
                                        )
                                        .await?
                                }
                                None => false,
                            };
                            if transitioned {
                                self.retain_approval_feedback(&approval, true, now).await;
                                approval.status = ApprovalStatus::Executed;
                                approval.decided_at = Some(now);
                                approval_completed = true;
                            }
                        }
                    }
                    if !approval_completed && entry.approval_id.is_none() {
                        let doc = delivered_feedback_doc(
                            &entry.rule_name,
                            &entry.trigger_id,
                            entry.deliver.kind(),
                            &entry.title,
                            &entry.body,
                            now,
                        );
                        if let Err(e) = self.memory.retain(doc).await {
                            warn!(error = %e, "failed to retain delivery feedback");
                        }
                    }
                    info!(
                        outbox_id = %entry.id,
                        rule = %entry.rule_name,
                        approval_id = ?entry.approval_id,
                        "outbox delivery succeeded on retry"
                    );
                }
                OutboxAttempt::Failed {
                    error,
                    retry_scheduled_for,
                } => {
                    report.failed += 1;
                    warn!(
                        outbox_id = %entry.id,
                        rule = %entry.rule_name,
                        error = %error,
                        retry_at = ?retry_scheduled_for,
                        "outbox delivery retry failed"
                    );
                }
            }
        }
        Ok(report)
    }

    /// Claim an approval for a decision, so a concurrent approve/reject cannot
    /// act on the same pending suggestion twice.
    fn claim_approval(&self, approval_id: &str) -> Result<ApprovalClaim<'_>, AgencyError> {
        let mut in_flight = self
            .approvals_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !in_flight.insert(approval_id.to_string()) {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` is already being decided"
            )));
        }
        Ok(ApprovalClaim {
            engine: self,
            id: approval_id.to_string(),
        })
    }

    /// Approve a pending suggestion: deliver it, record the decision, and
    /// retain the acceptance as feedback.
    pub async fn approve(&self, approval_id: &str) -> Result<Approval, AgencyError> {
        let _claim = self.claim_approval(approval_id)?;
        let Some(mut approval) = self.ledger.approval(approval_id).await? else {
            return Err(AgencyError::NotFound(format!("approval `{approval_id}`")));
        };
        if approval.status != ApprovalStatus::Pending {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` is {} (not pending)",
                approval.status.as_str()
            )));
        }
        let now = self.clock.now();
        let entry = self
            .queue_outbox(
                Some(approval_id),
                &approval.rule_name,
                &approval.trigger_id,
                &approval.title,
                &approval.body,
                &approval.deliver,
                now,
            )
            .await?;
        if let OutboxAttempt::Failed {
            error,
            retry_scheduled_for,
        } = self.attempt_outbox(&entry, now).await?
        {
            let _ = self
                .ledger
                .transition_approval(
                    approval_id,
                    ApprovalStatus::Pending,
                    ApprovalStatus::Failed,
                    Some(now),
                )
                .await;
            let detail = match retry_scheduled_for {
                Some(next) => format!("{error}; retry scheduled for {}", next.to_rfc3339()),
                None => error,
            };
            return Err(AgencyError::Delivery(strip_delivery_prefix(&detail)));
        }
        if !self
            .ledger
            .transition_approval(
                approval_id,
                ApprovalStatus::Pending,
                ApprovalStatus::Executed,
                Some(now),
            )
            .await?
        {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` was decided while being approved"
            )));
        }
        self.retain_approval_feedback(&approval, true, now).await;
        approval.status = ApprovalStatus::Executed;
        approval.decided_at = Some(now);
        Ok(approval)
    }

    /// Retain an approval decision as a preference-feedback document, except
    /// for memory-curation actions (bookkeeping, not a suggestion to learn
    /// from).
    async fn retain_approval_feedback(
        &self,
        approval: &Approval,
        accepted: bool,
        now: DateTime<Utc>,
    ) {
        if !approval.deliver.retains_feedback_document() {
            return;
        }
        let doc = approval_feedback_doc(approval, accepted, now);
        if let Err(e) = self.memory.retain(doc).await {
            warn!(error = %e, accepted, "failed to retain approval feedback");
        }
    }

    /// Reject a pending suggestion and retain the rejection as feedback.
    pub async fn reject(&self, approval_id: &str) -> Result<Approval, AgencyError> {
        let _claim = self.claim_approval(approval_id)?;
        let Some(mut approval) = self.ledger.approval(approval_id).await? else {
            return Err(AgencyError::NotFound(format!("approval `{approval_id}`")));
        };
        if approval.status != ApprovalStatus::Pending {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` is {} (not pending)",
                approval.status.as_str()
            )));
        }
        let now = self.clock.now();
        if !self
            .ledger
            .transition_approval(
                approval_id,
                ApprovalStatus::Pending,
                ApprovalStatus::Rejected,
                Some(now),
            )
            .await?
        {
            return Err(AgencyError::InvalidState(format!(
                "approval `{approval_id}` was decided while being rejected"
            )));
        }
        self.retain_approval_feedback(&approval, false, now).await;
        approval.status = ApprovalStatus::Rejected;
        approval.decided_at = Some(now);
        Ok(approval)
    }
}

/// RAII claim on an approval id; released when the decision finishes (or
/// fails) so a later attempt can retry.
struct ApprovalClaim<'a> {
    engine: &'a AgencyEngine,
    id: String,
}

impl Drop for ApprovalClaim<'_> {
    fn drop(&mut self) {
        self.engine
            .approvals_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// Build the concrete delivery for a rule's draft.
/// A completed draft: the title, body, and any typed proposals the agent
/// produced during its run.
struct Draft {
    title: String,
    body: String,
    proposals: Vec<DeliverAction>,
}

/// Human-readable approval copy for a queued proposal.
fn proposal_approval_copy(proposal: &DeliverAction, rule_name: &str) -> (String, String) {
    match proposal {
        DeliverAction::CreateReminder {
            title,
            due_at,
            notes,
            source_document,
            ..
        } => {
            let mut body = format!("Reminder due {}.", due_at.to_rfc3339());
            if let Some(notes) = notes {
                body.push_str(&format!("\n{notes}"));
            }
            if let Some(document) = source_document {
                body.push_str(&format!("\nFrom memory document {document}."));
            }
            body.push_str(&format!("\nProposed by the \"{rule_name}\" rule."));
            (format!("Create reminder: {title}"), body)
        }
        DeliverAction::CalendarEvent {
            title,
            starts_at,
            ends_at,
            description,
            location,
        } => {
            let mut body = format!(
                "Event from {} to {}.",
                starts_at.to_rfc3339(),
                ends_at.to_rfc3339()
            );
            if let Some(location) = location {
                body.push_str(&format!("\nLocation: {location}"));
            }
            let description = description.trim();
            if !description.is_empty() {
                body.push_str(&format!("\n{description}"));
            }
            body.push_str(&format!("\nProposed by the \"{rule_name}\" rule."));
            (format!("Create calendar event: {title}"), body)
        }
        other => (
            format!("Proposed {} action from \"{rule_name}\"", other.kind()),
            format!(
                "The \"{rule_name}\" rule proposed a {} action that needs your approval.",
                other.kind()
            ),
        ),
    }
}

/// Failure reason for an outbox attempt, noting whether a retry is scheduled.
fn outbox_failure_reason(error: &str, retry_scheduled_for: Option<DateTime<Utc>>) -> String {
    match retry_scheduled_for {
        Some(next) => format!("{error}; retry scheduled for {}", next.to_rfc3339()),
        None => format!("{error}; gave up after {OUTBOX_MAX_ATTEMPTS} attempts"),
    }
}

/// Apply the learning adjustment to a copy of the rule (never mutates the
/// loaded rule): a rejection streak downgrades `autonomous` to `managed` for
/// this evaluation.
fn effective_rule(rule: &Rule, adjustment: &Adjustment) -> Rule {
    let mut effective = rule.clone();
    if adjustment.downgrade_autonomous {
        effective.policy.mode = PolicyMode::Managed;
    }
    effective
}

/// `; note` appended to a `managed` reason when learning adjusted policy.
fn learning_suffix(note: Option<&str>) -> String {
    note.map(|note| format!("; {note}")).unwrap_or_default()
}

/// Avoid a doubled `delivery failed:` prefix when re-wrapping an outbox error.
fn strip_delivery_prefix(message: &str) -> String {
    message
        .strip_prefix("delivery failed: ")
        .unwrap_or(message)
        .to_string()
}

fn build_delivery(
    rule: &Rule,
    trigger: &Trigger,
    title: &str,
    body: &str,
    now: DateTime<Utc>,
) -> Result<DeliverAction, AgencyError> {
    let mut vars = template_vars(trigger, &rule.name);
    vars.insert("draft_title", title.to_string());
    vars.insert("draft_body", body.to_string());
    match &rule.deliver {
        RuleDeliver::Notify => Ok(DeliverAction::Notify {
            title: title.to_string(),
            body: body.to_string(),
        }),
        RuleDeliver::EmailDraft { to } => Ok(DeliverAction::EmailDraft {
            to: to.clone(),
            subject: title.to_string(),
            body: body.to_string(),
        }),
        RuleDeliver::HomeAssistant { service, data } => {
            let rendered = data
                .as_ref()
                .map(|data| render_value_templates(data, &vars))
                .unwrap_or_else(|| serde_json::json!({}));
            Ok(DeliverAction::HomeAssistant {
                service: service.clone(),
                data: rendered,
            })
        }
        RuleDeliver::CalendarEvent {
            title: title_tpl,
            start,
            offset,
            duration,
            description,
            location,
        } => {
            let starts_at = if let Some(template) = start {
                let rendered = render_template(template, &vars);
                DateTime::parse_from_rfc3339(rendered.trim())
                    .map_err(|e| {
                        AgencyError::Rule(format!(
                            "deliver.start `{rendered}` is not an RFC 3339 time: {e}"
                        ))
                    })?
                    .with_timezone(&Utc)
            } else {
                let base = trigger.anchor().unwrap_or(now);
                match offset {
                    Some(raw) => {
                        let shift = parse_offset_duration(raw)
                            .map_err(|e| AgencyError::Rule(format!("deliver.offset: {e}")))?;
                        base.checked_add_signed(shift).ok_or_else(|| {
                            AgencyError::Rule("deliver.offset overflows the calendar".into())
                        })?
                    }
                    None => base,
                }
            };
            let duration = match duration {
                Some(raw) => {
                    let parsed = parse_duration(raw)
                        .map_err(|e| AgencyError::Rule(format!("deliver.duration: {e}")))?;
                    chrono::Duration::from_std(parsed)
                        .map_err(|e| AgencyError::Rule(format!("deliver.duration: {e}")))?
                }
                None => chrono::Duration::minutes(30),
            };
            let ends_at = starts_at.checked_add_signed(duration).ok_or_else(|| {
                AgencyError::Rule("deliver.start + duration overflows the calendar".into())
            })?;
            let title = title_tpl
                .as_deref()
                .map(|template| render_template(template, &vars))
                .unwrap_or_else(|| title.to_string());
            let description = description
                .as_deref()
                .map(|template| render_template(template, &vars))
                .unwrap_or_else(|| body.to_string());
            let location = location
                .as_deref()
                .map(|template| render_template(template, &vars))
                .map(|rendered| rendered.trim().to_string())
                .filter(|rendered| !rendered.is_empty());
            Ok(DeliverAction::CalendarEvent {
                title,
                starts_at,
                ends_at,
                description,
                location,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decision_record(
    id: String,
    rule: &Rule,
    trigger: &Trigger,
    now: DateTime<Utc>,
    score: f64,
    outcome: DecisionOutcome,
    evidence: Vec<Evidence>,
    context: Vec<ContextBlock>,
) -> DecisionRecord {
    DecisionRecord {
        id,
        trigger_id: trigger.id.clone(),
        rule_name: rule.name.clone(),
        rule_version: rule.version,
        score,
        outcome: outcome.kind().to_string(),
        reason: outcome.reason(),
        evidence,
        context,
        created_at: now,
    }
}

fn title_from_goal(goal: &str) -> String {
    let first_line = goal.lines().next().unwrap_or(goal).trim();
    let truncated: String = first_line.chars().take(80).collect();
    if first_line.chars().count() > 80 {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// Compute the deterministic score for a trigger with no evidence (exposed
/// for callers that want to preview).
pub fn preview_score(trigger: &Trigger, now: DateTime<Utc>) -> Score {
    scoring::score(trigger, now, 0, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::AgentRunner;
    use crate::actions::{
        AgentRunOutput, Deliverer, NotifyOnly, RecordingDeliverer, RecordingNotifier,
    };
    use crate::clock::FixedClock;
    use crate::event::CalendarEvent;
    use crate::ledger::Ledger;
    use crate::rule::RuleSet;
    use crate::trigger::{EventUpcoming, TriggerKind, TriggerPayload};
    use async_trait::async_trait;
    use mimir_memory::FakeMemory;
    use mimir_memory::RetainDoc;
    use std::sync::Mutex;

    struct FakeAgent {
        answer: String,
        requests: Mutex<Vec<AgentRunRequest>>,
        fail: bool,
        proposals: Vec<DeliverAction>,
    }

    impl FakeAgent {
        fn new(answer: &str) -> Self {
            Self {
                answer: answer.to_string(),
                requests: Mutex::new(Vec::new()),
                fail: false,
                proposals: Vec::new(),
            }
        }

        fn failing() -> Self {
            Self {
                answer: String::new(),
                requests: Mutex::new(Vec::new()),
                fail: true,
                proposals: Vec::new(),
            }
        }

        fn with_proposals(mut self, proposals: Vec<DeliverAction>) -> Self {
            self.proposals = proposals;
            self
        }

        fn requests(&self) -> Vec<AgentRunRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AgentRunner for FakeAgent {
        async fn run(&self, request: AgentRunRequest) -> Result<AgentRunOutput, AgencyError> {
            self.requests.lock().unwrap().push(request);
            if self.fail {
                return Err(AgencyError::Agent("boom".into()));
            }
            Ok(AgentRunOutput {
                text: self.answer.clone(),
                tool_calls: 2,
                proposals: self.proposals.clone(),
            })
        }
    }

    const FLIGHT_RULE: &str = r#"
name = "flight.prep"
version = 3
cooldown = "12h"

[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"

[evidence]
recall_query = "What do I know about {{title}} and travel preferences?"
recall_tags = ["dom:travel"]
mental_model = "preferences"

[policy]
mode = "suggest"

[action]
type = "agent_run"
goal = "Prepare a brief for {{title}} on {{date}} at {{time}} from {{location}}."
tools = ["memory_recall", "get_weather"]
notify_title = "Upcoming flight: {{title}}"
"#;

    const AUTO_RULE: &str = r#"
name = "flight.auto"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "notify"
[action]
type = "notify"
title = "Flight soon: {{title}}"
body = "Starts {{time}} from {{location}}."
"#;

    const HA_RULE: &str = r#"
name = "flight.ha"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight soon"
body = "Leaving for {{location}}"
[deliver]
type = "home_assistant"
service = "notify.phone"
data = { message = "{{draft_body}}", title = "{{draft_title}}", event = "{{title}}" }
"#;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn flight_trigger(hours_from_now: i64) -> Trigger {
        Trigger::new(
            TriggerKind::Connector,
            format!("event.upcoming:calendar:default:uid-1:{hours_from_now}"),
            now(),
            vec![
                "src:calendar".into(),
                "dom:travel".into(),
                "kind:flight".into(),
            ],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "calendar:default:uid-1".into(),
                title: "Flight NZ123".into(),
                starts_at: now() + chrono::Duration::hours(hours_from_now),
                ends_at: None,
                location: Some("Auckland Airport".into()),
                event_kind: "flight".into(),
                attendees: vec!["Alice".into()],
                document_id: Some("mimir:calendar:default:uid-1".into()),
            }),
        )
    }

    struct Fixture {
        engine: AgencyEngine,
        memory: Arc<FakeMemory>,
        notifier: Arc<RecordingNotifier>,
        agent: Arc<FakeAgent>,
    }

    async fn fixture(rules: &[&str], agent: FakeAgent) -> Fixture {
        let memory = Arc::new(FakeMemory::new());
        memory
            .retain(
                RetainDoc::new("mimir:test:travel-prefs")
                    .tag("dom:travel")
                    .text("User prefers aisle seats on flights and arrives early at airports"),
            )
            .await
            .unwrap();
        memory.insert_mental_model(MentalModel {
            id: "preferences".into(),
            name: "Preferences".into(),
            content: Some("Prefers concise briefs.".into()),
            last_refreshed_at: None,
        });
        let ledger = Ledger::open_in_memory().await.unwrap();
        let parsed: Vec<Rule> = rules
            .iter()
            .map(|r| RuleSet::parse_rule(r).unwrap())
            .collect();
        let rule_set = RuleSet::new(parsed).unwrap();
        let notifier = Arc::new(RecordingNotifier::new());
        let deliverer = Arc::new(NotifyOnly(notifier.clone()));
        let agent = Arc::new(agent);
        let engine = AgencyEngine::new(
            memory.clone(),
            ledger,
            rule_set,
            agent.clone(),
            deliverer,
            Arc::new(FixedClock::utc(now())),
        );
        Fixture {
            engine,
            memory,
            notifier,
            agent,
        }
    }

    #[tokio::test]
    async fn suggest_rule_queues_an_approval_with_evidence_and_agent_brief() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let trigger = flight_trigger(5);
        assert!(fx.engine.submit_trigger(&trigger).await.unwrap());
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.outcome, "suggested");
        assert_eq!(record.rule_name, "flight.prep");
        assert_eq!(record.rule_version, 3);
        assert!(record.score > 0.5);
        assert_eq!(
            record.reason,
            format!(
                "policy mode managed (score {:.2}); approval {}",
                record.score,
                record.reason.split("approval ").nth(1).unwrap()
            )
        );
        assert!(!record.evidence.is_empty(), "evidence should be recorded");

        let pending = fx.engine.pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 1);
        let approval = &pending[0];
        assert_eq!(approval.title, "Upcoming flight: Flight NZ123");
        assert_eq!(approval.body, "Bring a raincoat.");

        let requests = fx.agent.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].goal.contains("Flight NZ123"));
        assert!(requests[0].goal.contains("Auckland Airport"));
        assert!(!requests[0].evidence.is_empty());
        assert_eq!(
            requests[0].mental_model.as_ref().map(|m| m.id.as_str()),
            Some("preferences")
        );
        assert_eq!(requests[0].tools, vec!["memory_recall", "get_weather"]);
        assert!(
            fx.notifier.sent().is_empty(),
            "suggestions are not delivered until approved"
        );
    }

    #[tokio::test]
    async fn approving_delivers_and_retains_acceptance_feedback() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        fx.engine.process_trigger(&trigger).await.unwrap();
        let approval = fx.engine.pending_approvals().await.unwrap().remove(0);

        let decided = fx.engine.approve(&approval.id).await.unwrap();
        assert_eq!(decided.status, ApprovalStatus::Executed);
        assert_eq!(
            fx.notifier.sent(),
            vec![(
                "Upcoming flight: Flight NZ123".to_string(),
                "Bring a raincoat.".to_string()
            )]
        );
        assert!(fx.engine.pending_approvals().await.unwrap().is_empty());

        let feedback_id = format!("mimir:feedback:{}", approval.id);
        let (tags, content) = fx.memory.document(&feedback_id).unwrap();
        assert!(tags.contains(&"outcome:accepted".to_string()));
        assert!(tags.contains(&"rule:flight-prep".to_string()));
        assert!(content[0].contains("approved"));
    }

    #[tokio::test]
    async fn concurrent_triggers_for_one_rule_fire_only_once() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let first = flight_trigger(5);
        let second = flight_trigger(6);
        let (a, b) = tokio::join!(
            fx.engine.process_trigger(&first),
            fx.engine.process_trigger(&second)
        );
        let mut outcomes: Vec<String> = a
            .unwrap()
            .into_iter()
            .chain(b.unwrap())
            .map(|record| record.outcome)
            .collect();
        outcomes.sort();
        assert_eq!(outcomes, vec!["skipped_cooldown", "suggested"]);
        assert_eq!(fx.engine.pending_approvals().await.unwrap().len(), 1);
        assert_eq!(fx.agent.requests().len(), 1);
    }

    #[tokio::test]
    async fn timer_trigger_fires_only_the_rule_it_names() {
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
        let other = TIMER_RULE.replace("timer.brief", "timer.other");
        let fx = fixture(&[TIMER_RULE, other.as_str()], FakeAgent::new("unused")).await;
        let slot = DateTime::parse_from_rfc3339("2026-12-21T08:00:00+00:00").unwrap();
        let trigger = Trigger::new(
            TriggerKind::Timer,
            "timer:timer.brief:slotslot",
            now(),
            vec![],
            TriggerPayload::Timer(crate::trigger::TimerFired {
                rule: "timer.brief".into(),
                schedule: "weekdays 08:00".into(),
                scheduled_for: slot,
            }),
        );
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(
            records.len(),
            1,
            "only the named timer rule matches: {records:?}"
        );
        assert_eq!(records[0].rule_name, "timer.brief");
        assert_eq!(records[0].outcome, "notified");
        assert!(
            (records[0].score - 0.5).abs() < 1e-9,
            "{}",
            records[0].score
        );
        assert_eq!(
            fx.notifier.sent(),
            vec![(
                "Brief for Monday 21 December 2026".to_string(),
                "Scheduled weekdays 08:00 at 08:00".to_string()
            )]
        );
    }

    async fn engine_with_deliverer(rules: &[&str], deliverer: Arc<dyn Deliverer>) -> AgencyEngine {
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let parsed: Vec<Rule> = rules
            .iter()
            .map(|rule| RuleSet::parse_rule(rule).unwrap())
            .collect();
        AgencyEngine::new(
            memory,
            ledger,
            RuleSet::new(parsed).unwrap(),
            Arc::new(FakeAgent::new("Draft body.")),
            deliverer,
            Arc::new(FixedClock::utc(now())),
        )
    }

    #[tokio::test]
    async fn email_draft_delivery_is_queued_on_the_approval() {
        const EMAIL_RULE: &str = r#"
name = "flight.email"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "suggest"
[action]
type = "agent_run"
goal = "Draft a note for {{title}}"
[deliver]
type = "email_draft"
to = "me@example.com"
"#;
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[EMAIL_RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        let approval = engine.pending_approvals().await.unwrap().remove(0);
        assert_eq!(
            approval.deliver,
            DeliverAction::EmailDraft {
                to: Some("me@example.com".into()),
                subject: "Draft a note for Flight NZ123".into(),
                body: "Draft body.".into(),
            }
        );
        assert!(
            deliverer.actions().is_empty(),
            "suggestion waits for approval"
        );
        engine.approve(&approval.id).await.unwrap();
        assert_eq!(deliverer.actions(), vec![approval.deliver.clone()]);
    }

    #[tokio::test]
    async fn home_assistant_delivery_renders_data_templates() {
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[HA_RULE], deliverer.clone())
            .await
            .with_autonomous_side_effects(true);
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified");
        assert_eq!(
            deliverer.actions(),
            vec![DeliverAction::HomeAssistant {
                service: "notify.phone".into(),
                data: serde_json::json!({
                    "message": "Leaving for Auckland Airport",
                    "title": "Flight soon",
                    "event": "Flight NZ123"
                }),
            }]
        );
    }

    #[tokio::test]
    async fn autonomous_consequential_delivery_requires_approval_by_default() {
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[HA_RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        assert!(
            records[0].reason.contains("requires approval"),
            "{}",
            records[0].reason
        );
        assert!(
            deliverer.actions().is_empty(),
            "Home Assistant must wait for approval"
        );
        let approval = engine.pending_approvals().await.unwrap().remove(0);
        engine.approve(&approval.id).await.unwrap();
        assert_eq!(deliverer.actions().len(), 1);
    }

    #[test]
    fn policy_modes_accept_new_names_and_legacy_aliases() {
        for (name, expected) in [
            ("autonomous", crate::rule::PolicyMode::Autonomous),
            ("notify", crate::rule::PolicyMode::Autonomous),
            ("managed", crate::rule::PolicyMode::Managed),
            ("suggest", crate::rule::PolicyMode::Managed),
            ("prohibited", crate::rule::PolicyMode::Prohibited),
            ("ignore", crate::rule::PolicyMode::Prohibited),
        ] {
            let rule = RuleSet::parse_rule(&FLIGHT_RULE.replace("suggest", name)).unwrap();
            assert_eq!(rule.policy.mode, expected, "mode `{name}`");
            assert_eq!(rule.policy.mode.as_str(), expected.as_str());
        }
    }

    #[tokio::test]
    async fn calendar_event_delivery_uses_offset_from_the_trigger_anchor() {
        const CAL_RULE: &str = r#"
name = "flight.reminder"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "suggest"
[action]
type = "agent_run"
goal = "Prepare check-in for {{title}}"
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-24h"
duration = "45m"
description = "Notes: {{draft_body}}"
"#;
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[CAL_RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        let flight_start = match &trigger.payload {
            TriggerPayload::EventUpcoming(event) => event.starts_at,
            other => panic!("expected event trigger, got {other:?}"),
        };
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        let approval = engine.pending_approvals().await.unwrap().remove(0);
        assert_eq!(
            approval.deliver,
            DeliverAction::CalendarEvent {
                title: "Check in: Flight NZ123".into(),
                starts_at: flight_start - chrono::Duration::hours(24),
                ends_at: flight_start - chrono::Duration::hours(24) + chrono::Duration::minutes(45),
                description: "Notes: Draft body.".into(),
                location: None,
            }
        );
    }

    #[tokio::test]
    async fn calendar_event_delivery_renders_the_location_template() {
        const RULE: &str = r#"
name = "flight.reminder"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "suggest"
[action]
type = "agent_run"
goal = "Prepare check-in for {{title}}"
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-24h"
duration = "45m"
description = "Notes: {{draft_body}}"
location = "{{title}} venue"
"#;
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        let approval = engine.pending_approvals().await.unwrap().remove(0);
        match &approval.deliver {
            DeliverAction::CalendarEvent { location, .. } => {
                assert_eq!(location.as_deref(), Some("Flight NZ123 venue"));
            }
            other => panic!("expected a calendar event approval, got {other:?}"),
        }
        let (title, body) = proposal_approval_copy(&approval.deliver, "flight.reminder");
        assert_eq!(title, "Create calendar event: Check in: Flight NZ123");
        assert!(body.contains("Location: Flight NZ123 venue"), "{body}");
    }

    #[tokio::test]
    async fn autonomous_calendar_events_run_without_approval_when_allowed_by_kind() {
        const RULE: &str = r#"
name = "auto.calendar"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight tomorrow"
body = "Check in"
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-24h"
duration = "45m"
"#;
        // Without the per-kind allowance the calendar write waits for approval.
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested", "{:?}", records[0]);
        assert!(
            deliverer
                .actions()
                .iter()
                .all(|action| action.kind() != "calendar_event"),
            "the calendar write must not run without approval"
        );

        // With `calendar_event` allowed by kind it delivers autonomously.
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[RULE], deliverer.clone())
            .await
            .with_autonomous_outcomes(["calendar_event"]);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified", "{:?}", records[0]);
        assert!(
            deliverer
                .actions()
                .iter()
                .any(|action| action.kind() == "calendar_event"),
            "{:?}",
            deliverer.actions()
        );
        assert!(engine.pending_approvals().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn other_consequential_outcomes_still_wait_for_approval() {
        let ha = DeliverAction::HomeAssistant {
            service: "notify.phone".into(),
            data: serde_json::json!({}),
        };
        let (engine, deliverer, _ledger) =
            engine_with_proposals(AUTO_AGENT_RULE, vec![ha.clone()]).await;
        let engine = engine.with_autonomous_outcomes(["calendar_event"]);
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified", "{:?}", records[0]);
        assert!(
            deliverer
                .actions()
                .iter()
                .all(|action| !matches!(action, DeliverAction::HomeAssistant { .. })),
            "only the allowed outcome kind may run without approval"
        );
        let pending = engine.pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].deliver, ha);
    }

    #[tokio::test]
    async fn invalid_delivery_template_fails_the_decision() {
        const BAD_RULE: &str = r#"
name = "flight.bad"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
[policy]
mode = "suggest"
[action]
type = "notify"
title = "Bad"
body = "Body"
[deliver]
type = "calendar_event"
start = "not-a-date"
"#;
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = engine_with_deliverer(&[BAD_RULE], deliverer.clone()).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "failed");
        assert!(
            records[0].reason.contains("preparing delivery failed"),
            "{}",
            records[0].reason
        );
        assert!(engine.pending_approvals().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn calendar_context_pack_reaches_the_agent_and_the_decision_audit() {
        let rule_toml = format!(
            "{FLIGHT_RULE}\n[[context]]\ntype = \"calendar_window\"\nbefore = \"2h\"\nafter = \"8h\"\n"
        );
        let fx = fixture(&[rule_toml.as_str()], FakeAgent::new("Bring a raincoat.")).await;
        let trigger = flight_trigger(5);
        let dentist = CalendarEvent {
            id: "calendar:default:dentist".into(),
            account: "default".into(),
            source: "calendar:default".into(),
            key: "dentist".into(),
            href: None,
            uid: Some("dentist".into()),
            title: "Dentist".into(),
            starts_at: now() + chrono::Duration::hours(4),
            ends_at: Some(now() + chrono::Duration::hours(5)),
            location: None,
            description: None,
            status: None,
            recurrence_rule: None,
            timezone: None,
            exdates: vec![],
            overrides: vec![],
            attendees: vec![],
            organizer: None,
            event_kind: crate::event::EventKind::Appointment,
            document_id: "mimir:calendar:default:dentist".into(),
        };
        fx.engine
            .ledger()
            .upsert_event(&dentist, now())
            .await
            .unwrap();

        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        let requests = fx.agent.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].context.len(), 1, "{:?}", requests[0].context);
        assert_eq!(requests[0].context[0].source, "calendar_window");
        assert!(requests[0].context[0].text.contains("Dentist"));

        assert_eq!(records[0].context, requests[0].context);
        let stored = fx.engine.ledger().decisions(10).await.unwrap();
        assert_eq!(stored[0].context, requests[0].context);
    }

    #[tokio::test]
    async fn dry_run_previews_without_side_effects() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let rule = RuleSet::parse_rule(FLIGHT_RULE).unwrap();
        let trigger = flight_trigger(5);

        let report = fx.engine.dry_run(&rule, &trigger, true).await.unwrap();
        assert!(report.matched);
        assert_eq!(report.outcome, "would_manage");
        assert!(report.score > 0.5, "{}", report.score);
        assert!(!report.evidence.is_empty());
        assert!(report.has_mental_model);
        assert_eq!(
            report.title.as_deref(),
            Some("Upcoming flight: Flight NZ123")
        );
        assert_eq!(report.body.as_deref(), Some("Bring a raincoat."));
        assert_eq!(
            report.deliver,
            Some(DeliverAction::Notify {
                title: "Upcoming flight: Flight NZ123".into(),
                body: "Bring a raincoat.".into(),
            })
        );

        // No ledger rows, no approvals, no notifications, no cooldown.
        assert!(fx.engine.pending_approvals().await.unwrap().is_empty());
        assert!(fx.engine.ledger().decisions(10).await.unwrap().is_empty());
        assert_eq!(
            fx.engine
                .ledger()
                .rule_last_fired("flight.prep")
                .await
                .unwrap(),
            None
        );
        assert!(fx.notifier.sent().is_empty());
        assert_eq!(
            fx.agent.requests().len(),
            1,
            "the agent ran for the preview"
        );

        // --no-agent skips the model and reports the rendered goal instead.
        let report = fx.engine.dry_run(&rule, &trigger, false).await.unwrap();
        assert_eq!(report.outcome, "would_manage");
        assert_eq!(fx.agent.requests().len(), 1);
        let goal = report.goal.as_deref().unwrap();
        assert!(goal.contains("Flight NZ123"), "{goal}");
        assert!(report.title.is_some());
        assert!(report.body.is_none());
        assert!(report.deliver.is_none());
        assert!(report.reason.contains("agent not run"), "{}", report.reason);

        // Non-matching and disabled rules are reported plainly.
        let mut other = flight_trigger(5);
        if let TriggerPayload::EventUpcoming(event) = &mut other.payload {
            event.event_kind = "appointment".into();
        }
        let report = fx.engine.dry_run(&rule, &other, true).await.unwrap();
        assert!(!report.matched);
        assert_eq!(report.outcome, "not_matched");
        let mut disabled = rule.clone();
        disabled.enabled = false;
        let report = fx.engine.dry_run(&disabled, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "disabled");

        // Once the rule has actually fired, a dry run reports the cooldown.
        fx.engine.submit_trigger(&trigger).await.unwrap();
        fx.engine.process_trigger(&trigger).await.unwrap();
        let report = fx.engine.dry_run(&rule, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "skipped_cooldown");
    }

    #[tokio::test]
    async fn concurrent_decisions_on_one_approval_deliver_once() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        fx.engine.process_trigger(&trigger).await.unwrap();
        let approval = fx.engine.pending_approvals().await.unwrap().remove(0);

        let (first, second) = tokio::join!(
            fx.engine.approve(&approval.id),
            fx.engine.approve(&approval.id)
        );
        let results = [first, second];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter_map(|r| r.as_ref().err())
                .all(|e| matches!(e, AgencyError::InvalidState(_))),
            "{results:?}"
        );
        assert_eq!(fx.notifier.sent().len(), 1);
        assert_eq!(
            fx.engine
                .ledger()
                .approval(&approval.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ApprovalStatus::Executed
        );
    }

    #[tokio::test]
    async fn rejecting_retains_rejection_feedback_and_delivers_nothing() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Bring a raincoat.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        fx.engine.process_trigger(&trigger).await.unwrap();
        let approval = fx.engine.pending_approvals().await.unwrap().remove(0);

        let decided = fx.engine.reject(&approval.id).await.unwrap();
        assert_eq!(decided.status, ApprovalStatus::Rejected);
        assert!(fx.notifier.sent().is_empty());
        let feedback_id = format!("mimir:feedback:{}", approval.id);
        let (tags, content) = fx.memory.document(&feedback_id).unwrap();
        assert!(tags.contains(&"outcome:rejected".to_string()));
        assert!(content[0].contains("rejected"));
        assert!(matches!(
            fx.engine.approve(&approval.id).await,
            Err(AgencyError::InvalidState(_))
        ));
        assert!(matches!(
            fx.engine.approve("does-not-exist").await,
            Err(AgencyError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn cooldown_skips_the_second_trigger() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Brief.")).await;
        let first = flight_trigger(5);
        let second = flight_trigger(4);
        fx.engine.submit_trigger(&first).await.unwrap();
        fx.engine.process_trigger(&first).await.unwrap();
        fx.engine.submit_trigger(&second).await.unwrap();
        let records = fx.engine.process_trigger(&second).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, "skipped_cooldown");
        assert_eq!(fx.agent.requests().len(), 1);
        assert_eq!(
            fx.engine
                .ledger()
                .rule_fire_count("flight.prep")
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn auto_notify_rule_delivers_and_retains_feedback() {
        let fx = fixture(&[AUTO_RULE], FakeAgent::new("unused")).await;
        let trigger = flight_trigger(3);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified");
        let sent = fx.notifier.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "Flight soon: Flight NZ123");
        assert!(sent[0].1.contains("Auckland Airport"));

        let feedback_id = format!("mimir:feedback:auto-{}", trigger.id);
        let (tags, _) = fx.memory.document(&feedback_id).unwrap();
        assert!(tags.contains(&"outcome:delivered".to_string()));
    }

    #[tokio::test]
    async fn agent_failure_is_recorded_as_a_failed_decision() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::failing()).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "failed");
        assert!(records[0].reason.contains("boom"));
        assert!(fx.engine.pending_approvals().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_matching_rule_produces_no_decisions() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("x")).await;
        let mut trigger = flight_trigger(5);
        trigger.payload = TriggerPayload::EventUpcoming(EventUpcoming {
            event_id: "calendar:default:uid-2".into(),
            title: "Dentist".into(),
            starts_at: now() + chrono::Duration::hours(5),
            ends_at: None,
            location: None,
            event_kind: "appointment".into(),
            attendees: vec![],
            document_id: None,
        });
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert!(records.is_empty());
    }

    #[tokio::test]
    async fn quiet_hours_downgrade_to_suggestion() {
        let rule = FLIGHT_RULE.replace(
            "mode = \"suggest\"",
            "mode = \"notify\"\nquiet_hours = \"22:00-07:00\"",
        );
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let rules = RuleSet::new(vec![RuleSet::parse_rule(&rule).unwrap()]).unwrap();
        let notifier = Arc::new(RecordingNotifier::new());
        // 23:00 UTC local time, inside quiet hours.
        let clock = FixedClock::new(
            DateTime::parse_from_rfc3339("2026-12-19T23:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            0,
        );
        let engine = AgencyEngine::new(
            memory,
            ledger,
            rules,
            Arc::new(FakeAgent::new("Brief.")),
            Arc::new(NotifyOnly(notifier.clone())),
            Arc::new(clock),
        );
        let trigger = Trigger::new(
            TriggerKind::Connector,
            "k-quiet",
            clock.now(),
            vec![],
            TriggerPayload::EventUpcoming(EventUpcoming {
                event_id: "e".into(),
                title: "Flight NZ123".into(),
                starts_at: clock.now() + chrono::Duration::hours(5),
                ends_at: None,
                location: None,
                event_kind: "flight".into(),
                attendees: vec![],
                document_id: None,
            }),
        );
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        assert!(records[0].reason.contains("quiet hours"));
        assert!(notifier.sent().is_empty());
    }

    #[tokio::test]
    async fn score_below_min_score_is_ignored() {
        let rule =
            FLIGHT_RULE.replace("mode = \"suggest\"", "mode = \"suggest\"\nmin_score = 0.99");
        let fx = fixture(&[&rule], FakeAgent::new("Brief.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "ignored");
        assert!(records[0].reason.contains("min_score"));
    }

    #[tokio::test]
    async fn policy_mode_ignore_records_ignored() {
        let rule = FLIGHT_RULE.replace("mode = \"suggest\"", "mode = \"ignore\"");
        let fx = fixture(&[&rule], FakeAgent::new("Brief.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "ignored");
    }

    #[tokio::test]
    async fn replace_rules_swaps_the_active_rules() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Brief.")).await;
        assert_eq!(fx.engine.rule_count(), 1);
        fx.engine.replace_rules(RuleSet::default());
        assert_eq!(fx.engine.rule_count(), 0);
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert!(records.is_empty());
    }

    #[tokio::test]
    async fn decision_log_persists_and_reads_back() {
        let fx = fixture(&[FLIGHT_RULE], FakeAgent::new("Brief.")).await;
        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        fx.engine.process_trigger(&trigger).await.unwrap();
        let decisions = fx.engine.ledger().decisions(10).await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].outcome, "suggested");
        assert!(!decisions[0].evidence.is_empty());
    }

    async fn record_rejected_approvals(engine: &AgencyEngine, rule_name: &str, count: usize) {
        use crate::ledger::{Approval, ApprovalStatus};
        let base = now();
        for index in 0..count {
            let decided_at = base - chrono::Duration::minutes(index as i64 + 1);
            engine
                .ledger()
                .create_approval(&Approval {
                    id: format!("{rule_name}-rejected-{index}"),
                    decision_id: format!("d-{index}"),
                    rule_name: rule_name.to_string(),
                    trigger_id: "t".into(),
                    title: "Suggestion".into(),
                    body: "Body".into(),
                    status: ApprovalStatus::Rejected,
                    deliver: DeliverAction::Notify {
                        title: "Suggestion".into(),
                        body: "Body".into(),
                    },
                    evidence: vec![],
                    created_at: decided_at,
                    decided_at: Some(decided_at),
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn rejection_streak_downgrades_an_autonomous_rule_to_managed() {
        let rule = r#"
name = "flight.auto"
cooldown = "12h"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight: {{title}}"
body = "{{time}}"
"#;
        let fx = fixture(&[rule], FakeAgent::new("unused")).await;
        record_rejected_approvals(&fx.engine, "flight.auto", 3).await;
        let trigger = flight_trigger(5);

        // Dry run shows the learning reason without side effects.
        let parsed = RuleSet::parse_rule(rule).unwrap();
        let report = fx.engine.dry_run(&parsed, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "would_manage");
        assert!(
            report.reason.contains("downgraded autonomous to managed"),
            "{}",
            report.reason
        );

        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, "suggested");
        assert!(
            records[0]
                .reason
                .contains("3 consecutive rejections downgraded autonomous to managed"),
            "{}",
            records[0].reason
        );
        assert!(
            fx.notifier.sent().is_empty(),
            "a downgraded rule must wait for approval"
        );
        assert_eq!(fx.engine.pending_approvals().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rejection_streak_stretches_cooldown_past_the_base_window() {
        let rule = r#"
name = "flight.prep"
cooldown = "1h"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "managed"
[action]
type = "notify"
title = "Flight: {{title}}"
body = "{{time}}"
"#;
        let fx = fixture(&[rule], FakeAgent::new("unused")).await;
        fx.engine
            .ledger()
            .touch_rule_fired("flight.prep", now() - chrono::Duration::minutes(90))
            .await
            .unwrap();
        record_rejected_approvals(&fx.engine, "flight.prep", 3).await;

        let trigger = flight_trigger(5);
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(
            records[0].outcome, "skipped_cooldown",
            "90m is inside the stretched 2h cooldown: {}",
            records[0].reason
        );

        // With only two rejections the base 1h cooldown applies and the rule
        // would proceed.
        let fx = fixture(&[rule], FakeAgent::new("unused")).await;
        fx.engine
            .ledger()
            .touch_rule_fired("flight.prep", now() - chrono::Duration::minutes(90))
            .await
            .unwrap();
        record_rejected_approvals(&fx.engine, "flight.prep", 2).await;
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
    }

    fn reminder_proposal(title: &str) -> DeliverAction {
        DeliverAction::CreateReminder {
            title: title.into(),
            due_at: now() + chrono::Duration::days(3),
            notes: Some("Before flying".into()),
            source_document: None,
            source: "rule:flight.agent".into(),
        }
    }

    const MANAGED_AGENT_RULE: &str = r#"
name = "flight.agent"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "managed"
[action]
type = "agent_run"
goal = "Draft a brief"
max_turns = 3
"#;

    const AUTO_AGENT_RULE: &str = r#"
name = "flight.agent"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "agent_run"
goal = "Draft a brief"
max_turns = 3
"#;

    async fn engine_with_proposals(
        rule: &str,
        proposals: Vec<DeliverAction>,
    ) -> (AgencyEngine, Arc<RecordingDeliverer>, Ledger) {
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(RecordingDeliverer::new());
        let rules = RuleSet::new(vec![RuleSet::parse_rule(rule).unwrap()]).unwrap();
        let agent = FakeAgent::new("Draft brief.").with_proposals(proposals);
        let engine = AgencyEngine::new(
            memory,
            ledger.clone(),
            rules,
            Arc::new(agent),
            deliverer.clone(),
            Arc::new(FixedClock::utc(now())),
        );
        (engine, deliverer, ledger)
    }

    #[tokio::test]
    async fn managed_rule_queues_agent_proposals_for_approval() {
        let (engine, deliverer, ledger) =
            engine_with_proposals(MANAGED_AGENT_RULE, vec![reminder_proposal("Check visa")]).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "suggested");
        assert!(
            records[0]
                .reason
                .contains("1 proposal(s) queued for approval"),
            "{}",
            records[0].reason
        );
        assert!(
            deliverer.actions().is_empty(),
            "managed proposals wait for approval"
        );
        assert!(ledger.reminders(false, 10).await.unwrap().is_empty());

        let pending = engine.pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 2, "suggestion + reminder proposal");
        let reminder_approval = pending
            .iter()
            .find(|approval| approval.deliver.kind() == "create_reminder")
            .expect("reminder proposal approval");
        assert_eq!(reminder_approval.title, "Create reminder: Check visa");
        assert!(
            reminder_approval.body.contains("Before flying"),
            "{}",
            reminder_approval.body
        );
        assert!(
            reminder_approval.body.contains("flight.agent"),
            "{}",
            reminder_approval.body
        );

        let executed = engine.approve(&reminder_approval.id).await.unwrap();
        assert_eq!(executed.status, ApprovalStatus::Executed);
        assert_eq!(deliverer.actions(), vec![reminder_proposal("Check visa")]);
    }

    #[tokio::test]
    async fn autonomous_rule_applies_safe_agent_proposals_then_delivers_main() {
        let (engine, deliverer, _ledger) =
            engine_with_proposals(AUTO_AGENT_RULE, vec![reminder_proposal("Check visa")]).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified");
        let actions = deliverer.actions();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0], reminder_proposal("Check visa"));
        assert!(matches!(actions[1], DeliverAction::Notify { .. }));
        assert!(engine.pending_approvals().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn autonomous_rule_queues_consequential_proposals_for_approval() {
        let ha = DeliverAction::HomeAssistant {
            service: "notify.phone".into(),
            data: serde_json::json!({ "message": "hi" }),
        };
        let (engine, deliverer, _ledger) =
            engine_with_proposals(AUTO_AGENT_RULE, vec![ha.clone()]).await;
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified");
        assert!(
            deliverer
                .actions()
                .iter()
                .all(|action| !matches!(action, DeliverAction::HomeAssistant { .. })),
            "consequential proposals must not run without approval"
        );
        let pending = engine.pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].deliver, ha);

        // With autonomous side effects enabled the proposal runs immediately.
        let (engine, deliverer, _ledger) =
            engine_with_proposals(AUTO_AGENT_RULE, vec![ha.clone()]).await;
        let engine = engine.with_autonomous_side_effects(true);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "notified");
        assert!(engine.pending_approvals().await.unwrap().is_empty());
        assert!(
            deliverer
                .actions()
                .iter()
                .any(|action| matches!(action, DeliverAction::HomeAssistant { .. }))
        );
    }

    #[tokio::test]
    async fn dry_run_reports_agent_proposals_and_gating() {
        let trigger = flight_trigger(5);
        let (engine, _, _) =
            engine_with_proposals(MANAGED_AGENT_RULE, vec![reminder_proposal("Check visa")]).await;
        let rule = RuleSet::parse_rule(MANAGED_AGENT_RULE).unwrap();
        let report = engine.dry_run(&rule, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "would_manage");
        assert_eq!(report.proposals, vec![reminder_proposal("Check visa")]);
        assert!(
            report.reason.contains("proposal(s) queued for approval"),
            "{}",
            report.reason
        );

        let (engine, _, _) =
            engine_with_proposals(AUTO_AGENT_RULE, vec![reminder_proposal("Check visa")]).await;
        let rule = RuleSet::parse_rule(AUTO_AGENT_RULE).unwrap();
        let report = engine.dry_run(&rule, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "would_autonomous");
        assert_eq!(report.proposals.len(), 1);

        let ha = DeliverAction::HomeAssistant {
            service: "notify.phone".into(),
            data: serde_json::json!({ "message": "hi" }),
        };
        let (engine, _, _) = engine_with_proposals(AUTO_AGENT_RULE, vec![ha]).await;
        let report = engine.dry_run(&rule, &trigger, true).await.unwrap();
        assert_eq!(report.outcome, "would_manage");
        assert!(
            report.reason.contains("proposal(s) require approval"),
            "{}",
            report.reason
        );
    }

    #[tokio::test]
    async fn memory_forget_approval_runs_the_delivery_without_retaining_feedback() {
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(RecordingDeliverer::new());
        let engine = AgencyEngine::new(
            memory.clone(),
            ledger.clone(),
            RuleSet::default(),
            Arc::new(FakeAgent::new("unused")),
            deliverer.clone(),
            Arc::new(FixedClock::utc(now())),
        );
        let make_approval = |id: &str| Approval {
            id: id.into(),
            decision_id: "memory-curation".into(),
            rule_name: "memory.curation".into(),
            trigger_id: "tool:memory_forget".into(),
            title: "Forget memory: mimir:harness:old".into(),
            body: "Obsolete".into(),
            status: ApprovalStatus::Pending,
            deliver: DeliverAction::MemoryForget {
                document_id: "mimir:harness:old".into(),
                reason: "Obsolete".into(),
            },
            evidence: vec![],
            created_at: now(),
            decided_at: None,
        };
        ledger
            .create_approval(&make_approval("forget-approve"))
            .await
            .unwrap();
        let executed = engine.approve("forget-approve").await.unwrap();
        assert_eq!(executed.status, ApprovalStatus::Executed);
        assert_eq!(deliverer.actions().len(), 1);
        assert!(matches!(
            deliverer.actions()[0],
            DeliverAction::MemoryForget { .. }
        ));
        assert!(
            memory.document_ids().is_empty(),
            "forget approvals must not retain preference feedback"
        );

        ledger
            .create_approval(&make_approval("forget-reject"))
            .await
            .unwrap();
        let rejected = engine.reject("forget-reject").await.unwrap();
        assert_eq!(rejected.status, ApprovalStatus::Rejected);
        assert_eq!(deliverer.actions().len(), 1, "rejection delivers nothing");
        assert!(
            memory.document_ids().is_empty(),
            "forget rejections must not retain preference feedback"
        );
    }

    #[tokio::test]
    async fn reminder_due_rule_notifies_with_rendered_reminder_vars() {
        let rule = r#"
name = "reminder.due"
[trigger]
kind = "reminder_due"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "{{reminder_notes}} (source {{reminder_source}})"
"#;
        let fx = fixture(&[rule], FakeAgent::new("unused")).await;
        let trigger = Trigger::new(
            TriggerKind::Reminder,
            "reminder.due:r1:1766232000",
            now(),
            vec!["src:mimir".into(), "kind:reminder".into()],
            TriggerPayload::ReminderDue(crate::trigger::ReminderDue {
                reminder_id: "r1".into(),
                title: "Check visa".into(),
                due_at: now(),
                notes: Some("Bring passport".into()),
                source: "tool".into(),
                source_document: Some("mimir:email:1".into()),
                snooze_count: 0,
            }),
        );
        fx.engine.submit_trigger(&trigger).await.unwrap();
        let records = fx.engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, "notified");
        assert!(records[0].score >= 0.7);
        assert_eq!(
            fx.notifier.sent(),
            vec![(
                "Reminder: Check visa".to_string(),
                "Bring passport (source tool)".to_string()
            )]
        );
        assert!(
            fx.agent.requests().is_empty(),
            "a notify rule must not run the agent"
        );
    }

    struct FlakyDeliverer {
        fail: std::sync::atomic::AtomicBool,
        delivered: Mutex<Vec<DeliverAction>>,
    }

    impl FlakyDeliverer {
        fn new(fail: bool) -> Self {
            Self {
                fail: std::sync::atomic::AtomicBool::new(fail),
                delivered: Mutex::new(Vec::new()),
            }
        }

        fn set_fail(&self, fail: bool) {
            self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
        }

        fn delivered(&self) -> Vec<DeliverAction> {
            self.delivered.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Deliverer for FlakyDeliverer {
        async fn deliver(&self, action: &DeliverAction) -> Result<(), AgencyError> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(AgencyError::Delivery("transport down".into()));
            }
            self.delivered.lock().unwrap().push(action.clone());
            Ok(())
        }
    }

    fn outbox_engine(
        rule: &str,
        deliverer: Arc<FlakyDeliverer>,
        memory: Arc<FakeMemory>,
        ledger: Ledger,
        agent: FakeAgent,
    ) -> AgencyEngine {
        let rules = RuleSet::new(vec![RuleSet::parse_rule(rule).unwrap()]).unwrap();
        AgencyEngine::new(
            memory,
            ledger,
            rules,
            Arc::new(agent),
            deliverer,
            Arc::new(FixedClock::utc(now())),
        )
    }

    #[tokio::test]
    async fn autonomous_failed_delivery_is_queued_and_retried() {
        let rule = r#"
name = "flight.auto"
cooldown = "1h"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight: {{title}}"
body = "{{time}}"
"#;
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(FlakyDeliverer::new(true));
        let engine = outbox_engine(
            rule,
            deliverer.clone(),
            memory.clone(),
            ledger.clone(),
            FakeAgent::new("unused"),
        );
        let trigger = flight_trigger(5);
        engine.submit_trigger(&trigger).await.unwrap();
        let records = engine.process_trigger(&trigger).await.unwrap();
        assert_eq!(records[0].outcome, "failed");
        assert!(
            records[0].reason.contains("retry scheduled for"),
            "{}",
            records[0].reason
        );
        let entries = ledger.outbox_entries(false, 10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].attempts, 1);
        assert!(entries[0].approval_id.is_none());
        let next = entries[0].next_attempt_at;
        assert_eq!(next, now() + chrono::Duration::seconds(60));

        // Not due yet: nothing attempted.
        let report = engine.retry_due_outbox(now(), 10).await.unwrap();
        assert_eq!(report, OutboxReport::default());

        // Due with a healthy transport: delivered and feedback retained.
        deliverer.set_fail(false);
        let report = engine.retry_due_outbox(next, 10).await.unwrap();
        assert_eq!(report.attempted, 1);
        assert_eq!(report.delivered, 1);
        assert_eq!(report.failed, 0);
        let entry = ledger.outbox_entry(&entries[0].id).await.unwrap().unwrap();
        assert_eq!(entry.status, OutboxStatus::Delivered);
        assert_eq!(entry.attempts, 2);
        assert_eq!(deliverer.delivered().len(), 1);
        assert!(
            memory
                .document_ids()
                .iter()
                .any(|id| id.starts_with("mimir:feedback:")),
            "delivery feedback should be retained on retry success"
        );
        // Already delivered: no further retries.
        assert_eq!(
            engine
                .retry_due_outbox(next + chrono::Duration::hours(1), 10)
                .await
                .unwrap(),
            OutboxReport::default()
        );
    }

    #[tokio::test]
    async fn failed_approval_can_be_retried_manually() {
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(FlakyDeliverer::new(true));
        let engine = outbox_engine(
            FLIGHT_RULE,
            deliverer.clone(),
            memory.clone(),
            ledger.clone(),
            FakeAgent::new("Bring a raincoat."),
        );
        let trigger = flight_trigger(5);
        engine.process_trigger(&trigger).await.unwrap();
        let approval = engine.pending_approvals().await.unwrap().remove(0);

        let err = engine.approve(&approval.id).await.unwrap_err();
        assert!(matches!(err, AgencyError::Delivery(_)), "{err}");
        assert_eq!(
            ledger.approval(&approval.id).await.unwrap().unwrap().status,
            ApprovalStatus::Failed
        );
        let entry = ledger
            .outbox_by_approval(&approval.id)
            .await
            .unwrap()
            .expect("approved delivery should be in the outbox");
        assert_eq!(entry.status, OutboxStatus::Pending);
        assert_eq!(entry.attempts, 1);

        // Manual retry with a healthy transport: delivered, approval executed.
        deliverer.set_fail(false);
        let retried = engine.retry_approval(&approval.id).await.unwrap();
        assert_eq!(retried.status, ApprovalStatus::Executed);
        assert_eq!(deliverer.delivered(), vec![approval.deliver.clone()]);
        let entry = ledger.outbox_entry(&entry.id).await.unwrap().unwrap();
        assert_eq!(entry.status, OutboxStatus::Delivered);
        assert_eq!(entry.attempts, 2);
        assert!(
            memory
                .document_ids()
                .iter()
                .any(|id| id == &format!("mimir:feedback:{}", approval.id))
        );

        // A non-failed approval is not retryable.
        let err = engine.retry_approval(&approval.id).await.unwrap_err();
        assert!(matches!(err, AgencyError::InvalidState(_)), "{err}");
    }

    #[tokio::test]
    async fn daemon_retry_completes_a_failed_approval_delivery() {
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(FlakyDeliverer::new(true));
        let engine = outbox_engine(
            FLIGHT_RULE,
            deliverer.clone(),
            memory,
            ledger.clone(),
            FakeAgent::new("Bring a raincoat."),
        );
        let trigger = flight_trigger(5);
        engine.process_trigger(&trigger).await.unwrap();
        let approval = engine.pending_approvals().await.unwrap().remove(0);
        engine.approve(&approval.id).await.unwrap_err();
        let entry = ledger
            .outbox_by_approval(&approval.id)
            .await
            .unwrap()
            .unwrap();

        deliverer.set_fail(false);
        let report = engine
            .retry_due_outbox(entry.next_attempt_at, 10)
            .await
            .unwrap();
        assert_eq!(report.attempted, 1);
        assert_eq!(report.delivered, 1);
        assert_eq!(
            ledger.approval(&approval.id).await.unwrap().unwrap().status,
            ApprovalStatus::Executed
        );
        assert_eq!(deliverer.delivered().len(), 1);
    }

    #[tokio::test]
    async fn outbox_gives_up_after_max_attempts() {
        let rule = r#"
name = "flight.auto"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight: {{title}}"
body = "{{time}}"
"#;
        let memory = Arc::new(FakeMemory::new());
        let ledger = Ledger::open_in_memory().await.unwrap();
        let deliverer = Arc::new(FlakyDeliverer::new(true));
        let engine = outbox_engine(
            rule,
            deliverer,
            memory,
            ledger.clone(),
            FakeAgent::new("unused"),
        );
        let trigger = flight_trigger(5);
        engine.process_trigger(&trigger).await.unwrap();
        let id = ledger.outbox_entries(false, 10).await.unwrap()[0]
            .id
            .clone();

        // Four retries fail with doubling backoff; the fifth attempt gives up.
        let mut at = now();
        for expected_attempts in 2..=OUTBOX_MAX_ATTEMPTS {
            let entry = ledger.outbox_entry(&id).await.unwrap().unwrap();
            assert_eq!(entry.status, OutboxStatus::Pending);
            let next = entry.next_attempt_at;
            let report = engine.retry_due_outbox(next, 10).await.unwrap();
            assert_eq!(report.failed, 1, "attempt {expected_attempts}");
            let after = ledger.outbox_entry(&id).await.unwrap().unwrap();
            assert_eq!(after.attempts, expected_attempts);
            if expected_attempts == OUTBOX_MAX_ATTEMPTS {
                assert_eq!(after.status, OutboxStatus::Failed);
            } else {
                assert_eq!(after.status, OutboxStatus::Pending);
                assert_eq!(after.next_attempt_at, next + backoff(expected_attempts));
            }
            at = next;
        }
        assert_eq!(
            engine
                .retry_due_outbox(at + chrono::Duration::days(1), 10)
                .await
                .unwrap(),
            OutboxReport::default(),
            "a failed entry is not retried automatically"
        );
    }
}
