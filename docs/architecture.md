# Architecture (slice 0)

Mimir is a local daemon plus CLI. Hindsight is the memory; Mimir is the senses, judgement, and hands. This document covers the implementation of that split.

## Crate map and dependency direction

```text
mimir (binary: CLI + daemon + HTTP API)
  ├── mimir-agency ──▶ mimir-memory
  │        └─────────▶ mimir-calendar
  ├── mimir-core ────▶ mimir-memory
  ├── mimir-memory
  ├── mimir-calendar
  └── mimir-mail
```

- `mimir-memory` depends on nothing Mimir-specific. It is the only crate that knows Hindsight's wire format.
- `mimir-agency` depends on memory and calendar, never on the LLM client or the daemon. Its boundaries (`AgentRunner`, `Deliverer`/`Notifier`, `Clock`, `Memory`) make it fully testable without a network.
- `mimir-core` is infrastructure: config, LLM client, harness loop, tools.
- `mimir-calendar` and `mimir-mail` are deterministic parsers with no Mimir-specific dependencies (iCalendar/CalDAV, and Apple Mail `.emlx`/RFC 822 email).
- `mimir` wires everything: daemon tasks, the HTTP API, the CLI.

## The memory boundary

`mimir-memory::Memory` has five verbs, all in Mimir-owned types:

```rust
trait Memory {
    async fn retain(&self, doc: RetainDoc) -> Result<RetainReceipt, MemoryError>;
    async fn recall(&self, query: RecallQuery) -> Result<Vec<Evidence>, MemoryError>;
    async fn reflect(&self, query: ReflectQuery) -> Result<Reflection, MemoryError>;
    async fn mental_model(&self, id: &str) -> Result<Option<MentalModel>, MemoryError>;
    async fn delete_document(&self, document_id: &str) -> Result<(), MemoryError>;
}
```

`HindsightMemory` maps these to the Hindsight REST API: `POST /v1/default/banks/{bank}/memories`, `/memories/recall`, `/reflect`, `GET /mental-models/{id}`, and `DELETE /documents/{document_id}` (document ids are percent-encoded as a path segment; a 404 counts as success because deletion is idempotent). `FakeMemory` is an in-memory double used across the test suite (replace-by-document-id, tag filtering, word-overlap ranking, deletion).

Hindsight is read-write for Mimir: the daemon retains event documents, approval feedback and harness memories (chat turns only when `--remember` asks for them), and replaces documents by id when facts change. Curation follows one rule: remembers and updates are automatic, forgets are inboxed. The agent's `memory_remember` tool writes or replaces a document immediately (it refuses Mimir-managed ids `mimir:calendar:…` and `mimir:feedback:…`), while the agent's `memory_forget` tool only queues an approval (`rule_name = memory.curation`, `DeliverAction::MemoryForget`); approving deletes the document through the deliverer (and the outbox retries a failed delete), rejecting leaves it untouched, and neither retains a preference-feedback document. The CLI `mimir memory forget <document-id>` deletes immediately because the user asked for it directly. Calendar sync deletes documents when events disappear. Knowledge features (extraction, consolidation, mental models, directives, knowledge-base pages) stay in Hindsight; Mimir does not rebuild them.

### Conventions (`mimir-memory::conventions`)

The personal bank is shared with other agents, so every Mimir write follows two rules:

- **Document ids** are `mimir:<source>:<stable-id>` (e.g. `mimir:calendar:default:uid-1`, `mimir:feedback:<approval-id>`, `mimir:chat:<session-id>-<turn>`). Hindsight's `replace` update mode is the default, so re-syncing replaces the document instead of duplicating.
- **Tags** are namespaced lowercase slugs: `src:` (calendar, hindsight, chat, mimir), `dom:` (travel, schedule), `kind:` (flight, event, conversation), `ent:` (an entity, e.g. `ent:alice-smith`), `outcome:` (accepted, rejected, delivered), `rule:` (the rule that acted), `feedback:` (the feedback kind).

**Retention hygiene.** `RetainItem::content` is human prose only. Bookkeeping (ids, kinds, accounts, rule names) goes in `context` or `metadata`. Hindsight's extraction treats content as things to remember about the user; anything shaped like agent bookkeeping in content gets extracted as a user fact. `RetainDoc::validate()` rejects empty content, empty documents, and whitespace in ids or tags before a network call is made.

## Email sense (`mimir-mail` + `mimir/src/mail_source.rs`)

Mimir reads Apple Mail's local store (`~/Library/Mail/V<n>/<account>/...`) directly; no network or credentials are involved, but the daemon/CLI process needs Full Disk Access on macOS. The sense is opt-in via `[email] mail_root` in the config (a leading `~` is expanded; `MIMIR_MAIL_ROOT` overrides).

