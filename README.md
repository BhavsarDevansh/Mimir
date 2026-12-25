# Mimir

**A local daemon and CLI that remembers and acts: Hindsight is the memory, Mimir is the senses, judgement, and hands.**

Named after the Norse god Mimir, the keeper of wisdom whose severed head preserved all knowledge and gave counsel to the gods.

## What Mimir is

Mimir is being rebuilt around a simple division of labour:

- **Hindsight is memory.** One personal memory bank holds everything Mimir and the other local agents know about the user: facts, observations, mental models, and documents. Mimir reads it, writes and updates facts as it runs, proposes forgetting stale documents for your approval in the inbox, and never re-implements a knowledge store.
- **Mimir is agency.** It ingests structured signals (calendar, Apple Mail inbox email, scheduled timer rules, its own internal reminders), subscribes to memory changes, decides whether something deserves attention with deterministic rules and scoring, and acts: a desktop notification, an email draft, a Home Assistant call, a calendar event, a queued suggestion for approval, or a bounded agent run that gathers evidence and writes a brief.

The loop:

```text
connectors ──▶ deterministic parse ──┬─▶ Hindsight retain (stable document id + tags)
                                     └─▶ typed operational records (events, reminders)
                                                │
   scheduler ── event.upcoming / timer / reminder.due ─┐
   Hindsight webhooks ── memory.changed ───────────────┤ triggers (deduped)
                                                        ▼
                                                    rule match
                                                        │
                     evidence: recall + preference mental model + context packs
                                                        │
                                      deterministic score ─▶ policy
                                                        │
                    ┌──────────────────┬────────────────┴───────────────┐
               prohibited          managed (inbox)             autonomous (safe outcomes)
                                                        │
                                               approve / reject
                                                        │
                             approve / reject retained as feedback ─▶ consolidation ─▶ preferences
```

The reactive side — `mimir run "…"` and `mimir chat` — runs the same bounded agent harness with memory tools over the same bank.

## What's next

The goal is a local daemon and CLI that remembers and acts — Hindsight owns memory, Mimir owns the senses, deterministic judgement, and hands. The full direction and deliberate limits live in `docs/roadmap.md`. Next up:

- Travel-aware nudges: when an appointment has a location, use `maps_lookup` to compute the journey and schedule a leave-by reminder before it.
- Daemon-side CalDAV sync: read the external calendar back automatically and backfill locally created events, so an appointment added in chat reaches your phone without a manual `mimir calendar sync`.

## Workspace

| Crate | Role |
|---|---|
| `mimir` | The binary: CLI and daemon (HTTP API on loopback, webhook receiver, scheduler, worker). |
| `mimir-core` | Config, OpenAI-compatible LLM client, bounded agent harness, tool registry (`memory_recall`, `memory_reflect`, `memory_remember`, `get_current_time`, `get_weather`, `maps_lookup`); the binary adds ledger-backed `calendar_search`, `create_calendar_event`, `create_reminder`, `email_search`, and the `memory_forget` proposal tool. |
| `mimir-memory` | The `Memory` trait, the Hindsight REST adapter, an in-memory fake, and the document-id / tag conventions. |
| `mimir-agency` | Triggers, TOML rules, scoring, policy, the SQLite operational ledger, the action/agent/notifier boundaries, the engine, scheduler and webhook verification. |
| `mimir-calendar` | iCalendar `VEVENT` parsing and a small CalDAV transport client. |
| `mimir-mail` | Deterministic Apple Mail `.emlx` and RFC 822 email parsing (MIME, encoded words, bounded HTML-to-text). |

## Quick start

Prerequisites: Rust 1.85+, and a running Hindsight API (default `http://127.0.0.1:8888`, bank `devansh`).

Build and initialise:

```bash
cargo build --release
./target/release/mimir init
```

`mimir init` writes the config file and two example rules (flight preparation and reminder delivery), and prints their paths. On macOS the config is `~/Library/Application Support/mimir/config.toml` with rules in `~/Library/Application Support/mimir/rules/`; on Linux they are `~/.config/mimir/config.toml` and `~/.config/mimir/rules/`. Edit the config: set the `[llm]` section (`base_url`, `api_key`, `model`) for your provider and confirm the `[memory]` section points at your Hindsight URL and bank.

The examples below assume `mimir` is on your `PATH`; otherwise prefix each command with `./target/release/`.

Start the daemon and check everything:

```bash
mimir start
mimir doctor
```

Bring in calendar events from a real `.ics` export:

```bash
mimir calendar import path/to/your-trip.ics
```

Or sync a CalDAV calendar, with the password supplied through an environment variable:

```bash
export CALDAV_PW='your-app-password'
mimir calendar sync --url 'https://caldav.example.com/cal/' --username 'you@example.com' --password-env CALDAV_PW --account personal
```

When an event enters the 24-hour look-ahead window the scheduler emits `event.upcoming`, the example rule drafts a brief into the inbox (`mimir inbox` prints each suggestion's id), and you decide:

```bash
mimir inbox
mimir approve APPROVAL_ID
mimir decisions
```

`mimir init` generates a webhook secret in the config, so subscribing Mimir to Hindsight memory-change webhooks is one command:

```bash
mimir hooks register
```

Ask the agent to put appointments in your calendar and it adds them straight away (Mimir keeps its own calendar in the ledger; connect `[actions.calendar]` to mirror them into a CalDAV calendar):

```bash
mimir run "Flat viewing today at 5pm in Lavender Hill, Clapham — add it to my calendar"
mimir events
```

To be reminded about something later, add an internal reminder — the example `reminder.due` rule delivers it when it comes due:

```bash
mimir reminders add "Check travel insurance" --in 3d
mimir reminders
```

With `[email] mail_root = "~/Library/Mail"` set (and Full Disk Access granted on macOS), Mimir reads Apple Mail's local store: `mimir email sync` indexes inbox mail, `email_received` rules fire for new mail, and `mimir email search "visa"` (or the agent's `email_search` tool) searches received mail on demand.

