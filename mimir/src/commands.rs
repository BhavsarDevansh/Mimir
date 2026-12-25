//! CLI command implementations.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use mimir_agency::{
    AgencyEngine, Approval, CalendarDeletion, CalendarEvent, Clock, DecisionRecord, DeliverAction,
    Deliverer, Ledger, LogNotifier, NotifyOnly, Reminder, Rule, RuleSet, SystemClock, TimerFired,
    Trigger, TriggerKind, TriggerPayload, parse_duration, reminder::validate_due_at,
};
use mimir_calendar::{CalDavAuth, CalDavClient, parse_icalendar};
use mimir_core::config::{Config, example_config_toml_with_secret};
use mimir_core::harness::{
    DEFAULT_SYSTEM_PROMPT, Harness, HarnessConfig, HarnessEvent, HarnessRequest, default_tool_names,
};
use mimir_core::llm::LlmClient;
use mimir_core::tools::builtins::default_registry;
use mimir_memory::conventions::{document_id, slug, tag};
use mimir_memory::{
    HindsightAdmin, HindsightMemory, Memory, RecallQuery, ReflectQuery, RetainDoc, RetainItem,
};
use serde_json::json;
use uuid::Uuid;

use crate::calendar_import::events_from_ical;
use crate::calendar_write::CalendarWriter;
use crate::cli::{
    CalendarCommand, Cli, Commands, EmailCommand, HooksCommand, MemoryCommand, RemindersCommand,
    RulesCommand,
};
use crate::client::DaemonClient;
use crate::harness_runner::HarnessRunner;
use crate::tools::{
    CalendarSearchTool, CreateCalendarEventTool, CreateReminderTool, EmailSearchTool,
    ProposeForgetTool, TOOL_CALENDAR_SEARCH, TOOL_CREATE_CALENDAR_EVENT, TOOL_CREATE_REMINDER,
    TOOL_EMAIL_SEARCH,
};

/// The Hindsight webhook events Mimir subscribes to when registering.
pub const DEFAULT_WEBHOOK_EVENTS: [&str; 3] = [
    "retain.completed",
    "consolidation.completed",
    "memory_defense.triggered",
];

/// The example flight-preparation rule written by `mimir init`.
pub const EXAMPLE_FLIGHT_RULE: &str = r#"# Example rule: suggest a brief before an upcoming flight.
# Drop more rule files into this directory; each file is one rule.
name = "flight.prep"
description = "Suggest a brief when a flight is within 24 hours"
version = 1
cooldown = "12h"

[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"

[evidence]
recall_query = "What do I know about {{title}} and my travel preferences?"
recall_tags = ["dom:travel"]
mental_model = "preferences"
max_tokens = 1000

[policy]
mode = "managed"
quiet_hours = "22:00-07:00"

[action]
type = "agent_run"
goal = "Prepare a short, practical brief for the upcoming flight {{title}} on {{date}} at {{time}} from {{location}}. Check the weather at the destination if you can, and note anything from memory that matters for this trip."
tools = ["memory_recall", "get_weather", "get_current_time"]
max_turns = 5
max_seconds = 90
notify_title = "Upcoming flight: {{title}}"
"#;

/// The example reminder rule written by `mimir init`.
pub const EXAMPLE_REMINDER_RULE: &str = r#"# Example rule: deliver Mimir's internal reminders when they come due.
# Add reminders with `mimir reminders add "…" --in 3d` or let the agent set
# them with the create_reminder tool.
name = "reminder.due"
description = "Notify when an internal reminder is due"
version = 1

[trigger]
kind = "reminder_due"

[policy]
mode = "autonomous"

[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "Reminder due {{reminder_due}} UTC.\n{{reminder_notes}}"
"#;

/// Resolve the config path: explicit `--config`, else `MIMIR_CONFIG`, else
/// the default location.
fn resolve_config_path(override_path: Option<&PathBuf>) -> PathBuf {
    override_path
        .cloned()
        .unwrap_or_else(Config::default_config_path)
}

fn load_config(override_path: Option<&PathBuf>) -> Result<(Config, PathBuf)> {
    let path = resolve_config_path(override_path);
    let config = Config::load_from(&path)
        .with_context(|| format!("loading config from {}", path.display()))?;
    Ok((config, path))
}

fn memory_from_config(config: &Config) -> Result<Arc<dyn Memory>> {
    let memory = HindsightMemory::new(config.hindsight_config())
        .context("building the Hindsight memory client")?;
    Ok(Arc::new(memory))
}

fn client_from_config(config: &Config) -> Result<DaemonClient> {
    DaemonClient::new(&config.daemon.listen).context("building the daemon client")
}

fn fmt_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn parse_tags(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.replace(char::is_whitespace, "-"))
        .collect()
}

async fn build_harness(
    config: &Config,
    memory: Arc<dyn Memory>,
    progress: bool,
) -> Result<Harness> {
    let llm = Arc::new(LlmClient::new(&config.llm).context("building the LLM client")?);
    // The free-form harness uses the fast default tool set (memory_reflect is
    // opt-in because it can take minutes; memory_forget is safe to include
    // because it only queues a forget proposal for approval) plus the
    // ledger-backed calendar search, reminder, and forget-proposal tools.
    let mut full = default_registry(memory.clone());
    // Re-register maps with the configured endpoints (defaults otherwise).
    if let Ok(maps) = mimir_core::maps::MapsLookupTool::from_config(&config.maps) {
        full.register(Arc::new(maps));
    }
    let ledger = Ledger::open(&config.ledger_path())
        .await
        .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
    full.register(Arc::new(CalendarSearchTool::new(ledger.clone())));
    full.register(Arc::new(CreateReminderTool::new(ledger.clone())));
    let writer = Arc::new(CalendarWriter::new(
        Arc::new(config.clone()),
        ledger.clone(),
        memory,
    ));
    full.register(Arc::new(CreateCalendarEventTool::new(writer)));
    full.register(Arc::new(ProposeForgetTool::new(ledger)));
    let mail_root = config.email.resolved_mail_root();
    let email_search_enabled = mail_root.is_some();
    full.register(Arc::new(EmailSearchTool::new(mail_root)));
    let mut names = default_tool_names();
    names.push(TOOL_CALENDAR_SEARCH.to_string());
    names.push(TOOL_CREATE_REMINDER.to_string());
    names.push(TOOL_CREATE_CALENDAR_EVENT.to_string());
    if email_search_enabled {
        names.push(TOOL_EMAIL_SEARCH.to_string());
    }
    let tools = Arc::new(full.subset(&names));
    let harness = Harness::new(
        llm,
        tools,
        HarnessConfig {
            max_rounds: config.agent.max_rounds.max(1),
            max_seconds: config.agent.max_seconds.max(1),
            max_calls_per_tool: config.agent.max_calls_per_tool,
            system_prompt: config
                .agent
                .system_prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
        },
    );
    if !progress {
        return Ok(harness);
    }
    Ok(
        harness.with_observer(Arc::new(|event: HarnessEvent| match event {
            HarnessEvent::ToolStarted {
                name, arguments, ..
            } => {
                let preview: String = arguments.chars().take(120).collect();
                eprintln!("  · {name}({preview}) …");
            }
            HarnessEvent::ToolFinished {
                name,
                duration_ms,
                is_error,
                ..
            } => {
                let secs = duration_ms as f64 / 1000.0;
                eprintln!(
                    "    ← {name} {} in {secs:.1}s",
                    if is_error { "failed" } else { "done" }
                );
            }
        })),
    )
}

/// Fetch the user's preference mental model as a context block, if present.
async fn preference_context(memory: &Arc<dyn Memory>) -> Option<String> {
    match memory.mental_model("preferences").await {
        Ok(Some(model)) => model
            .content
            .filter(|c| !c.trim().is_empty())
            .map(|content| {
                format!(
                    "User preference profile ({}): {}",
                    model.name,
                    content.trim()
                )
            }),
        _ => None,
    }
}

/// Dispatch a parsed CLI command.
pub async fn dispatch(cli: Cli) -> Result<()> {
    let config_arg = cli.config;
    match cli.command {
        Commands::Init => cmd_init(config_arg.as_ref()).await,
        Commands::Start => cmd_start(config_arg.as_ref()).await,
        Commands::Daemon => {
            let (config, _) = load_config(config_arg.as_ref())?;
            crate::daemon::run_daemon(config).await
        }
        Commands::Stop => cmd_stop(config_arg.as_ref()).await,
        Commands::Status { json } => cmd_status(config_arg.as_ref(), json).await,
        Commands::Run {
            task,
            context,
            verbose,
        } => cmd_run(config_arg.as_ref(), task, context, verbose).await,
        Commands::Chat { remember } => cmd_chat(config_arg.as_ref(), remember).await,
        Commands::Inbox { all, limit, json } => {
            cmd_inbox(config_arg.as_ref(), all, limit, json).await
        }
        Commands::Approve { id, json } => cmd_decide(config_arg.as_ref(), &id, true, json).await,
        Commands::Reject { id, json } => cmd_decide(config_arg.as_ref(), &id, false, json).await,
        Commands::Retry { id, json } => cmd_retry(config_arg.as_ref(), &id, json).await,
        Commands::Outbox { all, limit, json } => {
            cmd_outbox(config_arg.as_ref(), all, limit, json).await
        }
        Commands::Rules { command } => cmd_rules(config_arg.as_ref(), command).await,
        Commands::Memory { command } => cmd_memory(config_arg.as_ref(), command).await,
        Commands::Calendar { command } => cmd_calendar(config_arg.as_ref(), command).await,
        Commands::Reminders { command } => cmd_reminders(config_arg.as_ref(), command).await,
        Commands::Email { command } => cmd_email(config_arg.as_ref(), command).await,
        Commands::Hooks { command } => cmd_hooks(config_arg.as_ref(), command).await,
        Commands::Reload { json } => cmd_reload(config_arg.as_ref(), json).await,
        Commands::Doctor { json } => cmd_doctor(config_arg.as_ref(), json).await,
        Commands::Events { json } => cmd_events(config_arg.as_ref(), json).await,
        Commands::Decisions { limit, json } => {
            cmd_decisions(config_arg.as_ref(), limit, json).await
        }
        Commands::Trigger { file, json } => cmd_trigger(config_arg.as_ref(), &file, json).await,
    }
}

// ---------------------------------------------------------------------------
// init / lifecycle
// ---------------------------------------------------------------------------

async fn cmd_init(config_arg: Option<&PathBuf>) -> Result<()> {
    let config_path = resolve_config_path(config_arg);
    if config_path.exists() {
        println!("Config already exists at {}", config_path.display());
    } else {
        if let Some(parent) = config_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        std::fs::write(&config_path, example_config_toml_with_secret(&secret))
            .with_context(|| format!("writing {}", config_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600));
        }
        println!("Wrote {}", config_path.display());
    }

    let (config, _) = load_config(config_arg)?;
    std::fs::create_dir_all(config.data_dir())
        .with_context(|| format!("creating {}", config.data_dir().display()))?;
    let rules_dir = config.rules_dir();
    std::fs::create_dir_all(&rules_dir)
        .with_context(|| format!("creating {}", rules_dir.display()))?;
    let has_rules = std::fs::read_dir(&rules_dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("toml"))
        })
        .unwrap_or(false);
    if !has_rules {
        for (file, contents) in [
            ("flight_prep.toml", EXAMPLE_FLIGHT_RULE),
            ("reminder_due.toml", EXAMPLE_REMINDER_RULE),
        ] {
            let rule_path = rules_dir.join(file);
            std::fs::write(&rule_path, contents)
                .with_context(|| format!("writing {}", rule_path.display()))?;
            println!("Wrote example rule {}", rule_path.display());
        }
    }
    println!("Data directory: {}", config.data_dir().display());
    println!(
        "Next: set your LLM credentials in {}, then run `mimir start`.",
        config_path.display()
    );
    if config.daemon.webhook_secret.is_some() {
        println!(
            "A webhook secret is set in the config; after starting, run `mimir hooks register` to enable memory-change triggers."
        );
    }
    Ok(())
}