- `mimir-mail` parses `.emlx` (count line + RFC 822 message + plist), headers (folded lines, RFC 2047 encoded words), MIME multipart bodies (prefer `text/plain`, bounded HTML-to-text fallback, quoted-printable/base64 decoding, charset fallback), and skips attachments. Reads are bounded (`MAX_EMLX_BYTES` 4 MiB, MIME depth 5, parts 100, body text 20,000 chars).
- `sync_mail_store` walks inbox mailboxes (`Inbox.mbox` / `INBOX.mbox`; account labels are heuristic: `[Gmail]` → `gmail`, `Sync Issues`/`Junk Email` → `outlook`, else `account-<id>`), parses new or changed files (path + mtime unchanged files are skipped; a second local copy of the same Message-ID is skipped so one email is indexed once), and upserts a bounded ledger record: stable id (`email:<account>:mid:<message-id>` or `:path:<relative-path>`), account, folder, source path/mtime, subject, sender, recipients, received time (Date header, else file mtime), and a ~320-character plain-text snippet. The full body is not stored in the ledger.
- A message is not retained in Hindsight by email sync; only what the agent later chooses to remember goes into the bank (selective retention).
- `search_mail_store` powers `email_search` and `mimir email search`: it walks every non-skipped mailbox (skips Drafts, Sent, Outbox, Deleted/Bin, Spam/Junk, Sync Issues, Notes, Tasks, RSS), parses bounded messages on demand, filters by query words (all must appear in subject/sender/body), sender substring, subject substring, and date range, and returns newest matches with a snippet centred on the match, deduped by email id. Up to 5,000 files / 128 MiB per call.
- `mimir email sync` runs the same index pass from the CLI (no daemon needed). The daemon also scans every `[email] sync_interval_secs` when `mail_root` is set (0 disables automatic scans).

## Maps (`mimir-core::maps`)

`maps_lookup` gives the harness place lookups and travel-time estimates over keyless OpenStreetMap-compatible HTTP services whose endpoints live in `[maps]`: a Nominatim-style `geocode_url` and OSRM-style route endpoints for driving, cycling and walking (the defaults are Nominatim and the OpenStreetMap.de routers, so the tool works with no setup). `MapsClient` geocodes a query (at most 3 matches, best first), passes `lat,lon` coordinates through untouched so a resolved place never needs a second lookup, and asks the router for the route between the resolved points, returning distance and duration.