The same memory and tools are available on demand from the harness:

```bash
mimir run "What do I know about my trip to Wellington?"
mimir chat
```

Stop the daemon when you are done:

```bash
mimir stop
```

`mimir init` writes two example rules (flight preparation and reminder delivery) to the rules directory; see `docs/rules.md` for the rule language and `examples/rules/` for ready-to-copy rules (morning brief, reminder delivery, calendar check-in reminder, weekly email draft, travel memory watcher). Preview any rule against a trigger without side effects: `mimir rules test <name> [--trigger file.json] [--no-agent]`.

## Configuration

`mimir init` writes the config to the platform config directory (macOS: `~/Library/Application Support/mimir/config.toml`; Linux: `~/.config/mimir/config.toml`); `mimir doctor` prints the actual path. Override it with `--config <path>` or `MIMIR_CONFIG`. Every field has a default.

```toml
[llm]
base_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
# Must not exceed the model's maximum output tokens (provider-specific).
max_tokens = 1024

[memory]
hindsight_url = "http://127.0.0.1:8888"
bank = "devansh"

[agent]
max_rounds = 6
max_seconds = 120
max_calls_per_tool = 3

[daemon]
listen = "127.0.0.1:7777"
calendar_lookahead_hours = 24
scheduler_interval_secs = 20
worker_concurrency = 4          # triggers processed at once
notifications = "system"        # or "log" for headless machines
# webhook_secret = "…"          # set and register the same secret with Hindsight

[email]
# mail_root = "~/Library/Mail"    # Apple Mail local store (macOS; needs Full Disk Access)
# sync_interval_secs = 300        # daemon scan cadence (0 = manual `mimir email sync`)
# trigger_window_hours = 72       # only mail received within this window fires email_received

[actions]
# drafts_dir = "…"                # email drafts (default: <data_dir>/drafts)
# allow_autonomous_side_effects = false  # autonomous rules may call HA/CalDAV without approval
# autonomous_outcomes = ["calendar_event"]  # consequential kinds autonomous rules may still run
[actions.home_assistant]
# base_url = "http://homeassistant.local:8123"
# token_env = "HOME_ASSISTANT_TOKEN"   # or token = "…"
[actions.calendar]
# url = "https://caldav.example.com/cal/"   # events Mimir creates are also written here
# account = "mimir"                # label created events are stored under
# username = "you@example.com"
# password_env = "CALDAV_PW"           # or token_env = "CALDAV_TOKEN"

[maps]
# Geocoding and travel times for `maps_lookup`. Defaults are keyless OpenStreetMap
# services (Nominatim + OSRM); point them at any compatible provider if you prefer.
# geocode_url = "https://nominatim.openstreetmap.org"
# driving_url = "https://routing.openstreetmap.de/routed-car/route/v1/driving"
# cycling_url = "https://routing.openstreetmap.de/routed-bike/route/v1/bike"
# walking_url = "https://routing.openstreetmap.de/routed-foot/route/v1/foot"
# timeout_secs = 15

[paths]
# data_dir = "…"                # ledger.sqlite, mimir.log, mimir.pid
# rules_dir = "…"               # one .toml file per rule
```

Data — the SQLite ledger (`ledger.sqlite`), `mimir.log`, and `mimir.pid` — lives in the platform data directory: `~/Library/Application Support/mimir/` on macOS and `~/.local/share/mimir/` on Linux (override with `[paths] data_dir` or `MIMIR_DATA_DIR`). Rules live in the `rules/` subdirectory of the config directory (override with `[paths] rules_dir` or `MIMIR_RULES_DIR`).

Environment overrides: `MIMIR_HINDSIGHT_URL`, `MIMIR_BANK`, `MIMIR_LLM_BASE_URL`, `MIMIR_LLM_MODEL`, `MIMIR_DATA_DIR`, `MIMIR_RULES_DIR`, `MIMIR_WEBHOOK_SECRET`, `MIMIR_CONFIG`.

## Documentation

- `docs/roadmap.md` — design direction, sense and agency roadmaps, memory curation, delivery order.
- `docs/architecture.md` — how the pieces fit: memory boundary, conventions, engine, ledger, daemon API, webhook verification, harness.
- `docs/rules.md` — the rule format in full, with templates and policy fields.
- `docs/cli.md` — every command.
- `docs/wiki/Overview.md` — user-facing walkthrough of the flight journey and day-to-day use.
- `Mimir-Implementation-Context.md` — orientation notes for contributors and agents.
- `VISION/` — historical product thinking from before the rethink.

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

The suite includes a full slice-0 end-to-end test (`mimir/tests/slice0_e2e.rs`): it runs the real binary against a wiremock Hindsight + LLM backend through calendar import → scheduler → rule → agent run → inbox → approve → feedback.

## License

GNU General Public License v3.0. See `LICENSE`.
