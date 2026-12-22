//! Mimir configuration.
//!
//! Loaded from `~/.config/mimir/config.toml` (or `MIMIR_CONFIG`); every field
//! has a default so Mimir starts with no config file. A few environment
//! variables override the common settings for tests and one-off runs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Configuration load error.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Reading the config file failed.
    #[error("failed to read config file {path}: {source}")]
    Io {
        /// The file that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The config file was not valid TOML for Mimir's shape.
    #[error("invalid config file {path}: {source}")]
    Parse {
        /// The file that failed.
        path: PathBuf,
        /// Underlying TOML error.
        #[source]
        source: toml::de::Error,
    },
}

/// Top-level Mimir configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    /// The LLM used by the harness.
    pub llm: LlmConfig,
    /// The memory backend (Hindsight).
    pub memory: MemoryConfig,
    /// Harness budgets and prompt.
    pub agent: AgentConfig,
    /// Daemon listen address, webhook secret, scheduler cadence.
    pub daemon: DaemonConfig,
    /// Outbound action settings (email drafts, Home Assistant, CalDAV).
    pub actions: ActionsConfig,
    /// Email sense settings (Apple Mail local store).
    pub email: EmailConfig,
    /// Maps: geocoding and travel-time lookups.
    pub maps: MapsConfig,
    /// Optional path overrides (defaults are derived from the OS dirs).
    pub paths: PathsConfig,
}

/// Maps settings: a Nominatim-compatible geocoder and OSRM-compatible routing
/// endpoints per travel mode. The defaults are keyless OpenStreetMap services,
/// so `maps_lookup` works with no setup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MapsConfig {
    /// Nominatim-compatible geocoder base URL.
    pub geocode_url: String,
    /// OSRM-compatible driving route endpoint (up to `/route/v1/driving`).
    pub driving_url: String,
    /// OSRM-compatible cycling route endpoint.
    pub cycling_url: String,
    /// OSRM-compatible walking route endpoint.
    pub walking_url: String,
    /// HTTP timeout for a maps request, in seconds.
    pub timeout_secs: u64,
    /// `User-Agent` sent to the maps services (their usage policies ask for
    /// one that identifies the application).
    pub user_agent: String,
}

impl Default for MapsConfig {
    fn default() -> Self {
        Self {
            geocode_url: "https://nominatim.openstreetmap.org".into(),
            driving_url: "https://routing.openstreetmap.de/routed-car/route/v1/driving".into(),
            cycling_url: "https://routing.openstreetmap.de/routed-bike/route/v1/bike".into(),
            walking_url: "https://routing.openstreetmap.de/routed-foot/route/v1/foot".into(),
            timeout_secs: 15,
            user_agent: "mimir/1.0 (local personal assistant)".into(),
        }
    }
}

/// Email sense settings for reading the local Apple Mail store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmailConfig {
    /// Root of the Apple Mail store (e.g. `~/Library/Mail`). `None` disables
    /// the email sense; on macOS the daemon process needs Full Disk Access to
    /// read it.
    pub mail_root: Option<PathBuf>,
    /// How often the daemon scans the mail store, in seconds (0 disables
    /// periodic scans; `mimir email sync` still works).
    pub sync_interval_secs: u64,
    /// Only emails received within this many hours become `email_received`
    /// triggers; older unnotified mail is indexed silently.
    pub trigger_window_hours: u64,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            mail_root: None,
            sync_interval_secs: 300,
            trigger_window_hours: 72,
        }
    }
}

impl EmailConfig {
    /// The configured mail root with a leading `~` resolved to the home dir.
    pub fn resolved_mail_root(&self) -> Option<PathBuf> {
        let raw = self.mail_root.as_ref()?;
        let text = raw.to_string_lossy();
        if text == "~" {
            return dirs::home_dir();
        }
        if let Some(rest) = text.strip_prefix("~/") {
            return dirs::home_dir().map(|home| home.join(rest));
        }
        Some(raw.clone())
    }
}

