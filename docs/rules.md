# Rules

A rule is one `.toml` file in the rules directory (`~/.config/mimir/rules` by default). Every file is one rule; files are loaded sorted by name and names must be unique. Restart the daemon after editing rules.

```toml
name = "flight.prep"
description = "Suggest a brief when a flight is within 24 hours"
enabled = true            # default true
version = 1               # default 1; recorded in every decision
cooldown = "12h"          # optional; e.g. "90m", "2h 30m"

[trigger]
kind = "event_upcoming"   # "event_upcoming", "memory_changed", or "timer"

[evidence]                # optional
recall_query = "What do I know about {{title}} and my travel preferences?"
recall_tags = ["dom:travel"]
mental_model = "preferences"
max_tokens = 1000
budget = "low"

[policy]
mode = "suggest"          # "suggest" (default), "notify", "ignore"
quiet_hours = "22:00-07:00"
min_score = 0.0           # default unset (no floor)

[action]
type = "agent_run"        # or "notify"
goal = "Prepare a brief for {{title}} on {{date}} at {{time}} from {{location}}."
tools = ["memory_recall", "get_weather", "get_current_time"]
max_turns = 5
max_seconds = 90
notify_title = "Upcoming flight: {{title}}"
```

## Trigger selectors

### `kind = "event_upcoming"`

| Field | Meaning |
|---|---|
| `event_kind` | Only events classified as this kind: `flight` or `appointment`. Classification is a title/location keyword heuristic (`flight`, `airport`, `airlines`, `boarding`, `departure`, `departs`, `check-in`, `terminal` → flight). |
| `within` | Only when the event starts within this duration (`24h`, `90m`, …). |

### `kind = "memory_changed"`

Matches triggers from Hindsight webhooks. Hindsight sends the document's tags with `retain.completed`; the receiver adds `src:hindsight`.

| Field | Meaning |
|---|---|
| `tags` | Subscribe to any trigger carrying one of these tags. Empty = every change. |

### `kind = "timer"`

Fires on a schedule — the standing-rule path (morning brief, weekly review, periodic check). Each timer rule owns its schedule and receives its own trigger named after the rule; two timer rules never collide, and each scheduled slot fires once (deduped by `timer:<rule name>:<slot unix seconds>`).

| Field | Meaning |
|---|---|
| `schedule` | Required. When to fire, in local time: `HH:MM` (daily), `daily HH:MM`, `weekdays HH:MM` (Monday–Friday), `weekends HH:MM`, or a comma list of days (`mon,thu 18:30`); or a fixed UTC-aligned interval, `every <duration>` (e.g. `every 6h`, `every 30m`). |

Wall-clock schedules only fire inside a 10-minute grace window after the scheduled time, so a daemon started at 23:50 does not deliver the 08:00 brief; a machine that wakes a few minutes late still gets it. Interval schedules fire on the first scheduler tick inside each interval slot. The local offset comes from the system clock at evaluation time (same as `quiet_hours`), and the scheduler re-reads the active rule set every tick, so `mimir reload` picks up new or edited schedules.

```toml
name = "timer.morning"
description = "Weekday morning brief"
cooldown = "12h"

[trigger]
kind = "timer"
schedule = "weekdays 08:00"

[evidence]
recall_query = "What do I know about today's plans and my preferences?"
mental_model = "preferences"

[policy]
mode = "suggest"

[action]
type = "agent_run"
goal = "Write a short brief for {{date}}."
tools = ["memory_recall", "get_current_time"]
notify_title = "Morning brief — {{date}}"
```

## Evidence

| Field | Meaning |
|---|---|
| `recall_query` | Template for the recall query. If omitted but `recall_tags` is set, the trigger's summary is used as the query. |
| `recall_tags` | Tags to scope the recall to (any match). |
| `mental_model` | Id of a Hindsight mental model to read (cheap, precomputed). Its content is added to the agent-run context. |
| `max_tokens` | Recall result budget (default 1000). |
| `budget` | Recall thoroughness: `low` (default, fastest), `mid`, or `high`. Hindsight's reranker dominates recall latency, so `low` is the default. |

## Scoring and policy

The deterministic score is `0.3 + 0.4*urgency + 0.2*evidence + 0.1*has_mental_model`, clamped to `0..=1`.

- Event urgency: ≤2h → 1.0, ≤6h → 0.8, ≤24h → 0.5, ≤72h → 0.2, otherwise 0.1.
- Memory-change urgency: 0.3.
- Timer urgency: 0.5 (the slot is due by design).
- Evidence: `min(1, evidence_count / 5)`.

Policy order: cooldown → mode → `min_score` → quiet hours.

- `suggest` — draft goes to the inbox (`mimir inbox`); nothing is delivered until approved.
- `notify` — draft is delivered immediately and the outcome is retained as feedback. Inside `quiet_hours` (local time, window may cross midnight) a notify is downgraded to a suggestion.
- `ignore` — record an ignore and do nothing.

Ignored and skipped decisions are still audited in `mimir decisions`.

## Actions

### `type = "agent_run"`

Runs the bounded harness with the rendered `goal`, the gathered evidence and mental model as context, and only the tools named in `tools` (empty = the default tool set). The default tool set is `memory_recall`, `memory_remember`, `get_current_time`, `get_weather`. `memory_reflect` is available but opt-in (name it in `tools`) because Hindsight's reflect agent can take minutes; `memory_recall` uses the fast low-budget retrieval unless the rule sets `evidence.budget`.