Requests carry a `User-Agent` (the services' usage policies require one), time out after `[maps] timeout_secs` (default 15) and accept at most 512 KiB of response. The tool has two shapes: `place` geocodes an address; `from` + `to` (place names, addresses, or `lat,lon`; optional `mode` `walk`/`cycle`/`drive`, default drive) estimates the journey, and optional `arrive_by` or `depart_at` turns the duration into a leave-by or arrival time — rounded up to whole minutes so a leave-by time is never optimistic. The binary re-registers the builtin with the configured endpoints for both `mimir run`/`mimir chat` and rule runs.

## Triggers

A `Trigger` is a unique id, a family (`timer` / `connector` / `memory` / `reminder`), a `dedupe_key`, subscription `tags`, and a typed payload:

- `event_upcoming`: from the calendar scheduler. Fields: event id, title, start/end, location, kind (`flight` / `appointment`), attendees, document id. Dedupe key `event.upcoming:<event-id>:<starts_at unix seconds>` — an event produces one upcoming trigger per scheduled start time, so rescheduling it fires again at the new time.
- `memory_changed`: from Hindsight webhooks. Carries event type, bank, operation id, status, document id, tags, and a short summary. Dedupe key = Hindsight's `event_id`.
- `timer`: from the scheduler when an enabled timer rule's schedule is due. Carries the rule name, the schedule expression as written, and the scheduled slot in local time (offset preserved). Dedupe key `timer:<rule-name>:<slot unix seconds>` — one slot fires once. Each timer rule gets its own trigger and the rule matches only the trigger that names it.
- `email_received`: from the scheduler for new inbox mail indexed by the email sense. Carries the email id, account, folder, subject, sender address/name, received time, and snippet; tags `src:email`, `kind:email`. Dedupe key `email.received:<email-id>` — one trigger per message. Rules filter with `from` and `subject` substrings.
- `reminder_due`: from the scheduler when an internal reminder in the ledger comes due. Carries the reminder id, title, due time, notes, source/provenance label, optional Hindsight document id, and snooze count; tags `src:mimir`, `kind:reminder`. Dedupe key `reminder.due:<reminder-id>:<due_at unix seconds>` — one firing per due time, and a snooze (which moves `due_at`) re-arms it.

Triggers are inserted into the ledger with a unique `dedupe_key`; a duplicate submit is ignored. The daemon worker processes up to `daemon.worker_concurrency` triggers at once (default 4) and marks each processed; triggers left unprocessed before a shutdown are re-queued at startup. Evaluations of the same rule are serialized with a per-rule async lock, so two triggers matching one rule cannot both pass the cooldown check and fire twice; different rules run concurrently.

## Rules, scoring, policy

A rule is one `.toml` file in the rules directory (see `docs/rules.md` for all fields). The engine evaluates every enabled rule whose trigger selector matches:

1. **Cooldown** (`rule.cooldown` against `rule_state.last_fired_at`) — skipped before any evidence work.
2. **Evidence** — if the rule declares `evidence`, the engine runs `recall` (query template + tag filter + token budget + budget, default `low`) and reads the named `mental_model` (Hindsight's precomputed living document; cheap).
3. **Score** (`mimir-agency::scoring`) — deterministic: `0.3 + 0.4*urgency + 0.2*evidence + 0.1*mental_model`, clamped to `0..=1`. The rule's cooldown and mode come from the learning adjustment (see below). Urgency bands for events: ≤2h → 1.0, ≤6h → 0.8, ≤24h → 0.5, ≤72h → 0.2, else 0.1; memory changes → 0.3; timer slots → 0.5; due reminders → 1.0; received emails → 0.6. Evidence = `min(1, count/5)`.
4. **Policy** (`mimir-agency::policy`) — order: cooldown → mode → `min_score` → quiet hours. Modes are `managed` (default; draft waits in the inbox), `autonomous` (safe deliveries proceed; consequential deliveries are routed to the inbox unless `actions.allow_autonomous_side_effects` is enabled or that outcome kind is listed in `actions.autonomous_outcomes`, e.g. `["calendar_event"]`), and `prohibited` (record the decision, do nothing). Legacy names `suggest` / `notify` / `ignore` still parse as aliases. Quiet hours downgrade `autonomous` to `managed`.
5. **Action** — `agent_run` (bounded harness with an allow-listed tool subset; goal and title are `{{var}}` templates over the trigger) or `notify` (fixed templates). Drafting uses `[context]` packs gathered in Rust before the run (`calendar_window` from the ledger with recurring occurrences expanded and conflicts flagged, `weather` through a context provider); context blocks are injected into the prompt as `[context:<source>] …` and recorded on the decision. Proposals the agent produces (e.g. `create_reminder`) are routed through the policy decision as described below. In `managed` mode (or an `autonomous` rule whose delivery is consequential) the draft and its resolved `DeliverAction` are stored as an approval and the rule's cooldown starts; otherwise the delivery runs immediately, the outcome is retained, and the cooldown starts.

Every evaluated rule produces a `DecisionRecord` (rule name + version, score, outcome, reason, evidence list with memory ids, and context blocks). Rule failures become `failed` decisions rather than aborting other rules. `AgencyEngine::dry_run` mirrors the same evaluation for `mimir rules test` without writing the ledger, queueing approvals, delivering, or touching cooldowns; `--no-agent` stops before the harness run and reports the rendered goal.

## Approvals and feedback

Approvals are the user's inbox: pending, executed, rejected, or failed. They carry both rule suggestions and agent-proposed memory forgets (`rule_name = memory.curation`, `deliver = memory_forget`). `approve` delivers the stored `DeliverAction`, marks the approval executed, and retains a feedback document (`mimir:feedback:<approval-id>`, tags `outcome:accepted`, `rule:<name>`) with plain prose about what the user approved — skipped for memory-curation approvals, which are bookkeeping rather than a preference signal. `reject` retains the rejection (`outcome:rejected`) and delivers nothing. Automatic deliveries retain no feedback document: that a notification was sent is bookkeeping, already recorded in the operational ledger, not a user decision to learn from. Hindsight's consolidation can then synthesize observations and refresh preference mental models from this feedback.

A decision on an approval is claimed in-process before any await and the status write is a conditional transition (`pending → executed/rejected/failed`), so concurrent approve/reject requests on the same suggestion deliver at most once; the second gets a 409 conflict (or `InvalidState` from the engine). A failed delivery leaves the approval `failed` and the attempt in the outbox; the daemon retries it with backoff and `mimir retry <approval-id>` retries it immediately (`failed → executed`).

## Learning loop (`mimir-agency::learning`)

Feedback documents give Hindsight's consolidation and preference mental models a record of what the user accepts and rejects. Alongside that, Mimir applies a small, deterministic, auditable adjustment per rule from the user's recent approval decisions (`Ledger::recent_approval_outcomes`: executed/rejected approvals for the rule, newest first, look-back 5).

- Signals are the trailing streak of decisions (`RuleSignals::from_outcomes`); a `pending` or `failed` approval is not a user decision and ends the streak.
- A rejection streak of 3 stretches a non-zero rule cooldown by 2× (capped at 7 days) and downgrades an `autonomous` rule to `managed` for evaluation (`learning::adjust`, applied to a cloned rule in the engine — the loaded rule is never mutated). The adjustment note is appended to the decision reason (and dry-run report), so `mimir decisions` shows why a rule became more cautious.
- An acceptance streak of 3 makes no runtime change; `mimir rules stats` reports a promotion hint for `managed` rules. Promotion is always a user edit to the rule file.
- Evaluation reads the signals from the ledger each time, so the adjustment decays naturally as new decisions arrive; nothing needs resetting. `mimir rules stats` aggregates decision counts (`decisions`), approval counts (`approvals`), fire count and streaks for each loaded rule.

## Deliveries

A rule's draft is delivered through the typed `DeliverAction` enum: `notify` (desktop notification), `email_draft`, `calendar_event`, `home_assistant`, `memory_forget` (approved memory-curation proposals; the daemon's deliverer calls `Memory::delete_document`), and `create_reminder` (approved reminder proposals; the deliverer writes the reminder into the ledger). The engine renders the rule's optional `[deliver]` target at decision time (templates over the trigger vars plus `draft_title`/`draft_body`), so the concrete action — including a calendar event's resolved start/end and Home Assistant's rendered JSON — is stored on the approval and executed unchanged when approved. `suggest`-mode approvals are executed on approve; `notify`-mode rules execute immediately. Delivery goes through the `Deliverer` boundary (`NotifyOnly` wraps a notifier for tests; the daemon's `SystemDeliverer` dispatches to the real transports). Every attempt is recorded in the delivery outbox before the transport is called: execution failures mark an approval `failed` (or a decision `failed` in `notify` mode), schedule a retry, and never report success.

