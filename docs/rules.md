# Rules

A rule is one `.toml` file in the rules directory (`~/.config/mimir/rules` by default). Every file is one rule; files are loaded sorted by name and names must be unique. Restart the daemon after editing rules.

```toml
name = "flight.prep"
description = "Suggest a brief when a flight is within 24 hours"
enabled = true            # default true
version = 1               # default 1; recorded in every decision
cooldown = "12h"          # optional; e.g. "90m", "2h 30m"

[trigger]
kind = "event_upcoming"   # or "memory_changed"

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

## Template variables

Any `{{name}}` is substituted in `recall_query`, `goal`, `notify_title`, `title`, and `body`. Unknown placeholders are left as-is.

For `event_upcoming`: `title`, `date` (e.g. `Sunday 20 December 2026`), `time` (`HH:MM UTC`), `starts_at`, `ends_at`, `location`, `event_kind`, `attendees`, `event_id`, `document_id`, `trigger_id`, `rule_name`, `dedupe_key`.

For `memory_changed`: `event`, `document_id`, `summary`, `trigger_id`, `rule_name`, `dedupe_key`.

## Reloading

After editing rule files, run `mimir reload` (or send SIGHUP to the daemon). `POST /reload` re-reads the rules directory and swaps the active set; invalid TOML is rejected without replacing the working set.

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
