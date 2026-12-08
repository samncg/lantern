//! TOML configuration: file locations, defaults and validation.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The commented example file, embedded so `init-config` can write it and the
/// test suite can prove it parses.
pub const EXAMPLE_CONFIG: &str = include_str!("../lantern.toml.example");

/// `%APPDATA%\Lantern`
pub fn app_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Lantern")
}

pub fn default_config_path() -> PathBuf {
    app_dir().join("lantern.toml")
}

pub fn log_dir() -> PathBuf {
    app_dir().join("logs")
}

/// The SQLite queue.
pub fn db_path() -> PathBuf {
    app_dir().join("lantern.db")
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub idle: IdleConfig,
    pub llm: LlmConfig,
    pub pipeline: PipelineConfig,
    pub sources: SourcesConfig,
    pub notify: NotifyConfig,
    pub urgent: UrgentConfig,
    pub agent: AgentConfig,
    pub logging: LoggingConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdleConfig {
    pub idle_minutes: u64,
    pub cooldown_minutes: u64,
    pub gpu_busy_percent: u32,
    pub gpu_quiet_seconds: u64,
    pub gpu_index: u32,
    pub min_free_ram_gb: f64,
    pub blocked_processes: Vec<String>,
    pub block_steam_games: bool,
    pub block_fullscreen: bool,
    pub fullscreen_ignore: Vec<String>,
    pub poll_ms_running: u64,
    pub poll_ms_idle: u64,
    pub slow_probe_ms: u64,
    pub dry_run_heartbeat_seconds: u64,
    pub force_run_minutes: u64,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            idle_minutes: 10,
            cooldown_minutes: 5,
            gpu_busy_percent: 15,
            gpu_quiet_seconds: 60,
            gpu_index: 0,
            min_free_ram_gb: 6.0,
            blocked_processes: vec!["r5apex.exe".into(), "r5apex_dx12.exe".into()],
            block_steam_games: true,
            block_fullscreen: true,
            fullscreen_ignore: vec!["LockApp.exe".into()],
            poll_ms_running: 200,
            poll_ms_idle: 1000,
            slow_probe_ms: 2000,
            dry_run_heartbeat_seconds: 30,
            force_run_minutes: 15,
        }
    }
}

impl IdleConfig {
    pub fn idle_threshold(&self) -> Duration {
        Duration::from_secs(self.idle_minutes * 60)
    }
    pub fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_minutes * 60)
    }
    pub fn gpu_quiet(&self) -> Duration {
        Duration::from_secs(self.gpu_quiet_seconds)
    }
    pub fn force_run(&self) -> Duration {
        Duration::from_secs(self.force_run_minutes * 60)
    }
    pub fn min_free_ram_bytes(&self) -> u64 {
        (self.min_free_ram_gb * 1024.0 * 1024.0 * 1024.0) as u64
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub server_path: PathBuf,
    pub model_path: PathBuf,
    pub host: String,
    pub port: u16,
    pub args: Vec<String>,
    pub batch_size: usize,
    pub startup_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub keep_alive_secs: u64,
    pub max_tokens: u32,
    pub temperature: f32,
    pub extra_body: toml::Table,
}

impl Default for LlmConfig {
    fn default() -> Self {
        let mut kwargs = toml::Table::new();
        kwargs.insert("enable_thinking".into(), toml::Value::Boolean(false));
        let mut extra_body = toml::Table::new();
        extra_body.insert("chat_template_kwargs".into(), toml::Value::Table(kwargs));
        Self {
            server_path: PathBuf::from("C:/llama.cpp/llama-server.exe"),
            model_path: PathBuf::from("D:/models/Qwen4-35B-A3B-UD-IQ3_XXS.gguf"),
            host: "127.0.0.1".into(),
            port: 8089,
            args: [
                "-ngl", "99", "--n-cpu-moe", "20", "-c", "16384", "-fa", "on", "--jinja",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            batch_size: 10,
            startup_timeout_secs: 180,
            request_timeout_secs: 120,
            keep_alive_secs: 300,
            max_tokens: 300,
            temperature: 0.2,
            extra_body,
        }
    }
}

impl LlmConfig {
    pub fn base_url(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("http://{host}:{}", self.port)
    }