/// Outbound action settings for deliverers beyond notifications.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ActionsConfig {
    /// Directory email drafts are written to (default `<data_dir>/drafts`).
    pub drafts_dir: Option<PathBuf>,
    /// Allow `autonomous` rules to perform consequential deliveries (Home
    /// Assistant calls, calendar writes) without approval. Off by default.
    pub allow_autonomous_side_effects: bool,
    /// Consequential outcome kinds an `autonomous` rule may still perform
    /// without approval (e.g. `["calendar_event"]`). Kinds: `calendar_event`,
    /// `home_assistant`, `memory_forget`. Empty by default.
    pub autonomous_outcomes: Vec<String>,
    /// Home Assistant REST API settings.
    pub home_assistant: HomeAssistantConfig,
    /// CalDAV write-back settings.
    pub calendar: CalendarActionConfig,
}

/// Home Assistant REST settings.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HomeAssistantConfig {
    /// Base URL, e.g. `http://homeassistant.local:8123`.
    pub base_url: Option<String>,
    /// Bearer token (long-lived access token). Prefer `token_env`.
    pub token: Option<String>,
    /// Name of an environment variable holding the token (takes precedence).
    pub token_env: Option<String>,
}

impl std::fmt::Debug for HomeAssistantConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HomeAssistantConfig")
            .field("base_url", &self.base_url)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("token_env", &self.token_env)
            .finish()
    }
}

/// CalDAV write-back settings.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CalendarActionConfig {
    /// CalDAV calendar collection URL that events are created in.
    pub url: Option<String>,
    /// Account label Mimir-created events are stored under (default
    /// `mimir`). Use the same label you pass to `mimir calendar sync --account`
    /// so synced and created events merge into one record.
    pub account: Option<String>,
    /// HTTP Basic username.
    pub username: Option<String>,
    /// HTTP Basic password. Prefer `password_env`.
    pub password: Option<String>,
    /// Name of an environment variable holding the Basic password.
    pub password_env: Option<String>,
    /// Bearer token alternative to username/password. Prefer `token_env`.
    pub token: Option<String>,
    /// Name of an environment variable holding the bearer token.
    pub token_env: Option<String>,
}

impl CalendarActionConfig {
    /// The account label events created by Mimir are stored under.
    pub fn account_label(&self) -> String {
        self.account
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or("mimir")
            .to_string()
    }

    /// Whether a CalDAV write-back target is configured.
    pub fn is_configured(&self) -> bool {
        self.url
            .as_deref()
            .map(str::trim)
            .is_some_and(|url| !url.is_empty())
    }
}

impl std::fmt::Debug for CalendarActionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalendarActionConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("password_env", &self.password_env)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("token_env", &self.token_env)
            .finish()
    }
}

/// LLM provider settings (OpenAI-compatible chat completions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Base URL, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    /// API key (sent as `Authorization: Bearer` when non-empty).
    pub api_key: String,
    /// Model name.
    pub model: String,
    /// Optional `max_tokens` for each completion.
    pub max_tokens: Option<u32>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
            max_tokens: Some(1024),
            temperature: None,
            timeout_secs: 120,
        }
    }
}

/// Hindsight memory settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    /// Base URL of the Hindsight API.
    pub hindsight_url: String,
    /// Bank id — the single personal bank Mimir shares with the other agents.
    pub bank: String,
    /// Optional bearer token for Hindsight deployments with API auth.
    pub api_key: Option<String>,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
    /// Prefix for document ids Mimir writes (kept as `mimir` by convention).
    pub document_prefix: String,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            hindsight_url: "http://127.0.0.1:8888".into(),
            bank: "devansh".into(),
            api_key: None,
            timeout_secs: 120,
            document_prefix: "mimir".into(),
        }
    }
}

/// Harness budgets and prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Maximum tool-call rounds per harness run.
    pub max_rounds: u8,
    /// Wall-clock budget per harness run, in seconds.
    pub max_seconds: u64,
    /// Maximum calls to the same tool per run (0 = unlimited). Guards
    /// against a model looping on a slow tool.
    pub max_calls_per_tool: u8,
    /// Optional system prompt override.
    pub system_prompt: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_rounds: 6,
            max_seconds: 120,
            max_calls_per_tool: 3,
            system_prompt: None,
        }
    }
}

