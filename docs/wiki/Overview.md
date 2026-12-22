# Mimir — user guide

Mimir is a small assistant that lives on your machine. It remembers through Hindsight and acts on what it knows: it watches for moments worth noticing, decides whether to bother you, and if you've allowed it, speaks up — or asks first.

## The two halves

**Remembering** is Hindsight's job. Mimir uses one personal memory bank (the same bank your other local agents can write to). Mimir adds two things to the bank carefully:

- Every document it writes has a stable id, so re-importing your calendar doesn't create duplicates. Cancelled or server-deleted calendar events remove both their stored record and their memory document, and a rescheduled event triggers again at its new time.
- Facts are plain prose about your life; internal details (ids, rule names) never go into the fact text, so the bank stays clean.

**Acting** is Mimir's job. Several things wake it up:

1. The calendar scheduler noticing an event is coming up.
2. A connector finishing an import.
3. Hindsight telling Mimir that memory changed (via a webhook).
4. A schedule you asked for coming round (a timer rule — e.g. a weekday morning brief).
5. One of Mimir's own reminders coming due.

Each wake-up is checked against your rules. A matching rule gathers evidence from memory (and optionally a precomputed preference profile), gets a deterministic score, and policy decides what happens next.

## First run

```bash
mimir init
```

This writes a config file and two example rules (`flight_prep.toml` and `reminder_due.toml`) and prints the paths (on macOS the config is `~/Library/Application Support/mimir/config.toml`; on Linux `~/.config/mimir/config.toml`). Open the config and set your LLM (`base_url`, `api_key`, `model`); confirm the Hindsight URL and bank.

With Hindsight running:

```bash
mimir start
mimir status
```

The daemon stays in the background. Its log is `<data_dir>/mimir.log`.

## A journey: the upcoming flight

Import a calendar file, or sync a CalDAV calendar:

```bash
mimir calendar import path/to/your-trip.ics
```

Or sync a CalDAV calendar incrementally, with the password in an environment variable:

```bash
export CALDAV_PW='your-app-password'
mimir calendar sync --url 'https://caldav.example.com/cal/' --username 'you@example.com' --password-env CALDAV_PW --account personal
```

For every event in the file Mimir keeps two things: a memory document (what the event is, where, who, when) and a small typed record so the scheduler can notice the event approaching. Recurring events (`RRULE`) are kept as one series and expanded by the scheduler, so each occurrence triggers in turn; excluded dates (`EXDATE`) and moved or cancelled single occurrences (`RECURRENCE-ID`) are respected, and a meeting set for 09:00 local stays at 09:00 local across daylight-saving changes.

When a flight starts within 24 hours, the example rule `flight.prep` wakes up:

1. It recalls what memory knows about the flight and your travel preferences, and reads the `preferences` mental model if one exists.
2. It scores the opportunity (closer flight → higher urgency, more evidence → higher score).
3. Policy says **managed**, so Mimir runs a short, bounded agent to draft a brief and queues it for your approval. The agent can search memory and your calendar, check the weather at your destination, and look at the clock — nothing else.
4. The draft waits in your inbox:

```bash
mimir inbox
mimir approve APPROVAL_ID
```

Approving delivers the notification and records that you accepted it. Rejecting records that you didn't. Both records land back in memory as plain sentences, so Hindsight's consolidation can learn what you actually want over time. `mimir decisions` shows exactly why each suggestion happened: rule, score, reason, and the memories that were used.

## Talking to Mimir directly

The same memory and tools are available on demand:

```bash
mimir run "What do I know about my trip to Wellington?"
mimir chat
```

`mimir run` and `mimir chat` don't need the daemon. A memory lookup can take several seconds (Hindsight reranks candidates locally before answering), so both print a progress line for each tool call while they wait; the whole turn is bounded by `agent.max_seconds` in the config. Use `mimir memory recall/reflect/remember` to search or write memory directly.

## Writing your own rule

