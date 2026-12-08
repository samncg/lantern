//! Drives the [`Gate`] from real (or fake) probes on a dedicated OS thread.
//!
//! The kill path runs synchronously on this thread, not on the async runtime,
//! so a busy executor can never delay killing llama-server.

use super::gate::{fmt_dur, Blocker, Evaluation, Gate, GateParams, GateState, Observation};
use crate::config::IdleConfig;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{debug, info, warn};

pub trait Clock: Send {
    fn now(&self) -> Instant;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Everything the gate needs to know about the machine.
pub trait Probes: Send {
    fn idle_for(&mut self) -> Duration;
    fn session_locked(&mut self) -> bool;
    /// First running process whose (lower-case) exe name is in `blocked`.
    fn blocked_process(&mut self, blocked: &[String]) -> Option<String>;
    fn steam_game(&mut self) -> Option<u32>;
    fn fullscreen_app(&mut self) -> Option<String>;
    fn gpu_utilization(&mut self) -> Option<u32>;
    fn free_ram_bytes(&mut self) -> Option<u64>;
    fn gpu_available(&self) -> bool;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct KillReport {
    pub was_running: bool,
    pub elapsed: Duration,
}

/// What the gate tells the model side.
pub trait ModelControl: Send + Sync {
    /// The gate opened: the model may be started when there is work.
    fn gate_opened(&self);
    /// The gate closed: kill the model now. Must not return before the
    /// process tree is gone.
    fn gate_closed(&self) -> KillReport;
}

/// Switches the tray and Discord commands flip; the monitor reads them on
/// every tick.
#[derive(Debug, Default)]
pub struct Overrides {
    pub paused: AtomicBool,
    pub always_on: AtomicBool,
    /// Set by `run`; the monitor turns it into a forced run of
    /// `idle.force_run_minutes`.
    force: AtomicBool,
    /// Set by `stop`: end a forced run now.
    stop: AtomicBool,
}

impl Overrides {
    pub fn request_force_run(&self) {
        self.stop.store(false, Ordering::Relaxed);
        self.force.store(true, Ordering::Relaxed);
    }