async fn cmd_start(config_arg: Option<&PathBuf>) -> Result<()> {
    let (config, config_path) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    if client.is_running().await {
        println!(
            "Mimir daemon is already running at {}.",
            config.daemon.listen
        );
        return Ok(());
    }
    std::fs::create_dir_all(config.data_dir())
        .with_context(|| format!("creating {}", config.data_dir().display()))?;
    let log_path = config.log_path();
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening log file {}", log_path.display()))?;
    let config_existed = config_path.exists();
    let rule_count = RuleSet::from_dir(&config.rules_dir())
        .map(|set| set.len())
        .unwrap_or(0);
    let exe = std::env::current_exe().context("locating the mimir executable")?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("--config")
        .arg(&config_path)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file.try_clone()?))
        .stderr(std::process::Stdio::from(log_file));
    let child = command.spawn().context("spawning the daemon")?;
    // Detach: we do not wait on the child; the daemon writes its own pid file.
    let pid = child.id();
    for _ in 0..60 {
        if client.is_running().await {
            println!(
                "Mimir daemon started (pid {pid}) at {}.",
                config.daemon.listen
            );
            if !config_existed {
                println!(
                    "Note: no config file at {} — using defaults. Run `mimir init` and set your LLM credentials.",
                    config_path.display()
                );
            }
            if rule_count == 0 {
                println!(
                    "Note: no rules loaded from {} — run `mimir init` for an example rule.",
                    config.rules_dir().display()
                );
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "Mimir daemon did not become healthy within 6s; check {}",
        log_path.display()
    );
}

async fn cmd_stop(config_arg: Option<&PathBuf>) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    if !client.is_running().await {
        println!("Mimir daemon is not running.");
        return Ok(());
    }
    client
        .shutdown()
        .await
        .context("asking the daemon to shut down")?;
    for _ in 0..60 {
        if !client.is_running().await {
            println!("Mimir daemon stopped.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("Mimir daemon did not stop within 6s");
}

async fn cmd_status(config_arg: Option<&PathBuf>, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let status = match client.status().await {
        Ok(status) => status,
        Err(crate::client::ClientError::Unreachable { .. }) => {
            if json {
                println!("{}", json!({"status": "stopped"}));
            } else {
                println!("Mimir daemon is not running.");
            }
            return Ok(());
        }
        Err(e) => return Err(e).context("querying daemon status"),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        println!(
            "Mimir daemon: {}",
            status["status"].as_str().unwrap_or("unknown")
        );
        println!(
            "  version:           {}",
            status["version"].as_str().unwrap_or("?")
        );
        println!(
            "  listen:            {}",
            status["listen"].as_str().unwrap_or("?")
        );
        println!(
            "  bank:              {}",
            status["bank"].as_str().unwrap_or("?")
        );
        println!(
            "  hindsight:         {}",
            status["hindsight_url"].as_str().unwrap_or("?")
        );
        println!("  rules:             {}", status["rules"]);
        println!("  pending approvals: {}", status["pending_approvals"]);
        println!(
            "  outbox:            {} pending, {} failed",
            status["outbox_pending"], status["outbox_failed"]
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// harness: run / chat
// ---------------------------------------------------------------------------

async fn cmd_run(
    config_arg: Option<&PathBuf>,
    task: String,
    context: Vec<String>,
    verbose: bool,
) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let memory = memory_from_config(&config)?;
    let harness = build_harness(&config, memory.clone(), true).await?;
    let mut context_blocks = context;
    if let Some(pref) = preference_context(&memory).await {
        context_blocks.insert(0, pref);
    }
    let outcome = harness
        .run(HarnessRequest {
            task,
            context: context_blocks,
        })
        .await
        .context("running the harness")?;
    if verbose {
        for call in &outcome.tool_invocations {
            eprintln!("[tool] {} {}", call.name, call.arguments);
            let preview: String = call.output.chars().take(300).collect();
            eprintln!("       -> {preview}");
        }
        eprintln!(
            "[rounds: {}, tool calls: {}]",
            outcome.rounds,
            outcome.tool_invocations.len()
        );
    }
    println!("{}", outcome.text);
    Ok(())
}

async fn cmd_chat(config_arg: Option<&PathBuf>, remember: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let memory = memory_from_config(&config)?;
    let harness = build_harness(&config, memory.clone(), true).await?;
    let session_id = Uuid::new_v4().to_string();
    let mut turn: u32 = 0;
    println!("Mimir chat — type a message, `exit` or EOF to quit.");
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    loop {
        print!("mimir> ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        if input.read_line(&mut line).context("reading stdin")? == 0 {
            break;
        }
        let task = line.trim().to_string();
        if task.is_empty() {
            continue;
        }
        if task == "exit" || task == "quit" {
            break;
        }
        let mut context = Vec::new();
        if let Some(pref) = preference_context(&memory).await {
            context.push(pref);
        }
        match harness
            .run(HarnessRequest {
                task: task.clone(),
                context,
            })
            .await
        {
            Ok(outcome) => {
                println!("{}\n", outcome.text);
                if remember {
                    // Opt-in only: a chat turn is conversation, not a durable
                    // fact about the user. When asked for, it is one document
                    // per exchange with its own id, because Hindsight rejects
                    // batches that repeat a document_id.
                    turn += 1;
                    let doc_id = document_id("chat", &format!("{session_id}-{turn}"));
                    let doc = RetainDoc::new(doc_id)
                        .tag(tag::source("chat"))
                        .tag(tag::kind("conversation"))
                        .item(
                            RetainItem::new(format!(
                                "User said: {task}\nMimir answered: {}",
                                outcome.text
                            ))
                            .with_context("Chat turn with Mimir")
                            .with_timestamp(Utc::now()),
                        );
                    if let Err(e) = memory.retain(doc).await {
                        eprintln!("warning: could not retain chat turn: {e}");
                    }
                }
            }
            Err(e) => eprintln!("error: {e}"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// inbox / approvals
// ---------------------------------------------------------------------------

fn print_approval(approval: &Approval) {
    let status = approval.status.as_str();
    println!("{}  [{}]  {}", approval.id, status, approval.title);
    for line in approval.body.lines() {
        println!("    {line}");
    }
    println!(
        "    rule={}  deliver={}  evidence={}  created={}",
        approval.rule_name,
        approval.deliver.kind(),
        approval.evidence.len(),
        fmt_time(approval.created_at)
    );
}

async fn cmd_inbox(config_arg: Option<&PathBuf>, all: bool, limit: u32, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let approvals = client
        .inbox(all, limit)
        .await
        .context("listing the inbox")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&approvals)?);
        return Ok(());
    }
    if approvals.is_empty() {
        if all {
            println!("No approvals yet.");
        } else {
            println!("Inbox is empty.");
        }
        return Ok(());
    }
    for approval in &approvals {
        print_approval(approval);
        println!();
    }
    if !all {
        println!("Approve: mimir approve <id>");
        println!("Reject:  mimir reject <id>");
    }
    Ok(())
}

async fn cmd_decide(
    config_arg: Option<&PathBuf>,
    id: &str,
    approve: bool,
    json: bool,
) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let approval = if approve {
        client
            .approve(id)
            .await
            .with_context(|| format!("approving suggestion {id}"))?
    } else {
        client
            .reject(id)
            .await
            .with_context(|| format!("rejecting suggestion {id}"))?
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&approval)?);
    } else if approve {
        println!("Approved and delivered: {}", approval.title);
    } else {
        println!("Rejected: {} (recorded as feedback)", approval.title);
    }
    Ok(())
}

async fn cmd_retry(config_arg: Option<&PathBuf>, id: &str, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let approval = client
        .retry(id)
        .await
        .with_context(|| format!("retrying approval {id}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&approval)?);
    } else {
        println!("Retried and delivered: {}", approval.title);
    }
    Ok(())
}

async fn cmd_outbox(config_arg: Option<&PathBuf>, all: bool, limit: u32, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let ledger = Ledger::open(&config.ledger_path())
        .await
        .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
    let entries = ledger.outbox_entries(all, limit).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        if all {
            println!("No deliveries recorded yet.");
        } else {
            println!("No deliveries waiting to be retried.");
        }
        return Ok(());
    }
    for entry in &entries {
        println!(
            "[{}] attempts={} {}  {}  rule={}  id={}",
            entry.status.as_str(),
            entry.attempts,
            fmt_time(entry.next_attempt_at),
            entry.title,
            entry.rule_name,
            entry.id
        );
        if let Some(approval_id) = &entry.approval_id {
            println!("    approval: {approval_id}");
        }
        if let Some(error) = &entry.last_error {
            println!("    last error: {error}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rules
// ---------------------------------------------------------------------------

fn rule_trigger_summary(rule: &Rule) -> String {
    use mimir_agency::rule::RuleTriggerKind;
    match rule.trigger.kind {
        RuleTriggerKind::EventUpcoming => {
            let mut parts = vec!["event_upcoming".to_string()];
            if let Some(kind) = &rule.trigger.event_kind {
                parts.push(format!("kind={kind}"));
            }
            if let Some(within) = &rule.trigger.within {
                parts.push(format!("within={within}"));
            }
            parts.join(" ")
        }
        RuleTriggerKind::MemoryChanged => {
            if rule.trigger.tags.is_empty() {
                "memory_changed".to_string()
            } else {
                format!("memory_changed tags={}", rule.trigger.tags.join(","))
            }
        }
        RuleTriggerKind::Timer => match &rule.trigger.schedule {
            Some(schedule) => format!("timer schedule={schedule}"),
            None => "timer".to_string(),
        },
        RuleTriggerKind::ReminderDue => "reminder_due".to_string(),
        RuleTriggerKind::EmailReceived => {
            let mut parts = vec!["email_received".to_string()];
            if let Some(from) = &rule.trigger.from {
                parts.push(format!("from={from}"));
            }
            if let Some(subject) = &rule.trigger.subject {
                parts.push(format!("subject={subject}"));
            }
            parts.join(" ")
        }
    }
}

fn format_counts(counts: Option<&serde_json::Map<String, serde_json::Value>>) -> String {
    let Some(counts) = counts else {
        return "-".to_string();
    };
    if counts.is_empty() {
        return "-".to_string();
    }
    counts
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn rule_action_summary(rule: &Rule) -> &'static str {
    use mimir_agency::rule::RuleAction;
    match &rule.action {
        RuleAction::AgentRun { .. } => "agent_run",
        RuleAction::Notify { .. } => "notify",
    }
}

fn missing_rule_error(config: &Config, set: &RuleSet, name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "no rule named `{name}` in {} (have: {})",
        config.rules_dir().display(),
        set.rules()
            .iter()
            .map(|rule| rule.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn dry_run_trigger(
    rule: &Rule,
    source: Option<&str>,
    now: DateTime<Utc>,
    local_offset_secs: i32,
) -> Result<Trigger> {
    use mimir_agency::rule::RuleTriggerKind;
    if let Some(source) = source {
        let text = if source == "-" {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("reading trigger from stdin")?;
            buf
        } else {
            std::fs::read_to_string(Path::new(source))
                .with_context(|| format!("reading {source}"))?
        };
        return serde_json::from_str(&text).context("parsing trigger JSON");
    }
    if rule.trigger.kind == RuleTriggerKind::Timer {
        let offset = chrono::FixedOffset::east_opt(local_offset_secs)
            .ok_or_else(|| anyhow::anyhow!("invalid local UTC offset {local_offset_secs}"))?;
        return Ok(Trigger::new(
            TriggerKind::Timer,
            format!("dry-run:{}", rule.name),
            now,
            Vec::new(),
            TriggerPayload::Timer(TimerFired {
                rule: rule.name.clone(),
                schedule: rule.trigger.schedule.clone().unwrap_or_default(),
                scheduled_for: now.with_timezone(&offset),
            }),
        ));
    }
    bail!(
        "rule `{}` needs a trigger: pass --trigger <file.json> (or `-` for stdin)",
        rule.name
    )
}

async fn cmd_rules(config_arg: Option<&PathBuf>, command: Option<RulesCommand>) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let set = RuleSet::from_dir(&config.rules_dir())
        .with_context(|| format!("loading rules from {}", config.rules_dir().display()))?;
    match command.unwrap_or(RulesCommand::List { json: false }) {
        RulesCommand::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(set.rules())?);
                return Ok(());
            }
            if set.is_empty() {
                println!(
                    "No rules loaded from {}. Add .toml rule files or run `mimir init`.",
                    config.rules_dir().display()
                );
                return Ok(());
            }
            for rule in set.rules() {
                let flag = if rule.enabled { "on " } else { "off" };
                println!(
                    "{flag}  {:<24}  {:<9}  {:<40}  {}",
                    rule.name,
                    rule.policy.mode.as_str(),
                    rule_trigger_summary(rule),
                    rule_action_summary(rule),
                );
            }
            Ok(())
        }
        RulesCommand::Show { name } => {
            let rule = set
                .get(&name)
                .ok_or_else(|| missing_rule_error(&config, &set, &name))?;
            println!(
                "{}",
                toml::to_string_pretty(rule).context("rendering rule")?
            );
            Ok(())
        }
        RulesCommand::Stats { json } => {
            use mimir_agency::learning::{STREAK_LOOKBACK, adjust, promotion_hint};
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let mut rows = Vec::new();
            for rule in set.rules() {
                let signals = mimir_agency::RuleSignals::from_outcomes(
                    &ledger
                        .recent_approval_outcomes(&rule.name, STREAK_LOOKBACK)
                        .await?,
                );
                let adjustment = adjust(rule, &signals);
                let note = match (adjustment.note, promotion_hint(rule, &signals)) {
                    (Some(adjust), Some(hint)) => Some(format!("{adjust}; {hint}")),
                    (adjust, hint) => adjust.or(hint),
                };
                rows.push(json!({
                    "rule": rule.name,
                    "mode": rule.policy.mode.as_str(),
                    "enabled": rule.enabled,
                    "fire_count": ledger.rule_fire_count(&rule.name).await?,
                    "last_fired_at": ledger.rule_last_fired(&rule.name).await?,
                    "decisions": ledger.decision_outcome_counts(&rule.name).await?,
                    "approvals": ledger.approval_status_counts(&rule.name).await?,
                    "signals": signals,
                    "note": note,
                }));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            if rows.is_empty() {
                println!(
                    "No rules loaded from {}. Add .toml rule files or run `mimir init`.",
                    config.rules_dir().display()
                );
                return Ok(());
            }
            for row in &rows {
                let decisions = format_counts(row["decisions"].as_object());
                let approvals = format_counts(row["approvals"].as_object());
                println!(
                    "{:<24}  {:<10}  fired={}  decisions: {}  approvals: {}  accept_streak={} reject_streak={}",
                    row["rule"].as_str().unwrap_or("?"),
                    row["mode"].as_str().unwrap_or("?"),
                    row["fire_count"],
                    decisions,
                    approvals,
                    row["signals"]["acceptance_streak"],
                    row["signals"]["rejection_streak"],
                );
                if let Some(note) = row["note"].as_str() {
                    println!("    {note}");
                }
            }
            Ok(())
        }
        RulesCommand::Test {
            name,
            trigger,
            no_agent,
            json,
        } => {
            let rule = set
                .get(&name)
                .cloned()
                .ok_or_else(|| missing_rule_error(&config, &set, &name))?;
            let clock = SystemClock;
            let now = clock.now();
            let trigger =
                dry_run_trigger(&rule, trigger.as_deref(), now, clock.local_offset_secs())?;
            let memory = memory_from_config(&config)?;
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let agent = Arc::new(
                HarnessRunner::from_config(&config, memory.clone(), ledger.clone())
                    .map_err(|e| anyhow::anyhow!("building the agent runner: {e}"))?,
            );
            let deliverer: Arc<dyn Deliverer> = Arc::new(NotifyOnly(Arc::new(LogNotifier)));
            let provider = Arc::new(
                crate::context_provider::SystemContextProvider::new()
                    .map_err(|e| anyhow::anyhow!("building the context provider: {e}"))?,
            );
            let engine = AgencyEngine::new(memory, ledger, set, agent, deliverer, Arc::new(clock))
                .with_context_provider(provider);
            let report = engine.dry_run(&rule, &trigger, !no_agent).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Rule: {} — {}", report.rule_name, report.outcome);
                println!("  matched: {}", report.matched);
                println!("  score: {:.2}", report.score);
                println!("  reason: {}", report.reason);
                if !report.evidence.is_empty() {
                    println!("  evidence: {} item(s)", report.evidence.len());
                    for item in report.evidence.iter().take(5) {
                        let preview: String = item.text.chars().take(120).collect();
                        println!("    • {preview}");
                    }
                }
                if let Some(goal) = &report.goal {
                    println!("  goal: {goal}");
                }
                if let Some(title) = &report.title {
                    println!("  title: {title}");
                }
                if let Some(body) = &report.body {
                    println!("  body: {body}");
                }
                if let Some(deliver) = &report.deliver {
                    println!("  deliver: {}", deliver.kind());
                }
                for proposal in &report.proposals {
                    let summary = match proposal {
                        DeliverAction::CreateReminder { title, due_at, .. } => {
                            format!("create_reminder \"{title}\" due {}", due_at.to_rfc3339())
                        }
                        DeliverAction::CalendarEvent {
                            title,
                            starts_at,
                            location,
                            ..
                        } => format!(
                            "create_calendar_event \"{title}\" at {}{}",
                            starts_at.to_rfc3339(),
                            location
                                .as_deref()
                                .map(|place| format!(" ({place})"))
                                .unwrap_or_default()
                        ),
                        other => other.kind().to_string(),
                    };
                    println!("  proposal: {summary}");
                }
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// memory
// ---------------------------------------------------------------------------

async fn cmd_memory(config_arg: Option<&PathBuf>, command: MemoryCommand) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let memory = memory_from_config(&config)?;
    match command {
        MemoryCommand::Recall {
            query,
            tags,
            max_tokens,
            json,
        } => {
            let mut recall = RecallQuery::new(query.clone()).with_tags(parse_tags(tags.as_deref()));
            if let Some(max) = max_tokens {
                recall = recall.with_max_tokens(max);
            }
            let results = memory
                .recall(recall)
                .await
                .context("recalling from memory")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
                return Ok(());
            }
            if results.is_empty() {
                println!("No matching memories.");
                return Ok(());
            }
            for ev in &results {
                println!(
                    "• {}  [{}]  (doc: {})",
                    ev.text,
                    ev.fact_type.as_deref().unwrap_or("memory"),
                    ev.document_id.as_deref().unwrap_or("-")
                );
            }
            Ok(())
        }
        MemoryCommand::Reflect { query, tags, json } => {
            let reflection = memory
                .reflect(ReflectQuery::new(query).with_tags(parse_tags(tags.as_deref())))
                .await
                .context("reflecting over memory")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reflection)?);
            } else {
                println!("{}", reflection.text);
            }
            Ok(())
        }
        MemoryCommand::Remember {
            content,
            tags,
            document_id: doc_id,
            context,
            wait,
            json,
        } => {
            let doc_id =
                doc_id.unwrap_or_else(|| document_id("harness", &Uuid::new_v4().to_string()));
            let mut doc = RetainDoc::new(doc_id).tag(tag::SOURCE_MIMIR).wait(wait);
            for t in parse_tags(tags.as_deref()) {
                doc = doc.tag(t);
            }
            let mut item = RetainItem::new(content);
            if let Some(context) = context {
                item = item.with_context(context);
            }
            doc = doc.item(item);
            let receipt = memory.retain(doc).await.context("retaining to memory")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            } else {
                println!(
                    "Remembered {} ({} item(s){}).",
                    receipt.document_id,
                    receipt.items_count,
                    if receipt.accepted_async {
                        ", async"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
        MemoryCommand::Forget { document_id, json } => {
            memory
                .delete_document(&document_id)
                .await
                .context("forgetting the document")?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"forgot": document_id}))?
                );
            } else {
                println!("Forgot {document_id}.");
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// reminders
// ---------------------------------------------------------------------------

fn parse_positive_duration(raw: &str, flag: &str) -> Result<chrono::TimeDelta> {
    let duration = parse_duration(raw).map_err(|e| anyhow::anyhow!("invalid {flag}: {e}"))?;
    if duration.is_zero() {
        bail!("{flag} must be a positive duration");
    }
    chrono::TimeDelta::from_std(duration).map_err(|e| anyhow::anyhow!("invalid {flag}: {e}"))
}

async fn cmd_reminders(
    config_arg: Option<&PathBuf>,
    command: Option<RemindersCommand>,
) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let ledger = Ledger::open(&config.ledger_path())
        .await
        .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
    match command.unwrap_or(RemindersCommand::List {
        all: false,
        limit: 50,
        json: false,
    }) {
        RemindersCommand::List { all, limit, json } => {
            let reminders = ledger.reminders(all, limit).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reminders)?);
                return Ok(());
            }
            if reminders.is_empty() {
                println!("No reminders.");
                return Ok(());
            }
            for reminder in &reminders {
                println!(
                    "[{}] {}  {}  {}  (source: {})",
                    reminder.status.as_str(),
                    fmt_time(reminder.due_at),
                    reminder.id,
                    reminder.title,
                    reminder.source
                );
                if let Some(notes) = &reminder.notes {
                    println!("    {notes}");
                }
            }
            Ok(())
        }
        RemindersCommand::Add {
            title,
            in_duration,
            at,
            notes,
            source_document,
            json,
        } => {
            let now = Utc::now();
            let due_at = match (in_duration, at) {
                (Some(raw), None) => now
                    .checked_add_signed(parse_positive_duration(&raw, "--in")?)
                    .ok_or_else(|| anyhow::anyhow!("--in is too large"))?,
                (None, Some(raw)) => DateTime::parse_from_rfc3339(raw.trim())
                    .map(|value| value.with_timezone(&Utc))
                    .map_err(|e| anyhow::anyhow!("invalid --at: {e}"))?,
                (None, None) => bail!("provide --in <duration> or --at <RFC 3339 time>"),
                (Some(_), Some(_)) => bail!("provide either --in or --at, not both"),
            };
            let reminder = Reminder::new(
                &title,
                due_at,
                "cli",
                notes.as_deref(),
                source_document.as_deref(),
                now,
            )?;
            ledger.create_reminder(&reminder).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reminder)?);
            } else {
                println!(
                    "Reminder {}: {} due {} (source: cli).",
                    reminder.id,
                    reminder.title,
                    fmt_time(reminder.due_at)
                );
            }
            Ok(())
        }
        RemindersCommand::Done { id, json } => close_reminder(&ledger, &id, true, json).await,
        RemindersCommand::Cancel { id, json } => close_reminder(&ledger, &id, false, json).await,
        RemindersCommand::Snooze { id, duration, json } => {
            let now = Utc::now();
            let delta = parse_positive_duration(&duration, "duration")?;
            let existing = ledger
                .reminder(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no reminder with id {id}"))?;
            if !existing.is_open() {
                bail!("reminder {id} is already {}", existing.status.as_str());
            }
            let base = if existing.due_at > now {
                existing.due_at
            } else {
                now
            };
            let until = base
                .checked_add_signed(delta)
                .ok_or_else(|| anyhow::anyhow!("snooze time overflows the calendar"))?;
            validate_due_at(until, now)?;
            if !ledger.snooze_reminder(&id, until, now).await? {
                bail!("reminder {id} changed state; try again");
            }
            let updated = ledger
                .reminder(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("reminder {id} disappeared"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else {
                println!(
                    "Snoozed {}: {} until {}.",
                    updated.id,
                    updated.title,
                    fmt_time(updated.due_at)
                );
            }
            Ok(())
        }
    }
}

async fn close_reminder(ledger: &Ledger, id: &str, done: bool, json: bool) -> Result<()> {
    let now = Utc::now();
    let existing = ledger
        .reminder(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no reminder with id {id}"))?;
    if !existing.is_open() {
        bail!("reminder {id} is already {}", existing.status.as_str());
    }
    let changed = if done {
        ledger.complete_reminder(id, now).await?
    } else {
        ledger.cancel_reminder(id, now).await?
    };
    if !changed {
        bail!("reminder {id} changed state; try again");
    }
    let status = if done { "done" } else { "cancelled" };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "id": id, "status": status }))?
        );
    } else if done {
        println!("Done: {} ({id}).", existing.title);
    } else {
        println!("Cancelled: {} ({id}).", existing.title);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// email
// ---------------------------------------------------------------------------

fn resolve_mail_root(config: &Config, override_root: Option<PathBuf>) -> Result<PathBuf> {
    let root = override_root
        .or_else(|| config.email.resolved_mail_root())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no email mail_root configured: set [email] mail_root in the config or pass --root"
            )
        })?;
    if !root.exists() {
        bail!("mail root {} does not exist", root.display());
    }
    Ok(root)
}

