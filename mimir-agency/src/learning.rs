//! Auditable adaptive policy: Mimir learns from the user's decisions.
//!
//! The loop is deliberately small and explainable. Approvals the user has
//! accepted or rejected are the signal (they are already retained in Hindsight
//! as feedback documents for Hindsight's own preference learning). A trailing
//! rejection streak of [`STREAK_THRESHOLD`] makes Mimir more cautious with that
//! rule: it stretches the rule's cooldown (if it has one) and downgrades an
//! `autonomous` rule to `managed` at runtime. An acceptance streak of the same
//! length is reported in `mimir rules stats` as a hint that a `managed` rule
//! could be promoted to `autonomous` — promotion stays the user's decision.
//!
//! Nothing here mutates rules: the adjustment is computed on each evaluation
//! from the recent outcome history and written into the decision reason, so it
//! decays naturally as new decisions arrive and is always auditable.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ledger::ApprovalStatus;
use crate::rule::{PolicyMode, Rule};

/// Trailing decisions needed before learning adjusts a rule.
pub const STREAK_THRESHOLD: u32 = 3;
/// How many recent user decisions are inspected per rule.
pub const STREAK_LOOKBACK: u32 = 5;
/// Cooldown multiplier applied while a rejection streak is active.
pub const REJECTION_COOLDOWN_MULTIPLIER: u32 = 2;
/// Upper bound for an adaptively stretched cooldown (7 days).
pub const MAX_ADAPTIVE_COOLDOWN_HOURS: i64 = 7 * 24;

/// The user's trailing decision streak for one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuleSignals {
    /// Consecutive most-recent decisions that were accepted.
    pub acceptance_streak: u32,
    /// Consecutive most-recent decisions that were rejected.
    pub rejection_streak: u32,
}

impl RuleSignals {
    /// Derive the trailing streak from approval outcomes ordered most recent
    /// first. Only real user decisions (`executed` / `rejected`) count; any
    /// other status ends the streak.
    pub fn from_outcomes(recent_first: &[ApprovalStatus]) -> Self {
        let mut signals = Self::default();
        let mut leading: Option<ApprovalStatus> = None;
        for status in recent_first {
            let decision = match status {
                ApprovalStatus::Executed => ApprovalStatus::Executed,
                ApprovalStatus::Rejected => ApprovalStatus::Rejected,
                ApprovalStatus::Pending | ApprovalStatus::Failed => break,
            };
            match leading {
                None => leading = Some(decision),
                Some(previous) if previous == decision => {}
                Some(_) => break,
            }
            if decision == ApprovalStatus::Executed {
                signals.acceptance_streak += 1;
            } else {
                signals.rejection_streak += 1;
            }
        }
        signals
    }

    /// Whether the rejection streak is long enough to adjust policy.
    pub fn rejection_streak_active(&self) -> bool {
        self.rejection_streak >= STREAK_THRESHOLD
    }

    /// Whether the acceptance streak is long enough to suggest promotion.
    pub fn acceptance_streak_active(&self) -> bool {
        self.acceptance_streak >= STREAK_THRESHOLD
    }
}

/// The effective policy inputs after learning has been applied.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Adjustment {
    /// Cooldown to enforce for this evaluation.
    pub cooldown: Duration,
    /// Whether an `autonomous` rule is downgraded to `managed` right now.
    pub downgrade_autonomous: bool,
    /// Human-readable explanation recorded on the decision, if any.
    pub note: Option<String>,
}

/// Apply the learning signals to a rule's cooldown and autonomy.
///
/// A rejection streak stretches a non-zero cooldown by
/// [`REJECTION_COOLDOWN_MULTIPLIER`] (capped at [`MAX_ADAPTIVE_COOLDOWN_HOURS`])
/// and downgrades an `autonomous` rule to `managed`. A rule without a cooldown
/// stays without one; only its autonomy is adjusted.
pub fn adjust(rule: &Rule, signals: &RuleSignals) -> Adjustment {
    let base = rule.cooldown_duration();
    let mut cooldown = base;
    let mut downgrade_autonomous = false;
    let mut notes = Vec::new();
    if signals.rejection_streak_active() {
        if !base.is_zero() {
            let max = Duration::from_secs((MAX_ADAPTIVE_COOLDOWN_HOURS * 3600) as u64);
            let stretched = base.saturating_mul(REJECTION_COOLDOWN_MULTIPLIER).min(max);
            if stretched > base {
                cooldown = stretched;
                notes.push(format!(
                    "learning: {} consecutive rejections stretched cooldown from {} to {}",
                    signals.rejection_streak,
                    format_duration(base),
                    format_duration(stretched)
                ));
            }
        }
        if rule.policy.mode == PolicyMode::Autonomous {
            downgrade_autonomous = true;
            notes.push(format!(
                "learning: {} consecutive rejections downgraded autonomous to managed",
                signals.rejection_streak
            ));
        }
    }
    Adjustment {
        cooldown,
        downgrade_autonomous,
        note: if notes.is_empty() {
            None
        } else {
            Some(notes.join("; "))
        },
    }
}