    /// Flags Lantern sets itself; they must not also appear in `args`.
    pub const RESERVED_ARGS: &'static [&'static str] = &[
        "-m",
        "--model",
        "-mu",
        "--model-url",
        "-hf",
        "-hfr",
        "--hf-repo",
        "--host",
        "--port",
    ];
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineConfig {
    pub max_body_chars: usize,
    pub retention_days: u32,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            max_body_chars: 2000,
            retention_days: 14,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourcesConfig {
    pub toast: ToastConfig,
    pub graph: GraphConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToastConfig {
    pub enabled: bool,
    pub apps: Vec<String>,
    pub poll_seconds: u64,
    pub max_age_hours: u64,
}

impl Default for ToastConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            apps: vec!["Outlook".into(), "Teams".into()],
            poll_seconds: 5,
            max_age_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphConfig {
    pub enabled: bool,
    pub client_id: String,
    pub tenant: String,
    pub poll_seconds: u64,
    pub max_backoff_seconds: u64,
    pub mail: bool,
    pub teams: bool,
    pub initial_lookback_hours: u64,
    pub skip_read: bool,
    pub fetch_full_body: bool,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            client_id: String::new(),
            tenant: "organizations".into(),
            poll_seconds: 120,
            max_backoff_seconds: 1800,
            mail: true,
            teams: true,
            initial_lookback_hours: 24,
            skip_read: true,
            fetch_full_body: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub discord: DiscordConfig,
    pub whatsapp: WhatsAppConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscordConfig {
    pub user_id: String,
    pub digest_max_age_minutes: u64,
    pub digest_max_items: usize,
    pub send_urgent_digest_immediately: bool,
    pub commands: bool,
    pub command_poll_seconds: u64,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            user_id: String::new(),
            digest_max_age_minutes: 60,
            digest_max_items: 25,
            send_urgent_digest_immediately: true,
            commands: true,
            command_poll_seconds: 20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WhatsAppConfig {
    pub enabled: bool,
    pub phone_number_id: String,
    pub to: String,
    pub api_version: String,
    pub template_name: String,
    pub template_language: String,
}

impl Default for WhatsAppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            phone_number_id: String::new(),
            to: String::new(),
            api_version: "v23.0".into(),
            template_name: String::new(),
            template_language: "en".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UrgentConfig {
    pub senders: Vec<String>,
    pub keywords: Vec<String>,
    pub max_per_hour: usize,
    pub preview_chars: usize,
}

impl Default for UrgentConfig {
    fn default() -> Self {
        Self {
            senders: Vec::new(),
            keywords: vec!["deadline".into(), "exam".into(), "urgent".into()],
            max_per_hour: 10,
            preview_chars: 300,
        }
    }
}

/// The Discord chat agent: answers questions about your messages, drafts
/// replies, and manages Lantern's own rules and reminders.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub enabled: bool,
    /// Most tool calls the model may make for one question.
    pub max_steps: usize,
    /// Longest answer, in tokens.
    pub max_tokens: u32,
    /// Earlier questions and answers kept as context for follow-ups.
    pub history_turns: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_steps: 6,
            max_tokens: 768,
            history_turns: 3,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: String,
    pub keep_days: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            keep_days: 7,
        }
    }
}

impl Config {
    /// Parse and validate. Returns the config plus non-fatal warnings.
    pub fn from_toml(text: &str) -> Result<(Config, Vec<String>)> {
        let cfg: Config = toml::from_str(text).context("config is not valid TOML for Lantern")?;
        let warnings = cfg.validate()?;
        Ok((cfg, warnings))
    }

    pub fn load(path: &Path) -> Result<(Config, Vec<String>)> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "cannot read config {} (run `lantern init-config` to create it)",
                path.display()
            )
        })?;
        Self::from_toml(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Hard errors fail; soft problems come back as warnings.
    pub fn validate(&self) -> Result<Vec<String>> {
        let mut errors: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();

        let i = &self.idle;
        if i.idle_minutes == 0 {
            errors.push("idle.idle_minutes must be at least 1".into());
        }
        if i.cooldown_minutes > 24 * 60 {
            errors.push("idle.cooldown_minutes must be at most 1440".into());
        }
        if !(1..=100).contains(&i.gpu_busy_percent) {
            errors.push("idle.gpu_busy_percent must be between 1 and 100".into());
        }
        if i.gpu_quiet_seconds > 3600 {
            errors.push("idle.gpu_quiet_seconds must be at most 3600".into());
        }
        if !(0.0..=1024.0).contains(&i.min_free_ram_gb) {
            errors.push("idle.min_free_ram_gb must be between 0 and 1024".into());
        }
        if !(50..=1000).contains(&i.poll_ms_running) {
            errors.push(
                "idle.poll_ms_running must be 50..=1000 (the 2-second kill budget depends on it)"
                    .into(),
            );
        }
        if !(100..=5000).contains(&i.poll_ms_idle) {
            errors.push("idle.poll_ms_idle must be 100..=5000".into());
        }
        if !(200..=30_000).contains(&i.slow_probe_ms) {
            errors.push("idle.slow_probe_ms must be 200..=30000".into());
        }
        if i.blocked_processes.iter().any(|p| p.trim().is_empty()) {
            errors.push("idle.blocked_processes contains an empty name".into());
        }
        if i
            .blocked_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case("steam.exe"))
        {
            warnings.push(
                "idle.blocked_processes contains steam.exe, which runs all the time; \
                 use block_steam_games = true to block only while a game runs"
                    .into(),
            );
        }

        let l = &self.llm;
        match l.host.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => {}
            _ => errors.push(format!(
                "llm.host must be a loopback address such as 127.0.0.1 (got {:?})",
                l.host
            )),
        }
        if l.port == 0 {
            errors.push("llm.port must not be 0".into());
        }
        for a in &l.args {
            for r in LlmConfig::RESERVED_ARGS {
                if a == r || a.starts_with(&format!("{r}=")) {
                    errors.push(format!(
                        "llm.args must not contain {r}: Lantern sets model, host and port itself"
                    ));
                }
            }
        }
        if !(1..=100).contains(&l.batch_size) {
            errors.push("llm.batch_size must be 1..=100".into());
        }
        if !(10..=1800).contains(&l.startup_timeout_secs) {
            errors.push("llm.startup_timeout_secs must be 10..=1800".into());
        }
        if !(5..=1800).contains(&l.request_timeout_secs) {
            errors.push("llm.request_timeout_secs must be 5..=1800".into());
        }
        if !(16..=4096).contains(&l.max_tokens) {
            errors.push("llm.max_tokens must be 16..=4096".into());
        }
        let a = &self.agent;
        if !(1..=12).contains(&a.max_steps) {
            errors.push("agent.max_steps must be 1..=12".into());
        }
        if !(64..=4096).contains(&a.max_tokens) {
            errors.push("agent.max_tokens must be 64..=4096".into());
        }
        if a.history_turns > 10 {
            errors.push("agent.history_turns must be 0..=10".into());
        }
        if !(1..=240).contains(&self.idle.force_run_minutes) {
            errors.push("idle.force_run_minutes must be 1..=240".into());
        }
        if !(0.0..=2.0).contains(&l.temperature) {
            errors.push("llm.temperature must be 0..=2".into());
        }
        for reserved in ["messages", "response_format", "stream", "tools", "tool_choice"] {
            if l.extra_body.contains_key(reserved) {
                errors.push(format!("llm.extra_body must not set {reserved:?}"));
            }
        }
        if !l.server_path.is_file() {
            warnings.push(format!(
                "llm.server_path {} does not exist (fine for --dry-run)",
                l.server_path.display()
            ));
        }
        if !l.model_path.is_file() {
            warnings.push(format!(
                "llm.model_path {} does not exist (fine for --dry-run)",
                l.model_path.display()
            ));
        }

        if !(200..=50_000).contains(&self.pipeline.max_body_chars) {
            errors.push("pipeline.max_body_chars must be 200..=50000".into());
        }
        if self.pipeline.retention_days == 0 {
            errors.push("pipeline.retention_days must be at least 1".into());
        }

        let t = &self.sources.toast;
        if t.enabled && t.apps.iter().all(|a| a.trim().is_empty()) {
            errors.push("sources.toast.apps must list at least one app".into());
        }
        if !(1..=300).contains(&t.poll_seconds) {
            errors.push("sources.toast.poll_seconds must be 1..=300".into());
        }

        let g = &self.sources.graph;
        if g.enabled {
            if !looks_like_guid(&g.client_id) {
                errors.push(
                    "sources.graph.client_id must be your Entra app's Application (client) ID"
                        .into(),
                );
            }
            if g.tenant.trim().is_empty() {
                errors.push("sources.graph.tenant must not be empty".into());
            }
            if !g.mail && !g.teams {
                warnings.push("sources.graph is enabled but both mail and teams are off".into());
            }
        }
        if g.poll_seconds < 30 {
            errors.push("sources.graph.poll_seconds must be at least 30".into());
        }
        if g.max_backoff_seconds < g.poll_seconds {
            errors.push("sources.graph.max_backoff_seconds must be >= poll_seconds".into());
        }

        if g.enabled {
            let toast_has = |name: &str| {
                t.enabled && t.apps.iter().any(|a| a.to_lowercase().contains(name))
            };
            if g.mail && toast_has("outlook") {
                warnings.push(
                    "Outlook mail would arrive twice (toast and Graph): remove \"Outlook\" from                      sources.toast.apps while sources.graph.mail is on"
                        .into(),
                );
            }
            if g.teams && toast_has("teams") {
                warnings.push(
                    "Teams chats would arrive twice (toast and Graph): remove \"Teams\" from                      sources.toast.apps while sources.graph.teams is on"
                        .into(),
                );
            }
        }

        let d = &self.notify.discord;
        if d.user_id.is_empty() {
            warnings.push(
                "notify.discord.user_id is empty: Discord DMs are disabled until you set it".into(),
            );
        } else if !d.user_id.chars().all(|c| c.is_ascii_digit()) || d.user_id.len() < 15 {
            errors.push("notify.discord.user_id must be your numeric Discord user ID".into());
        }
        if d.digest_max_age_minutes == 0 {
            errors.push("notify.discord.digest_max_age_minutes must be at least 1".into());
        }
        if d.digest_max_items == 0 {
            errors.push("notify.discord.digest_max_items must be at least 1".into());
        }
        if d.command_poll_seconds < 5 {
            errors.push("notify.discord.command_poll_seconds must be at least 5".into());
        }

        let w = &self.notify.whatsapp;
        if w.enabled {
            if cfg!(not(feature = "whatsapp")) {
                warnings.push(
                    "notify.whatsapp.enabled = true, but this build has no \"whatsapp\" feature"
                        .into(),
                );
            }
            if w.phone_number_id.is_empty() || !w.phone_number_id.chars().all(|c| c.is_ascii_digit())
            {
                errors.push("notify.whatsapp.phone_number_id must be the numeric ID".into());
            }
            if w.to.is_empty() || !w.to.chars().all(|c| c.is_ascii_digit()) {
                errors.push(
                    "notify.whatsapp.to must be the recipient number, digits only (e.g. 447700900123)"
                        .into(),
                );
            }
        }

        if self.urgent.keywords.iter().any(|k| k.trim().is_empty())
            || self.urgent.senders.iter().any(|s| s.trim().is_empty())
        {
            errors.push("urgent.senders / urgent.keywords contain an empty entry".into());
        }
        if !(40..=1500).contains(&self.urgent.preview_chars) {
            errors.push("urgent.preview_chars must be 40..=1500".into());
        }

        if self
            .logging
            .level
            .parse::<tracing_subscriber::filter::LevelFilter>()
            .is_err()
        {
            errors.push(format!(
                "logging.level {:?} is not one of off/error/warn/info/debug/trace",
                self.logging.level
            ));
        }

        if errors.is_empty() {
            Ok(warnings)
        } else {
            bail!("invalid configuration:\n  - {}", errors.join("\n  - "))
        }
    }
}