The daemon's `SystemDeliverer` (`mimir/src/delivery.rs`):
- **email_draft** writes `<actions.drafts_dir or data_dir/drafts>/<timestamp>-<slug>-<id>.eml` with `To`/`Subject` headers (CR/LF stripped) and a plain-text body. Nothing is sent.
- **home_assistant** `POST`s JSON to `{base_url}/api/services/{domain}/{service}` with a bearer token. The token comes from `actions.home_assistant.token_env` (if set) or `token`; the bearer token for CalDAV uses the same precedence.
- **calendar_event** hands the event to `CalendarWriter::create` (next section): it is stored in Mimir's ledger calendar and, when `[actions.calendar]` is configured, rendered as a single-`VEVENT` iCalendar document (`LOCATION` included, RFC 5545 text escaping, UTC times) and `PUT` to `{actions.calendar.url}/{key}.ics` with `If-None-Match: *`.
- Secrets in `actions` config are redacted in `Debug` output; token/password values are read from environment variables when a `*_env` name is configured.

## Calendar write (`mimir/src/calendar_write.rs`)

Mimir keeps its own calendar in the ledger's `events` table, so it can create appointments with no external dependency, and mirrors them into a CalDAV calendar when one is configured.

- `CalendarWriter::create` takes a validated `NewCalendarEvent` (title ≤ 200 chars on one line, optional location ≤ 300, description ≤ 2 000, end strictly after start, duration ≤ 30 days, start ≤ 5 years ahead; `mimir-agency::event::NewCalendarEvent`) and derives a deterministic VEVENT key from the account and the event's fields (`mimir-<16 hex>`). It pushes the event to `[actions.calendar]` when configured, then retains the Hindsight calendar document (`mimir:calendar:<account>:<key>`, tags `src:calendar` plus the event's domain/kind tags, prose from `CalendarEvent::to_retain_doc`) and upserts the ledger record carrying the resource `href`.
- Because the key is deterministic, a retried delivery updates the same event instead of duplicating it, and a later CalDAV sync of the same calendar merges into the same record — provided the sync uses the same account label (`[actions.calendar] account`, default `mimir`). A CalDAV failure leaves nothing stored, so the outbox retry creates it cleanly.
- Created events are ordinary ledger events: `calendar_search`, `mimir events`, `event_upcoming` rules and the `calendar_window` context pack see them immediately, and they are retained in Hindsight as calendar documents.
- The `create_calendar_event` tool is direct in interactive runs (`mimir run`/`mimir chat`), so the event is created immediately. Inside a rule run the tool is wrapped by `ProposedCreateCalendarEventTool`, which records a `DeliverAction::CalendarEvent` proposal (location included) for the engine to route through the rule's policy: `managed` rules inbox it as `Create calendar event: <title>`, `autonomous` rules apply it when `calendar_event` is allowed by `actions.autonomous_outcomes` (or `allow_autonomous_side_effects`).
- `mimir calendar add <title> --at <RFC 3339>` (`--in <duration>`, `--duration`, `--ends-at`, `--location`, `--description`) creates an event from the CLI through the same validated writer — no daemon or LLM needed — which is also the deterministic way to backfill an appointment.
- `mimir doctor` reports the `calendar` check: local-only, or CalDAV write-back with credentials resolved.