    /// End a forced run: the model stops unless the normal rules (you're
    /// away, or always-on mode) still allow it.
    pub fn request_stop(&self) {
        self.force.store(false, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Published on every tick for the tray, the LLM manager and DM commands.
#[derive(Debug, Clone)]
pub struct GateStatus {
    pub state: GateState,
    pub blockers: Vec<String>,
    pub idle_for: Duration,
    pub paused: bool,
    pub always_on: bool,
    pub forced: bool,
    pub dry_run: bool,
    pub last_kill: Option<Duration>,
}

impl GateStatus {
    pub fn initial(dry_run: bool) -> Self {
        Self {
            state: GateState::Active,
            blockers: Vec::new(),
            idle_for: Duration::ZERO,
            paused: false,
            always_on: false,
            forced: false,
            dry_run,
            last_kill: None,
        }
    }

    pub fn summary(&self) -> String {
        let mut s = self.state.to_string();
        if self.paused {
            s.push_str(" (paused)");
        } else if self.forced {
            s.push_str(" (forced run)");
        } else if self.always_on {
            s.push_str(" (always on)");
        }
        if self.dry_run {
            s.push_str(" [dry-run]");
        }
        if let Some(b) = self.blockers.first() {
            s.push_str(": ");
            s.push_str(b);
        }
        s
    }

    /// Second line for the tray: how long you've been away, last kill time.
    pub fn detail(&self) -> String {
        let mut s = format!("no input for {}", fmt_dur(self.idle_for));
        if let Some(k) = self.last_kill {
            s.push_str(&format!(", last model kill {} ms", k.as_millis()));
        }
        s
    }
}

pub struct MonitorSettings {
    pub params: GateParams,
    pub blocked: Vec<String>,
    pub steam_check: bool,
    pub fullscreen_check: bool,
    pub poll_running: Duration,
    pub poll_idle: Duration,
    pub slow_interval: Duration,
    pub heartbeat: Duration,
    pub dry_run: bool,
}

impl MonitorSettings {
    pub fn from_config(cfg: &IdleConfig, gpu_available: bool, dry_run: bool) -> Self {
        Self {
            params: GateParams {
                idle_threshold: cfg.idle_threshold(),
                cooldown: cfg.cooldown(),
                gpu_busy_percent: cfg.gpu_busy_percent,
                gpu_quiet: cfg.gpu_quiet(),
                gpu_check: gpu_available,
                min_free_ram_bytes: cfg.min_free_ram_bytes(),
                force_run: cfg.force_run(),
            },
            blocked: cfg
                .blocked_processes
                .iter()
                .map(|p| p.trim().to_ascii_lowercase())
                .collect(),
            steam_check: cfg.block_steam_games,
            fullscreen_check: cfg.block_fullscreen,
            poll_running: Duration::from_millis(cfg.poll_ms_running),
            poll_idle: Duration::from_millis(cfg.poll_ms_idle),
            slow_interval: Duration::from_millis(cfg.slow_probe_ms),
            heartbeat: Duration::from_secs(cfg.dry_run_heartbeat_seconds.max(1)),
            dry_run,
        }
    }
}

pub struct Monitor<P: Probes, C: Clock> {
    gate: Gate,
    probes: P,
    clock: C,
    model: Arc<dyn ModelControl>,
    settings: MonitorSettings,
    status_tx: watch::Sender<GateStatus>,
    overrides: Arc<Overrides>,
    cached: Observation,
    last_slow: Option<Instant>,
    was_locked: bool,
    last_keys: Option<(GateState, Vec<String>)>,
    last_heartbeat: Option<Instant>,
    last_kill: Option<Duration>,
}

impl<P: Probes, C: Clock> Monitor<P, C> {
    pub fn new(
        probes: P,
        clock: C,
        model: Arc<dyn ModelControl>,
        settings: MonitorSettings,
        status_tx: watch::Sender<GateStatus>,
        overrides: Arc<Overrides>,
    ) -> Self {
        Self {
            gate: Gate::new(settings.params.clone()),
            probes,
            clock,
            model,
            settings,
            status_tx,
            overrides,
            cached: Observation::default(),
            last_slow: None,
            was_locked: false,
            last_keys: None,
            last_heartbeat: None,
            last_kill: None,
        }
    }

    /// One evaluation. Returns how long to sleep before the next one.
    pub fn step(&mut self) -> Duration {
        let now = self.clock.now();
        self.gate.set_paused(self.overrides.paused.load(Ordering::Relaxed));
        let always_on = self.overrides.always_on.load(Ordering::Relaxed);
        if always_on != self.gate.always_on() {
            info!(always_on, "always-on mode changed");
            self.gate.set_always_on(always_on);
        }
        if self.overrides.force.swap(false, Ordering::Relaxed) {
            info!("forced run requested");
            self.gate.force(now);
        }
        if self.overrides.stop.swap(false, Ordering::Relaxed) && self.gate.forced(now) {
            info!("forced run stopped");
            self.gate.cancel_force();
        }
        let obs = self.observe(now);
        let eval = self.gate.tick(now, &obs);
        self.after_eval(now, &obs, &eval);
        if self.gate.state() == GateState::Running {
            self.settings.poll_running
        } else {
            self.settings.poll_idle
        }
    }

    fn observe(&mut self, now: Instant) -> Observation {
        let idle_for = self.probes.idle_for();
        let locked = self.probes.session_locked();
        let session_unlocked = self.was_locked && !locked;
        self.was_locked = locked;
        let state = self.gate.state();

        // While you're clearly at the PC nothing else matters: only the
        // input probe runs (~0% CPU).
        let engaged = state != GateState::Active
            || self.gate.wants_gpu_sample(idle_for)
            || self.gate.overriding(now);
        if !engaged {
            self.cached = Observation::default();
            self.last_slow = None;
        }

        let mut obs = Observation {
            idle_for,
            session_unlocked,
            blocked_process: self.cached.blocked_process.clone(),
            steam_game: self.cached.steam_game,
            fullscreen: None,
            gpu_sample: None,
            free_ram_bytes: self.cached.free_ram_bytes,
        };
        if !engaged {
            return obs;
        }

        // Fullscreen is cheap: every tick (200 ms while running).
        if self.settings.fullscreen_check && !locked {
            obs.fullscreen = self.probes.fullscreen_app();
        }

        let slow_every = if state == GateState::Running {
            self.settings.slow_interval.min(Duration::from_secs(1))
        } else {
            self.settings.slow_interval
        };
        let slow_due = self
            .last_slow
            .is_none_or(|t| now.saturating_duration_since(t) >= slow_every);
        if slow_due {
            self.last_slow = Some(now);
            obs.blocked_process = self.probes.blocked_process(&self.settings.blocked);
            obs.steam_game = if self.settings.steam_check {
                self.probes.steam_game()
            } else {
                None
            };
            if state != GateState::Running {
                // GPU/RAM only gate opening; our own model makes them busy.
                obs.gpu_sample = self.probes.gpu_utilization();
                obs.free_ram_bytes = self.probes.free_ram_bytes();
            }
            self.cached = obs.clone();
        }
        obs
    }

    fn after_eval(&mut self, now: Instant, obs: &Observation, eval: &Evaluation) {
        if let Some(t) = &eval.transition {
            info!(from = %t.from, to = %t.to, reason = %t.reason, "gate transition");
            match t.to {
                GateState::Running => {
                    if self.settings.dry_run {
                        info!("dry-run: gate is open; llama-server would start now (not starting)");
                    } else {
                        self.model.gate_opened();
                    }
                }
                GateState::Stopping => {
                    let report = if self.settings.dry_run {
                        KillReport::default()
                    } else {
                        self.model.gate_closed()
                    };
                    if report.was_running {
                        self.last_kill = Some(report.elapsed);
                        info!(
                            elapsed_ms = report.elapsed.as_millis() as u64,
                            "llama-server killed"
                        );
                        if report.elapsed > Duration::from_secs(2) {
                            warn!("kill took longer than the 2 s budget");
                        }
                    }
                    if let Some(t2) = self.gate.model_stopped(self.clock.now()) {
                        info!(from = %t2.from, to = %t2.to, reason = %t2.reason, "gate transition");
                    }
                }
                _ => {}
            }
        }
        self.log_decision(now, obs, eval);
        self.publish(obs, eval);
    }

    fn log_decision(&mut self, now: Instant, obs: &Observation, eval: &Evaluation) {
        let state = self.gate.state();
        let keys = (state, eval.blockers.iter().map(Blocker::key).collect::<Vec<_>>());
        let changed = self.last_keys.as_ref() != Some(&keys);
        let reasons = if eval.blockers.is_empty() {
            "open".to_string()
        } else {
            eval.blockers
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join("; ")
        };
        if changed {
            if self.settings.dry_run {
                info!(state = %state, "gate decision: {reasons}");
            } else {
                debug!(state = %state, "gate decision: {reasons}");
            }
            self.last_keys = Some(keys);
        }
        if self.settings.dry_run
            && self
                .last_heartbeat
                .is_none_or(|t| now.saturating_duration_since(t) >= self.settings.heartbeat)
        {
            self.last_heartbeat = Some(now);
            info!(
                state = %state,
                idle = %fmt_dur(obs.idle_for),
                gpu = ?self.cached.gpu_sample,
                free_ram_gb = ?obs.free_ram_bytes.map(|b| (b as f64 / 1_073_741_824.0 * 10.0).round() / 10.0),
                fullscreen = ?obs.fullscreen,
                blocked = ?obs.blocked_process,
                steam = ?obs.steam_game,
                "gate heartbeat: {reasons}"
            );
        }
    }

    fn publish(&self, obs: &Observation, eval: &Evaluation) {
        let status = GateStatus {
            state: self.gate.state(),
            blockers: eval.blockers.iter().map(|b| b.to_string()).collect(),
            idle_for: obs.idle_for,
            paused: self.overrides.paused.load(Ordering::Relaxed),
            always_on: self.gate.always_on(),
            forced: self.gate.forced(self.clock.now()),
            dry_run: self.settings.dry_run,
            last_kill: self.last_kill,
        };
        self.status_tx.send_replace(status);
    }

    /// Run until `shutdown` is set; kills the model on the way out.
    pub fn run(mut self, shutdown: Arc<AtomicBool>) {
        info!(
            dry_run = self.settings.dry_run,
            gpu_check = self.settings.params.gpu_check,
            "idle monitor started"
        );
        while !shutdown.load(Ordering::Relaxed) {
            let sleep = self.step();
            // Sleep in short slices so shutdown is prompt.
            let until = Instant::now() + sleep;
            while Instant::now() < until && !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep((until - Instant::now()).min(Duration::from_millis(100)));
            }
        }
        if !self.settings.dry_run {
            let r = self.model.gate_closed();
            if r.was_running {
                info!(elapsed_ms = r.elapsed.as_millis() as u64, "llama-server killed at shutdown");
            }
        }
        info!("idle monitor stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// Fake clock advanced by the test.
    #[derive(Clone)]
    struct FakeClock(Arc<Mutex<Instant>>);
    impl FakeClock {
        fn advance(&self, d: Duration) {
            *self.0.lock().unwrap() += d;
        }
    }
    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    /// Fake probes whose values the test sets directly.
    #[derive(Clone, Default)]
    struct World {
        last_input: Arc<Mutex<Option<Instant>>>,
        processes: Arc<Mutex<Vec<String>>>,
        fullscreen: Arc<Mutex<Option<String>>>,
        gpu: Arc<Mutex<u32>>,
        calls_processes: Arc<AtomicUsize>,
    }
    struct FakeProbes {
        world: World,
        clock: FakeClock,
        locked: bool,
    }

    impl Probes for FakeProbes {
        fn idle_for(&mut self) -> Duration {
            let now = self.clock.now();
            let last = self.world.last_input.lock().unwrap().unwrap_or(now);
            now - last
        }
        fn session_locked(&mut self) -> bool {
            self.locked
        }
        fn blocked_process(&mut self, blocked: &[String]) -> Option<String> {
            self.world.calls_processes.fetch_add(1, Ordering::Relaxed);
            self.world
                .processes
                .lock()
                .unwrap()
                .iter()
                .find(|p| blocked.contains(&p.to_ascii_lowercase()))
                .cloned()
        }
        fn steam_game(&mut self) -> Option<u32> {
            None
        }
        fn fullscreen_app(&mut self) -> Option<String> {
            self.world.fullscreen.lock().unwrap().clone()
        }
        fn gpu_utilization(&mut self) -> Option<u32> {
            Some(*self.world.gpu.lock().unwrap())
        }
        fn free_ram_bytes(&mut self) -> Option<u64> {
            Some(12 << 30)
        }
        fn gpu_available(&self) -> bool {
            true
        }
    }

    impl<P: Probes, C: Clock> Monitor<P, C> {
        fn state(&self) -> GateState {
            self.gate.state()
        }
    }

    #[derive(Default)]
    struct CountingModel {
        opened: AtomicUsize,
        closed: AtomicUsize,
    }
    impl ModelControl for CountingModel {
        fn gate_opened(&self) {
            self.opened.fetch_add(1, Ordering::SeqCst);
        }
        fn gate_closed(&self) -> KillReport {
            self.closed.fetch_add(1, Ordering::SeqCst);
            KillReport {
                was_running: true,
                elapsed: Duration::from_millis(120),
            }
        }
    }

    struct Harness {
        monitor: Monitor<FakeProbes, FakeClock>,
        clock: FakeClock,
        world: World,
        model: Arc<CountingModel>,
        status: watch::Receiver<GateStatus>,
        overrides: Arc<Overrides>,
    }

    fn harness(dry_run: bool) -> Harness {
        let clock = FakeClock(Arc::new(Mutex::new(Instant::now())));
        let world = World::default();
        *world.last_input.lock().unwrap() = Some(clock.now());
        let cfg = IdleConfig::default();
        let settings = MonitorSettings::from_config(&cfg, true, dry_run);
        let model = Arc::new(CountingModel::default());
        let (tx, rx) = watch::channel(GateStatus::initial(dry_run));
        let overrides = Arc::new(Overrides::default());
        let monitor = Monitor::new(
            FakeProbes {
                world: world.clone(),
                clock: clock.clone(),
                locked: false,
            },
            clock.clone(),
            model.clone(),
            settings,
            tx,
            overrides.clone(),
        );
        Harness {
            monitor,
            clock,
            world,
            model,
            status: rx,
            overrides,
        }
    }

    impl Harness {
        /// Advance the fake clock by the monitor's own sleep requests.
        fn run_for(&mut self, d: Duration) {
            let end = self.clock.now() + d;
            while self.clock.now() < end {
                let sleep = self.monitor.step();
                self.clock.advance(sleep);
            }
        }
        fn touch(&self) {
            *self.world.last_input.lock().unwrap() = Some(self.clock.now());
        }
    }

    #[test]
    fn leave_then_start_apex_scenario() {
        let mut h = harness(false);
        h.run_for(Duration::from_secs(9 * 60));
        assert_eq!(h.monitor.state(), GateState::Active);
        h.run_for(Duration::from_secs(62));
        assert_eq!(h.monitor.state(), GateState::Running);
        assert_eq!(h.model.opened.load(Ordering::SeqCst), 1);

        // Apex starts while away: closed within one slow-probe interval (1 s).
        h.world.processes.lock().unwrap().push("r5apex.exe".into());
        h.run_for(Duration::from_millis(1100));
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 1);
        assert_ne!(h.monitor.state(), GateState::Running);
        let st = h.status.borrow().clone();
        assert!(st.blockers.iter().any(|b| b.contains("r5apex.exe")));
        assert_eq!(st.last_kill, Some(Duration::from_millis(120)));
    }

    #[test]
    fn input_while_running_kills_within_one_fast_poll() {
        let mut h = harness(false);
        h.run_for(Duration::from_secs(11 * 60));
        assert_eq!(h.monitor.state(), GateState::Running);
        h.touch();
        let sleep = h.monitor.step();
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 1);
        assert_eq!(h.monitor.state(), GateState::Active);
        assert!(sleep <= Duration::from_secs(1));
    }

    #[test]
    fn run_command_opens_the_gate_while_you_type() {
        let mut h = harness(false);
        h.touch();
        h.run_for(Duration::from_secs(5));
        assert_eq!(h.monitor.state(), GateState::Active);
        h.overrides.request_force_run();
        for _ in 0..5 {
            h.touch();
            h.monitor.step();
        }
        assert_eq!(h.monitor.state(), GateState::Running);
        assert_eq!(h.model.opened.load(Ordering::SeqCst), 1);
        assert!(h.status.borrow().summary().contains("forced run"));
        // Typing doesn't kill it during the forced run.
        h.touch();
        h.monitor.step();
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 0);
        // "Stop model": killed on the next tick.
        h.overrides.request_stop();
        h.touch();
        h.monitor.step();
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 1);
        assert!(!h.status.borrow().forced);
    }

