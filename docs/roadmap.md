# Roadmap and design direction

Mimir is a local Rust daemon that remembers and acts. It uses **Hindsight** as its memory and knowledge system (read and write), **an LLM** as its intelligent core, and **SQLite** for operational state. The Rust host owns triggers, rules, context gathering, scoring, policy, approvals, execution and audit. The LLM is a capability behind narrow typed interfaces — it drafts prose, interprets fuzzy input into Rust-validated types, and may call a small set of typed Rust tools; it never owns state, permissions or side effects.

Two principles guide what gets built:

- **Rust first, LLM as the intelligent core.** When a workflow needs the model (writing a brief, reading intent, spotting something non-obvious), the LLM does that step inside a box. Whenever a pattern repeats, it graduates into deterministic Rust code. Capabilities are typed Rust modules and tools with validation and bounds — not a generic bridge (no MCP for calendar or system access).
- **Hindsight is read-write.** Mimir both reads memory and curates it as it runs: retaining new facts, updating/replacing documents, and forgetting documents that are wrong or no longer wanted. Mimir implements only what Hindsight does not do well enough; knowledge features stay in Hindsight.

## Current state

- **Memory:** Hindsight (`Memory` trait: retain / recall / reflect / mental model / delete). Documents use stable ids and namespaced tags; feedback documents close the approval loop. Remember and update are automatic (`memory_remember`, event/feedback documents; replacing by document id), forgets proposed by the agent are inboxed as `memory_forget` approvals, and `mimir memory forget` deletes directly when the user asks. Mimir-managed document ids (`mimir:calendar:…`, `mimir:feedback:…`) are protected from agent writes and forget proposals.
- **Senses:** calendar `.ics` import, CalDAV sync (incremental, deletions, cancellations), recurring events (bounded TZID-aware RRULE expansion with EXDATE/RECURRENCE-ID overrides), Apple Mail email sense (deterministic `.emlx`/MIME parsing, ledger inbox index with `email_received` triggers, on-demand search over received mail), internal reminders (ledger-backed due times, snooze, provenance), timer rules, Hindsight webhooks.
- **Agency:** TOML rules (`event_upcoming`, `timer`, `memory_changed`, `reminder_due`, `email_received`), evidence via Hindsight recall + mental models, deterministic context packs (`calendar_window`, `weather`), deterministic score, policy (`managed` / `autonomous` / `prohibited`, quiet hours, cooldowns, min score), structured agent proposals routed through policy, learning loop (decision streaks stretch cooldowns and downgrade autonomy; `mimir rules stats`), bounded agent harness, concurrent worker.
- **Hands:** notification, email draft file, Home Assistant service call, CalDAV event creation; consequential deliveries need approval unless `actions.allow_autonomous_side_effects` is enabled. Every attempt is persisted in the delivery outbox with exponential-backoff retries, `mimir outbox`, and `mimir retry`.
- **Tools:** typed Rust tools — `memory_recall`, `memory_reflect` (opt-in), `memory_remember`, `memory_forget` (forget proposal queued for approval), `get_current_time`, `get_weather`, `calendar_search`, `create_reminder`, `email_search` (searches the local Apple Mail store on demand when configured).
- **Operations:** ledger migrations + pruning, `mimir rules test` dry-run, `mimir rules stats` learning view, `mimir outbox` + `mimir retry` delivery reliability, `mimir init` with generated webhook secret, example rules, doctor/status/inbox/approvals.

## Senses roadmap

| Sense | State | Next |
|---|---|---|
| Calendar (`.ics`, CalDAV, recurring) | Done | Further calendar work only as needed (alarms, conflicts are already used by context packs) |
| Internal reminders / tasks | Done (reminders) | Ledger-backed reminders with due times, snooze, provenance; `reminder_due` trigger; typed `create_reminder` tool; CLI `mimir reminders`. Next in this sense: recurring reminders/tasks with checklists, optional CalDAV sync, and email-driven reminder proposals |
| Email (Apple Mail local store) | Done (v1) | Deterministic `.emlx`/MIME parsing (`mimir-mail`), ledger inbox index with `email_received` trigger (`from`/`subject` filters), typed `email_search` over received mail (full local store, on demand), `mimir email sync/list/search`. Next: IMAP ingestion for mail not in Apple Mail, automatic selective retention of trigger-matched mail into Hindsight, and richer sender/label filters |
| Contacts, files/documents, feeds/RSS, finance/orders, health | Later | Each added as a deterministic Rust parser with its own typed trigger and tests |