fn looks_like_guid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Write the example config to `path` if nothing is there yet.
pub fn write_example_if_missing(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(path, EXAMPLE_CONFIG)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses_and_matches_defaults() {
        let (cfg, _warnings) = Config::from_toml(EXAMPLE_CONFIG).expect("example must be valid");
        let d = Config::default();
        assert_eq!(cfg.idle.idle_minutes, d.idle.idle_minutes);
        assert_eq!(cfg.idle.blocked_processes, d.idle.blocked_processes);
        assert_eq!(cfg.llm.args, d.llm.args);
        assert_eq!(cfg.llm.port, d.llm.port);
        assert_eq!(cfg.llm.extra_body, d.llm.extra_body);
        assert_eq!(cfg.sources.toast.apps, d.sources.toast.apps);
        assert_eq!(cfg.urgent.keywords, d.urgent.keywords);
        assert_eq!(cfg.notify.whatsapp.api_version, d.notify.whatsapp.api_version);
    }

    #[test]
    fn empty_file_gives_defaults() {
        let (cfg, _) = Config::from_toml("").unwrap();
        assert_eq!(cfg.idle.idle_minutes, 10);
        assert_eq!(cfg.idle.gpu_busy_percent, 15);
        assert_eq!(cfg.llm.host, "127.0.0.1");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::from_toml("[idle]\nidle_minuts = 3\n").unwrap_err();
        assert!(format!("{err:#}").contains("idle_minuts"));
    }

    #[test]
    fn non_loopback_host_is_rejected() {
        let err = Config::from_toml("[llm]\nhost = \"0.0.0.0\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("loopback"));
    }

    #[test]
    fn reserved_llm_args_are_rejected() {
        for bad in ["--host", "--port=9000", "-m"] {
            let text = format!("[llm]\nargs = [\"{bad}\", \"x\"]\n");
            assert!(Config::from_toml(&text).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn poll_running_is_bounded_for_the_kill_budget() {
        assert!(Config::from_toml("[idle]\npoll_ms_running = 5000\n").is_err());
    }

    #[test]
    fn discord_user_id_must_be_numeric() {
        assert!(Config::from_toml("[notify.discord]\nuser_id = \"me\"\n").is_err());
        assert!(Config::from_toml("[notify.discord]\nuser_id = \"123456789012345678\"\n").is_ok());
    }

    #[test]
    fn graph_requires_a_client_id_when_enabled() {
        assert!(Config::from_toml("[sources.graph]\nenabled = true\n").is_err());
        let ok = "[sources.graph]\nenabled = true\nclient_id = \"0b5d7e2a-1c3f-4a5b-8d9e-0f1a2b3c4d5e\"\n";
        assert!(Config::from_toml(ok).is_ok());
    }

    #[test]
    fn ipv6_base_url_is_bracketed() {
        let l = LlmConfig {
            host: "::1".into(),
            ..LlmConfig::default()
        };
        assert_eq!(l.base_url(), "http://[::1]:8089");
    }
}