## Delivery outbox (`mimir-agency::outbox`)

Deliveries are persisted before they are attempted. `AgencyEngine` writes an `outbox` row (rule, trigger, title, body, concrete `DeliverAction`, optional `approval_id`, attempts, `next_attempt_at`, `last_error`) and then attempts the transport once:

- On success the row becomes `delivered`; for an approval-linked delivery the approval transitions to `executed` and acceptance feedback is retained. An autonomous delivery retains no feedback document: a sent notification is bookkeeping, not a user decision.
- On failure `attempts` is incremented, the truncated error is stored, and the next attempt is scheduled with exponential backoff — 60 s, 2 min, 4 min, 8 min, capped at 1 hour (`outbox::backoff`). After 5 failed attempts (`OUTBOX_MAX_ATTEMPTS`) the row becomes `failed` and is not retried automatically.
- The daemon scheduler runs `AgencyEngine::retry_due_outbox` each tick (up to 20 due entries): pending rows with `next_attempt_at <= now` are attempted, approval-linked retries share the approval in-flight claim so they never race a manual decision, and a successful retry completes a `failed` approval and retains its feedback.
- `mimir retry <approval-id>` calls `POST /retry/{id}` to attempt a failed approval immediately, bypassing the backoff; a `failed` (given-up) outbox row is reopened first. `mimir outbox` lists pending and failed entries, `/status` reports `outbox_pending` / `outbox_failed`, and `mimir doctor` fails its `outbox` check when any delivery gave up.

Retries are at-least-once: if the transport failed after the remote side already accepted the call (a lost response), the retry may apply it twice. Email drafts are files and Home Assistant services are service calls; calendar events are keyed by content so a retried delivery updates the same event instead of creating a second one.

## Operational ledger (`mimir-agency::ledger`)

A small SQLite database at `<data_dir>/ledger.sqlite` (WAL). It stores only what the system needs to run safely — never knowledge:

| Table | Purpose |
|---|---|
| `events` | Typed calendar records (minimal fields a rule keys on), plus `href` (CalDAV resource href, used to match server-reported deletions), `timezone`/`exdates_json`/`overrides_json` for recurring series, and `triggered_at`. Events Mimir creates itself (account `mimir` unless `[actions.calendar] account` says otherwise) live in the same table, so they take part in search, triggers and context packs. Re-upserting an event keeps `triggered_at` unless `starts_at` changed; recurring masters are never marked triggered and are expanded per occurrence by the scheduler. |
| `emails` | Email sense index: stable id, account, folder, source path + mtime (to skip unchanged files), message-id, subject, sender, recipients, `received_at`, snippet, `ingested_at`, `notified_at` (set when the scheduler emitted or deliberately suppressed the trigger). Bounded metadata only — no full bodies. |
| `reminders` | Mimir's own scheduler items: title, notes, `due_at`, status (`pending` / `fired` / `done` / `cancelled`), source/provenance label and optional Hindsight document id, `fired_at`, `snooze_count`, timestamps. Pending reminders become `reminder_due` triggers when due; firing is a conditional `pending → fired` update on the due time, so a concurrent snooze is never clobbered, and snoozing re-arms the reminder as `pending` at the new due time. |
| `triggers` | Deduped trigger inbox (`dedupe_key` unique) + processed marker. Payload stored as JSON. |
| `decisions` | Audit: trigger, rule, version, score, outcome, reason, evidence JSON, context-block JSON. |
| `approvals` | Inbox: title, body, status, deliver action JSON, evidence JSON, timestamps. |
| `outbox` | Persisted delivery attempts: rule/trigger/title/body, deliver action JSON, optional `approval_id`, status (`pending` / `delivered` / `failed`), `attempts`, `next_attempt_at`, `last_error`, timestamps. |
| `rule_state` | Per-rule `last_fired_at` and `fire_count` (cooldowns). |
| `webhook_events` | Hindsight webhook `event_id` dedupe. |
| `kv` | Cursors (the per-account CalDAV `sync-token`). |

Timestamps are stored as RFC 3339 text. All queries are parameterised; the schema is applied idempotently at open, and `Ledger::open` runs small column migrations (e.g. adding `events.href`, `events.timezone`, `events.exdates_json`, `events.overrides_json`) for ledgers created by earlier versions.

Retention: the daemon runs `Ledger::prune` at startup and then hourly (`RetentionPolicy::default()`): processed triggers older than 30 days, webhook dedupe rows older than 30 days, decisions older than 180 days, done/cancelled reminders older than 180 days, finished (delivered or failed) outbox entries older than 180 days, and email index records older than 90 days are deleted. Pending triggers, events, open reminders, pending outbox entries, approvals, rule state and cursors are never pruned. Pruning old dedupe rows is safe because calendar occurrences and timer slots are far in the past by then and Hindsight does not redeliver day-old webhooks.

