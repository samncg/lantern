//! tracing setup: daily-rolling file in %APPDATA%\Lantern\logs, plus the
//! console when one is attached.

use crate::config::{self, LoggingConfig};
use anyhow::{Context, Result};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};

/// Keep alive for the life of the process; flushes the file on drop.
pub struct LogGuard {
    _guard: WorkerGuard,
}

pub fn init(cfg: &LoggingConfig, to_console: bool) -> Result<LogGuard> {
    let dir = config::log_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("lantern")
        .filename_suffix("log")
        .max_log_files(cfg.keep_days.max(1))
        .build(&dir)
        .context("cannot open the log file")?;
    let (writer, guard) = tracing_appender::non_blocking(appender);

    // LANTERN_LOG (same syntax as RUST_LOG) overrides the config for debugging.
    let filter = EnvFilter::try_from_env("LANTERN_LOG").unwrap_or_else(|_| {
        EnvFilter::new(format!(
            "{},hyper=warn,hyper_util=warn,reqwest=warn,rustls=warn,h2=warn",
            cfg.level
        ))
    });

    // Local time, so log lines match the clock on the taskbar.
    let file_layer = fmt::layer()
        .with_timer(fmt::time::ChronoLocal::rfc_3339())
        .with_writer(writer)
        .with_ansi(false)
        .with_target(false);
    let console_layer = to_console.then(|| {
        fmt::layer()
            .with_timer(fmt::time::ChronoLocal::rfc_3339())
            .with_writer(std::io::stdout)
            .with_ansi(false)
            .with_target(false)
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(console_layer)
        .try_init()
        .context("logging already initialised")?;
    Ok(LogGuard { _guard: guard })
}
