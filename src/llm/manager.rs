//! Ties llama-server's lifecycle to the gate.
//!
//! Wait for (gate open AND work queued) → start → wait for `/health` → run
//! batches until the queue is empty → keep the model warm for `keep_alive`
//! → unload. The gate closing at any point cancels the in-flight batch; the
//! idle monitor has already killed the process tree by then, and the
//! interrupted items go back to the queue.

use super::client::{Health, LlmClient};
use super::process::{ServerSupervisor, SpawnError};
use crate::health::{HealthBoard, Level};
use crate::idle::{GateState, GateStatus};
use anyhow::{anyhow, Result};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};
use tracing::{error, info, warn};

/// What the model works on (the triage pipeline).
pub trait Work: Send + Sync + 'static {
    fn has_work(&self) -> bool;
    /// Process one batch. The future is dropped if the gate closes.
    fn run_batch(&self, client: &LlmClient) -> impl Future<Output = Result<()>> + Send;
    /// Put the items of an interrupted batch back in the queue.
    fn requeue_interrupted(&self) -> usize;
}

enum StartError {
    GateClosed,
    Failed(anyhow::Error),
}

enum ServeEnd {
    GateClosed,
    KeepAliveExpired,
    ServerDied(anyhow::Error),
}

const MIN_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(600);

pub struct Manager<W: Work> {
    pub sup: Arc<ServerSupervisor>,
    pub client: LlmClient,
    pub gate: watch::Receiver<GateStatus>,
    pub work: Arc<W>,
    pub notify: Arc<Notify>,
    pub health: Arc<HealthBoard>,
    pub startup_timeout: Duration,
    pub keep_alive: Duration,
}