Drop a `.toml` file into your rules directory and restart the daemon (or run `mimir reload`). A rule names when it fires (`event_upcoming`, `memory_changed`, `timer`, or `reminder_due`), what evidence and context to gather, how cautious to be (`managed` asks you first, `autonomous` acts immediately for safe outcomes, `prohibited` mutes it), and what to do (a fixed notification or an agent run). See `docs/rules.md` for every field.

Two good habits:

- Start with `mode = "managed"`. Promote to `autonomous` once you trust it — safe outcomes like notifications and email drafts then run without asking, while consequential deliveries (Home Assistant calls, calendar writes) still come to the inbox for approval unless you explicitly enable autonomous side effects.
- Set a `cooldown` and, for `autonomous` rules, `quiet_hours` (e.g. `"22:00-07:00"`).

Before letting a new rule run against real triggers, preview it with `mimir rules test <rule-name>` (timer rules work immediately; other rules take `--trigger trigger.json`; add `--no-agent` to skip the LLM). More ready-to-copy rules are in `examples/rules/` in the repository.

## Scheduled standing rules

A `timer` rule fires on a local-time schedule — every weekday at 08:00, every Sunday evening, or every few hours — which is how Mimir goes from reacting to calendar events to proactively checking in. For a weekday morning brief:

```toml
name = "timer.morning"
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

Schedules accept `HH:MM`, `weekdays HH:MM`, `weekends HH:MM`, `mon,thu 18:30`, or `every 6h`. Wall-clock schedules only fire within ten minutes of the scheduled time, so a daemon started later in the day does not replay a missed morning brief; each slot fires once. After editing the rule, run `mimir reload` — no restart needed.

## Calendar and maps

Ask Mimir in plain words and it puts the appointment in your calendar:

```bash
mimir run "Flat viewing today at 5pm in Lavender Hill, Clapham — add it to my calendar"
mimir events
```

Mimir keeps its own calendar in its ledger, so this works with no extra setup: the event appears in `mimir events`, is searchable by the agent (`calendar_search`), fires `event_upcoming` rules as it approaches, and is written to Hindsight as a calendar document so "when is the flat viewing?" is answerable from memory. To get those appointments onto your phone, connect a CalDAV calendar — iCloud, Google and Outlook all offer a CalDAV address with an app-specific password:

```toml
[actions.calendar]
url = "https://caldav.example.com/cal/"
account = "personal"        # match the label you sync with: mimir calendar sync --account personal
username = "you@example.com"
password_env = "CALDAV_PW"
```

You can also add an event without involving the agent: `mimir calendar add "Flat viewing" --at 2026-12-22T17:00:00Z --duration 30m --location "Lavender Hill, Clapham"` (or `--in 2h`). With `[actions.calendar]` set, every event Mimir creates is also written to that calendar (`mimir doctor` shows whether write-back is on), and a later `mimir calendar sync --account personal` merges the two copies into one record. Without it, the event stays local and the agent tells you so — nothing is lost, it just does not leave the Mac.

Mimir can also look places up and work out journeys through `maps_lookup`, which uses the keyless OpenStreetMap services (Nominatim for addresses, OSRM for driving, cycling and walking). Ask "how long does it take to walk to the viewing from King's Cross, and when should I leave?" and the agent resolves both ends and answers with distance, travel time and a leave-by time rounded up to the minute. The endpoints live under `[maps]` if you would rather point Mimir at your own or a paid provider. Inside rule runs the agent can propose events too: a `managed` rule inboxes them as "Create calendar event: …" for you to approve, and an `autonomous` rule adds them directly once you list `calendar_event` in `[actions] autonomous_outcomes` (or set `allow_autonomous_side_effects = true`).

## Reminders

Mimir keeps its own reminders, so "remind me in three days" works without any external calendar or task app:

```bash
mimir reminders add "Tickets go on sale" --in 3d --notes "Check the venue presale"
mimir reminders
mimir reminders snooze REMINDER_ID 1d
mimir reminders done REMINDER_ID
```

When a reminder is due, the scheduler wakes the daemon and the `reminder_due` rule decides what happens — the example rule `reminder.due` (written by `mimir init`, also in `examples/rules/reminder_due.toml`) sends a notification straight away. If a rule's agent decides a reminder would help, it does not create it behind your back in a `managed` rule: the reminder shows up in your inbox as "Create reminder: …" and is created when you approve it. In an `autonomous` rule the agent's reminders are created straight away (they are internal and safe). `mimir reminders cancel <id>` drops one you no longer need, and `mimir reminders list --all` shows closed ones. Reminders created this way record their source as `cli`; reminders the agent sets during a conversation or a rule run (through its `create_reminder` tool) record `tool` and can point back to the memory document they came from. A reminder that has fired stays visible in `mimir reminders` until you snooze or close it.

## Deliveries beyond notifications

By default a rule's suggestion becomes a desktop notification when you approve it. A rule can instead declare a `[deliver]` target:

- **email_draft** writes an `.eml` file to `<data_dir>/drafts` (or `actions.drafts_dir`). Nothing is sent; open the draft in your mail client.
- **home_assistant** calls a service such as `notify.mobile_app_phone` with templated data. Set `[actions.home_assistant] base_url` plus `token_env` (or `token`).
- **calendar_event** creates an event in Mimir's calendar and (when `[actions.calendar]` is set) also in that CalDAV calendar, optionally offset from the triggering event or timer (e.g. `offset = "-24h"`), with an optional `location`.

`mimir inbox` shows each suggestion's `deliver=` kind before you approve it; approving runs the stored delivery and records the outcome as feedback. See `docs/rules.md` for the full field reference.

Deliveries are tracked in an outbox. If a delivery fails — Home Assistant is down, the calendar server rejects the request — Mimir keeps the attempt, schedules a retry with growing gaps (a minute, two minutes, four, eight; five attempts in total), and shows it in `mimir outbox`. A failed suggestion shows `failed` in `mimir inbox --all`; retry it straight away with `mimir retry APPROVAL-ID` once the service is back. `mimir status` shows how many deliveries are waiting or failed, and `mimir doctor` flags any delivery that gave up.

## Mimir learns from your decisions

Every time you approve or reject a suggestion, Mimir remembers it — as plain feedback in Hindsight so the memory system can refine your preferences, and as a deterministic signal it uses itself. If you reject three suggestions from the same rule in a row, Mimir becomes more cautious with that rule: its cooldown (if it has one) is stretched to twice the length (up to a week), and an `autonomous` rule drops back to asking first (`managed`) until your decisions turn around. The reason is written on the decision, so `mimir decisions` shows why. When you accept three suggestions from a `managed` rule in a row, `mimir rules stats` suggests promoting it to `autonomous` — Mimir won't change the rule file for you. Run `mimir rules stats` any time to see per-rule decision counts, approvals, and streaks.

## Email (Apple Mail)

Mimir can read the email already on your Mac in Apple Mail — both Outlook and Gmail accounts — with no passwords. Turn it on by setting `[email] mail_root = "~/Library/Mail"` in the config and granting the terminal you start Mimir from **Full Disk Access** (System Settings → Privacy & Security → Full Disk Access). Then:

```bash
mimir email sync      # index inbox mail now
mimir email list      # recent inbox mail Mimir has seen
mimir email search visa
```

The daemon re-scans the mail store every few minutes (`[email] sync_interval_secs`) and fires an `email_received` trigger for new inbox mail received in the last 72 hours (`trigger_window_hours`); existing mail from the first sync is indexed quietly without triggering anything. Write rules on that trigger with optional `from` and `subject` filters — `examples/rules/email_watch.toml` shows an agent-run rule that drafts a brief for emails about tickets going on sale. When you ask Mimir a question in `mimir run` or `mimir chat` (or a rule runs the agent), it can search your received mail itself with the `email_search` tool — for example to check whether a visa confirmation ever arrived. Mail stays where it is: the ledger only keeps a short preview of recent inbox mail, full bodies are read from Mail when searched, and nothing is copied into Hindsight unless the agent chooses to remember it.

## Memory hygiene

Because one bank is shared, Mimir is strict about what it writes: prose that reads like a sentence about you or your world goes into the fact content; ids, rule names and event types go into metadata. If you write memory yourself with `mimir memory remember`, write it the same way. Mimir treats memory as read-write with one simple rule: remembers and updates are automatic, forgets are inboxed. When the agent learns something it writes it straight away, and it updates a fact by replacing the same document id (re-importing a calendar event, or `memory_remember` with an existing document id). When it believes a memory is wrong or obsolete, it does not delete anything — the proposal appears in your inbox titled "Forget memory: <document id>" with its reason. Approve it to delete the document and everything derived from it; reject it to leave memory untouched. You can always delete something yourself with `mimir memory forget <document-id>`.

## Privacy and safety

- Everything runs locally: the daemon listens on `127.0.0.1`, memory stays in your Hindsight instance, and the LLM is whichever OpenAI-compatible provider you configure. The one deliberate exception is `maps_lookup`, which sends the place or address text to the maps endpoints in `[maps]` (OpenStreetMap's Nominatim and OSRM by default) — point `[maps]` at your own endpoint if you would rather those queries stayed on hardware you control.
- Approvals exist for anything consequential: `managed` rules never act until you say yes, and `autonomous` rules still ask before changing anything outside Mimir (a Home Assistant call or a calendar event) unless you explicitly opt in with `[actions] allow_autonomous_side_effects = true` — or, more narrowly, allow just the outcome kinds you trust with `[actions] autonomous_outcomes = ["calendar_event"]`.
- If you expose the daemon beyond loopback (you shouldn't need to), set `daemon.webhook_secret`, register the same secret with Hindsight, and put your own network controls in front of the API.
- On a headless machine, set `daemon.notifications = "log"` so notifications go to the daemon log instead of trying to show desktop alerts.

## Troubleshooting

- **`mimir status` says the daemon is not running.** Check `<data_dir>/mimir.log`; make sure Hindsight is up (`curl http://127.0.0.1:8888/health`).
- **Webhooks aren't arriving.** Run `mimir hooks list` to check the registration, make sure `daemon.webhook_secret` matches, and confirm the daemon is running (`mimir doctor` checks config, rules, Hindsight, LLM config, and the daemon in one go).
- **A suggestion never appears.** Confirm the rule file loads (`mimir rules list`), the event is within the look-ahead window (`mimir events`), and look at `mimir decisions` — a matching rule that ignored or skipped always leaves a record explaining why.
- **Email rules never fire.** Check `[email] mail_root` is set, `mimir doctor` says the email check is ok, and `mimir email sync` finds files. New mail must arrive in Apple Mail's inbox and be received within `trigger_window_hours`; run `mimir decisions` to see whether the email matched a rule.
- **`mimir calendar import` fails.** If Hindsight is unreachable the import stops before storing anything, so you can safely retry once it is back.
- **An appointment Mimir added isn't on your phone.** Check `mimir doctor`: it reports either "local calendar only" or "CalDAV write-back to …". If it is local-only, set `[actions.calendar]` (url, account, username, password in an env var) in the config and restart the daemon; events created after that are pushed to the calendar.
- **`maps_lookup` fails or returns nothing.** The default OpenStreetMap services are public and rate-limited; try a fuller address (street plus town), and if it keeps failing check network access or point `[maps]` at another Nominatim/OSRM endpoint.
- **Recall is slow.** Hindsight's reranker dominates recall latency. The daemon is asynchronous so this mostly affects the first suggestion after a trigger; precomputed mental models keep the harness's standing context fast.
