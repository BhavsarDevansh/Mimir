# Rules

A rule is one `.toml` file in the rules directory (`~/.config/mimir/rules` by default). Every file is one rule; files are loaded sorted by name and names must be unique. After editing rules, run `mimir reload` (or restart the daemon).

```toml
name = "flight.prep"
description = "Suggest a brief when a flight is within 24 hours"
enabled = true            # default true
version = 1               # default 1; recorded in every decision
cooldown = "12h"          # optional; e.g. "90m", "2h 30m"

[trigger]
kind = "event_upcoming"   # "event_upcoming", "memory_changed", "timer", "reminder_due", or "email_received"

[evidence]                # optional
recall_query = "What do I know about {{title}} and my travel preferences?"
recall_tags = ["dom:travel"]
mental_model = "preferences"
max_tokens = 1000
budget = "low"

[[context]]               # optional; deterministic Rust context packs
type = "calendar_window"
before = "2h"
after = "24h"

[policy]
mode = "managed"          # "managed" (default), "autonomous", "prohibited"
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
mode = "managed"

[action]
type = "agent_run"
goal = "Write a short brief for {{date}}."
tools = ["memory_recall", "get_current_time"]
notify_title = "Morning brief — {{date}}"
```

### `kind = "reminder_due"`

Matches Mimir's internal reminders when they come due. Reminders live in the operational ledger (see `mimir reminders`), created by the CLI, by the agent through the typed `create_reminder` tool, or later by connectors. The scheduler emits a `reminder.due` trigger once per due time (deduped by `reminder.due:<reminder id>:<due_at unix seconds>`), marks the reminder fired, and only emits while at least one enabled `reminder_due` rule exists — so a due reminder is never consumed silently. Snoozing a reminder moves its due time and re-arms it for another firing.

```toml
name = "reminder.due"
[trigger]
kind = "reminder_due"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "Reminder due {{reminder_due}} UTC.\n{{reminder_notes}}"
```

### `kind = "email_received"`

Matches new inbox mail indexed by the email sense (Apple Mail local store; see `[email] mail_root`). The scheduler emits one trigger per message (`email.received:<email id>`) for inbox mail received within `[email] trigger_window_hours` (default 72); older mail from a first sync is indexed silently. Optional filters narrow the rule:

| Field | Meaning |
|---|---|
| `from` | Only mail whose sender display name or email address contains this text (case-insensitive). |
| `subject` | Only mail whose subject contains this text (case-insensitive). |

```toml
name = "email.tickets"
[trigger]
kind = "email_received"
subject = "ticket"
[policy]
mode = "managed"
[action]
type = "notify"
title = "Email: {{subject}}"
body = "From {{from}} — {{snippet}}"
```

`examples/rules/email_watch.toml` is a ready-to-copy agent-run version.

## Evidence

| Field | Meaning |
|---|---|
| `recall_query` | Template for the recall query. If omitted but `recall_tags` is set, the trigger's summary is used as the query. |
| `recall_tags` | Tags to scope the recall to (any match). |
| `mental_model` | Id of a Hindsight mental model to read (cheap, precomputed). Its content is added to the agent-run context. |
| `max_tokens` | Recall result budget (default 1000). |
| `budget` | Recall thoroughness: `low` (default, fastest), `mid`, or `high`. Hindsight's reranker dominates recall latency, so `low` is the default. |

## Context packs

Context packs are structured facts Rust gathers *before* the agent runs, so the model reasons over known data instead of fetching it. Each pack is injected into the agent prompt as `[context:<source>] …` and recorded on the decision for audit. Declare zero or more with `[[context]]` tables:

```toml
[[context]]
type = "calendar_window"
before = "2h"      # default 6h
after = "24h"     # default 24h

[[context]]
type = "weather"
location = "{{location}}"   # optional template; defaults to the trigger's event location
```

- `calendar_window` — events from Mimir's ledger around the trigger's anchor (an event's start, a timer's slot, else now), recurring series expanded, with overlapping pairs flagged as conflicts.
- `weather` — current weather at the location from the daemon's context provider (wttr.in). Unavailable providers are logged and skipped rather than failing the decision.

## Scoring and policy

The deterministic score is `0.3 + 0.4*urgency + 0.2*evidence + 0.1*has_mental_model`, clamped to `0..=1`.

- Event urgency: ≤2h → 1.0, ≤6h → 0.8, ≤24h → 0.5, ≤72h → 0.2, otherwise 0.1.
- Memory-change urgency: 0.3.
- Timer urgency: 0.5 (the slot is due by design).
- Reminder urgency: 1.0 (an internal reminder is due now).
- Email urgency: 0.6 (fresh mail is worth a look, below an imminent event or due reminder).
- Evidence: `min(1, evidence_count / 5)`.

Policy order: cooldown → mode → `min_score` → quiet hours.

