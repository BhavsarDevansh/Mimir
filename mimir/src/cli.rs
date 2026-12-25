//! Command-line interface definition.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Mimir: a local proactive agent daemon and CLI.
#[derive(Debug, Parser)]
#[command(name = "mimir", version, about)]
pub struct Cli {
    /// Path to the config file (overrides MIMIR_CONFIG).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// The command to run.
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level commands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Write the example config and rules, and create the data directory.
    Init,
    /// Start the daemon in the background.
    Start,
    /// Run the daemon in the foreground.
    Daemon,
    /// Stop a running daemon.
    Stop,
    /// Show whether the daemon is running.
    Status {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a bounded agent task once and print its answer.
    Run {
        /// The task for the agent.
        task: String,
        /// Extra context blocks to prepend to the task (repeatable).
        #[arg(long = "context")]
        context: Vec<String>,
        /// Also print the tool calls made.
        #[arg(long)]
        verbose: bool,
    },
    /// Chat with the agent interactively (lines from stdin, EOF to exit).
    Chat {
        /// Retain each exchange in memory as a `mimir:chat:<session>-<turn>`
        /// document. Off by default: chat turns are conversation, not user memory.
        #[arg(long)]
        remember: bool,
    },
    /// List pending suggestions in the inbox.
    Inbox {
        /// Include decided approvals (most recent first).
        #[arg(long)]
        all: bool,
        /// Maximum entries when --all is used.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a pending suggestion (delivers it and records acceptance).
    Approve {
        /// The approval id from `mimir inbox`.
        id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reject a pending suggestion (records the rejection).
    Reject {
        /// The approval id from `mimir inbox`.
        id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Retry the delivery of a failed approval.
    Retry {
        /// The approval id from `mimir inbox --all`.
        id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the delivery outbox (pending retries and failed deliveries).
    Outbox {
        /// Include delivered entries.
        #[arg(long)]
        all: bool,
        /// Maximum entries to show.
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the loaded rules.
    Rules {
        /// The rule action.
        #[command(subcommand)]
        command: Option<RulesCommand>,
    },
    /// Query or write memory directly.
    Memory {
        /// The memory action.
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// Calendar ingestion.
    Calendar {
        /// The calendar action.
        #[command(subcommand)]
        command: CalendarCommand,
    },
    /// Manage Mimir's internal reminders.
    Reminders {
        /// The reminders action (default: list open reminders).
        #[command(subcommand)]
        command: Option<RemindersCommand>,
    },
    /// Email sense: sync the Apple Mail store, list indexed mail, or search.
    Email {
        /// The email action.
        #[command(subcommand)]
        command: EmailCommand,
    },
    /// Manage Hindsight webhooks for memory-change triggers.
    Hooks {
        /// The hooks action.
        #[command(subcommand)]
        command: HooksCommand,
    },
    /// Reload rules from the rules directory without restarting the daemon.
    Reload {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check configuration, rules, Hindsight connectivity, and the daemon.
    Doctor {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// List stored calendar events.
    Events {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the decision audit log.
    Decisions {
        /// Maximum entries.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Submit a trigger JSON payload to the daemon (for testing rules).
    Trigger {
        /// Path to a JSON trigger file, or `-` for stdin.
        file: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `mimir hooks` subcommands.
#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// Register Mimir's webhook receiver on the Hindsight bank.
    Register {
        /// Callback URL (defaults to `http://<daemon.listen>/hooks/hindsight`).
        #[arg(long)]
        url: Option<String>,
        /// HMAC signing secret (defaults to `daemon.webhook_secret`).
        #[arg(long)]
        secret: Option<String>,
        /// Event type to subscribe (repeatable; defaults to all three).
        #[arg(long = "event")]
        events: Vec<String>,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// List webhooks registered on the bank.
    List {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a webhook by id.
    Remove {
        /// The webhook id.
        id: String,
    },
}

/// `mimir rules` subcommands.
#[derive(Debug, Subcommand)]
pub enum RulesCommand {
    /// List rules.
    List {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one rule in full.
    Show {
        /// The rule name.
        name: String,
    },
    /// Show per-rule decision/approval history and learning signals.
    Stats {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Preview what a rule would do for a trigger, without side effects.
    Test {
        /// The rule name.
        name: String,
        /// Trigger JSON file, or `-` for stdin. Optional for timer rules, which
        /// use the current time as their slot.
        #[arg(long)]
        trigger: Option<String>,
        /// Skip the agent run and show the rendered goal instead.
        #[arg(long)]
        no_agent: bool,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `mimir memory` subcommands.
#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// Recall evidence from the memory bank.
    Recall {
        /// The query.
        query: String,
        /// Comma-separated tag filter.
        #[arg(long)]
        tags: Option<String>,
        /// Result token budget.
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ask memory to synthesize an answer.
    Reflect {
        /// The question.
        query: String,
        /// Comma-separated tag filter.
        #[arg(long)]
        tags: Option<String>,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remember a fact (retain a document).
    Remember {
        /// The fact, in plain prose.
        content: String,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
        /// Document id (defaults to a fresh `mimir:harness:<uuid>`).
        #[arg(long)]
        document_id: Option<String>,
        /// Optional context line.
        #[arg(long)]
        context: Option<String>,
        /// Wait for extraction to finish before returning.
        #[arg(long)]
        wait: bool,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Forget a memory document (delete it and everything derived from it).
    Forget {
        /// The document id, e.g. mimir:calendar:default:uid-1.
        document_id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `mimir email` subcommands.
#[derive(Debug, Subcommand)]
pub enum EmailCommand {
    /// Scan the Apple Mail store and index inbox mail into the ledger.
    Sync {
        /// Mail store root (overrides `[email] mail_root`).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// List recently indexed inbox mail from the ledger.
    List {
        /// Maximum emails to show.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Search received mail in the local Apple Mail store.
    Search {
        /// Words to find in subject, sender, or body.
        query: Option<String>,
        /// Only mail whose sender name or address contains this text.
        #[arg(long)]
        from: Option<String>,
        /// Only mail whose subject contains this text.
        #[arg(long)]
        subject: Option<String>,
        /// Only mail received on or after this RFC 3339 time.
        #[arg(long)]
        since: Option<String>,
        /// Only mail received on or before this RFC 3339 time.
        #[arg(long)]
        until: Option<String>,
        /// Maximum matches to show.
        #[arg(long, default_value_t = 10)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `mimir reminders` subcommands.
#[derive(Debug, Subcommand)]
pub enum RemindersCommand {
    /// List open reminders (pending or fired), soonest first.
    List {
        /// Include done and cancelled reminders instead.
        #[arg(long)]
        all: bool,
        /// Maximum reminders to show.
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a reminder due after a duration, or at an RFC 3339 time.
    Add {
        /// What to remind you about.
        title: String,
        /// Delay from now, e.g. `3d`, `6h`, `2h 30m`.
        #[arg(long = "in", conflicts_with = "at")]
        in_duration: Option<String>,
        /// Absolute due time in RFC 3339 (UTC or with offset).
        #[arg(long)]
        at: Option<String>,
        /// Optional extra details.
        #[arg(long)]
        notes: Option<String>,
        /// Optional Hindsight document id this reminder came from.
        #[arg(long)]
        source_document: Option<String>,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Mark a reminder done.
    Done {
        /// The reminder id from `mimir reminders`.
        id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a reminder.
    Cancel {
        /// The reminder id from `mimir reminders`.
        id: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Postpone a reminder by a duration from its due time (or from now if
    /// it is already overdue).
    Snooze {
        /// The reminder id from `mimir reminders`.
        id: String,
        /// How long to postpone, e.g. `1h`, `1d`.
        duration: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `mimir calendar` subcommands.
#[derive(Debug, Subcommand)]
pub enum CalendarCommand {
    /// Add an event to Mimir's calendar (and to the CalDAV calendar when
    /// `[actions.calendar]` is configured).
    Add {
        /// Event title.
        title: String,
        /// Start time in RFC 3339 (UTC or with an offset).
        #[arg(long)]
        at: Option<String>,
        /// Start time as a delay from now, e.g. '2h' or '3d' (instead of --at).
        #[arg(long = "in")]
        in_delay: Option<String>,
        /// Event length, e.g. '30m' or '1h 30m' (default 1h).
        #[arg(long)]
        duration: Option<String>,
        /// End time in RFC 3339 (instead of --duration).
        #[arg(long)]
        ends_at: Option<String>,
        /// Where the event is.
        #[arg(long)]
        location: Option<String>,
        /// Extra notes for the event.
        #[arg(long)]
        description: Option<String>,
        /// Print the created event as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sync a CalDAV calendar into the daemon, incrementally via a stored
    /// sync token.
    Sync {
        /// The CalDAV calendar collection URL.
        #[arg(long)]
        url: String,
        /// Account label used in event ids and document ids.
        #[arg(long, default_value = "default")]
        account: String,
        /// HTTP Basic username (used with --password-env).
        #[arg(long)]
        username: Option<String>,
        /// Name of the environment variable holding the app password.
        #[arg(long)]
        password_env: Option<String>,
        /// Name of the environment variable holding an OAuth bearer token.
        #[arg(long)]
        token_env: Option<String>,
        /// Ignore the stored sync token and perform a full sync.
        #[arg(long)]
        full: bool,
    },
    /// Import an iCalendar (.ics) file into the daemon: retains documents and
    /// stores typed event records for the scheduler.
    Import {
        /// Path to the .ics file.
        file: PathBuf,
        /// Account label used in event ids and document ids.
        #[arg(long, default_value = "default")]
        account: String,
    },
    /// Parse an iCalendar file and print the events it would import (no daemon).
    Parse {
        /// Path to the .ics file.
        file: PathBuf,
        /// Account label.
        #[arg(long, default_value = "default")]
        account: String,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Output format helper for list commands.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable table.
    Text,
    /// JSON.
    Json,
}
