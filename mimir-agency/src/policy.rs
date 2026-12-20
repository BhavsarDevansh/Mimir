//! The single policy point: cooldown, minimum score, quiet hours, and mode.

use std::time::Duration;

use chrono::{DateTime, NaiveTime, Timelike, Utc};

use crate::rule::{PolicyMode, Rule};
use crate::scoring::Score;

/// A local-time quiet-hours window, possibly wrapping midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    start_minute: u16,
    end_minute: u16,
}

impl QuietHours {
    /// Parse `HH:MM-HH:MM` (24-hour local time). A window may cross midnight
    /// (`22:00-07:00`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (start, end) = raw
            .split_once('-')
            .ok_or_else(|| format!("expected `HH:MM-HH:MM`, got `{raw}`"))?;
        let start_minute = parse_hhmm(start.trim())?;
        let end_minute = parse_hhmm(end.trim())?;
        if start_minute == end_minute {
            return Err(format!("quiet-hours window `{raw}` is empty"));
        }
        Ok(Self {
            start_minute,
            end_minute,
        })
    }

    /// Whether `time` falls inside the window.
    pub fn contains(&self, time: NaiveTime) -> bool {
        let minute = time.hour() as u16 * 60 + time.minute() as u16;
        if self.start_minute < self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

fn parse_hhmm(raw: &str) -> Result<u16, String> {
    let (h, m) = raw
        .split_once(':')
        .ok_or_else(|| format!("expected `HH:MM`, got `{raw}`"))?;
    let hour: u16 = h.parse().map_err(|_| format!("invalid hour in `{raw}`"))?;
    let minute: u16 = m
        .parse()
        .map_err(|_| format!("invalid minute in `{raw}`"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("time out of range in `{raw}`"));
    }
    Ok(hour * 60 + minute)
}

/// What policy decides for one rule × trigger pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Do nothing; `reason` is recorded in the decision log.
    Ignore {
        /// Why the rule was ignored.
        reason: String,
    },
    /// The rule is in cooldown; recorded but not acted on.
    SkipCooldown,
    /// Draft and deliver automatically.
    Notify,
    /// Draft and queue for approval; `reason` explains any downgrade.
    Suggest {
        /// Why the suggestion is queued (e.g. mode, quiet hours).
        reason: String,
    },
}

/// Whether a rule that last fired at `last_fired` is still in its cooldown
/// window at `now`. A future-dated `last_fired` never counts as elapsed.
pub fn in_cooldown(
    last_fired: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    cooldown: Duration,
) -> bool {
    if cooldown.is_zero() {
        return false;
    }
    let Some(last) = last_fired else {
        return false;
    };
    let elapsed = now.signed_duration_since(last);
    elapsed.num_seconds() >= 0 && elapsed.to_std().unwrap_or(Duration::ZERO) < cooldown
}

