# Mimir Project Rules

## What this project is

Mimir is a local proactive agent: a single Rust binary that runs as a daemon and a CLI. It integrates **Hindsight** (an external, self-hosted memory service) as its memory and acts on what that memory knows — through deterministic triggers, rules, scoring, policy, approvals, and bounded agent runs.

The workspace is small and layered. Respect the dependency direction:

| Crate | Role |
|---|---|
| `mimir` | The binary: CLI, daemon tasks, loopback HTTP API, webhook receiver. Wires everything. |
| `mimir-core` | Config, OpenAI-compatible LLM client, bounded agent harness, tool registry and builtin tools. |
| `mimir-agency` | Triggers, TOML rules, scoring, policy, SQLite operational ledger, engine, approvals, actions, scheduler, webhook verification. |
| `mimir-memory` | The `Memory` trait, Hindsight REST adapter, admin helpers, in-memory fake, document-id and tag conventions. Depends on no other Mimir crate. |
| `mimir-calendar` | iCalendar parsing and CalDAV transport. Depends on no other Mimir crate. |
| `mimir-mail` | Deterministic Apple Mail `.emlx` / RFC 822 email parsing. Depends on no other Mimir crate. |

`mimir-agency` and `mimir-core` depend on `mimir-memory`; never add a dependency from `mimir-memory` upward into agency, core, or the binary.

## Context Sources

- Read `Mimir-Implementation-Context.md` first for orientation.
- Read `docs/architecture.md` for the design; `docs/rules.md` and `docs/cli.md` are the reference for rules and commands.
- `VISION/` is historical product thinking from before the rethink. Do not treat it as the current spec; if it conflicts with `docs/architecture.md`, the docs win.

## Architecture Guardrails

These are the invariants that keep the rethink intact. A change that breaks one of them is wrong even if it compiles.

- **Hindsight is the memory.** Mimir never builds a second knowledge store. Anything a human would ask a question about — facts, people, preferences, history, documents — belongs in Hindsight.
- **The ledger is operational state only.** The SQLite database at `<data_dir>/ledger.sqlite` holds events, the email index (bounded metadata + snippet), reminders, triggers, decisions, approvals, the delivery outbox, rule state, webhook dedupe, and cursors. It is never a source of knowledge. Rule of thumb: *if a human would ask a question about it, it belongs in Hindsight; if the system needs it to run safely, it belongs in the ledger.*
- **One memory boundary.** All memory access goes through `mimir_memory::Memory` (retain / recall / reflect / mental_model). Hindsight's wire format lives only in `mimir-memory` and never leaks into agency, core, or CLI code. Evidence is referenced by opaque memory/document ids.
- **Hindsight is an external dependency.** Talk to it only through its public HTTP API. Do not fork, vendor, or patch Hindsight; keep its adapter swappable and its client types private to `mimir-memory`.
- **One personal bank, shared with other agents.** The bank (default `devansh`) is also written by other local agents, so every Mimir write must follow the conventions: document ids are `mimir:<source>:<stable-id>` via `conventions::document_id` (re-retaining replaces instead of duplicating), tags are namespaced lowercase slugs via `conventions::tag` (`src:`, `dom:`, `kind:`, `ent:`, `outcome:`, `rule:`, `feedback:`), and `RetainDoc::validate()` must pass before any network call.
- **Retention hygiene.** `content` is human-readable prose only. Bookkeeping (ids, kinds, accounts, rule names, outcomes) goes in `context` or `metadata`. Hindsight extracts content as things to remember about the user; agent bookkeeping in content poisons the bank.
- **Hard semantics stay in Rust.** Times, recurrence, amounts, flight numbers, and event classification come from deterministic parsing and live in typed operational records. Hindsight is for the fuzzy world. Never ask Hindsight for a fact Mimir already parsed.
- **The LLM is bounded.** The model only synthesizes prose, drafts suggestions, or proposes candidates. Rust owns triggers, rule matching, scoring, policy, approvals, execution, and audit. No model output directly executes an action, alters permissions, or decides control flow. Inside rule runs, side-effecting tools (e.g. `create_reminder`, `create_calendar_event`) return typed proposals that the engine routes through the rule's policy and the inbox; read-only tools and direct user-facing CLI runs are the only exceptions.
- **Rules are data.** Proactive behaviour lives in versioned TOML rule files (one rule per file). The engine provides generic machinery; do not hard-code individual rules in Rust.
- **Loopback and secrets.** The daemon listens on loopback by default and has no remote auth. Keep it that way; when `daemon.webhook_secret` is configured, verify Hindsight signatures (prefer the timestamped v2 header) and never bypass verification. Never log or `Debug`-print API keys or webhook secrets; never write test data to the personal bank (use a throwaway bank and delete it).