/// Resolves once the gate is no longer Running (or the sender is gone).
async fn gate_closed(mut rx: watch::Receiver<GateStatus>) {
    loop {
        if rx.borrow_and_update().state != GateState::Running {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

impl<W: Work> Manager<W> {
    fn gate_running(&self) -> bool {
        self.gate.borrow().state == GateState::Running
    }

    pub async fn run(mut self) {
        let mut backoff = MIN_BACKOFF;
        loop {
            if !self.wait_for_opportunity().await {
                return;
            }
            match self.start().await {
                Ok(()) => {}
                Err(StartError::GateClosed) => {
                    self.cleanup();
                    continue;
                }
                Err(StartError::Failed(e)) => {
                    error!("llama-server failed to start: {e:#}");
                    self.health
                        .set("llm", Level::Error, "llama-server failed to start (see log)");
                    self.cleanup();
                    self.sleep_unless_closed(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            }
            self.health.set("llm", Level::Ok, "model loaded");
            let end = self.serve().await;
            self.cleanup();
            match end {
                ServeEnd::GateClosed => {
                    backoff = MIN_BACKOFF;
                    self.health.set("llm", Level::Ok, "unloaded (gate closed)");
                }
                ServeEnd::KeepAliveExpired => {
                    backoff = MIN_BACKOFF;
                    info!("queue empty for keep-alive period; model unloaded");
                    self.health.set("llm", Level::Ok, "unloaded (queue empty)");
                }
                ServeEnd::ServerDied(e) => {
                    error!("llama-server died while working: {e:#}");
                    self.health
                        .set("llm", Level::Error, "llama-server crashed (see log)");
                    self.sleep_unless_closed(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// Wait for gate open + queued work. False when the app is shutting down.
    async fn wait_for_opportunity(&mut self) -> bool {
        loop {
            if self.gate_running() && self.work.has_work() {
                return true;
            }
            tokio::select! {
                r = self.gate.changed() => if r.is_err() { return false },
                _ = self.notify.notified() => {}
            }
        }
    }

    async fn start(&self) -> Result<(), StartError> {
        let started = Instant::now();
        match self.sup.spawn() {
            Ok(_) => {}
            Err(SpawnError::Revoked) => return Err(StartError::GateClosed),
            Err(SpawnError::Failed(e)) => return Err(StartError::Failed(e)),
        }
        let deadline = started + self.startup_timeout;
        let closed = gate_closed(self.gate.clone());
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => return Err(StartError::GateClosed),
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            if !self.sup.is_alive() {
                if !self.gate_running() {
                    return Err(StartError::GateClosed);
                }
                let status = self.sup.exit_status().unwrap_or_else(|| "unknown".into());
                return Err(StartError::Failed(anyhow!(
                    "llama-server exited during startup ({status}). Last lines of {}:\n{}",
                    self.sup.log_path().display(),
                    self.sup.log_tail(8)
                )));
            }
            match self.client.health().await {
                Health::Ready => {
                    info!(
                        load_secs = started.elapsed().as_secs_f32(),
                        "llama-server ready"
                    );
                    return Ok(());
                }
                Health::Loading | Health::Down => {}
            }
            if Instant::now() > deadline {
                return Err(StartError::Failed(anyhow!(
                    "llama-server not ready after {} s (llm.startup_timeout_secs)",
                    self.startup_timeout.as_secs()
                )));
            }
        }
    }

    async fn serve(&self) -> ServeEnd {
        loop {
            if !self.gate_running() {
                return ServeEnd::GateClosed;
            }
            if self.work.has_work() {
                // Don't let Windows sleep in the middle of a batch.
                let _awake = crate::winutil::PowerRequest::system_required(
                    "Lantern is summarizing notifications",
                );
                tokio::select! {
                    r = self.work.run_batch(&self.client) => {
                        if let Err(e) = r {
                            if !self.gate_running() {
                                return ServeEnd::GateClosed;
                            }
                            if !self.sup.is_alive() {
                                return ServeEnd::ServerDied(e);
                            }
                            warn!("batch failed: {e:#}");
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    }
                    _ = gate_closed(self.gate.clone()) => return ServeEnd::GateClosed,
                }
            } else {
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = tokio::time::sleep(self.keep_alive) => return ServeEnd::KeepAliveExpired,
                    _ = gate_closed(self.gate.clone()) => return ServeEnd::GateClosed,
                }
            }
        }
    }

    fn cleanup(&self) {
        self.sup.stop();
        let n = self.work.requeue_interrupted();
        if n > 0 {
            info!(items = n, "interrupted batch returned to the queue");
        }
    }

    async fn sleep_unless_closed(&self, d: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = gate_closed(self.gate.clone()) => {}
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::LlmConfig;
    use crate::idle::ModelControl;
    use crate::llm::mock;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// cmd.exe + ping.exe pretend to be llama-server; the mock answers HTTP.
    pub fn fake_cfg(port: u16) -> LlmConfig {
        LlmConfig {
            server_path: PathBuf::from(r"C:\Windows\System32\cmd.exe"),
            args: ["/c", r"C:\Windows\System32\PING.EXE", "-n", "60", "127.0.0.1", ">nul", "&", "rem"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            port,
            ..LlmConfig::default()
        }
    }

    pub fn status(state: GateState) -> GateStatus {
        GateStatus {
            state,
            ..GateStatus::initial(false)
        }
    }

    /// Work that holds the model until cancelled, counting batches.
    struct Hold {
        batches: AtomicUsize,
        requeued: AtomicUsize,
    }
    impl Work for Hold {
        fn has_work(&self) -> bool {
            true
        }
        async fn run_batch(&self, _c: &LlmClient) -> Result<()> {
            self.batches.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        }
        fn requeue_interrupted(&self) -> usize {
            self.requeued.fetch_add(1, Ordering::SeqCst);
            0
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn starts_on_open_waits_for_health_and_stops_on_close() {
        let health_calls = Arc::new(AtomicUsize::new(0));
        let hc = health_calls.clone();
        let server = mock::start(move |_m, _p, _b| {
            if hc.fetch_add(1, Ordering::SeqCst) < 2 {
                mock::reply(503, "{}")
            } else {
                mock::reply(200, r#"{"status":"ok"}"#)
            }
        })
        .await;
        let cfg = fake_cfg(server.port);
        let log = std::env::temp_dir().join(format!("lantern-mgr-{}.log", std::process::id()));
        let sup = Arc::new(ServerSupervisor::new(&cfg, log, 0).unwrap());
        let (tx, rx) = watch::channel(status(GateState::Active));
        let work = Arc::new(Hold {
            batches: AtomicUsize::new(0),
            requeued: AtomicUsize::new(0),
        });
        let health = Arc::new(HealthBoard::default());
        let mgr = Manager {
            sup: sup.clone(),
            client: LlmClient::new(&cfg).unwrap(),
            gate: rx,
            work: work.clone(),
            notify: Arc::new(Notify::new()),
            health: health.clone(),
            startup_timeout: Duration::from_secs(20),
            keep_alive: Duration::from_secs(60),
        };
        let task = tokio::spawn(mgr.run());

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!sup.is_alive(), "nothing starts while the gate is closed");

        // Gate opens (the monitor would call gate_opened then publish).
        sup.gate_opened();
        tx.send_replace(status(GateState::Running));
        let t = Instant::now();
        while work.batches.load(Ordering::SeqCst) == 0 && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(work.batches.load(Ordering::SeqCst), 1, "batch runs after /health is 200");
        assert!(health_calls.load(Ordering::SeqCst) >= 3);
        assert!(sup.is_alive());

        // You come back: the monitor kills synchronously, then publishes.
        let report = sup.gate_closed();
        tx.send_replace(status(GateState::Active));
        assert!(report.was_running && report.elapsed < Duration::from_secs(2));
        let t = Instant::now();
        while work.requeued.load(Ordering::SeqCst) == 0 && t.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(work.requeued.load(Ordering::SeqCst), 1, "interrupted batch requeued");
        assert!(!sup.is_alive());
        task.abort();
    }
}