fn parse_optional_time(raw: Option<&str>, flag: &str) -> Result<Option<DateTime<Utc>>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(raw)
        .map(|value| Some(value.with_timezone(&Utc)))
        .map_err(|e| anyhow::anyhow!("invalid {flag}: {e}"))
}

async fn cmd_email(config_arg: Option<&PathBuf>, command: EmailCommand) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    match command {
        EmailCommand::Sync { root, json } => {
            let root = resolve_mail_root(&config, root)?;
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let report = crate::mail_source::sync_mail_store(&root, &ledger, Utc::now()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Synced {}: {} new, {} updated, {} unchanged, {} error(s) ({} file(s) scanned).",
                    root.display(),
                    report.new,
                    report.updated,
                    report.skipped_unchanged,
                    report.errors,
                    report.files
                );
            }
            Ok(())
        }
        EmailCommand::List { limit, json } => {
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let emails = ledger.emails(limit).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&emails)?);
                return Ok(());
            }
            if emails.is_empty() {
                println!("No emails indexed yet. Sync with `mimir email sync`.");
                return Ok(());
            }
            for email in &emails {
                println!(
                    "{}  [{}/{}]  {}  —  {}  ({})",
                    fmt_time(email.received_at),
                    email.account,
                    email.folder,
                    email.from_display(),
                    email.subject,
                    email.id
                );
            }
            Ok(())
        }
        EmailCommand::Search {
            query,
            from,
            subject,
            since,
            until,
            limit,
            json,
        } => {
            let root = resolve_mail_root(&config, None)?;
            let since = parse_optional_time(since.as_deref(), "--since")?;
            let until = parse_optional_time(until.as_deref(), "--until")?;
            if let (Some(since), Some(until)) = (since, until)
                && until < since
            {
                bail!("--until must not be before --since");
            }
            let query = query
                .map(|q| q.trim().to_string())
                .filter(|q| !q.is_empty());
            let from = from.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            let subject = subject
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            if query.is_none()
                && from.is_none()
                && subject.is_none()
                && since.is_none()
                && until.is_none()
            {
                bail!("provide a query or one of --from, --subject, --since, --until");
            }
            let search = crate::mail_source::MailSearchQuery {
                query,
                from,
                subject,
                since,
                until,
                limit: limit as usize,
            };
            let hits = crate::mail_source::search_mail_store(&root, &search);
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
                return Ok(());
            }
            if hits.is_empty() {
                println!("No matching emails.");
                return Ok(());
            }
            for hit in &hits {
                println!(
                    "{}  [{}]  {}  —  {}  ({})\n    {}",
                    fmt_time(hit.received_at),
                    hit.folder,
                    hit.from,
                    hit.subject,
                    hit.email_id,
                    hit.snippet
                );
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// calendar
// ---------------------------------------------------------------------------

fn build_caldav_auth(
    username: Option<&str>,
    password_env: Option<&str>,
    token_env: Option<&str>,
) -> Result<CalDavAuth> {
    match (username, password_env, token_env) {
        (Some(username), Some(env_name), None) => {
            let password = std::env::var(env_name)
                .with_context(|| format!("reading the CalDAV password from ${env_name}"))?;
            if password.is_empty() {
                bail!("${env_name} is empty");
            }
            Ok(CalDavAuth::Basic {
                username: username.to_string(),
                password,
            })
        }
        (None, None, Some(env_name)) => {
            let token = std::env::var(env_name)
                .with_context(|| format!("reading the CalDAV token from ${env_name}"))?;
            if token.is_empty() {
                bail!("${env_name} is empty");
            }
            Ok(CalDavAuth::Bearer { token })
        }
        _ => bail!("provide either --username with --password-env, or --token-env"),
    }
}

async fn cmd_calendar(config_arg: Option<&PathBuf>, command: CalendarCommand) -> Result<()> {
    match command {
        CalendarCommand::Add {
            title,
            at,
            in_delay,
            duration,
            ends_at,
            location,
            description,
            json,
        } => {
            let (config, _) = load_config(config_arg)?;
            let now = Utc::now();
            let starts_at = match (at, in_delay) {
                (Some(raw), None) => raw,
                (None, Some(delay)) => {
                    let parsed = mimir_agency::parse_duration(&delay)
                        .map_err(|e| anyhow::anyhow!("invalid --in: {e}"))?;
                    let delta = chrono::TimeDelta::from_std(parsed)
                        .map_err(|e| anyhow::anyhow!("invalid --in: {e}"))?;
                    (now + delta).to_rfc3339()
                }
                (Some(_), Some(_)) => bail!("give either --at or --in, not both"),
                (None, None) => bail!("give a start time with --at (RFC 3339) or --in (e.g. 2h)"),
            };
            let mut args = json!({ "title": title, "starts_at": starts_at });
            if let Some(duration) = duration {
                args["duration"] = json!(duration);
            }
            if let Some(ends_at) = ends_at {
                args["ends_at"] = json!(ends_at);
            }
            if let Some(location) = location {
                args["location"] = json!(location);
            }
            if let Some(description) = description {
                args["description"] = json!(description);
            }
            let draft = crate::tools::parse_calendar_event_fields(&args, now)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let memory = memory_from_config(&config)?;
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let writer = CalendarWriter::new(Arc::new(config), ledger, memory);
            let created = writer
                .create(draft)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&created.event)?);
            } else {
                println!(
                    "Event added: \"{}\" from {} to {}{}{}",
                    created.event.title,
                    created.event.starts_at.to_rfc3339(),
                    created
                        .event
                        .ends_at
                        .map(|ends| ends.to_rfc3339())
                        .unwrap_or_default(),
                    created
                        .event
                        .location
                        .as_ref()
                        .map(|place| format!(" @ {place}"))
                        .unwrap_or_default(),
                    if created.pushed_to_caldav {
                        " (written to your CalDAV calendar)"
                    } else {
                        " (saved in Mimir's calendar)"
                    }
                );
            }
            Ok(())
        }
        CalendarCommand::Sync {
            url,
            account,
            username,
            password_env,
            token_env,
            full,
        } => {
            let (config, _) = load_config(config_arg)?;
            let auth = build_caldav_auth(
                username.as_deref(),
                password_env.as_deref(),
                token_env.as_deref(),
            )?;
            let caldav =
                CalDavClient::with_default_http(auth).context("building the CalDAV client")?;
            let ledger = Ledger::open(&config.ledger_path())
                .await
                .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
            let cursor_key = format!("caldav_sync_token:{account}");
            let mut token = if full {
                None
            } else {
                ledger
                    .kv_get(&cursor_key)
                    .await
                    .context("reading the CalDAV sync cursor")?
            };

            // Page through truncated responses (RFC 6578 §6.5) until drained.
            let mut resources = Vec::new();
            let mut deleted_hrefs = std::collections::BTreeSet::new();
            for _ in 0..10 {
                let result = caldav
                    .sync_collection(&url, token.as_deref())
                    .await
                    .context("running the CalDAV sync")?;
                resources.extend(result.changed);
                deleted_hrefs.extend(result.deleted);
                let truncated = result.truncated;
                let advanced = result.new_sync_token.is_some() && result.new_sync_token != token;
                token = result.new_sync_token;
                if !truncated || !advanced {
                    break;
                }
            }

            let mut by_id: std::collections::BTreeMap<String, CalendarEvent> =
                std::collections::BTreeMap::new();
            for resource in &resources {
                let Some(ical) = &resource.calendar_data else {
                    continue;
                };
                let vevents: Vec<_> =
                    parse_icalendar(ical, &resource.href, resource.etag.as_deref())
                        .into_iter()
                        .map(|raw| raw.vevent)
                        .collect();
                for event in
                    mimir_agency::events_from_vevents(&vevents, &account, Some(&resource.href))
                {
                    by_id.insert(event.id.clone(), event);
                }
            }
            let events: Vec<CalendarEvent> = by_id.into_values().collect();
            let cancelled = events.iter().filter(|e| e.is_cancelled()).count();
            let account_slug = slug(&account);
            let deletions: Vec<CalendarDeletion> = deleted_hrefs
                .into_iter()
                .map(|href| CalendarDeletion {
                    account: account_slug.clone(),
                    href,
                })
                .collect();

            let (stored, removed) = if events.is_empty() && deletions.is_empty() {
                (0, 0)
            } else {
                let client = client_from_config(&config)?;
                let result = client
                    .ingest_calendar(&events, &deletions)
                    .await
                    .context("sending events to the daemon")?;
                (
                    result["stored"].as_u64().unwrap_or(0) as usize,
                    result["deleted"].as_u64().unwrap_or(0) as usize,
                )
            };
            if let Some(token) = &token {
                ledger
                    .kv_set(&cursor_key, token, Utc::now())
                    .await
                    .context("saving the CalDAV sync cursor")?;
            }

            println!(
                "Synced {} changed resource(s): imported {} event(s), removed {} event(s) ({} cancelled).",
                resources.len(),
                stored,
                removed,
                cancelled
            );
            for event in events.iter().filter(|e| !e.is_cancelled()).take(10) {
                println!(
                    "  {}  {:<9}  {}",
                    fmt_time(event.starts_at),
                    event.event_kind.as_str(),
                    event.title
                );
            }
            Ok(())
        }
        CalendarCommand::Parse {
            file,
            account,
            json,
        } => {
            let ical = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let events = events_from_ical(&ical, &account);
            if json {
                println!("{}", serde_json::to_string_pretty(&events)?);
                return Ok(());
            }
            if events.is_empty() {
                println!("No events found in {}.", file.display());
                return Ok(());
            }
            for event in &events {
                println!(
                    "{}  {:<9}  {}{}{}",
                    fmt_time(event.starts_at),
                    event.event_kind.as_str(),
                    event.title,
                    event
                        .location
                        .as_ref()
                        .map(|l| format!(" @ {l}"))
                        .unwrap_or_default(),
                    if event.is_cancelled() {
                        "  [CANCELLED]"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
        CalendarCommand::Import { file, account } => {
            let (config, _) = load_config(config_arg)?;
            let ical = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let events = events_from_ical(&ical, &account);
            if events.is_empty() {
                println!("No events found in {}.", file.display());
                return Ok(());
            }
            let cancelled = events.iter().filter(|e| e.is_cancelled()).count();
            let client = client_from_config(&config)?;
            let result = client
                .ingest_calendar(&events, &[])
                .await
                .context("sending events to the daemon")?;
            let stored = result["stored"].as_u64().unwrap_or(0);
            println!(
                "Imported {stored} event(s) from {} ({} cancelled).",
                file.display(),
                cancelled
            );
            for event in events.iter().filter(|e| !e.is_cancelled()) {
                println!(
                    "  {}  {:<9}  {}",
                    fmt_time(event.starts_at),
                    event.event_kind.as_str(),
                    event.title
                );
            }
            println!(
                "The scheduler will emit `event.upcoming` triggers as events enter the look-ahead window."
            );
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// hooks / doctor
// ---------------------------------------------------------------------------

fn admin_from_config(config: &Config) -> Result<HindsightAdmin> {
    HindsightAdmin::new(config.hindsight_config()).context("building the Hindsight admin client")
}

async fn cmd_hooks(config_arg: Option<&PathBuf>, command: HooksCommand) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let admin = admin_from_config(&config)?;
    match command {
        HooksCommand::Register {
            url,
            secret,
            events,
            json,
        } => {
            let url =
                url.unwrap_or_else(|| format!("http://{}/hooks/hindsight", config.daemon.listen));
            let secret = secret
                .or_else(|| config.daemon.webhook_secret.clone())
                .filter(|s| !s.trim().is_empty());
            if secret.is_none() {
                bail!(
                    "no webhook secret: set daemon.webhook_secret in the config or pass --secret \
                     (the receiver needs the same secret to verify deliveries)"
                );
            }
            let event_types: Vec<String> = if events.is_empty() {
                DEFAULT_WEBHOOK_EVENTS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                events
            };
            let registration = admin
                .register_webhook(&url, secret.as_deref(), &event_types)
                .await
                .context("registering the Hindsight webhook")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&registration)?);
            } else {
                println!(
                    "Registered webhook {} -> {} ({})",
                    registration.id,
                    registration.url,
                    registration.event_types.join(", ")
                );
            }
            Ok(())
        }
        HooksCommand::List { json } => {
            let hooks = admin
                .list_webhooks()
                .await
                .context("listing Hindsight webhooks")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hooks)?);
            } else if hooks.is_empty() {
                println!("No webhooks registered on bank {}.", config.memory.bank);
            } else {
                for hook in &hooks {
                    println!(
                        "{}  enabled={}  {}  [{}]",
                        hook.id,
                        hook.enabled,
                        hook.url,
                        hook.event_types.join(", ")
                    );
                }
            }
            Ok(())
        }
        HooksCommand::Remove { id } => {
            admin
                .delete_webhook(&id)
                .await
                .with_context(|| format!("removing webhook {id}"))?;
            println!("Removed webhook {id}.");
            Ok(())
        }
    }
}

