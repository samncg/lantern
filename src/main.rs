//! Lantern: idle-only local-LLM triage of Outlook/Teams notifications,
//! delivered as a Discord DM.
//!
//! Startup, CLI, tray and wiring live here; see README.md for the design.

// No console window when started at logon. CLI subcommands attach to the
// terminal they were started from (see winutil::attach_console).
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod agent;
mod autostart;
mod config;
mod health;
mod http;
mod idle;
mod llm;
mod logging;
mod notify;
mod pipeline;
mod secrets;
mod sources;
mod store;
mod tray;
mod winutil;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use config::Config;
use health::{HealthBoard, Level};
use idle::{
    GateStatus, ModelControl, Monitor, MonitorSettings, Overrides, Probes, SystemClock, WinProbes,
};
use llm::{LlmClient, Manager, ServerSupervisor};
use secrets::Secret;
use std::path::PathBuf;
use store::Store;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{error, info, warn};
use tray::Control;

#[derive(Parser)]
#[command(
    name = "lantern",
    version,
    about = "Idle-only local-LLM triage of Outlook/Teams notifications, delivered as a Discord DM"
)]
struct Cli {
    /// Config file (default: %APPDATA%\Lantern\lantern.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Log every gate decision with its reason, but never start the model
    #[arg(long)]
    dry_run: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the tray app (the default when no command is given)
    Run {
        /// Log every gate decision with its reason, but never start the model
        #[arg(long)]
        dry_run: bool,
    },
    /// Print live probe readings (input idle time, fullscreen, processes, GPU, RAM)
    Probe {
        /// Seconds between readings
        #[arg(long, default_value_t = 1)]
        interval: u64,
        /// Print one reading and exit
        #[arg(long)]
        once: bool,
    },
    /// Validate the config file and print warnings
    CheckConfig,
    /// Store a secret in Windows Credential Manager (prompts with hidden input)
    SetSecret {
        #[arg(value_enum)]
        secret: Secret,
    },
    /// Remove a secret from Windows Credential Manager
    DeleteSecret {
        #[arg(value_enum)]
        secret: Secret,
    },
    /// Send a test DM to the configured Discord user
    TestDiscord,
    /// Show the toasts in the Windows notification center and how Lantern classifies them
    ListToasts,
    /// Show the queue: counts per status and the newest items
    Queue {
        /// How many items to list
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Sign in to Microsoft Graph (device code; read-only scopes)
    GraphLogin,
    /// Forget the Microsoft Graph sign-in (deletes the refresh token)
    GraphLogout,
    /// Start Lantern at logon (per-user Run registry key)
    Autostart {
        #[arg(value_enum)]
        action: AutostartAction,
    },
    /// Send a test WhatsApp message to notify.whatsapp.to
    #[cfg(feature = "whatsapp")]
    TestWhatsapp,
    /// Write the commented example config to %APPDATA%\Lantern\lantern.toml if missing
    InitConfig,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum AutostartAction {
    Enable,
    Disable,
    Status,
}

fn main() -> ExitCode {
    let has_args = std::env::args_os().len() > 1;
    let console = has_args && winutil::attach_console();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    match dispatch(cli, console) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let text = format!("{e:#}");
            if console {
                eprintln!("error: {text}");
            } else {
                winutil::message_box(&format!("Lantern could not start:\n\n{text}"), true);
            }
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli, console: bool) -> Result<()> {
    let config_path = cli.config.clone().unwrap_or_else(config::default_config_path);
    match cli.command {
        None => run_app(&config_path, cli.dry_run, console),
        Some(Command::Run { dry_run }) => run_app(&config_path, dry_run || cli.dry_run, console),
        Some(Command::Probe { interval, once }) => cmd_probe(&config_path, interval, once),
        Some(Command::CheckConfig) => cmd_check_config(&config_path),
        Some(Command::SetSecret { secret }) => cmd_set_secret(secret),
        Some(Command::DeleteSecret { secret }) => {
            if secrets::delete(secret)? {
                println!("Deleted {}", secret.target());
            } else {
                println!("{} was not stored", secret.target());
            }
            Ok(())
        }
        Some(Command::TestDiscord) => cmd_test_discord(&config_path),
        Some(Command::ListToasts) => cmd_list_toasts(&config_path),
        Some(Command::Queue { limit }) => cmd_queue(limit),
        Some(Command::GraphLogin) => cmd_graph_login(&config_path),
        Some(Command::GraphLogout) => {
            if secrets::delete(Secret::GraphRefresh)? {
                println!("Signed out: deleted {}.", Secret::GraphRefresh.target());
            } else {
                println!("Not signed in.");
            }
            Ok(())
        }
        Some(Command::Autostart { action }) => cmd_autostart(action, cli.config.as_deref()),
        #[cfg(feature = "whatsapp")]
        Some(Command::TestWhatsapp) => cmd_test_whatsapp(&config_path),
        Some(Command::InitConfig) => {
            if config::write_example_if_missing(&config_path)? {
                println!("Wrote {}", config_path.display());
            } else {
                println!("{} already exists; left unchanged", config_path.display());
            }
            Ok(())
        }
    }
}

fn load_config(path: &std::path::Path) -> Result<(Config, Vec<String>)> {
    if config::write_example_if_missing(path)? {
        eprintln!(
            "Created {} from the example; edit it to set your Discord user id and model paths.",
            path.display()
        );
    }
    Config::load(path)
}

fn cmd_check_config(path: &std::path::Path) -> Result<()> {
    let (cfg, warnings) = Config::load(path)?;
    println!("Config: {}", path.display());
    for w in &warnings {
        println!("  warning: {w}");
    }
    println!(
        "  idle gate: {} min idle, {} min cooldown, GPU < {}% for {} s, >= {} GB free RAM",
        cfg.idle.idle_minutes,
        cfg.idle.cooldown_minutes,
        cfg.idle.gpu_busy_percent,
        cfg.idle.gpu_quiet_seconds,
        cfg.idle.min_free_ram_gb
    );
    println!("  blocked processes: {}", cfg.idle.blocked_processes.join(", "));
    println!(
        "  llama-server: {} on {}",
        cfg.llm.server_path.display(),
        cfg.llm.base_url()
    );
    println!("OK");
    Ok(())
}

fn cmd_set_secret(secret: Secret) -> Result<()> {
    let what = match secret {
        Secret::Discord => "Discord bot token",
        Secret::WhatsApp => "WhatsApp Cloud API access token",
        Secret::GraphRefresh => "Microsoft Graph refresh token",
    };
    let (value, console) = winutil::read_secret(what)?;
    let result = secrets::set(secret, &value);
    let msg = match &result {
        Ok(()) => format!("Saved to Windows Credential Manager as {}.", secret.target()),
        Err(e) => format!("Not saved: {e:#}"),
    };
    match console {
        Some(mut c) => {
            c.say(&msg);
            c.pause("Press Enter to close this window.");
        }
        None => println!("{msg}"),
    }
    result
}

fn current_thread_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

fn cmd_test_discord(path: &std::path::Path) -> Result<()> {
    let (cfg, _) = Config::load(path)?;
    let user_id = cfg.notify.discord.user_id.clone();
    if user_id.is_empty() {
        bail!("set notify.discord.user_id in {}", path.display());
    }
    let token = secrets::require(Secret::Discord)?;
    current_thread_runtime()?.block_on(async {
        let d = notify::discord::Discord::new(token, user_id)?;
        let sample = "@everyone **not bold** <@123456789012345678> ||not a spoiler|| [link](https://example.com)";
        let msg = format!(
            "\u{1F3EE} **Lantern test message**\nIf you can read this, Lantern can DM you.\n\
             The next line is untrusted sample text. It must show literally: no ping, no bold, no spoiler, no link.\n> {}",
            notify::escape_markdown(sample)
        );
        let parts = d.send_long(&msg).await?;
        println!("Sent a test DM ({parts} message).");
        Ok(())
    })
}

fn cmd_graph_login(path: &std::path::Path) -> Result<()> {
    use sources::graph::{scopes, CredentialStore, GraphClient};
    let (cfg, _) = Config::load(path)?;
    let g = &cfg.sources.graph;
    if g.client_id.trim().is_empty() {
        bail!(
            "set sources.graph.client_id in {} to your Entra app's Application (client) ID (see README)",
            path.display()
        );
    }
    current_thread_runtime()?.block_on(async {
        let mut client = GraphClient::new(g, Box::new(CredentialStore))?;
        println!("Lantern asks Microsoft for read-only access: {}", scopes(g));
        client.device_login(|msg| println!("\n{msg}\n\nWaiting for you to finish signing in...")).await?;
        let me = client
            .get("/me?$select=displayName,userPrincipalName", &[])
            .await
            .map_err(|e| anyhow::anyhow!("signed in, but reading your profile failed: {e}"))?;
        println!(
            "Signed in as {} ({}). The refresh token is in Credential Manager ({}).",
            me["displayName"].as_str().unwrap_or("?"),
            me["userPrincipalName"].as_str().unwrap_or("?"),
            Secret::GraphRefresh.target()
        );
        if !g.enabled {
            println!("Set sources.graph.enabled = true in the config to start using Graph.");
        }
        Ok(())
    })
}

fn cmd_autostart(action: AutostartAction, config: Option<&std::path::Path>) -> Result<()> {
    match action {
        AutostartAction::Enable => {
            let config = config.map(std::path::absolute).transpose()?;
            let cmd = autostart::enable(config.as_deref())?;
            println!("Lantern will start when you sign in:\n  {cmd}");
            println!("(If you move lantern.exe, run `lantern autostart enable` again.)");
        }
        AutostartAction::Disable => {
            if autostart::disable()? {
                println!("Lantern will no longer start at sign-in.");
            } else {
                println!("Lantern was not set to start at sign-in.");
            }
        }
        AutostartAction::Status => match autostart::current()? {
            Some(cmd) => {
                println!("Starts at sign-in: {cmd}");
                let exe = std::env::current_exe()?;
                if !cmd.contains(&exe.display().to_string()) {
                    println!("Note: that is not this lantern.exe ({}).", exe.display());
                }
            }
            None => println!("Not set to start at sign-in (run `lantern autostart enable`)."),
        },
    }
    if action != AutostartAction::Disable && autostart::disabled_in_settings() {
        println!(
            "Warning: Lantern is switched off under Settings → Apps → Startup (or Task Manager → \
             Startup apps). Switch it on there, or it won't start."
        );
    }
    Ok(())
}

#[cfg(feature = "whatsapp")]
fn cmd_test_whatsapp(path: &std::path::Path) -> Result<()> {
    let (cfg, _) = Config::load(path)?;
    let w = &cfg.notify.whatsapp;
    if w.phone_number_id.is_empty() || w.to.is_empty() {
        bail!("set notify.whatsapp.phone_number_id and notify.whatsapp.to in {}", path.display());
    }
    let token = secrets::require(Secret::WhatsApp)?;
    current_thread_runtime()?.block_on(async {
        let wa = notify::whatsapp::WhatsApp::new(w, token)?;
        let sample = "*not bold* https://example.com ~not struck~";
        wa.send(&format!(
            "\u{1F3EE} Lantern test message\nIf you can read this, Lantern can message you on WhatsApp.\n\
             Untrusted sample, shown inert: {}",
            notify::whatsapp::clean(sample)
        ))
        .await?;
        println!("Sent a WhatsApp test message to {}.", w.to);
        Ok(())
    })
}

fn cmd_list_toasts(path: &std::path::Path) -> Result<()> {
    let (cfg, _) = Config::load(path)?;
    sources::toast::ensure_access()?;
    let toasts = sources::toast::read_all()?;
    println!("{} toast(s) in the notification center:", toasts.len());
    for t in &toasts {
        let class = sources::toast::classify(t, &cfg.sources.toast.apps)
            .map_or("ignored (not in sources.toast.apps)", |s| s.as_str());
        println!(
            "\n[{}] {}  ({})\n  app id: {}\n  lantern: {class}",
            t.created.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"),
            t.app_name,
            t.id,
            t.aumid,
        );
        for (i, line) in t.texts.iter().enumerate() {
            println!("  text[{i}]: {}", notify::truncate_chars(&line.replace(['\r', '\n'], " "), 100));
        }
    }
    Ok(())
}

fn cmd_queue(limit: usize) -> Result<()> {
    let path = config::db_path();
    if !path.exists() {
        println!("No queue yet ({} does not exist).", path.display());
        return Ok(());
    }
    let store = Store::open(&path)?;
    let counts = store.counts()?;
    let summary: Vec<String> = counts
        .iter()
        .map(|(st, n)| format!("{n} {}", st.as_str()))
        .collect();
    println!(
        "{}: {}",
        path.display(),
        if summary.is_empty() { "empty".to_string() } else { summary.join(", ") }
    );
    for it in store.recent(limit)? {
        let sender = match &it.sender_address {
            Some(a) => format!("{} <{a}>", it.sender),
            None => it.sender.clone(),
        };
        println!(
            "#{:<5} {:<10} {:<13} {}  {} | {}{}",
            it.id,
            it.status.as_str(),
            it.source.as_str(),
            it.received_at.with_timezone(&chrono::Local).format("%m-%d %H:%M"),
            notify::truncate_chars(&sender, 40),
            notify::truncate_chars(&it.title, 60),
            if it.attempts > 0 { format!("  (attempts: {})", it.attempts) } else { String::new() },
        );
    }
    Ok(())
}

fn cmd_probe(path: &std::path::Path, interval: u64, once: bool) -> Result<()> {
    let (cfg, _) = Config::load(path)?;
    let blocked: Vec<String> = cfg
        .idle
        .blocked_processes
        .iter()
        .map(|p| p.to_ascii_lowercase())
        .collect();
    let mut p = WinProbes::new(cfg.idle.gpu_index, &cfg.idle.fullscreen_ignore)?;
    loop {
        let gpu = p
            .gpu_utilization()
            .map_or("n/a".to_string(), |u| format!("{u}%"));
        let vram = p
            .gpu_memory_used_mib()
            .map_or("n/a".to_string(), |m| format!("{:.1} GiB", m as f64 / 1024.0));
        let ram = p
            .free_ram_bytes()
            .map_or("n/a".to_string(), |b| format!("{:.1} GB", b as f64 / 1_073_741_824.0));
        println!(
            "idle {:>7} | locked {:<3} | fullscreen {:<20} | blocked {:<16} | steam game {:<8} | GPU {:>4} (VRAM used {}) | free RAM {}",
            idle::gate::fmt_dur(p.idle_for()),
            if p.session_locked() { "yes" } else { "no" },
            p.fullscreen_app().unwrap_or_else(|| "-".into()),
            p.blocked_process(&blocked).unwrap_or_else(|| "-".into()),
            p.steam_game().map_or("-".to_string(), |id| id.to_string()),
            gpu,
            vram,
            ram,
        );
        if once {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(interval.max(1)));
    }
}

/// Remembers always-on mode across restarts.
const ALWAYS_ON_KEY: &str = "mode.always_on";

/// Dry-run: the gate is evaluated, the model never starts.
struct DryRunModel;

impl ModelControl for DryRunModel {
    fn gate_opened(&self) {}
    fn gate_closed(&self) -> idle::KillReport {
        idle::KillReport::default()
    }
}

fn run_app(config_path: &std::path::Path, dry_run: bool, console: bool) -> Result<()> {
    if !winutil::acquire_single_instance()? {
        bail!("Lantern is already running (look for its tray icon).");
    }
    let (cfg, warnings) = load_config(config_path)?;
    let _log = logging::init(&cfg.logging, console)?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        dry_run,
        config = %config_path.display(),
        "Lantern starting"
    );
    for w in &warnings {
        warn!("config: {w}");
    }

    let health = Arc::new(HealthBoard::default());
    let shutdown = Arc::new(AtomicBool::new(false));
    let store = Arc::new(Store::open(&config::db_path())?);
    let requeued = store.requeue_processing()?;
    if requeued > 0 {
        info!(items = requeued, "items interrupted by the last shutdown are back in the queue");
    }
    info!(pending = store.pending_count()?, "queue opened");
    let overrides = Arc::new(Overrides::default());
    let always_on = store.kv_get(ALWAYS_ON_KEY)?.as_deref() == Some("1");
    overrides.always_on.store(always_on, Ordering::Relaxed);
    if always_on {
        info!("always-on mode is on (send `idle only` on Discord or use the tray to turn it off)");
    }
    let (gate_tx, gate_rx) = watch::channel(GateStatus::initial(dry_run));

    // Idle monitor on its own OS thread.
    let probes = WinProbes::new(cfg.idle.gpu_index, &cfg.idle.fullscreen_ignore)?;
    if probes.gpu_available() {
        health.set("gpu", Level::Ok, "");
    } else {
        health.set("gpu", Level::Warn, "NVML unavailable, GPU-quiet check off");
    }
    let settings = MonitorSettings::from_config(&cfg.idle, probes.gpu_available(), dry_run);
    let supervisor = if dry_run {
        health.set("llm", Level::Ok, "dry-run: model never starts");
        None
    } else {
        if !cfg.llm.server_path.is_file() || !cfg.llm.model_path.is_file() {
            health.set("llm", Level::Error, "llama-server or model file not found");
        } else {
            health.set("llm", Level::Ok, "not loaded");
        }
        Some(Arc::new(ServerSupervisor::new(
            &cfg.llm,
            config::log_dir().join("llama-server.log"),
            cfg.idle.gpu_index,
        )?))
    };
    let model: Arc<dyn ModelControl> = match &supervisor {
        Some(s) => s.clone(),
        None => Arc::new(DryRunModel),
    };
    let monitor = Monitor::new(probes, SystemClock, model, settings, gate_tx, overrides.clone());
    let monitor_thread = {
        let shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("idle-monitor".into())
            .spawn(move || {
                winutil::raise_current_thread_priority();
                monitor.run(shutdown)
            })
            .context("cannot start the idle monitor thread")?
    };

    // Async side: control requests (tray / later Discord), Ctrl+C.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("lantern-rt")
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;
    let work_notify = Arc::new(Notify::new());
    let digest_wake = Arc::new(Notify::new());
    let digest_flush = Arc::new(Notify::new());
    let notifiers = Arc::new(notify::Notifiers::from_config(&cfg.notify, &health));
    let agent = (cfg.agent.enabled && notifiers.discord().is_some()).then(|| {
        Arc::new(agent::Agent::new(
            store.clone(),
            notifiers.clone(),
            cfg.agent.clone(),
            &cfg.urgent,
        ))
    });
    if let Some(sup) = &supervisor {
        let manager = Manager {
            sup: sup.clone(),
            client: LlmClient::new(&cfg.llm)?,
            gate: gate_rx.clone(),
            work: Arc::new(agent::Tasks {
                agent: agent.clone(),
                pipeline: Arc::new(pipeline::Pipeline {
                    store: store.clone(),
                    batch_size: cfg.llm.batch_size,
                    max_body_chars: cfg.pipeline.max_body_chars,
                    digest_wake: digest_wake.clone(),
                }),
            }),
            notify: work_notify.clone(),
            health: health.clone(),
            startup_timeout: Duration::from_secs(cfg.llm.startup_timeout_secs),
            keep_alive: Duration::from_secs(cfg.llm.keep_alive_secs),
        };
        rt.spawn(manager.run());
    }

    // Collectors → ingest (dedupe into SQLite, urgent fallback, wake the model).
    let (item_tx, item_rx) = mpsc::unbounded_channel();
    let ingestor =
        sources::Ingestor::new(store.clone(), notifiers.clone(), &cfg.urgent, work_notify.clone());
    rt.spawn(ingestor.run(item_rx));
    let toast_thread = if cfg.sources.toast.enabled {
        Some(sources::toast::spawn(
            cfg.sources.toast.clone(),
            item_tx.clone(),
            health.clone(),
            shutdown.clone(),
        )?)
    } else {
        info!("toast source disabled in config");
        None
    };
    if cfg.sources.graph.enabled {
        use sources::graph::{CredentialStore, GraphClient, GraphSource};
        match GraphClient::new(&cfg.sources.graph, Box::new(CredentialStore)) {
            Ok(client) => {
                rt.spawn(
                    GraphSource {
                        cfg: cfg.sources.graph.clone(),
                        client,
                        store: store.clone(),
                        tx: item_tx.clone(),
                        health: health.clone(),
                    }
                    .run(),
                );
            }
            Err(e) => {
                error!("Microsoft Graph disabled: {e:#}");
                health.set("graph", Level::Error, "cannot start (see log)");
            }
        }
    }
    drop(item_tx);

    // Digest: urgent first, when due or on demand.
    rt.spawn(
        notify::digest::Scheduler {
            store: store.clone(),
            notifiers: notifiers.clone(),
            cfg: cfg.notify.discord.clone(),
            health: health.clone(),
            wake: digest_wake,
            flush: digest_flush.clone(),
        }
        .run(),
    );

    // Retention: delete delivered items after pipeline.retention_days.
    {
        let store = store.clone();
        let days = cfg.pipeline.retention_days;
        rt.spawn(async move {
            loop {
                match store.purge_sent_older_than(days) {
                    Ok(0) => {}
                    Ok(n) => info!(items = n, days, "purged old delivered items"),
                    Err(e) => warn!("purge failed: {e:#}"),
                }
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            }
        });
    }

    rt.spawn(agent::run_reminders(store.clone(), notifiers.clone()));

    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<Control>();
    if cfg.notify.discord.commands {
        rt.spawn(
            notify::commands::Commands {
                notifiers,
                store: store.clone(),
                gate: gate_rx.clone(),
                health: health.clone(),
                control: control_tx.clone(),
                poll: Duration::from_secs(cfg.notify.discord.command_poll_seconds),
                agent: agent.clone(),
                work: work_notify.clone(),
            }
            .run(),
        );
    }
    {
        let overrides = overrides.clone();
        let shutdown = shutdown.clone();
        let store = store.clone();
        let work_notify = work_notify.clone();
        rt.spawn(async move {
            while let Some(c) = control_rx.recv().await {
                info!(?c, "control request");
                match c {
                    Control::Pause => overrides.paused.store(true, Ordering::Relaxed),
                    Control::Resume => overrides.paused.store(false, Ordering::Relaxed),
                    Control::RunNow => {
                        overrides.request_force_run();
                        work_notify.notify_one();
                    }
                    Control::StopRun => overrides.request_stop(),
                    Control::AlwaysOn(on) => {
                        overrides.always_on.store(on, Ordering::Relaxed);
                        if let Err(e) = store.kv_set(ALWAYS_ON_KEY, if on { "1" } else { "0" }) {
                            warn!("cannot remember always-on mode: {e:#}");
                        }
                        work_notify.notify_one();
                    }
                    Control::Flush => digest_flush.notify_one(),
                    Control::Quit => {
                        shutdown.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        });
    }
    {
        let tx = control_tx.clone();
        rt.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = tx.send(Control::Quit);
            }
        });
    }

    // Tray on the main thread until Quit.
    let tray_result = tray::run(tray::TrayCtx {
        gate_rx,
        health,
        control: control_tx,
        shutdown: shutdown.clone(),
        config_path: config_path.to_path_buf(),
    });
    if let Err(e) = &tray_result {
        error!("tray failed: {e:#}");
    }
    shutdown.store(true, Ordering::Relaxed);
    let _ = monitor_thread.join();
    if let Some(t) = toast_thread {
        let _ = t.join();
    }
    rt.shutdown_timeout(Duration::from_secs(3));
    info!("Lantern stopped");
    tray_result
}