- `max_turns` overrides the harness round budget.
- `max_seconds` overrides the wall-clock budget.
- `notify_title` is the inbox/notification title (defaults to the first 80 characters of the goal).

The agent's answer is the suggestion/notification body.

### `type = "notify"`

Delivers a fixed notification:

```toml
[action]
type = "notify"
title = "Flight soon: {{title}}"
body = "Departs {{time}} from {{location}}."
```

## Delivery targets

By default the draft (title + body) becomes a desktop notification. An optional `[deliver]` table sends it somewhere else instead. The delivery target applies to both `suggest` (executed when you approve) and `notify` (executed immediately); `mimir inbox` shows each suggestion's `deliver=` kind.

```toml
[deliver]
type = "email_draft"          # or "notify" (default), "home_assistant", "calendar_event"
```

### `type = "email_draft"`

Writes an `.eml` draft file to the drafts directory (`[actions] drafts_dir`, default `<data_dir>/drafts`) when approved/delivered. Nothing is sent; the draft is ready to open in your mail client. The draft title becomes the `Subject` and the body becomes the message body.

| Field | Meaning |
|---|---|
| `to` | Optional recipient, written as the `To` header. |

### `type = "home_assistant"`

Calls a Home Assistant REST service (`POST {base_url}/api/services/{domain}/{service}`) with a bearer token. Configure `[actions.home_assistant]` (`base_url`, and `token_env` or `token`) in the config.

| Field | Meaning |
|---|---|
| `service` | Required. `domain.service`, e.g. `notify.mobile_app_phone` or `light.turn_on`. |
| `data` | Optional table sent as the JSON service data. Every string value renders templates; `{{draft_title}}` and `{{draft_body}}` are the rendered draft, alongside the trigger variables (`{{title}}`, `{{date}}`, …). |

```toml
[deliver]
type = "home_assistant"
service = "notify.mobile_app_phone"
data = { title = "{{draft_title}}", message = "{{draft_body}}" }
```

### `type = "calendar_event"`

Creates an event in your CalDAV calendar via `PUT` (`If-None-Match: *`, so a new resource per delivery). Configure `[actions.calendar]` (`url`, plus `username`/`password_env` or `token_env`) in the config.

| Field | Meaning |
|---|---|
| `title` | Event title template (default: the draft title). |
| `start` | Explicit start as an RFC 3339 template, e.g. `{{starts_at}}` or `{{scheduled_for}}`. |
| `offset` | Signed offset from the trigger's anchor instant (an event's start time, a timer's slot, else now), e.g. `-24h`. Set either `start` or `offset`, not both. |
| `duration` | Event length (default `30m`). |
| `description` | Description template (default: the draft body). |

```toml
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-24h"
duration = "30m"
description = "{{draft_body}}"
```

## Template variables

Any `{{name}}` is substituted in `recall_query`, `goal`, `notify_title`, `title`, and `body` (and in `[deliver]` templates). Unknown placeholders are left as-is. `[deliver]` templates additionally get `draft_title` and `draft_body` (the rendered draft).

For `event_upcoming`: `title`, `date` (e.g. `Sunday 20 December 2026`), `time` (`HH:MM UTC`), `starts_at`, `ends_at`, `location`, `event_kind`, `attendees`, `event_id`, `document_id`, `trigger_id`, `rule_name`, `dedupe_key`.

For `memory_changed`: `event`, `document_id`, `summary`, `trigger_id`, `rule_name`, `dedupe_key`.

For `timer`: `scheduled_for` (RFC 3339 with local offset), `date` (local, e.g. `Monday 21 December 2026`), `time` (local `HH:MM`), `schedule` (the rule's schedule expression), `rule` (the rule name), `trigger_id`, `rule_name`, `dedupe_key`.

## Testing a rule

Preview a rule without side effects — no ledger rows, no inbox item, no delivery, no cooldown, no feedback retained:

```bash
mimir rules test timer.morning --no-agent
mimir rules test flight.prep --trigger trigger.json
```

Timer rules use the current time as their slot when `--trigger` is omitted; other rules need a trigger JSON file (same shape as `mimir trigger`, or `-` for stdin). `--no-agent` skips the LLM and reports the rendered goal; `--json` prints the full report (`outcome`, `score`, `reason`, `evidence`, `title`, `body`, `deliver`). A rule that would be skipped for cooldown, disabled, or not matching the trigger is reported plainly.

Ready-to-copy rules live in `examples/rules/` in the repository.

## Reloading

After editing rule files, run `mimir reload` (or send SIGHUP to the daemon). `POST /reload` re-reads the rules directory and swaps the active set; invalid TOML is rejected without replacing the working set. Timer schedules are read from the active set on every scheduler tick, so reload also applies schedule changes.

## Minimal daily reminder

```toml
name = "timer.stretch"
[trigger]
kind = "timer"
schedule = "every 2h"
[policy]
mode = "notify"
quiet_hours = "22:00-07:00"
[action]
type = "notify"
title = "Stretch break"
body = "You scheduled a reminder for {{time}}."
```

## Minimal memory watcher

```toml
name = "travel.watch"
[trigger]
kind = "memory_changed"
tags = ["dom:travel"]
[policy]
mode = "notify"
[action]
type = "notify"
title = "New travel memory"
body = "{{summary}}"
```
