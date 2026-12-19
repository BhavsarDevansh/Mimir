# CLI reference

Every command accepts `--config <path>` to override the config file.

## Lifecycle

| Command | Description |
|---|---|
| `mimir init` | Write the example config (if absent) and example rule, create the data and rules directories. |
| `mimir start` | Spawn `mimir daemon` detached with output appended to `<data_dir>/mimir.log`, wait until `/status` answers. |
| `mimir daemon` | Run the daemon in the foreground (used by `start`, launchd, systemd, tests). |
| `mimir stop` | Ask the daemon to shut down (`POST /shutdown`) and wait for it to exit. |
| `mimir status [--json]` | Show daemon health, version, bank, rule count, pending approvals. |

## Harness (reactive)

| Command | Description |
|---|---|
| `mimir run <task> [--context <text>]… [--verbose]` | Run one bounded harness task with the default tools and print the answer. `--verbose` prints the tool calls made to stderr. |
| `mimir chat [--no-remember]` | Read lines from stdin and answer each with the harness. Retains the growing transcript as a `mimir:chat:<session>` document unless `--no-remember`. Exit with `exit`, `quit`, or EOF. |

Both work without the daemon; they need only the config and Hindsight.

## Inbox

| Command | Description |
|---|---|
| `mimir inbox [--all] [--limit N] [--json]` | Pending suggestions (or history with `--all`). |
| `mimir approve <id> [--json]` | Deliver the suggestion, mark it executed, retain acceptance feedback. |
| `mimir reject <id> [--json]` | Mark it rejected and retain rejection feedback. |

## Rules

| Command | Description |
|---|---|
| `mimir rules list [--json]` | List loaded rules with enabled state, policy mode, trigger, and action. |
| `mimir rules show <name>` | Print one rule as TOML. |

## Memory

| Command | Description |
|---|---|
| `mimir memory recall <query> [--tags a,b] [--max-tokens N] [--json]` | Recall evidence from Hindsight. |
| `mimir memory reflect <query> [--tags a,b] [--json]` | Ask Hindsight to synthesize an answer. |
| `mimir memory remember <content> [--tags a,b] [--document-id id] [--context text] [--wait] [--json]` | Retain a document (default id `mimir:harness:<uuid>`, tag `src:mimir`). `--wait` waits for extraction. |

## Calendar and audit

| Command | Description |
|---|---|
| `mimir calendar import <file.ics> [--account default]` | Parse an `.ics` file, retain each event's document via the daemon, store the typed event record. Cancelled events are skipped. |
| `mimir calendar parse <file.ics> [--account default] [--json]` | Parse and print the events without the daemon. |
| `mimir events [--json]` | List stored calendar events. |
| `mimir decisions [--limit N] [--json]` | Decision audit log: time, rule, outcome, score, reason, evidence. |
| `mimir trigger <file-or-dash> [--json]` | Submit a trigger JSON to the daemon (handy for testing a rule). |

## Example: import a trip and see the loop

```bash
mimir start
mimir calendar import trip.ics
mimir events
# wait for the scheduler or submit the trigger by hand:
mimir trigger my-trigger.json
mimir inbox
mimir approve <id>
mimir decisions
```

## Exit codes

`0` on success; `1` with `error: …` on stderr for any failure (including an unreachable daemon or an invalid config).