## Agency roadmap

1. **Context packs (done, extend as needed):** Rust gathers facts before the agent runs — calendar windows with conflict flags, weather — injected into the prompt and recorded in the decision. Future packs: reminders due, email threads, travel advisories (when a source is chosen).
2. **Typed tools (done, extend):** `calendar_search` over the ledger; `email_search` over the local Apple Mail store; more read-only tools only where model-chosen lookups help. Every tool is typed, bounded and audited.
3. **Memory curation (done):** remembers and updates are automatic (`memory_remember` writes immediately and replaces by document id; Mimir-managed ids are protected), forgets proposed by the agent are queued as inbox approvals (`DeliverAction::MemoryForget`, delivered through the outbox, no preference-feedback document); calendar deletions remove their documents; source tags and stable document ids give provenance; Hindsight's own extraction/consolidation/mental models/directives carry fuzzy knowledge. Next: richer provenance tags on curated facts and superseding hints if use shows a need.
4. **Internal reminders (done):** ledger-backed reminders with a `reminder_due` trigger, snooze/done/cancel, CLI `mimir reminders`, and the typed `create_reminder` tool — also the foundation for "remind me when tickets go on sale in 3 days" from an email.
5. **Learning loop (done):** per-rule outcome counters (decisions by outcome, approvals by status), trailing acceptance/rejection streaks; a rejection streak of 3 stretches a non-zero cooldown 2× (capped at 7 days) and downgrades `autonomous` to `managed` at evaluation time with the reason audited; acceptance streaks hint promotion in `mimir rules stats`; Hindsight feedback documents continue to feed preference learning. Next: tune thresholds or learn from ignore/skip signals if the data warrants it.
6. **Structured LLM proposals (done):** side-effecting tools used inside a rule's agent run (currently `create_reminder`) no longer act directly: the harness returns typed proposals (`AgentRunOutput::proposals`) and the engine routes them through the rule's policy — safe proposals apply automatically (through the outbox) for `autonomous` rules, consequential ones and every `managed`-rule proposal queue as inbox approvals (`deliver=create_reminder`); `mimir rules test` reports them. Interactive CLI sessions keep direct tool behaviour.
7. **Delivery reliability (done):** persisted outbox with exponential-backoff retry for notifications, email drafts, Home Assistant and CalDAV deliveries (5 attempts, at-least-once); daemon retry pass each scheduler tick; `mimir outbox`; `mimir retry <approval-id>`; failures surfaced in `/status` and `mimir doctor`.

## Delivery order

1. **Slice 1 (done):** policy rename to `autonomous` / `managed` / `prohibited` with consequential-delivery guardrails; context-pack framework (`calendar_window`, `weather`); typed `calendar_search` tool; memory write/forget basics (`mimir memory forget`, opt-in `memory_forget`).
2. **Slice 2 (done):** internal reminders + `reminder_due` trigger + `create_reminder` + `mimir reminders`; memory curation (remember/update automatic, forgets inboxed through approvals).
3. **Slice 3 (done):** Apple Mail local-store email sense, `email_received` trigger, `email_search` tool, `mimir email` CLI.
4. **Slice 4 (done):** learning loop and delivery outbox/retry.
5. **Slice 5 (done):** structured LLM proposals from rule agent runs, routed through rule policy and inbox approval.

## Deliberate limits

- No generic MCP bridge: integrations are typed Rust modules with explicit bounds; the calendar is read from Mimir's ledger, not fetched by the model.
- LLM output is never trusted for control flow: context packs, scoring, policy, approvals and delivery are Rust decisions; LLM prose is drafted from gathered facts.
- Email is drafted to disk, not sent; Home Assistant and CalDAV calls are single-shot until the delivery outbox exists.
- Recurrence expansion covers the documented RRULE subset and falls back to the single master occurrence otherwise.
- The ledger holds operational state only; knowledge lives in Hindsight.