/// How the daemon delivers notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationMode {
    /// OS notifications (macOS Notification Centre via `osascript`; logged on
    /// other platforms).
    #[default]
    System,
    /// Log notifications only (headless machines, tests).
    Log,
}

/// Daemon settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Loopback address the daemon serves its API on.
    pub listen: String,
    /// Optional HMAC secret for the Hindsight webhook receiver.
    pub webhook_secret: Option<String>,
    /// How far ahead the scheduler looks for upcoming calendar events, in hours.
    pub calendar_lookahead_hours: u32,
    /// Scheduler tick interval, in seconds.
    pub scheduler_interval_secs: u64,
    /// Maximum triggers processed concurrently by the worker.
    pub worker_concurrency: usize,
    /// How notifications are delivered.
    pub notifications: NotificationMode,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7777".into(),
            webhook_secret: None,
            calendar_lookahead_hours: 24,
            scheduler_interval_secs: 20,
            worker_concurrency: 4,
            notifications: NotificationMode::System,
        }
    }
}

/// Optional path overrides. When `None`, OS-idiomatic defaults are used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PathsConfig {
    /// Override the data directory (ledger, logs, pid file).
    pub data_dir: Option<PathBuf>,
    /// Override the rules directory.
    pub rules_dir: Option<PathBuf>,
}

impl Config {
    /// The default config file path (`~/.config/mimir/config.toml`, or
    /// `MIMIR_CONFIG`).
    pub fn default_config_path() -> PathBuf {
        if let Ok(path) = std::env::var("MIMIR_CONFIG") {
            if !path.trim().is_empty() {
                return PathBuf::from(path);
            }
        }
        config_dir().join("config.toml")
    }

    /// Load the config from the default path (or the path in `MIMIR_CONFIG`).
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&Self::default_config_path())
    }

    /// Load config from a specific path; a missing file yields defaults.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let mut config = if path.exists() {
            let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            toml::from_str::<Config>(&text).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?
        } else {
            Self::default()
        };
        config.apply_env_overrides();
        Ok(config)
    }

    /// Apply environment overrides (safe: reads only).
    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("MIMIR_HINDSIGHT_URL") {
            if !v.trim().is_empty() {
                self.memory.hindsight_url = v;
            }
        }
        if let Ok(v) = std::env::var("MIMIR_BANK") {
            if !v.trim().is_empty() {
                self.memory.bank = v;
            }
        }
        if let Ok(v) = std::env::var("MIMIR_LLM_BASE_URL") {
            if !v.trim().is_empty() {
                self.llm.base_url = v;
            }
        }
        if let Ok(v) = std::env::var("MIMIR_LLM_MODEL") {
            if !v.trim().is_empty() {
                self.llm.model = v;
            }
        }
        if let Ok(v) = std::env::var("MIMIR_DATA_DIR") {
            if !v.trim().is_empty() {
                self.paths.data_dir = Some(PathBuf::from(v));
            }
        }
        if let Ok(v) = std::env::var("MIMIR_RULES_DIR") {
            if !v.trim().is_empty() {
                self.paths.rules_dir = Some(PathBuf::from(v));
            }
        }
        if let Ok(v) = std::env::var("MIMIR_WEBHOOK_SECRET") {
            if !v.trim().is_empty() {
                self.daemon.webhook_secret = Some(v);
            }
        }
        if let Ok(v) = std::env::var("MIMIR_MAIL_ROOT") {
            if !v.trim().is_empty() {
                self.email.mail_root = Some(PathBuf::from(v));
            }
        }
    }

    /// Data directory: override, else `$XDG_DATA_HOME/mimir` (or the platform
    /// data dir), falling back to `./data`.
    pub fn data_dir(&self) -> PathBuf {
        if let Some(dir) = &self.paths.data_dir {
            return dir.clone();
        }
        dirs::data_dir()
            .map(|d| d.join("mimir"))
            .unwrap_or_else(|| PathBuf::from("data"))
    }

    /// Rules directory: override, else `<config_dir>/rules`.
    pub fn rules_dir(&self) -> PathBuf {
        if let Some(dir) = &self.paths.rules_dir {
            return dir.clone();
        }
        config_dir().join("rules")
    }

    /// Path to the operational SQLite ledger.
    pub fn ledger_path(&self) -> PathBuf {
        self.data_dir().join("ledger.sqlite")
    }

    /// Path to the daemon log file.
    pub fn log_path(&self) -> PathBuf {
        self.data_dir().join("mimir.log")
    }

    /// Path to the daemon pid file.
    pub fn pid_path(&self) -> PathBuf {
        self.data_dir().join("mimir.pid")
    }

    /// Build the `mimir-memory` Hindsight configuration from this config.
    pub fn hindsight_config(&self) -> mimir_memory::HindsightConfig {
        mimir_memory::HindsightConfig {
            base_url: self.memory.hindsight_url.clone(),
            bank: self.memory.bank.clone(),
            api_key: self.memory.api_key.clone(),
            timeout_secs: self.memory.timeout_secs,
        }
    }
}