## Scheduler

Every `daemon.scheduler_interval_secs` (and once at startup), the scheduler asks the ledger for non-cancelled events with `starts_at` in `(now, now + calendar_lookahead_hours]` that have never been triggered. Each becomes an `event.upcoming` trigger; the engine submit dedupes by key, and the event is marked triggered. If submit fails the event stays untriggered and is retried next tick. When a sync moves an event's `starts_at`, `upsert_event` clears `triggered_at` and the start-time component of the dedupe key makes the new time a fresh trigger; an unchanged re-sync keeps the event triggered.

Recurring events are expanded at scheduling time rather than stored per occurrence: the ledger query also returns recurring masters, and `CalendarEvent::occurrences_between` expands the RRULE inside `(now, now + lookahead]` (see below), removes EXDATEs and cancelled overrides, and applies RECURRENCE-ID overrides (including moved times inside the window). Each occurrence becomes an `event.upcoming` trigger whose dedupe key includes its start time, so it fires once per occurrence and a moved occurrence gets a fresh trigger. Expansion is timezone-aware (`TZID` stored with the event) so a 09:00 local meeting stays at 09:00 across DST changes. The supported RRULE subset lives in `mimir-calendar::rrule`: `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY`, `INTERVAL`, `COUNT`, `UNTIL`, `BYDAY` (plain weekday codes), `BYMONTHDAY`, `BYMONTH`, `WKST`, bounded to 256 occurrences per window and 20,000 periods with fast-forwarding for old series. Unsupported parts (e.g. `BYSETPOS`, ordinal `2MO`) fall back to treating the series as its single master occurrence.

The same tick evaluates due internal reminders (`due_reminder_triggers`, capped at 50 per tick): pending reminders with `due_at <= now`, but only while at least one enabled `reminder_due` rule exists so a due reminder is never consumed silently. Each becomes a `reminder_due` trigger submitted through the engine and marked fired (conditionally on its due time). Reminders are managed by the CLI (`mimir reminders`) or the typed `create_reminder` tool; their bounds (title ≤ 200 characters, notes ≤ 2000, due time no more than an hour in the past or five years ahead) are validated when the reminder is built.

The same tick evaluates email triggers (`due_email_triggers`) for an enabled `email_received` rule: unnotified inbox emails received within `[email] trigger_window_hours` (default 72) become `email_received` triggers; older or non-inbox rows are returned as stale and marked notified without firing, so a first sync of existing mail never floods the inbox. When `[email] mail_root` is configured the daemon also syncs the mail store every `sync_interval_secs` before evaluating triggers.

The same tick evaluates the active timer rules (`mimir-agency::schedule` + `due_timer_triggers`) with the clock's local offset. Schedules are parsed deterministically in Rust: a wall-clock time on selected weekdays (`08:00`, `weekdays 08:00`, `mon,thu 18:30`) or a UTC-aligned interval (`every 6h`). Wall-clock slots are due only within a 10-minute grace window (`CLOCK_GRACE_SECS`), so a missed time is skipped rather than fired late; interval slots are due for the whole slot. Each due rule yields a `timer` trigger whose dedupe key is `timer:<rule-name>:<slot unix seconds>`, submitted through the engine like any other trigger. Because the scheduler reads the engine's current rule snapshot each tick, `mimir reload` applies schedule edits without a restart. The tick also runs the due delivery-outbox retries (`retry_due_outbox`, up to 20 per tick).

## Hindsight webhook receiver

`POST /hooks/hindsight` accepts Hindsight's `retain.completed`, `consolidation.completed`, and `memory_defense.triggered` deliveries:

- If `daemon.webhook_secret` is set, the receiver verifies `X-Hindsight-Signature-V2` (`t=<unix>,v1=<hex>` over `<timestamp>.<body>`, ±300 s tolerance) when present, falling back to `X-Hindsight-Signature` (`sha256=<hex>` over the raw body) when only v1 is sent — a stale v2 is never rescued by a valid v1. Both use constant-time MAC verification. Missing/malformed signatures return 401.
- Deliveries whose `bank_id` differs from `memory.bank` are ignored (`{"ignored": true}`) rather than entering this daemon's memory context.
- Event ids are deduped in `webhook_events` (a retry returns `{"duplicate": true}`).
- The event is converted to a `memory_changed` trigger carrying the document's tags, so rules can subscribe to tags of interest (`trigger.tags` intersects the event's tags). An extra `src:hindsight` tag is added.

If no secret is configured the receiver logs a warning at startup and accepts unverified requests — acceptable only because the daemon binds loopback by default. Set a secret and register the webhook with Hindsight for anything else.

## Daemon HTTP API

