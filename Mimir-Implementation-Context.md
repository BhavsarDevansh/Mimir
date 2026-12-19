# Mimir implementation context

Orientation for contributors and agents working on the current codebase (post-rethink, slice 0). The previous SQLite knowledge-graph implementation and its docs were removed from the workspace in the `feat/rethink-slice-0` branch; their history remains in git. `VISION/` is kept as historical product thinking.

## What Mimir is now

A local daemon + CLI that integrates Hindsight as its memory and acts on that memory. Hindsight owns storage, extraction, consolidation, recall, reflect, mental models, and documents. Mimir owns ingestion adaptation, triggers, rules, scoring, policy, action execution, approvals, audit, and feedback.

Read `docs/architecture.md` first for the design; `docs/rules.md` and `docs/cli.md` are reference material.

## Workspace layout

- `mimir/` — binary crate: clap CLI (`cli.rs`, `commands.rs`), daemon (`daemon.rs`), loopback HTTP API (`server.rs`), typed daemon client (`client.rs`), harness bridge (`harness_runner.rs`), ICS import helper (`calendar_import.rs`), end-to-end test (`tests/slice0_e2e.rs`).
- `mimir-core/` — `config.rs` (config + env overrides + example TOML), `llm.rs` (OpenAI-compatible client), `harness.rs` (bounded tool loop), `tools/` (trait, registry, builtin tools).
- `mimir-memory/` — `types.rs` (Mimir-owned memory types + validation), `conventions.rs` (document-id and namespaced tag helpers), `memory.rs` (`Memory` trait), `hindsight.rs` (REST adapter), `fake.rs` (in-memory double).
- `mimir-agency/` — `trigger.rs`, `event.rs`, `rule.rs`, `schedule.rs`, `scoring.rs`, `policy.rs`, `ledger.rs`, `engine.rs`, `actions.rs`, `feedback.rs`, `scheduler.rs`, `webhook.rs`, `clock.rs`, `error.rs`.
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

calendar `.ics` → typed `CalendarEvent` + Hindsight document (same stable id) → scheduler emits `event.upcoming` trigger → matching rule gathers evidence (`recall` + `mental_model`) → deterministic score → policy (`suggest` default; quiet-hours downgrade) → `agent_run` or `notify` draft → inbox approval → delivery → feedback document retained → Hindsight consolidation learns preferences.

## Known follow-ups

- Recurring-event expansion: CalDAV sync stores one record per VEVENT (first occurrence); RRULEs are parsed and retained but occurrences are not expanded.
- Additional deliver actions: calendar write-back, Home Assistant, email draft.
- Richer webhook-driven standing rules (currently tag-subscription `memory_changed`).
- Ledger pruning for long-lived installs (processed triggers, old webhook_events, and old decisions currently accumulate).
- Hindsight reranker tuning for faster recall (locally: per-budget candidate caps 50/100/300, 4 ONNX threads, 256-token pairs, int8 quantized MiniLM-L-6 — recall now ~1.5–3 s; the harness also caps repeated tool calls at 3 and bounds every run with `max_seconds`).