- `managed` (default) — the draft goes to the inbox (`mimir inbox`); nothing is delivered until approved.
- `autonomous` — safe outcomes (notifications, email draft files, internal reminders) are delivered immediately and the outcome is recorded in the operational ledger (an automatic delivery retains no feedback document). **Consequential** deliveries (Home Assistant calls, calendar writes, memory forgets) are routed through the inbox like `managed` unless `[actions] allow_autonomous_side_effects = true` is set explicitly, or that outcome kind is listed in `[actions] autonomous_outcomes` (e.g. `["calendar_event"]` lets autonomous rules add calendar events without asking). Inside `quiet_hours` (local time, window may cross midnight) an autonomous rule is downgraded to `managed`.
- `prohibited` — record the decision and do nothing.

Legacy mode names from earlier versions still parse: `suggest` → `managed`, `notify` → `autonomous`, `ignore` → `prohibited`.

Ignored and skipped decisions are still audited in `mimir decisions`, including the context packs and evidence used.

## Learning from decisions

Mimir adjusts each rule's effective policy from the user's recent decisions on that rule's suggestions. The signal is the trailing streak in the approvals table (`executed` = accepted, `rejected` = rejected); pending and failed approvals are not decisions and end the streak.

- **Rejection streak of 3 or more** — the rule's cooldown (if it has one) is stretched by 2×, capped at 7 days, and an `autonomous` rule is downgraded to `managed` at runtime. The decision's reason records the adjustment (e.g. `learning: 3 consecutive rejections downgraded autonomous to managed`).
- **Acceptance streak of 3 or more** — no runtime change; `mimir rules stats` shows a hint that a `managed` rule could be promoted to `autonomous`. Promotion stays your decision (edit `policy.mode`).

The adjustment is recomputed on every evaluation from the last five decisions, so it decays as new decisions arrive, and it never edits the rule file. A rule with no cooldown keeps no cooldown; only its autonomy mode is adjusted. `mimir rules stats` shows the counters, streaks, and any active adjustment per rule.

## Actions

### `type = "agent_run"`

Runs the bounded harness with the rendered `goal`, the gathered evidence, context packs and mental model as context, and only the tools named in `tools` (empty = the default tool set). The default tool set is `memory_recall`, `memory_remember`, `memory_forget`, `get_current_time`, `get_weather`, `maps_lookup` (geocode a `place`, or estimate a journey from `from` to `to` with optional `mode` `walk`/`cycle`/`drive` and `arrive_by`/`depart_at` RFC 3339 times, returning distance, travel time and a leave-by time), `calendar_search` (a typed Rust tool over Mimir's calendar ledger: `from`/`to` RFC 3339, optional `query`, `limit`), `create_calendar_event` (adds an event from a `title` and `starts_at` RFC 3339, optional `ends_at` or `duration`, `location`, `description`), `create_reminder` (schedules an internal reminder from a `title` plus either `due_at` RFC 3339 or `in` duration such as `3d`, optional `notes` and `source_document`), and — when `[email] mail_root` is configured — `email_search` (searches received mail in the local Apple Mail store by `query` words, `from`, `subject`, `since`, `until`, `limit`). Remembers and updates are automatic: `memory_remember` writes immediately and replaces a document when given an existing `document_id` (it refuses Mimir-managed ids `mimir:calendar:…` and `mimir:feedback:…`). Forgets are inboxed: `memory_forget` takes a `document_id` and a `reason` and only queues an approval (`deliver=memory_forget`); the document is deleted when you approve it and untouched if you reject it. `memory_reflect` is slow and opt-in (name it in `tools`); `memory_recall` uses the fast low-budget retrieval unless the rule sets `evidence.budget`.

**Structured proposals.** Inside a rule's agent run, `create_reminder` and `create_calendar_event` do not act directly: the harness returns them as typed proposals and the engine routes them through the rule's policy. An `autonomous` rule creates safe proposals (internal reminders) automatically through the outbox; a calendar-event proposal is consequential, so it runs only when `[actions] autonomous_outcomes` includes `calendar_event` (or `allow_autonomous_side_effects = true`) and otherwise waits in the inbox. A `managed` rule queues each proposal as its own inbox approval (`Create reminder: <title>` or `Create calendar event: <title>`, with the concrete action as `deliver`), and approving it executes it (a reminder whose due time passed while you were deciding is still created as pending and fires on the next tick). In `mimir run`/`mimir chat` the tools create reminders and calendar events immediately because you are interacting directly.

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

By default the draft (title + body) becomes a desktop notification. An optional `[deliver]` table sends it somewhere else instead. The delivery target applies to both `managed` (executed when approved) and `autonomous` (executed immediately, except consequential targets which still wait for approval unless autonomous side effects are enabled); `mimir inbox` shows each suggestion's `deliver=` kind. Every delivery attempt is recorded in the ledger's outbox: a failure is retried by the daemon with exponential backoff (60 s, 2 min, 4 min, 8 min; up to 5 attempts) and a failed approval can be retried immediately with `mimir retry <approval-id>`. See `mimir outbox` for pending retries and failures.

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

Creates an event in Mimir's calendar (the ledger) — which makes it visible to `calendar_search`, `mimir events`, `event_upcoming` rules and the `calendar_window` context pack, and retains it in Hindsight as a calendar document — and, when `[actions.calendar]` is configured (`url`, plus `username`/`password_env` or `token_env`), also `PUT`s it to that CalDAV calendar. The event key is derived from the account and the event's fields, so a retried delivery updates one event instead of duplicating it. Events are validated (title ≤ 200 characters on one line, duration ≤ 30 days, start ≤ 5 years ahead); an invalid event fails the delivery with a clear reason.

| Field | Meaning |
|---|---|
| `title` | Event title template (default: the draft title). |
| `start` | Explicit start as an RFC 3339 template, e.g. `{{starts_at}}` or `{{scheduled_for}}`. |
| `offset` | Signed offset from the trigger's anchor instant (an event's start time, a timer's slot, a reminder's due time, else now), e.g. `-24h`. Set either `start` or `offset`, not both. |
| `duration` | Event length (default `30m`). |
| `description` | Description template (default: the draft body). |
| `location` | Location template (optional), e.g. `{{location}}` or a fixed venue. |