    #[test]
    fn always_on_switch_takes_effect_on_the_next_tick() {
        let mut h = harness(false);
        h.overrides.always_on.store(true, Ordering::Relaxed);
        for _ in 0..5 {
            h.touch();
            h.monitor.step();
        }
        assert_eq!(h.monitor.state(), GateState::Running);
        h.overrides.always_on.store(false, Ordering::Relaxed);
        h.touch();
        h.monitor.step();
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn running_polls_fast() {
        let mut h = harness(false);
        h.run_for(Duration::from_secs(11 * 60));
        assert_eq!(h.monitor.step(), Duration::from_millis(200));
    }

    #[test]
    fn dry_run_never_touches_the_model() {
        let mut h = harness(true);
        h.run_for(Duration::from_secs(11 * 60));
        assert_eq!(h.monitor.state(), GateState::Running);
        h.touch();
        h.monitor.step();
        assert_eq!(h.monitor.state(), GateState::Active);
        assert_eq!(h.model.opened.load(Ordering::SeqCst), 0);
        assert_eq!(h.model.closed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn no_expensive_probes_while_user_is_active() {
        let mut h = harness(false);
        for _ in 0..300 {
            h.touch();
            h.run_for(Duration::from_secs(1));
        }
        assert_eq!(h.world.calls_processes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn fullscreen_video_blocks_until_it_ends() {
        let mut h = harness(false);
        *h.world.fullscreen.lock().unwrap() = Some("vlc.exe".into());
        h.run_for(Duration::from_secs(15 * 60));
        assert_eq!(h.monitor.state(), GateState::Idle);
        *h.world.fullscreen.lock().unwrap() = None;
        h.run_for(Duration::from_secs(3));
        assert_eq!(h.monitor.state(), GateState::Running);
    }
}