## Build and Verification

Run all of these before committing:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The end-to-end suite (`mimir/tests/slice0_e2e.rs`) spawns the real `mimir` binary against a wiremock Hindsight + LLM backend and exercises the full flight journey, CalDAV sync, hooks, doctor, reload, run/chat, and memory commands. Run it explicitly when touching the CLI, daemon, or wiring:

```bash
cargo test -p mimir --test slice0_e2e
```

Live checks against the running Hindsight (`http://127.0.0.1:8888`) are for manual verification only, never for automated tests. Use a throwaway bank and delete it afterwards:

```bash
curl -s -X PUT http://127.0.0.1:8888/v1/default/banks/mimir-smoke -H 'content-type: application/json' -d '{"name":"Mimir smoke"}'
MIMIR_BANK=mimir-smoke cargo run -p mimir -- memory remember "smoke test fact" --tags dom:test --document-id mimir:test:smoke --wait
MIMIR_BANK=mimir-smoke cargo run -p mimir -- memory recall "smoke" --tags dom:test --json
curl -s -X DELETE http://127.0.0.1:8888/v1/default/banks/mimir-smoke
```

## Development Standards

- **Don't Repeat Yourself (DRY).** Share code through the crate boundaries above; don't copy a helper between crates.
- **Test Driven Development (TDD).** Write a failing test first, then implement. Every bug fix gets a regression test.
- **Keep logic in Rust, not in prompts.** System prompts only define role, personality, and high-level goals — never conditional logic, parsing rules, or workflow orchestration. Changing the LLM model must not require rewriting application code. Use structured outputs, tool schemas, and explicit Rust types for everything crossing the LLM boundary, and validate LLM output in Rust before acting on it.
- **Verify dependencies before adopting them.** Check the latest stable version and feature flags on crates.io and confirm current best practices from the library's own docs (Context7 or official docs). Do not rely on training-data version knowledge for new dependencies or unfamiliar APIs.
- **Performance and security are part of every decision.** Prefer bounded work (round/time budgets, row limits, token caps) and typed errors over panics in request paths.
- **Smallest sufficient data type.** Prefer `u8`/`u16` where sufficient, but do not cast values defined by libraries unless necessary.
- **Test-only infrastructure stays out of production builds.** Feature-gate test harnesses behind off-by-default `test-*` features when they would otherwise compile into the binary. In-crate test doubles (`mimir-memory::FakeMemory`, `mimir-agency::RecordingNotifier`) are part of the documented API and are fine to use from downstream tests.
- **No `unwrap`/`expect` in request-handling code.** Reserve them for static invariants and tests; propagate typed errors everywhere else.

## Testing Standards

- Unit tests live beside the code (`#[cfg(test)] mod tests`); use `wiremock` for HTTP doubles, `tempfile` for SQLite/config paths, and `mimir-memory::FakeMemory` + `mimir-agency::RecordingNotifier` for in-memory agency tests.
- Time-dependent tests use `mimir_agency::FixedClock`; never rely on wall-clock timing for logic.
- Tests must not require the network or the real Hindsight or a real LLM. The e2e suite uses wiremock servers for both Hindsight and the LLM.
- Keep the engine's boundary traits (`Memory`, `AgentRunner`, `Notifier`, `Clock`) in mind: if logic is hard to test, it probably crossed one of them incorrectly.

## Documentation

- After each set of changes, update the technical documentation in `docs/` and the user-facing documentation in `docs/wiki/`.
- Current docs: `docs/architecture.md` (design and invariants), `docs/rules.md` (rule language), `docs/cli.md` (commands), `docs/wiki/Overview.md` (user guide). `README.md` is the front door; `Mimir-Implementation-Context.md` is the contributor/orientation note.
- Technical docs should cover implementation details, rationale, and system connections. Wiki docs should cover features, how it works, use cases, and best practices.
- **Markdown prose formatting** applies to every repo `.md` file and to PR/commit messages: write flowing single-line paragraphs and single-line list items. Do not hard-wrap lines inside a paragraph or list item — keep blank lines only between blocks (headers, paragraphs, list items).

## Code Review

**Code review is mandatory and non-negotiable.** It must be run after every set of changes, after documentation is updated, and before any commit is made.

**Process:**

1. Run the review pass yourself against every file touched in the change set; do not delegate or outsource it to an external review tool.
2. Produce findings as a structured table (dimension, finding, severity).
3. **All findings must be actioned, no matter how trivial.** There are no "optional" or "minor" exceptions. Fix every finding before proceeding.
4. Re-run tests, clippy, and fmt after every fix.
5. Only commit when the review returns zero findings.

**Checklist:**