/// A non-binding hint shown by `mimir rules stats`.
pub fn promotion_hint(rule: &Rule, signals: &RuleSignals) -> Option<String> {
    if rule.policy.mode == PolicyMode::Managed && signals.acceptance_streak_active() {
        return Some(format!(
            "acceptance streak ({}): consider policy.mode = \"autonomous\"",
            signals.acceptance_streak
        ));
    }
    None
}

fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs % 86_400 == 0 && secs > 0 {
        format!("{}d", secs / 86_400)
    } else if secs % 3600 == 0 && secs > 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 && secs > 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::RuleSet;
    use std::time::Duration;

    const MANAGED_RULE: &str = r#"
name = "flight.prep"
cooldown = "1h"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "managed"
[action]
type = "notify"
title = "Soon: {{title}}"
body = "{{time}}"
"#;

    fn rule_with(mode: &str, cooldown: Option<&str>) -> Rule {
        let cooldown_line = cooldown
            .map(|value| format!("cooldown = \"{value}\"\n"))
            .unwrap_or_default();
        let text = MANAGED_RULE
            .replace("cooldown = \"1h\"\n", &cooldown_line)
            .replace("mode = \"managed\"", &format!("mode = \"{mode}\""));
        RuleSet::parse_rule(&text).unwrap()
    }

    #[test]
    fn signals_count_only_the_trailing_run_of_user_decisions() {
        use ApprovalStatus::*;
        assert_eq!(RuleSignals::from_outcomes(&[]), RuleSignals::default());
        assert_eq!(
            RuleSignals::from_outcomes(&[Rejected, Rejected, Rejected, Executed]),
            RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 3
            }
        );
        assert_eq!(
            RuleSignals::from_outcomes(&[Executed, Executed, Executed, Executed, Rejected]),
            RuleSignals {
                acceptance_streak: 4,
                rejection_streak: 0
            }
        );
        // A switch in outcome ends the streak; non-decisions end it too.
        assert_eq!(
            RuleSignals::from_outcomes(&[Rejected, Executed, Rejected]),
            RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 1
            }
        );
        assert_eq!(
            RuleSignals::from_outcomes(&[Pending, Rejected]),
            RuleSignals::default()
        );
        assert_eq!(
            RuleSignals::from_outcomes(&[Failed, Executed]),
            RuleSignals::default()
        );
    }

    #[test]
    fn rejection_streak_stretches_cooldown_for_managed_rules() {
        let rule = rule_with("managed", Some("1h"));
        let no_streak = adjust(
            &rule,
            &RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 2,
            },
        );
        assert_eq!(no_streak.cooldown, Duration::from_secs(3600));
        assert!(!no_streak.downgrade_autonomous);
        assert!(no_streak.note.is_none());

        let adjusted = adjust(
            &rule,
            &RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 3,
            },
        );
        assert_eq!(adjusted.cooldown, Duration::from_secs(7200));
        assert!(!adjusted.downgrade_autonomous);
        let note = adjusted.note.unwrap();
        assert!(note.contains("3 consecutive rejections"), "{note}");
        assert!(note.contains("from 1h to 2h"), "{note}");
    }

    #[test]
    fn rejection_streak_downgrades_autonomous_and_caps_cooldown() {
        let rule = rule_with("autonomous", Some("5d"));
        let adjusted = adjust(
            &rule,
            &RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 4,
            },
        );
        // 5d * 2 would be 10d; the adaptive cap is 7d.
        assert_eq!(adjusted.cooldown, Duration::from_secs(7 * 86_400));
        assert!(adjusted.downgrade_autonomous);
        let note = adjusted.note.unwrap();
        assert!(note.contains("downgraded autonomous to managed"), "{note}");
        assert!(note.contains("to 7d"), "{note}");
    }

    #[test]
    fn rule_without_cooldown_keeps_none_but_still_downgrades() {
        let rule = rule_with("autonomous", None);
        let adjusted = adjust(
            &rule,
            &RuleSignals {
                acceptance_streak: 0,
                rejection_streak: 3,
            },
        );
        assert_eq!(adjusted.cooldown, Duration::ZERO);
        assert!(adjusted.downgrade_autonomous);
        let note = adjusted.note.unwrap();
        assert!(!note.contains("stretched"), "{note}");
        assert!(note.contains("downgraded autonomous to managed"), "{note}");
    }

    #[test]
    fn acceptance_streak_suggests_promotion_but_never_changes_policy() {
        let managed = rule_with("managed", Some("1h"));
        let signals = RuleSignals {
            acceptance_streak: 3,
            rejection_streak: 0,
        };
        assert_eq!(
            adjust(&managed, &signals).cooldown,
            Duration::from_secs(3600)
        );
        assert!(!adjust(&managed, &signals).downgrade_autonomous);
        assert!(adjust(&managed, &signals).note.is_none());
        let hint = promotion_hint(&managed, &signals).unwrap();
        assert!(hint.contains("acceptance streak (3)"), "{hint}");
        assert!(hint.contains("autonomous"), "{hint}");

        // Already autonomous, or not enough accepts: no hint.
        let autonomous = rule_with("autonomous", Some("1h"));
        assert!(promotion_hint(&autonomous, &signals).is_none());
        assert!(
            promotion_hint(
                &managed,
                &RuleSignals {
                    acceptance_streak: 2,
                    rejection_streak: 0
                }
            )
            .is_none()
        );
    }
}