```toml
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-24h"
duration = "30m"
description = "{{draft_body}}"
location = "{{location}}"
```

## Template variables

Any `{{name}}` is substituted in `recall_query`, `goal`, `notify_title`, `title`, and `body` (and in `[deliver]` templates). Unknown placeholders are left as-is. `[deliver]` templates additionally get `draft_title` and `draft_body` (the rendered draft).

For `event_upcoming`: `title`, `date` (e.g. `Sunday 20 December 2026`), `time` (`HH:MM UTC`), `starts_at`, `ends_at`, `location`, `event_kind`, `attendees`, `event_id`, `document_id`, `trigger_id`, `rule_name`, `dedupe_key`.

For `memory_changed`: `event`, `document_id`, `summary`, `trigger_id`, `rule_name`, `dedupe_key`.

For `timer`: `scheduled_for` (RFC 3339 with local offset), `date` (local, e.g. `Monday 21 December 2026`), `time` (local `HH:MM`), `schedule` (the rule's schedule expression), `rule` (the rule name), `trigger_id`, `rule_name`, `dedupe_key`.

For `reminder_due`: `reminder_id`, `reminder_title`, `reminder_due` (RFC 3339 UTC), `reminder_notes`, `reminder_source` (e.g. `cli`, `tool`, `email`), `reminder_document` (the Hindsight document the reminder came from, if any), plus the aliases `title`, `date`, `time` (`HH:MM UTC`), and `document_id`, along with `trigger_id`, `rule_name`, `dedupe_key`.

For `email_received`: `email_id`, `account`, `folder`, `subject` (also aliased as `title`), `from` (`Name <address>` or the address), `from_email`, `from_name`, `received_at` (RFC 3339 UTC), `date`, `time` (`HH:MM UTC`), `snippet` (also `email_snippet`), along with `trigger_id`, `rule_name`, `dedupe_key`.

## Testing a rule

Preview a rule without side effects — no ledger rows, no inbox item, no delivery, no cooldown, no feedback retained:

```bash
mimir rules test timer.morning --no-agent
mimir rules test flight.prep --trigger trigger.json
```

Timer rules use the current time as their slot when `--trigger` is omitted; other rules need a trigger JSON file (same shape as `mimir trigger`, or `-` for stdin). `--no-agent` skips the LLM and reports the rendered goal; `--json` prints the full report (`outcome`, `score`, `reason`, `evidence`, `context`, `title`, `body`, `deliver`, `proposals`). Outcomes are `would_manage`, `would_autonomous` (or `would_manage` when a consequential delivery or proposal needs approval), `prohibited`, `skipped_cooldown`, `disabled`, `not_matched`, or `failed`. Proposals the agent would make are listed, e.g. `proposal: create_reminder "Check visa" due …` or `proposal: create_calendar_event "Flat viewing" at … (Lavender Hill, Clapham)`.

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
mode = "autonomous"
quiet_hours = "22:00-07:00"
[action]
type = "notify"
title = "Stretch break"
body = "You scheduled a reminder for {{time}}."
```

## Minimal reminder delivery

```toml
name = "reminder.due"
[trigger]
kind = "reminder_due"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "{{reminder_notes}}"
```

Create a reminder with `mimir reminders add "Check visa" --in 3d`; the scheduler delivers it through this rule when it comes due. `examples/rules/reminder_due.toml` is the ready-to-copy version.

## Minimal memory watcher

```toml
name = "travel.watch"
[trigger]
kind = "memory_changed"
tags = ["dom:travel"]
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "New travel memory"
body = "{{summary}}"
```