async fn cmd_reload(config_arg: Option<&PathBuf>, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let result = client.reload().await.context("reloading rules")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "Reloaded {} rule(s) from {}.",
            result["rules"],
            config.rules_dir().display()
        );
    }
    Ok(())
}

async fn cmd_doctor(config_arg: Option<&PathBuf>, json: bool) -> Result<()> {
    let path = resolve_config_path(config_arg);
    // (name, ok, detail)
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let config = match Config::load_from(&path) {
        Ok(config) => {
            let detail = if path.exists() {
                path.display().to_string()
            } else {
                format!(
                    "{} (file not found — using defaults; run `mimir init`)",
                    path.display()
                )
            };
            checks.push(("config".into(), true, detail));
            Some(config)
        }
        Err(e) => {
            checks.push(("config".into(), false, e.to_string()));
            None
        }
    };
    if let Some(config) = &config {
        match RuleSet::from_dir(&config.rules_dir()) {
            Ok(set) => {
                let detail = if set.is_empty() {
                    format!(
                        "0 rule(s) from {} (none yet — run `mimir init` or add .toml files)",
                        config.rules_dir().display()
                    )
                } else {
                    format!(
                        "{} rule(s) from {}",
                        set.len(),
                        config.rules_dir().display()
                    )
                };
                checks.push(("rules".into(), true, detail));
            }
            Err(e) => checks.push(("rules".into(), false, e.to_string())),
        }
        match admin_from_config(config) {
            Ok(admin) => match admin.health().await {
                Ok(()) => checks.push((
                    "hindsight".into(),
                    true,
                    format!(
                        "{} (bank {})",
                        config.memory.hindsight_url, config.memory.bank
                    ),
                )),
                Err(e) => checks.push((
                    "hindsight".into(),
                    false,
                    format!("{}: {e}", config.memory.hindsight_url),
                )),
            },
            Err(e) => checks.push(("hindsight".into(), false, e.to_string())),
        }
        let key_set = !config.llm.api_key.trim().is_empty();
        let llm_detail = format!(
            "{} (model {}, api key {})",
            config.llm.base_url,
            config.llm.model,
            if key_set { "set" } else { "not set" }
        );
        checks.push(("llm".into(), true, llm_detail));
        match DaemonClient::new(&config.daemon.listen) {
            Ok(client) => match client.status().await {
                Ok(_) => checks.push((
                    "daemon".into(),
                    true,
                    format!("running at {}", config.daemon.listen),
                )),
                Err(_) => checks.push((
                    "daemon".into(),
                    true,
                    format!("not running at {}", config.daemon.listen),
                )),
            },
            Err(e) => checks.push(("daemon".into(), false, e.to_string())),
        }
        let ledger_path = config.ledger_path();
        if ledger_path.exists() {
            match Ledger::open(&ledger_path).await {
                Ok(ledger) => match ledger.outbox_status_counts().await {
                    Ok(counts) => {
                        let pending = counts.get("pending").copied().unwrap_or(0);
                        let failed = counts.get("failed").copied().unwrap_or(0);
                        let detail = if failed > 0 {
                            format!(
                                "{pending} pending, {failed} failed (see `mimir outbox`; retry failed approvals with `mimir retry <id>`)"
                            )
                        } else {
                            format!("{pending} pending, 0 failed")
                        };
                        checks.push(("outbox".into(), failed == 0, detail));
                    }
                    Err(e) => checks.push(("outbox".into(), false, e.to_string())),
                },
                Err(e) => checks.push(("outbox".into(), false, e.to_string())),
            }
        } else {
            checks.push(("outbox".into(), true, "no ledger yet".into()));
        }
        match config.email.resolved_mail_root() {
            None => checks.push((
                "email".into(),
                true,
                "not configured (optional; set [email] mail_root)".into(),
            )),
            Some(root) => {
                let readable = std::fs::read_dir(&root).is_ok();
                if !readable {
                    checks.push((
                        "email".into(),
                        false,
                        format!(
                            "{} is not readable — grant Full Disk Access to the terminal/Mimir or fix [email] mail_root",
                            root.display()
                        ),
                    ));
                } else {
                    let indexed = if config.ledger_path().exists() {
                        match Ledger::open(&config.ledger_path()).await {
                            Ok(ledger) => ledger
                                .email_count()
                                .await
                                .map(|count| format!("{count} indexed"))
                                .unwrap_or_else(|e| format!("ledger error: {e}")),
                            Err(e) => format!("ledger error: {e}"),
                        }
                    } else {
                        "not synced yet".to_string()
                    };
                    checks.push((
                        "email".into(),
                        true,
                        format!("{} readable ({indexed})", root.display()),
                    ));
                }
            }
        }
        let calendar_cfg = &config.actions.calendar;
        if !calendar_cfg.is_configured() {
            checks.push((
                "calendar".into(),
                true,
                "local calendar only — events Mimir creates live in its ledger; set [actions.calendar] to also write them to CalDAV".into(),
            ));
        } else {
            match crate::calendar_write::calendar_auth(calendar_cfg) {
                Ok(_) => checks.push((
                    "calendar".into(),
                    true,
                    format!(
                        "CalDAV write-back to {} (account {})",
                        calendar_cfg.url.as_deref().unwrap_or_default().trim(),
                        calendar_cfg.account_label()
                    ),
                )),
                Err(e) => checks.push(("calendar".into(), false, e.to_string())),
            }
        }
    }
    if json {
        let value: Vec<_> = checks
            .iter()
            .map(|(check, ok, detail)| json!({"check": check, "ok": ok, "detail": detail}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        for (name, ok, detail) in &checks {
            println!(
                "[{}] {:<10} {}",
                if *ok { "ok" } else { "fail" },
                name,
                detail
            );
        }
    }
    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, ok, _)| !ok)
        .map(|(name, _, _)| name.as_str())
        .collect();
    if !failed.is_empty() {
        bail!(
            "doctor found {} failing check(s): {}",
            failed.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// events / decisions / trigger
// ---------------------------------------------------------------------------

async fn cmd_events(config_arg: Option<&PathBuf>, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let events: Vec<CalendarEvent> = client.events().await.context("listing events")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&events)?);
        return Ok(());
    }
    if events.is_empty() {
        println!("No events stored. Import one with `mimir calendar import <file.ics>`.");
        return Ok(());
    }
    for event in &events {
        println!(
            "{}  {:<10}  {}{}",
            fmt_time(event.starts_at),
            event.event_kind.as_str(),
            event.title,
            event
                .location
                .as_ref()
                .map(|l| format!(" @ {l}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

async fn cmd_decisions(config_arg: Option<&PathBuf>, limit: u32, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let decisions: Vec<DecisionRecord> =
        client.decisions(limit).await.context("listing decisions")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&decisions)?);
        return Ok(());
    }
    if decisions.is_empty() {
        println!("No decisions recorded yet.");
        return Ok(());
    }
    for d in &decisions {
        println!(
            "{}  {:<20}  {:<17}  score {:.2}  {}",
            fmt_time(d.created_at),
            d.rule_name,
            d.outcome,
            d.score,
            d.reason
        );
        if !d.evidence.is_empty() {
            println!("    evidence: {}", d.evidence.len());
            for ev in &d.evidence {
                let preview: String = ev.text.chars().take(120).collect();
                println!("      - [{}] {}", ev.id, preview);
            }
        }
    }
    Ok(())
}

async fn cmd_trigger(config_arg: Option<&PathBuf>, file: &str, json: bool) -> Result<()> {
    let (config, _) = load_config(config_arg)?;
    let client = client_from_config(&config)?;
    let text = if file == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading trigger from stdin")?;
        buf
    } else {
        std::fs::read_to_string(Path::new(file)).with_context(|| format!("reading {file}"))?
    };
    let trigger: Trigger = serde_json::from_str(&text).context("parsing trigger JSON")?;
    let result = client
        .trigger(&trigger)
        .await
        .context("submitting the trigger")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        let submitted = result["submitted"].as_bool().unwrap_or(false);
        println!(
            "Trigger {} {}",
            trigger.dedupe_key,
            if submitted {
                "submitted"
            } else {
                "already processed (duplicate)"
            }
        );
    }
    Ok(())
}