/// The config directory (`$XDG_CONFIG_HOME/mimir` or the platform config dir).
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("mimir"))
        .unwrap_or_else(|| PathBuf::from(".mimir"))
}

/// A commented default config template written by `mimir init`.
pub fn example_config_toml() -> &'static str {
    r#"# Mimir configuration
[llm]
base_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4o-mini"
# Must not exceed the model's maximum output tokens (provider-specific).
max_tokens = 1024
timeout_secs = 120

[memory]
# Hindsight (the single personal bank Mimir shares with other agents)
hindsight_url = "http://127.0.0.1:8888"
bank = "devansh"
timeout_secs = 120

[agent]
max_rounds = 6
max_seconds = 120
max_calls_per_tool = 3

[daemon]
listen = "127.0.0.1:7777"
calendar_lookahead_hours = 24
scheduler_interval_secs = 20
# Maximum triggers processed concurrently (same-rule triggers are serialized)
worker_concurrency = 4
# "system" (OS notifications) or "log" (headless)
notifications = "system"
# webhook_secret = "set-a-secret-and-register-it-with-hindsight"

[actions]
# drafts_dir = "…"                # email drafts (default: <data_dir>/drafts)
# allow_autonomous_side_effects = false  # autonomous rules may call HA/CalDAV without approval
# autonomous_outcomes = ["calendar_event"]  # consequential kinds autonomous rules may still run
[actions.home_assistant]
# base_url = "http://homeassistant.local:8123"
# token_env = "HOME_ASSISTANT_TOKEN"   # or token = "…"
[actions.calendar]
# CalDAV write-back: events Mimir creates are also written to this calendar
# url = "https://caldav.example.com/cal/"
# account = "mimir"                    # label to store created events under
# username = "you@example.com"
# password_env = "CALDAV_PW"           # or token_env = "CALDAV_TOKEN"

[maps]
# Geocoding and travel times for `maps_lookup`. Defaults are keyless
# OpenStreetMap services (Nominatim + OSRM); point these at any
# Nominatim/OSRM-compatible provider to change that.
# geocode_url = "https://nominatim.openstreetmap.org"
# driving_url = "https://routing.openstreetmap.de/routed-car/route/v1/driving"
# cycling_url = "https://routing.openstreetmap.de/routed-bike/route/v1/bike"
# walking_url = "https://routing.openstreetmap.de/routed-foot/route/v1/foot"
# timeout_secs = 15

[email]
# Apple Mail local store (macOS; the process needs Full Disk Access)
# mail_root = "~/Library/Mail"
# sync_interval_secs = 300        # daemon scan cadence (0 = manual `mimir email sync`)
# trigger_window_hours = 72       # only mail received within this window fires email_received

[paths]
# data_dir = "~/.local/share/mimir"
# rules_dir = "~/.config/mimir/rules"
"#
}