Loopback HTTP on `daemon.listen` (default `127.0.0.1:7777`), no auth beyond loopback binding:

| Route | Purpose |
|---|---|
| `GET /status` | Version, bank, rules count, pending approvals, outbox pending/failed counts. |
| `POST /shutdown` | Graceful shutdown (also Ctrl-C / SIGTERM). |
| `GET /inbox` | Pending approvals (`?all=true&limit=N` for history). |
| `POST /approve/{id}` · `POST /reject/{id}` | Decide a suggestion. 404 unknown, 409 not pending or already being decided. |
| `POST /retry/{id}` | Retry a failed approval's delivery immediately. 404 unknown, 409 not failed (or already being decided), 502 transport failure. |
| `POST /ingest/calendar` | Body `{events, deleted}`. Retain each non-cancelled event's document, then upsert the typed record; a cancelled event tombstones the stored record and deletes its memory document; each `deleted` entry (`{account, href}`) does the same for a server-reported deletion. Memory is changed first, so a Hindsight outage leaves the record in place for a retry. Response: `{stored, cancelled, deleted}`. |
| `GET /events` | Stored calendar events. |
| `GET /decisions?limit=N` | Audit log with evidence. |
| `POST /trigger` | Submit a trigger JSON (manual/testing). |
| `POST /reload` | Re-read the rules directory and swap the active rule set (also on SIGHUP). Invalid TOML is rejected and the working rules stay in place. |
| `POST /hooks/hindsight` | Webhook receiver (above). |

The CLI (`mimir/src/client.rs`) is a typed client for this API. `mimir run`/`chat`/`memory`/`rules`/`calendar parse` talk to Hindsight and the config directly without needing the daemon.

## Harness and tools

`mimir-core::harness::Harness` is a bounded tool loop: system prompt (role/goals only), user turn with task + context blocks, up to `max_rounds` LLM calls with tools, tool outputs fed back (unknown tools and malformed arguments return error text to the model instead of failing), a wall-clock budget, and a final tool-free call when the round budget is exhausted. The wall-clock budget bounds both LLM calls and tool calls (`timeout_at`): a tool that outlives the budget is cancelled and an error is returned to the model. The same tool may be called at most `agent.max_calls_per_tool` times per run (default 3) — beyond that the model is told to answer with what it already has, which stops loops on slow memory lookups. Progress events (`ToolStarted` / `ToolFinished`) go to an optional observer — the CLI prints them to stderr and the daemon logs them — so slow memory lookups never look frozen. Tool outputs are capped before entering the model context.

Builtin tools: `memory_recall`, `memory_reflect`, `memory_remember`, `get_current_time`, `get_weather` (wttr.in), `maps_lookup` (geocoding and travel times), plus the binary-level `calendar_search`, `create_calendar_event` (adds an event to the calendar after the same validation the deliverer uses), `create_reminder` (validated reminder creation with either an RFC 3339 `due_at` or an `in` duration; source recorded as `tool`), `memory_forget` (queues a forget proposal as a pending approval; it refuses `mimir:feedback:…` and `mimir:calendar:…` ids), and `email_search` (searches the local Apple Mail store on demand; registered and included in the default set only when `[email] mail_root` is configured). The free-form harness and a rule with an empty `tools` list use the fast default set (`memory_recall`, `memory_remember`, `memory_forget`, `get_current_time`, `get_weather`, `maps_lookup`, `calendar_search`, `create_calendar_event`, `create_reminder`, plus `email_search` when configured); `memory_reflect` is opt-in because Hindsight's reflect agent can take minutes. `memory_remember` refuses to overwrite Mimir-managed document ids (`mimir:calendar:…`, `mimir:feedback:…`), so the model cannot break calendar sync or feedback bookkeeping. Tools are typed Rust modules with validated arguments and bounded output — not a generic bridge. `memory_recall` always uses Hindsight budget `low` (no model-facing budget knob — letting the model escalate just made turns slower) and returns compact snippets (≤25 results, ~280 chars each) so more ranked facts survive the tool-output cap. Hindsight's local cross-encoder reranker dominates recall latency, so the local Hindsight instance is configured with per-budget candidate caps (low 50 / mid 100 / high 300), 4 ONNX threads, 256-token candidate pairs, and the int8 quantized MiniLM-L-6 cross-encoder — recall takes ~1.5–3 s instead of 8–33 s. Tool arguments are plain JSON Schema; the LLM client uses OpenAI-compatible function calling and keeps wire types inside `mimir-core::llm`.

Daemon-triggered runs (`AgentRunner`) get the subset of tools the rule allows, the rule's rendered goal, and a context pack built from the gathered evidence plus the preference mental model content. If a rule's tool list is empty, the default tool set is used; if no listed tool is registered, the run fails clearly.