- Code quality and typed errors (no panics in request paths)
- Performance and bounded work (budgets, limits, caps)
- Security and secrets (no key/secret in logs or `Debug`, loopback-only, HMAC verified)
- Doc comments on public items
- DRY compliance
- Architecture guardrails compliance (memory boundary, ledger scope, retention hygiene, deterministic logic)
- Type consistency across the workspace
- Public API and CLI/config/rule surface changes documented

## Commit and Authorship

- Do not co-sign or co-author commits or pull requests.

## Branching and Commit Workflow

- **Commit directly to `main`.** This is a single-developer repository: work lands on `main` without feature branches or pull requests unless the user explicitly asks for a branch or PR.
- Before pushing, make sure `main` is up to date (`git pull --rebase origin main`) and that fmt, clippy, and the full test suite pass locally.
- Never rewrite history that has already been pushed to `main` (no `git push --force`).
- Keep commits focused: one logical change per commit, with a clear message describing what changed and why.
- If a branch is used at the user's request, name it in lowercase with hyphens (`feat/<task-name>`, `bugfix/<description>`).

## Finishing Work

After implementation is complete and all tests pass:

1. Run the code review pass and action all findings.
2. Bump the version (see Semantic Versioning) and stage the change set (`git add ...`).
3. Commit with a clear, descriptive message summarising what was done (and why).
4. Push to `main` (`git push origin main`).
5. If the work resolves a GitHub issue, reference it in the commit message (`Closes #2`, `Fixes #5`) and update the issue tracker; otherwise just summarise what changed.

## Issue Hygiene

- Keep open GitHub issues accurate: when working in an area with open issues, refresh stale issue bodies and comments with the current state of the codebase instead of leaving outdated context in the tracker. Many older issues predate the rethink and may no longer apply.
- When you discover bugs, DRY violations, misplaced code, performance problems, or security concerns outside the current change set, file a new GitHub issue with clear, self-contained context, using only existing repository labels.

## Semantic Versioning

- The workspace version lives once, in the root `Cargo.toml` under `[workspace.package] version`; every member crate inherits it via `version.workspace = true`. Bump the root value.
- Bump the version before committing any change set (feature, bugfix, refactor, or documentation update) and keep all crates in sync automatically via inheritance.
- Follow [Semantic Versioning 2.0.0](https://semver.org/): **PATCH** for backwards-compatible bug fixes and documentation updates, **MINOR** for backwards-compatible features/refactors/subsystems, **MAJOR** for breaking changes to public APIs, configuration formats, or data models.
- The repository keeps no changelog file; release notes live on GitHub Releases.
- A change set with multiple logical changes bumps the highest applicable component once.

## Breaking Changes

Mimir is **not a public library** — it is a personal, self-hosted application. Breaking changes to internal Rust APIs, the ledger schema, or the config file are acceptable when they improve correctness or maintainability. The surfaces worth stability care are the CLI commands, config keys, the rule schema, the Hindsight document-id/tag conventions (the shared bank depends on them), and the Hindsight API contract itself.

## Planning Standards

- Every plan that introduces new dependencies must include version-checked dependency specifications.
- Every plan that relies on a library API must cite the current best-practice pattern (e.g. "per reqwest 0.13 docs, …").
- Even for well-known crates (tokio, axum, serde), verify the current version and guidance — training data may be stale.

## Workflow

1. Read `Mimir-Implementation-Context.md` and the relevant docs (`docs/architecture.md`, and `docs/rules.md`/`docs/cli.md` when the change touches those surfaces).
2. Verify dependency versions, feature flags, and API patterns (crates.io, official docs, Context7) before planning.
3. Write failing tests.
4. Implement minimally and correctly, respecting the architecture guardrails.
5. Run fmt, clippy, and the full test suite.
6. Update `docs/` and `docs/wiki/` (and `README.md` when commands or setup change).
7. Run the code review pass and action every finding.
8. Bump the version, commit, and push to `main` (use a branch/PR only when the user explicitly asks for one).

## Safety Policy

The Mimir codebase maintains a strict **no-unsafe** guarantee:

- `#![deny(unsafe_code)]` is enforced at the crate root of every workspace member.
- No `unsafe` blocks, `unsafe fn`, or `unsafe impl` are permitted in any source or test file.
- Process environment mutation (`std::env::set_var` / `remove_var`) is banned because it is `unsafe` in Rust 2024 edition. Tests must pass env overrides to child processes via `Command::env`, or use dependency injection, explicit parameters, and temporary files.
- If a third-party API requires `unsafe`, wrap it in a dedicated crate or module outside the main workspace, or choose a safe alternative.
- Secrets: keep API keys and webhook secrets out of logs and `Debug` output (implement manual redacting `Debug` for clients); write the config file with mode 0600 on Unix; never commit credentials.
