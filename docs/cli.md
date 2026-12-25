# CLI reference

Every command accepts `--config <path>` to override the config file.

## Lifecycle

| Command | Description |
|---|---|
| `mimir init` | Write the example config (if absent, with a generated `webhook_secret`) and example rules (`flight_prep.toml`, `reminder_due.toml`), create the data and rules directories, and print next steps. |
| `mimir start` | Spawn `mimir daemon` detached with output appended to `<data_dir>/mimir.log`, wait until `/status` answers. |
| `mimir daemon` | Run the daemon in the foreground (used by `start`, launchd, systemd, tests). |
| `mimir stop` | Ask the daemon to shut down (`POST /shutdown`) and wait for it to exit. |
| `mimir status [--json]` | Show daemon health, version, bank, rule count, pending approvals, and outbox pending/failed counts. |

## Harness (reactive)

| Command | Description |
|---|---|
| `mimir run <task> [--context <text>]… [--verbose]` | Run one bounded harness task with the default tools and print the answer. Tool progress lines are printed to stderr while it works; `--verbose` also prints each tool call and its output preview. |
| `mimir chat [--remember]` | Read lines from stdin and answer each with the harness (tool progress lines go to stderr). Retains nothing by default; with `--remember` it retains each exchange as its own `mimir:chat:<session>-<turn>` document. Exit with `exit`, `quit`, or EOF. |

Both work without the daemon; they need only the config and Hindsight. `mimir run` and `mimir chat` create reminders and calendar events directly (you are present), unlike rule runs where the same tools produce proposals that the rule's policy routes.

Adding an appointment from a sentence:

```bash
mimir run "Flat viewing today at 5pm in Lavender Hill, Clapham — add it to my calendar"
mimir events
```

The agent calls `create_calendar_event` (title, start, optional duration/end, location, description) and the event is stored in Mimir's calendar immediately — searchable with `calendar_search`, visible to `event_upcoming` rules, and retained in Hindsight as a calendar document. With `[actions.calendar]` configured the same event is also written to your CalDAV calendar; without it the event stays local (the tool's answer says so). For journeys and "when should I leave" questions the agent uses `maps_lookup` (geocoding plus travel times over the keyless OpenStreetMap services configured in `[maps]`).

## Inbox

| Command | Description |
|---|---|
| `mimir inbox [--all] [--limit N] [--json]` | Pending suggestions (or history with `--all`); each shows its delivery target (`deliver=notify`, `email_draft`, `home_assistant`, `calendar_event`, `memory_forget`, `create_reminder`, or `create_calendar_event` proposals, which arrive as `calendar_event`). |
| `mimir approve APPROVAL_ID [--json]` | Execute the suggestion's delivery (notification, email draft, Home Assistant call, calendar event, reminder, or approved memory forget), mark it executed, retain acceptance feedback (skipped for memory forgets). If the transport fails, exits non-zero, marks the approval failed, and leaves a pending outbox entry scheduled for retry. |
| `mimir reject APPROVAL_ID [--json]` | Mark it rejected and retain rejection feedback. |
| `mimir retry APPROVAL_ID [--json]` | Retry a failed approval's delivery immediately (bypassing the outbox backoff); on success the approval becomes executed and acceptance feedback is retained. 404 unknown, 409 not failed. |
| `mimir outbox [--all] [--limit N] [--json]` | List pending-retry and failed deliveries (with `--all`, delivered ones too): status, attempts, next attempt time, rule, last error, and linked approval id. |

## Rules

| Command | Description |
|---|---|
| `mimir rules list [--json]` | List loaded rules with enabled state, policy mode, trigger, and action. |
| `mimir rules show <name>` | Print one rule as TOML. |
| `mimir rules stats [--json]` | Per-rule learning view: fire count, decision counts by outcome, approval counts by status, trailing acceptance/rejection streaks, and any active learning adjustment or promotion hint. |
| `mimir rules test <name> [--trigger file.json\|-] [--no-agent] [--json]` | Preview what the rule would do for a trigger (evidence, context packs, score, policy, draft, delivery target, agent proposals) without writing the ledger, queueing approvals, running the deliverer, or retaining feedback. Timer rules use the current time when `--trigger` is omitted; `--no-agent` skips the LLM and shows the rendered goal. |

## Memory

| Command | Description |
|---|---|
| `mimir memory recall <query> [--tags a,b] [--max-tokens N] [--json]` | Recall evidence from Hindsight. |
| `mimir memory reflect <query> [--tags a,b] [--json]` | Ask Hindsight to synthesize an answer. |
| `mimir memory remember <content> [--tags a,b] [--document-id id] [--context text] [--wait] [--json]` | Retain a document (default id `mimir:harness:<uuid>`, tag `src:mimir`). Reusing a `--document-id` replaces it; `--wait` waits for extraction. |
| `mimir memory forget <document-id> [--json]` | Delete a document and everything derived from it immediately (idempotent) — the direct user path. Forgets proposed by the agent wait in the inbox as `deliver=memory_forget` approvals instead. |

## Reminders

Mimir's own scheduler items, stored in the ledger (no daemon needed to manage them; the running daemon picks new reminders up on its next scheduler tick). Reminders created through the CLI use source `cli`; the agent's `create_reminder` tool uses source `tool` and can record a `source_document` for provenance.