**Structured proposals from rule runs.** Inside a rule run, `create_reminder` and `create_calendar_event` are wrapped by `ProposedCreateReminderTool` and `ProposedCreateCalendarEventTool`: instead of acting they validate the arguments and record a typed `DeliverAction::CreateReminder` / `DeliverAction::CalendarEvent` in a per-run buffer (reminder proposals carry provenance `rule:<name>`). `HarnessRunner` returns those in `AgentRunOutput::proposals`. The engine routes proposals through the same policy/approval machinery as deliveries: for an `autonomous` rule, safe proposals (reminders have `is_consequential() == false`) run immediately through the outbox and the deliverer, while consequential proposals (calendar events) queue as inbox approvals unless `actions.allow_autonomous_side_effects` is set or the kind is allowed by `actions.autonomous_outcomes`; for a `managed` rule (including quiet-hours and learn-downgraded rules) every proposal becomes its own inbox approval (`Create reminder: <title>`, `Create calendar event: <title>`, with the concrete action as `deliver`) alongside the main suggestion, and approving it executes it through the outbox/deliverer. A reminder approved after its proposed due time is still created (pending) and fires on the next tick. Interactive `mimir run`/`mimir chat` keeps the direct tools (immediate reminder and event creation) because the user is present. `mimir rules test` lists the proposals a run would produce and marks a would-be-autonomous outcome as `would_manage` when a consequential proposal is gated. Other side-effecting tools stay direct: `memory_forget` always queues its own approval, and `memory_remember` writes immediately by the curation rule.

The CLI `run`/`chat` path uses the full registry and prepends a preference-mental-model context block when the `preferences` model exists (a 404 is silently ignored). Chat is conversation, not memory: it retains nothing by default. With `--remember` it retains each exchange as its own document, `mimir:chat:<session>-<turn>`, so Hindsight never sees a batch with a repeated `document_id` and each exchange is extracted once.

## Security notes

- API keys are redacted in `Debug` implementations for the LLM and Hindsight clients.
- `mimir init` writes the config with mode 0600 on Unix.
- Notifications escape AppleScript string literals and strip newlines.
- Weather location is percent-encoded into the wttr.in path.
- The daemon has no remote auth: keep `daemon.listen` on loopback and configure `webhook_secret` before exposing the webhook endpoint.

## Deliberate simplifications (slice 0)

- Recurrence expansion covers the documented RRULE subset; unsupported parts fall back to the single master occurrence rather than approximating. A recurring series' Hindsight document is retained once for the series; individual occurrences are not separately retained.
- Hindsight `recall` latency is dominated by its local cross-encoder reranker (measured 14–33 s at `mid` on this machine, roughly proportional to the candidate count); Mimir defaults recall to `low` and bounds every harness run by `agent.max_seconds`, while the preference mental model gives the harness a cheap standing-context path.
- Calendar ingestion is an `.ics` import plus `mimir calendar sync` (CalDAV sync-collection with a stored cursor; server-reported deletions and cancelled VEVENTs tombstone the record and its memory document).
- Deliveries are notifications, email draft files, Home Assistant service calls, and CalDAV event creation; email is drafted to disk, not sent. Failed deliveries are retried by the outbox with exponential backoff (at-least-once semantics), and failed approvals can be retried immediately with `mimir retry`.
- Memory curation is remember/update writes (automatic) plus forget proposals through the inbox; the agent cannot forget without approval, and Mimir-managed documents are protected from agent writes. The remaining structured LLM proposals slice is in `docs/roadmap.md`.
- The email sense reads Apple Mail's local store only (no IMAP yet) and indexes inbox mail; `email_search` scans the local store on demand rather than storing full bodies in the ledger, and email sync does not retain messages in Hindsight by itself.
- Structured proposals cover `create_reminder` and `create_calendar_event` from rule runs; other side-effecting tools keep their dedicated behaviour (`memory_forget` always queues an approval, `memory_remember` writes directly). Adding a new proposal type means adding a `DeliverAction` variant with a deliverer implementation and a proposing tool wrapper.
- Mimir's own calendar lives in the ledger; without `[actions.calendar]` a created appointment stays local (searchable, triggers rules, retained to Hindsight) and is not pushed to an external calendar. Calendar ingestion is still an explicit `mimir calendar import`/`sync`, so an externally created event is not seen in Mimir until re-synced.
- `maps_lookup` uses the public keyless OpenStreetMap services: Nominatim asks for at most one request a second and OSRM's public routers are best-effort, so it is fine for the handful of lookups an agent run makes but is not a routing backend for bulk work; point `[maps]` at your own or a paid endpoint if you need that.
- Reminders are Mimir-owned ledger items delivered through a rule (`reminder_due`, usually the autonomous notify rule from `mimir init`) rather than a hard-coded notification path; they are not synced to CalDAV and do not recur.