/// The example config with an active `webhook_secret` (written by `mimir init`).
pub fn example_config_toml_with_secret(secret: &str) -> String {
    example_config_toml().replace(
        "# webhook_secret = \"set-a-secret-and-register-it-with-hindsight\"",
        &format!("webhook_secret = \"{secret}\""),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sensible() {
        let cfg = Config::default();
        assert_eq!(cfg.memory.bank, "devansh");
        assert_eq!(cfg.daemon.listen, "127.0.0.1:7777");
        assert_eq!(cfg.daemon.worker_concurrency, 4);
        assert_eq!(cfg.agent.max_rounds, 6);
        assert_eq!(cfg.actions, ActionsConfig::default());
        assert!(cfg.actions.home_assistant.base_url.is_none());
    }

    #[test]
    fn actions_config_parses_and_redacts_secrets_in_debug() {
        let toml = r#"
[actions]
drafts_dir = "/tmp/drafts"
[actions.home_assistant]
base_url = "http://ha.local:8123"
token = "ha-secret-token"
[actions.calendar]
url = "https://caldav.example.com/cal/"
username = "me@example.com"
password = "cal-secret-password"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.actions.drafts_dir, Some(PathBuf::from("/tmp/drafts")));
        assert_eq!(
            cfg.actions.home_assistant.base_url.as_deref(),
            Some("http://ha.local:8123")
        );
        assert_eq!(
            cfg.actions.calendar.username.as_deref(),
            Some("me@example.com")
        );
        let debug = format!("{:?}", cfg.actions);
        assert!(!debug.contains("ha-secret-token"), "{debug}");
        assert!(!debug.contains("cal-secret-password"), "{debug}");
        assert!(debug.contains("***"), "{debug}");
    }

    #[test]
    fn missing_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load_from(&dir.path().join("missing.toml")).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[memory]\nbank = \"someone\"\n[daemon]\nlisten = \"127.0.0.1:9000\"\n",
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg.memory.bank, "someone");
        assert_eq!(cfg.memory.hindsight_url, "http://127.0.0.1:8888");
        assert_eq!(cfg.daemon.listen, "127.0.0.1:9000");
    }

    #[test]
    fn invalid_toml_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[memory\nbank = ").unwrap();
        assert!(matches!(
            Config::load_from(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn example_config_parses() {
        let cfg: Config = toml::from_str(example_config_toml()).unwrap();
        assert_eq!(cfg.memory.bank, "devansh");
        assert_eq!(cfg.daemon.listen, "127.0.0.1:7777");
    }

    #[test]
    fn example_config_with_secret_activates_the_webhook_secret() {
        let text = example_config_toml_with_secret("abc123");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.daemon.webhook_secret.as_deref(), Some("abc123"));
        assert!(!text.contains("set-a-secret-and-register-it-with-hindsight"));
    }

    #[test]
    fn email_config_parses_with_defaults_and_tilde_expansion() {
        let default = EmailConfig::default();
        assert_eq!(default.mail_root, None);
        assert_eq!(default.sync_interval_secs, 300);
        assert_eq!(default.trigger_window_hours, 72);
        assert_eq!(default.resolved_mail_root(), None);

        let cfg: Config = toml::from_str(
            "[email]\nmail_root = \"/tmp/Mail\"\nsync_interval_secs = 60\ntrigger_window_hours = 24\n",
        )
        .unwrap();
        assert_eq!(cfg.email.mail_root, Some(PathBuf::from("/tmp/Mail")));
        assert_eq!(cfg.email.sync_interval_secs, 60);
        assert_eq!(cfg.email.trigger_window_hours, 24);
        assert_eq!(
            cfg.email.resolved_mail_root(),
            Some(PathBuf::from("/tmp/Mail"))
        );

        let tilde = EmailConfig {
            mail_root: Some(PathBuf::from("~/Library/Mail")),
            ..EmailConfig::default()
        };
        let resolved = tilde.resolved_mail_root().unwrap();
        assert!(
            resolved.ends_with(PathBuf::from("Library/Mail")),
            "{}",
            resolved.display()
        );
    }

    #[test]
    fn path_overrides_are_honoured() {
        let mut cfg = Config::default();
        cfg.paths.data_dir = Some(PathBuf::from("/tmp/mimir-data"));
        cfg.paths.rules_dir = Some(PathBuf::from("/tmp/mimir-rules"));
        assert_eq!(
            cfg.ledger_path(),
            PathBuf::from("/tmp/mimir-data/ledger.sqlite")
        );
        assert_eq!(cfg.rules_dir(), PathBuf::from("/tmp/mimir-rules"));
    }
}