/// Decide whether a rule may act now.
///
/// Order: cooldown → mode → minimum score → quiet hours. All inputs are
/// explicit so the decision is deterministic and testable.
pub fn decide(
    rule: &Rule,
    score: &Score,
    local_time: NaiveTime,
    last_fired: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    cooldown: Duration,
) -> PolicyDecision {
    if in_cooldown(last_fired, now, cooldown) {
        return PolicyDecision::SkipCooldown;
    }

    if rule.policy.mode == PolicyMode::Ignore {
        return PolicyDecision::Ignore {
            reason: "rule policy mode is ignore".into(),
        };
    }

    if let Some(min_score) = rule.policy.min_score {
        if score.total < min_score {
            return PolicyDecision::Ignore {
                reason: format!(
                    "score {:.2} is below min_score {:.2}",
                    score.total, min_score
                ),
            };
        }
    }

    match rule.policy.mode {
        PolicyMode::Ignore => unreachable!("handled above"),
        PolicyMode::Suggest => PolicyDecision::Suggest {
            reason: format!("policy mode suggest (score {:.2})", score.total),
        },
        PolicyMode::Notify => {
            if let Some(window) = &rule.policy.quiet_hours {
                if let Ok(quiet) = QuietHours::parse(window) {
                    if quiet.contains(local_time) {
                        return PolicyDecision::Suggest {
                            reason: format!(
                                "quiet hours {window}: downgraded auto-notify to suggestion"
                            ),
                        };
                    }
                }
            }
            PolicyDecision::Notify
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::RuleAction;
    use crate::rule::{PolicyMode, RulePolicy, RuleTrigger, RuleTriggerKind};

    fn rule(mode: PolicyMode, quiet: Option<&str>, min_score: Option<f64>) -> Rule {
        Rule {
            name: "test.rule".into(),
            description: None,
            enabled: true,
            version: 1,
            trigger: RuleTrigger {
                kind: RuleTriggerKind::EventUpcoming,
                event_kind: None,
                within: None,
                tags: vec![],
                schedule: None,
            },
            evidence: None,
            policy: RulePolicy {
                mode,
                quiet_hours: quiet.map(str::to_string),
                min_score,
            },
            action: RuleAction::Notify {
                title: "t".into(),
                body: "b".into(),
            },
            deliver: crate::rule::RuleDeliver::Notify,
            cooldown: None,
        }
    }

    fn score(total: f64) -> Score {
        Score {
            total,
            urgency: 0.5,
            evidence: 0.5,
            has_mental_model: false,
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn quiet_hours_window_crossing_midnight() {
        let q = QuietHours::parse("22:00-07:00").unwrap();
        assert!(q.contains(t(22, 0)));
        assert!(q.contains(t(23, 30)));
        assert!(q.contains(t(0, 15)));
        assert!(q.contains(t(6, 59)));
        assert!(!q.contains(t(7, 0)));
        assert!(!q.contains(t(12, 0)));
    }

    #[test]
    fn quiet_hours_same_day_window() {
        let q = QuietHours::parse("09:00-17:00").unwrap();
        assert!(q.contains(t(9, 0)));
        assert!(q.contains(t(16, 59)));
        assert!(!q.contains(t(17, 0)));
        assert!(!q.contains(t(8, 59)));
    }

    #[test]
    fn invalid_quiet_hours_are_rejected() {
        assert!(QuietHours::parse("25:00-07:00").is_err());
        assert!(QuietHours::parse("22:00").is_err());
        assert!(QuietHours::parse("10:00-10:00").is_err());
    }

    #[test]
    fn cooldown_wins_over_everything() {
        let r = rule(PolicyMode::Suggest, None, None);
        let last = now() - chrono::Duration::hours(1);
        let decision = decide(
            &r,
            &score(0.9),
            t(12, 0),
            Some(last),
            now(),
            Duration::from_secs(6 * 3600),
        );
        assert_eq!(decision, PolicyDecision::SkipCooldown);
    }

    #[test]
    fn expired_cooldown_allows_acting() {
        let r = rule(PolicyMode::Suggest, None, None);
        let last = now() - chrono::Duration::hours(7);
        let decision = decide(
            &r,
            &score(0.9),
            t(12, 0),
            Some(last),
            now(),
            Duration::from_secs(6 * 3600),
        );
        assert!(matches!(decision, PolicyDecision::Suggest { .. }));
    }

    #[test]
    fn ignore_mode_ignores() {
        let r = rule(PolicyMode::Ignore, None, None);
        let decision = decide(&r, &score(0.9), t(12, 0), None, now(), Duration::ZERO);
        assert!(matches!(decision, PolicyDecision::Ignore { .. }));
    }

    #[test]
    fn score_below_minimum_is_ignored() {
        let r = rule(PolicyMode::Suggest, None, Some(0.75));
        let decision = decide(&r, &score(0.5), t(12, 0), None, now(), Duration::ZERO);
        assert!(matches!(decision, PolicyDecision::Ignore { .. }));
        let decision = decide(&r, &score(0.8), t(12, 0), None, now(), Duration::ZERO);
        assert!(matches!(decision, PolicyDecision::Suggest { .. }));
    }

    #[test]
    fn quiet_hours_downgrade_auto_notify_to_suggest() {
        let r = rule(PolicyMode::Notify, Some("22:00-07:00"), None);
        let decision = decide(&r, &score(0.9), t(23, 0), None, now(), Duration::ZERO);
        match decision {
            PolicyDecision::Suggest { reason } => assert!(reason.contains("quiet hours")),
            other => panic!("expected Suggest, got {other:?}"),
        }
        let daytime = decide(&r, &score(0.9), t(12, 0), None, now(), Duration::ZERO);
        assert_eq!(daytime, PolicyDecision::Notify);
    }

    #[test]
    fn suggest_mode_never_auto_notifies() {
        let r = rule(PolicyMode::Suggest, None, None);
        let decision = decide(&r, &score(0.9), t(12, 0), None, now(), Duration::ZERO);
        assert!(matches!(decision, PolicyDecision::Suggest { .. }));
    }
}