| Command | Description |
|---|---|
| `mimir reminders [list] [--all] [--limit N] [--json]` | Open reminders (pending or fired) ordered by due time; `--all` lists every reminder most recently updated first. |
| `mimir reminders add <title> (--in <duration> \| --at <RFC 3339>) [--notes text] [--source-document id] [--json]` | Add a reminder due after a duration (`3d`, `6h`, `2h 30m`) or at an absolute time. Due times more than an hour in the past or more than five years ahead are rejected. |
| `mimir reminders snooze <id> <duration> [--json]` | Postpone an open reminder by a duration from its due time (or from now if it is already overdue); it re-arms as pending and fires again at the new time. |
| `mimir reminders done <id> [--json]` | Close an open reminder as done. |
| `mimir reminders cancel <id> [--json]` | Cancel an open reminder. |

When a reminder is due the scheduler emits a `reminder.due` trigger and marks the reminder fired; a rule with `kind = "reminder_due"` decides what happens (the `reminder_due.toml` example notifies automatically). Reminders are only emitted while an enabled `reminder_due` rule exists. Closed reminders older than the retention window (180 days) are pruned with the rest of the ledger history. Reminders proposed by the agent inside a rule run follow that rule's policy: `autonomous` rules create them automatically, `managed` rules queue a `Create reminder: …` approval (`mimir approve`) first; `mimir run`/`mimir chat` create them immediately.

## Email (Apple Mail local store)

The email sense reads Apple Mail's local store directly (`[email] mail_root`, default unset; set `mail_root = "~/Library/Mail"`). On macOS the terminal or daemon process needs Full Disk Access. Inbox mail is indexed into the ledger as bounded metadata + snippet; full bodies stay in Mail and are searched on demand.

| Command | Description |
|---|---|
| `mimir email sync [--root <path>] [--json]` | Scan inbox mailboxes and index new or changed `.emlx` files (`{files, skipped_unchanged, parsed, new, updated, errors}`). Unchanged files are skipped by path + mtime; no daemon needed. |
| `mimir email list [--limit N] [--json]` | List recently indexed inbox mail from the ledger (received time, account/folder, sender, subject, id). |
| `mimir email search [query] [--from text] [--subject text] [--since RFC3339] [--until RFC3339] [--limit N] [--json]` | Search received mail in the local store on demand (skips Drafts, Sent, Outbox, Deleted/Bin, Spam/Junk, Sync Issues, Notes, Tasks, RSS). Returns newest matches with snippets centred on the match. |

The daemon scans the store every `[email] sync_interval_secs` (default 300; 0 disables automatic scans) and emits one `email_received` trigger per new inbox email received within `[email] trigger_window_hours` (default 72); older mail on a first sync is marked notified silently. `mimir doctor` checks that `mail_root` is readable and reports how many emails are indexed.

## Hooks and diagnostics

| Command | Description |
|---|---|
| `mimir hooks register [--url url] [--secret s] [--event type]… [--json]` | Register Mimir's webhook receiver on the Hindsight bank (`--url` defaults to `http://<daemon.listen>/hooks/hindsight`; the secret defaults to `daemon.webhook_secret`, which `mimir init` now generates). |
| `mimir hooks list [--json]` | List the bank's registered webhooks. |
| `mimir hooks remove <id>` | Delete a webhook from the bank. |
| `mimir doctor [--json]` | Check config, rules, Hindsight `/health`, LLM config, daemon status, the delivery outbox (fails when any delivery gave up after retries), the email store, and the calendar write-back (local-only, or CalDAV with resolved credentials). Exits non-zero if a check fails. |
| `mimir reload [--json]` | Re-read the rules directory in the running daemon without restarting (`POST /reload`; SIGHUP does the same). |

## Calendar and audit

| Command | Description |
|---|---|
| `mimir calendar add <title> (--at <rfc3339> \| --in <duration>) [--duration 30m] [--ends-at <rfc3339>] [--location <text>] [--description <text>] [--json]` | Add an event to Mimir's calendar (and to the CalDAV calendar when `[actions.calendar]` is configured) with the same validation the agent tools use. Needs no daemon or LLM; retains the event as a calendar document, so a reachable Hindsight is required. |
| `mimir calendar sync --url <caldav-url> (--username u --password-env VAR \| --token-env VAR) [--account default] [--full]` | Run a CalDAV sync-collection (incremental via a per-account sync token stored in the ledger; `--full` ignores it), retain/import changed events via the daemon, and propagate server-reported deletions (the stored record and its Hindsight document are removed). Cancelled events tombstone their stored record the same way; recurring VEVENTs are folded into one series record (with EXDATEs and RECURRENCE-ID overrides) whose occurrences the scheduler expands. Credentials are read from environment variables. |
| `mimir calendar import <file.ics> [--account default]` | Parse an `.ics` file, retain each event's document via the daemon, store the typed event record. Cancelled events tombstone a stored record with the same id (and remove its memory document). |
| `mimir calendar parse <file.ics> [--account default] [--json]` | Parse and print the events without the daemon. |
| `mimir events [--json]` | List stored calendar events, including ones Mimir created itself (account `mimir`, or `[actions.calendar] account`). |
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
mimir approve APPROVAL_ID
mimir decisions
```

## Exit codes

`0` on success; `1` with `error: …` on stderr for any failure (including an unreachable daemon or an invalid config).
