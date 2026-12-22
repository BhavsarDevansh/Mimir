# Mimir implementation context

Orientation for contributors and agents working on the current codebase (post-rethink, slice 0). The previous SQLite knowledge-graph implementation and its docs were removed from the workspace in the `feat/rethink-slice-0` branch; their history remains in git. `VISION/` is kept as historical product thinking.

## What Mimir is now

A local daemon + CLI that integrates Hindsight as its memory and acts on that memory. Hindsight owns storage, extraction, consolidation, recall, reflect, mental models, and documents. Mimir owns ingestion adaptation, triggers, rules, scoring, policy, action execution, approvals, audit, and feedback.

Read `docs/architecture.md` first for the design, `docs/roadmap.md` for the direction and next slices, and `docs/rules.md` / `docs/cli.md` as reference material.

## Workspace layout

- `mimir/` — binary crate: clap CLI (`cli.rs`, `commands.rs`), daemon (`daemon.rs`), loopback HTTP API (`server.rs`), typed daemon client (`client.rs`), delivery transports (`delivery.rs`), calendar writes (`calendar_write.rs`), external context provider (`context_provider.rs`), ledger-backed tools (`tools.rs`), harness bridge (`harness_runner.rs`), ICS import helper (`calendar_import.rs`), mail store scanner (`mail_source.rs`), end-to-end test (`tests/slice0_e2e.rs`).
- `mimir-core/` — `config.rs` (config + env overrides + example TOML), `llm.rs` (OpenAI-compatible client), `harness.rs` (bounded tool loop), `maps.rs` (geocoding/travel-time client + `maps_lookup` tool), `tools/` (trait, registry, builtin tools).
- `mimir-memory/` — `types.rs` (Mimir-owned memory types + validation), `conventions.rs` (document-id and namespaced tag helpers), `memory.rs` (`Memory` trait), `hindsight.rs` (REST adapter), `fake.rs` (in-memory double).
- `mimir-agency/` — `trigger.rs`, `event.rs`, `rule.rs`, `schedule.rs`, `context.rs`, `scoring.rs`, `policy.rs`, `ledger.rs`, `engine.rs`, `actions.rs`, `feedback.rs`, `scheduler.rs`, `webhook.rs`, `clock.rs`, `error.rs`.
- `mimir-calendar/` — `ical.rs` (VEVENT parsing, UTC/TZID resolution), `caldav/` (CalDAV client, XML parsing).

## Standing rules

- `#![deny(unsafe_code)]` at every crate root; no `unsafe`, no `std::env::set_var`.
- Logic lives in Rust; the LLM is bounded to synthesis and proposals. Prompts carry role/goals only.
- The memory boundary is `mimir_memory::Memory`; Hindsight wire types stay inside `mimir-memory::hindsight`.
- Retention hygiene: content is human prose, bookkeeping goes in `context`/`metadata`, document ids are `mimir:<source>:<stable-id>`, tags are namespaced lowercase slugs.
- The SQLite ledger stores operational state only (events, triggers, decisions, approvals, rule state, webhook dedupe) — never knowledge.
- Keep `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`, and `cargo test --workspace` clean.
- Bump the workspace version (`[workspace.package] version` in the root `Cargo.toml`) for every change set.

## Data flow in one line

calendar `.ics` → typed `CalendarEvent` + Hindsight document (same stable id) → scheduler emits `event.upcoming` trigger → matching rule gathers evidence (`recall` + `mental_model`) and Rust context packs (`calendar_window`, `weather`) → deterministic score → policy (`managed` default; `autonomous` downgraded in quiet hours or for consequential deliveries; `prohibited`) → `agent_run` or `notify` draft → inbox approval (or safe autonomous delivery) → typed delivery → feedback document retained → Hindsight consolidation learns preferences.

## Known follow-ups

The current direction and delivery order live in `docs/roadmap.md` (structured LLM proposals).

The email sense spans `mimir-mail` (deterministic `.emlx`/MIME parsing), `mimir-agency::email` (EmailRecord + stable ids), the ledger's `emails` table, and `mimir/src/mail_source.rs` (Apple Mail-store sync and on-demand search). `mimir email sync/list/search` and the `email_search` tool sit on top; the daemon scans on `[email] sync_interval_secs` and emits `email_received` triggers for fresh inbox mail.

Internal reminders live in `mimir-agency::reminder` and the ledger's `reminders` table; `due_reminder_triggers` emits a `reminder_due` trigger only while an enabled `reminder_due` rule exists, and the CLI (`mimir reminders`) plus the typed `create_reminder` tool (in `mimir/src/tools.rs`) create and manage them.

The learning loop lives in `mimir-agency::learning`: the engine reads recent approval outcomes from the ledger on each evaluation and applies a deterministic, audited adjustment (rejection streak stretches cooldowns and downgrades `autonomous` to `managed`; acceptance streaks surface as promotion hints in `mimir rules stats`).

Deliveries go through the outbox (`mimir-agency::outbox` + the ledger's `outbox` table): every attempt is persisted before the transport call, failures schedule exponential-backoff retries handled by `AgencyEngine::retry_due_outbox` each scheduler tick, and `POST /retry/{id}` / `mimir retry` retries a failed approval immediately.

Memory curation: remembers/updates are automatic through `memory_remember`; `memory_forget` is a binary ledger-backed tool that only queues a `memory_forget` approval (rule `memory.curation`), which the engine executes through the deliverer as `Memory::delete_document` when approved. Memory-curation approvals skip preference-feedback documents.

Structured proposals: in rule runs `HarnessRunner` swaps `create_reminder` and `create_calendar_event` for `ProposedCreateReminderTool` / `ProposedCreateCalendarEventTool`, which record `DeliverAction::CreateReminder` / `DeliverAction::CalendarEvent` proposals into `AgentRunOutput::proposals`; the engine applies safe proposals automatically for `autonomous` rules and queues approvals for `managed` rules (or consequential proposals, unless `actions.autonomous_outcomes` lists that outcome kind). `SystemDeliverer` executes `CreateReminder` by writing a `Reminder::from_proposal` into the ledger. Interactive CLI runs keep the direct tools.

Calendar writes: `CalendarWriter` (`mimir/src/calendar_write.rs`) validates a `NewCalendarEvent`, derives a deterministic `mimir-<hex>` key, pushes to `[actions.calendar]` when configured, retains the calendar document in Hindsight, and upserts the ledger event (account `mimir` by default), so created events join `calendar_search`, `mimir events`, `event_upcoming` rules and context packs. `mimir calendar add` and `mimir doctor` (calendar check) sit on top.

Maps: `mimir-core::maps` implements `MapsClient` (Nominatim geocode, OSRM route per mode) and the `maps_lookup` tool over the keyless defaults, with endpoints/timeouts in `[maps]`; the binary re-registers the tool with the configured endpoints.

- Travel-aware nudges: use `maps_lookup` in a context pack so an event with a location yields a leave-by time, and connect created events to an external calendar (CalDAV write-back is implemented; daemon-side CalDAV read-back sync and updating/cancelling created events are not).
- Richer webhook-driven standing rules (currently tag-subscription `memory_changed`).
- Hindsight reranker tuning for faster recall (locally: per-budget candidate caps 50/100/300, 4 ONNX threads, 256-token pairs, int8 quantized MiniLM-L-6 — recall now ~1.5–3 s; the harness also caps repeated tool calls at 3 and bounds every run with `max_seconds`).
