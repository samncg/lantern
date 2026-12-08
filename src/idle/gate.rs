//! The idle gate state machine: `Active → Idle → Running → Stopping → Active`.
//!
//! Pure logic: no clocks, no Win32. The caller passes `now` and an
//! [`Observation`] on every tick, which is what makes it testable with a fake
//! clock and fake probes.

use std::fmt;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    /// You are using the PC (input within `idle_minutes`).
    Active,
    /// You are away; waiting for every other condition before opening.
    Idle,
    /// Gate open: the model may run.
    Running,
    /// Gate just closed: the model is being killed.
    Stopping,
}

impl fmt::Display for GateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GateState::Active => "Active",
            GateState::Idle => "Idle",
            GateState::Running => "Running",
            GateState::Stopping => "Stopping",
        })
    }
}

/// One reason the gate is (or must become) closed.
#[derive(Debug, Clone, PartialEq)]
pub enum Blocker {
    UserActive { idle_for: Duration, needed: Duration },
    SessionUnlocked,
    Paused,
    Cooldown { remaining: Duration },
    BlockedProcess(String),
    SteamGame(u32),
    Fullscreen(String),
    GpuBusy { util: u32, limit: u32 },
    GpuWarmingUp { quiet_for: Duration, needed: Duration },
    LowRam { free_gb: f64, needed_gb: f64 },
}

impl Blocker {
    /// Identity without the changing numbers, used to log only real changes.
    pub fn key(&self) -> String {
        match self {
            Blocker::UserActive { .. } => "user_active".into(),
            Blocker::SessionUnlocked => "session_unlocked".into(),
            Blocker::Paused => "paused".into(),
            Blocker::Cooldown { .. } => "cooldown".into(),
            Blocker::BlockedProcess(p) => format!("process:{p}"),
            Blocker::SteamGame(id) => format!("steam:{id}"),
            Blocker::Fullscreen(app) => format!("fullscreen:{app}"),
            Blocker::GpuBusy { .. } => "gpu_busy".into(),
            Blocker::GpuWarmingUp { .. } => "gpu_warming_up".into(),
            Blocker::LowRam { .. } => "low_ram".into(),
        }
    }
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocker::UserActive { idle_for, needed } => write!(
                f,
                "user active (idle {} of {})",
                fmt_dur(*idle_for),
                fmt_dur(*needed)
            ),
            Blocker::SessionUnlocked => f.write_str("session unlocked"),
            Blocker::Paused => f.write_str("paused"),
            Blocker::Cooldown { remaining } => write!(f, "cooldown ({} left)", fmt_dur(*remaining)),
            Blocker::BlockedProcess(p) => write!(f, "blocked process running: {p}"),
            Blocker::SteamGame(id) => write!(f, "Steam game running (app {id})"),
            Blocker::Fullscreen(app) => write!(f, "fullscreen app: {app}"),
            Blocker::GpuBusy { util, limit } => write!(f, "GPU busy ({util}% >= {limit}%)"),
            Blocker::GpuWarmingUp { quiet_for, needed } => write!(
                f,
                "GPU quiet for {} of {}",
                fmt_dur(*quiet_for),
                fmt_dur(*needed)
            ),
            Blocker::LowRam { free_gb, needed_gb } => {
                write!(f, "free RAM {free_gb:.1} GB < {needed_gb:.1} GB")
            }
        }
    }
}

pub fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// What the probes saw on this tick.
#[derive(Debug, Clone, Default)]
pub struct Observation {
    /// Time since the last keyboard/mouse input.
    pub idle_for: Duration,
    /// The session went from locked to unlocked since the previous tick.
    pub session_unlocked: bool,
    pub blocked_process: Option<String>,
    pub steam_game: Option<u32>,
    pub fullscreen: Option<String>,
    /// A GPU utilization sample taken on this tick (None = not sampled now).
    pub gpu_sample: Option<u32>,
    /// Available RAM (None = unknown / not sampled).
    pub free_ram_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GateParams {
    pub idle_threshold: Duration,
    pub cooldown: Duration,
    pub gpu_busy_percent: u32,
    pub gpu_quiet: Duration,
    /// False when NVML is unavailable: the GPU condition is skipped.
    pub gpu_check: bool,
    pub min_free_ram_bytes: u64,
    /// How long a forced run (`run` command) ignores the idle rules.
    pub force_run: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transition {
    pub from: GateState,
    pub to: GateState,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Evaluation {
    pub transition: Option<Transition>,
    /// Why the gate isn't open (empty while Running).
    pub blockers: Vec<Blocker>,
}

pub struct Gate {
    params: GateParams,
    state: GateState,
    closed_at: Option<Instant>,
    gpu_quiet_since: Option<Instant>,
    last_gpu: Option<u32>,
    paused: bool,
    /// Always-on mode: your presence doesn't close the gate, but games,
    /// fullscreen apps, a busy GPU and low RAM still do.
    always_on: bool,
    /// A forced run (`run`): until then only pause and low RAM block.
    forced_until: Option<Instant>,
}

impl Gate {
    pub fn new(params: GateParams) -> Self {
        Self {
            params,
            state: GateState::Active,
            closed_at: None,
            gpu_quiet_since: None,
            last_gpu: None,
            paused: false,
            always_on: false,
            forced_until: None,
        }
    }

    pub fn state(&self) -> GateState {
        self.state
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn set_always_on(&mut self, on: bool) {
        self.always_on = on;
    }

    /// Start (or extend) a forced run of `force_run` from `now`.
    pub fn force(&mut self, now: Instant) {
        self.forced_until = Some(now + self.params.force_run);
    }

    /// End a forced run now; the normal rules apply again.
    pub fn cancel_force(&mut self) {
        self.forced_until = None;
    }

    pub fn forced(&self, now: Instant) -> bool {
        self.forced_until.is_some_and(|t| now < t)
    }

    pub fn always_on(&self) -> bool {
        self.always_on
    }

    /// Your presence is ignored right now (always-on or a forced run).
    pub fn overriding(&self, now: Instant) -> bool {
        self.always_on || self.forced(now)
    }

    /// GPU sampling starts `gpu_quiet` before the idle threshold, so the quiet
    /// window is already full when you've been away `idle_minutes`.
    pub fn wants_gpu_sample(&self, idle_for: Duration) -> bool {
        self.params.gpu_check
            && (self.state != GateState::Active
                || self.always_on
                || idle_for + self.params.gpu_quiet >= self.params.idle_threshold)
    }

    fn record_gpu(&mut self, now: Instant, obs: &Observation) {
        if self.state == GateState::Active && !self.wants_gpu_sample(obs.idle_for) {
            // Not in the pre-warm window: forget old quiet time.
            self.gpu_quiet_since = None;
            self.last_gpu = None;
            return;
        }
        if let Some(util) = obs.gpu_sample {
            self.last_gpu = Some(util);
            if util >= self.params.gpu_busy_percent {
                self.gpu_quiet_since = None;
            } else if self.gpu_quiet_since.is_none() {
                self.gpu_quiet_since = Some(now);
            }
        }
    }

    fn presence(&self, now: Instant, obs: &Observation) -> Option<Blocker> {
        if self.overriding(now) {
            None
        } else if obs.session_unlocked {
            Some(Blocker::SessionUnlocked)
        } else if obs.idle_for < self.params.idle_threshold {
            Some(Blocker::UserActive {
                idle_for: obs.idle_for,
                needed: self.params.idle_threshold,
            })
        } else {
            None
        }
    }

    /// Conditions that close a running gate immediately.
    fn close_blockers(&self, now: Instant, obs: &Observation) -> Vec<Blocker> {
        let mut b = Vec::new();
        if self.paused {
            b.push(Blocker::Paused);
        }
        if self.forced(now) {
            // You asked for this run: only pause stops it.
            return b;
        }
        if let Some(p) = self.presence(now, obs) {
            b.push(p);
        }
        if let Some(p) = &obs.blocked_process {
            b.push(Blocker::BlockedProcess(p.clone()));
        }
        if let Some(id) = obs.steam_game {
            b.push(Blocker::SteamGame(id));
        }
        if let Some(app) = &obs.fullscreen {
            b.push(Blocker::Fullscreen(app.clone()));
        }
        b
    }

    /// Everything that keeps a closed gate closed.
    fn open_blockers(&self, now: Instant, obs: &Observation) -> Vec<Blocker> {
        let mut b = self.close_blockers(now, obs);
        if self.forced(now) {
            self.push_low_ram(obs, &mut b);
            return b;
        }
        if self.always_on {
            // No cooldown or quiet window: only a GPU busy right now blocks.
            if let Some(util) = self.last_gpu.filter(|u| *u >= self.params.gpu_busy_percent) {
                if self.params.gpu_check {
                    b.push(Blocker::GpuBusy {
                        util,
                        limit: self.params.gpu_busy_percent,
                    });
                }
            }
            self.push_low_ram(obs, &mut b);
            return b;
        }
        if let Some(closed) = self.closed_at {
            let since = now.saturating_duration_since(closed);
            if since < self.params.cooldown {
                b.push(Blocker::Cooldown {
                    remaining: self.params.cooldown - since,
                });
            }
        }
        if self.params.gpu_check {
            match (self.last_gpu, self.gpu_quiet_since) {
                (Some(util), None) if util >= self.params.gpu_busy_percent => {
                    b.push(Blocker::GpuBusy {
                        util,
                        limit: self.params.gpu_busy_percent,
                    })
                }
                (_, Some(since)) if now.saturating_duration_since(since) >= self.params.gpu_quiet => {}
                (_, since) => b.push(Blocker::GpuWarmingUp {
                    quiet_for: since.map_or(Duration::ZERO, |s| now.saturating_duration_since(s)),
                    needed: self.params.gpu_quiet,
                }),
            }
        }
        self.push_low_ram(obs, &mut b);
        b
    }

    fn push_low_ram(&self, obs: &Observation, b: &mut Vec<Blocker>) {
        if let Some(free) = obs.free_ram_bytes {
            if free < self.params.min_free_ram_bytes {
                b.push(Blocker::LowRam {
                    free_gb: free as f64 / GIB,
                    needed_gb: self.params.min_free_ram_bytes as f64 / GIB,
                });
            }
        }
    }

    fn go(&mut self, to: GateState, now: Instant, reason: String) -> Transition {
        let from = self.state;
        self.state = to;
        match to {
            GateState::Stopping => self.closed_at = Some(now),
            GateState::Active => {
                self.gpu_quiet_since = None;
                self.last_gpu = None;
            }
            _ => {}
        }
        Transition { from, to, reason }
    }

    pub fn tick(&mut self, now: Instant, obs: &Observation) -> Evaluation {
        self.record_gpu(now, obs);
        match self.state {
            GateState::Active => {
                if self.presence(now, obs).is_some() {
                    let blockers = self.close_blockers(now, obs);
                    return self.eval(None, blockers);
                }
                let reason = if self.forced(now) {
                    "forced run".to_string()
                } else if self.always_on {
                    "always-on mode".to_string()
                } else {
                    format!("no input for {}", fmt_dur(obs.idle_for))
                };
                let t = self.go(GateState::Idle, now, reason);
                let blockers = self.open_blockers(now, obs);
                self.eval(Some(t), blockers)
            }
            GateState::Idle => {
                let blockers = self.open_blockers(now, obs);
                if let Some(p) = self.presence(now, obs) {
                    let t = self.go(GateState::Active, now, p.to_string());
                    return self.eval(Some(t), blockers);
                }
                if blockers.is_empty() {
                    let t = self.go(GateState::Running, now, "all conditions met".into());
                    return self.eval(Some(t), Vec::new());
                }
                self.eval(None, blockers)
            }
            GateState::Running => {
                let close = self.close_blockers(now, obs);
                if let Some(first) = close.first() {
                    let t = self.go(GateState::Stopping, now, first.to_string());
                    return self.eval(Some(t), close);
                }
                self.eval(None, Vec::new())
            }
            GateState::Stopping => self.eval(None, Vec::new()),
        }
    }

    /// The model is confirmed dead: `Stopping → Active`, cooldown running.
    pub fn model_stopped(&mut self, now: Instant) -> Option<Transition> {
        (self.state == GateState::Stopping)
            .then(|| self.go(GateState::Active, now, "model stopped".into()))
    }

    fn eval(&self, transition: Option<Transition>, blockers: Vec<Blocker>) -> Evaluation {
        Evaluation {
            transition,
            blockers,
        }
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> GateParams {
        GateParams {
            idle_threshold: Duration::from_secs(600),
            cooldown: Duration::from_secs(300),
            gpu_busy_percent: 15,
            gpu_quiet: Duration::from_secs(60),
            gpu_check: true,
            min_free_ram_bytes: 6 * 1024 * 1024 * 1024,
            force_run: Duration::from_secs(900),
        }
    }

    fn away(idle_secs: u64) -> Observation {
        Observation {
            idle_for: Duration::from_secs(idle_secs),
            gpu_sample: Some(2),
            free_ram_bytes: Some(10 * 1024 * 1024 * 1024),
            ..Default::default()
        }
    }

    /// Drive the gate one second at a time with a closure for the observation.
    fn run_secs(
        gate: &mut Gate,
        t0: Instant,
        from: u64,
        to: u64,
        mut obs: impl FnMut(u64) -> Observation,
    ) -> Vec<(u64, Transition)> {
        let mut out = Vec::new();
        for s in from..to {
            let e = gate.tick(t0 + Duration::from_secs(s), &obs(s));
            if let Some(t) = e.transition {
                out.push((s, t));
            }
        }
        out
    }

    #[test]
    fn opens_after_idle_threshold_with_quiet_gpu() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        let ts = run_secs(&mut g, t0, 0, 700, away);
        // Active -> Idle at 600 s. The GPU pre-warm started at 540 s, so the
        // 60 s quiet window is full at 600 s as well.
        assert_eq!(ts[0].0, 600);
        assert_eq!(ts[0].1.to, GateState::Idle);
        assert_eq!(ts[1].0, 601);
        assert_eq!(ts[1].1.to, GateState::Running);
        assert_eq!(g.state(), GateState::Running);
    }

    #[test]
    fn input_closes_immediately_and_cooldown_holds_it_shut() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 605, away);
        assert_eq!(g.state(), GateState::Running);

        // Mouse moves at t=605.
        let e = g.tick(t0 + Duration::from_secs(605), &away(0));
        let t = e.transition.expect("must close");
        assert_eq!((t.from, t.to), (GateState::Running, GateState::Stopping));
        assert!(t.reason.contains("user active"));
        let t = g.model_stopped(t0 + Duration::from_secs(605)).unwrap();
        assert_eq!(t.to, GateState::Active);

        // A blocked app (not input) closing the gate is where cooldown bites:
        // reach Running again first.
        let back = 605 + 700;
        run_secs(&mut g, t0, 606, back, |s| away(s - 605));
        assert_eq!(g.state(), GateState::Running);
        g.tick(
            t0 + Duration::from_secs(back),
            &Observation {
                fullscreen: Some("video.exe".into()),
                ..away(back - 605)
            },
        );
        assert_eq!(g.state(), GateState::Stopping);
        g.model_stopped(t0 + Duration::from_secs(back));
        // Still away, fullscreen gone: the gate must stay shut for 300 s.
        let ts = run_secs(&mut g, t0, back + 1, back + 400, |s| away(s - 605));
        let open = ts
            .iter()
            .find(|(_, t)| t.to == GateState::Running)
            .expect("reopens after cooldown");
        assert!(open.0 >= back + 300, "reopened at {} before cooldown", open.0);
    }

    #[test]
    fn blocked_process_prevents_opening_and_closes_a_running_gate() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        let apex = |s: u64| Observation {
            blocked_process: Some("r5apex.exe".into()),
            ..away(s)
        };
        run_secs(&mut g, t0, 0, 900, apex);
        assert_eq!(g.state(), GateState::Idle);
        let e = g.tick(t0 + Duration::from_secs(900), &apex(900));
        assert!(e
            .blockers
            .contains(&Blocker::BlockedProcess("r5apex.exe".into())));

        // Apex exits -> opens; Apex starts again -> closes.
        run_secs(&mut g, t0, 901, 905, away);
        assert_eq!(g.state(), GateState::Running);
        g.tick(t0 + Duration::from_secs(905), &apex(905));
        assert_eq!(g.state(), GateState::Stopping);
    }

    #[test]
    fn steam_game_blocks() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 800, |s| Observation {
            steam_game: Some(1172470),
            ..away(s)
        });
        assert_eq!(g.state(), GateState::Idle);
    }

    #[test]
    fn busy_gpu_resets_the_quiet_window() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        // GPU busy until t=650 (e.g. a render), then quiet.
        let ts = run_secs(&mut g, t0, 0, 800, |s| Observation {
            gpu_sample: Some(if s < 650 { 90 } else { 3 }),
            ..away(s)
        });
        let open = ts.iter().find(|(_, t)| t.to == GateState::Running).unwrap();
        assert_eq!(open.0, 710, "needs 60 s of quiet after the last busy sample");
    }

    #[test]
    fn gpu_check_can_be_disabled() {
        let t0 = Instant::now();
        let mut g = Gate::new(GateParams {
            gpu_check: false,
            ..params()
        });
        run_secs(&mut g, t0, 0, 602, |s| Observation {
            gpu_sample: None,
            ..away(s)
        });
        assert_eq!(g.state(), GateState::Running);
    }

    #[test]
    fn low_ram_blocks() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 800, |s| Observation {
            free_ram_bytes: Some(2 * 1024 * 1024 * 1024),
            ..away(s)
        });
        assert_eq!(g.state(), GateState::Idle);
    }

    #[test]
    fn fullscreen_closes_running_gate() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 605, away);
        let e = g.tick(
            t0 + Duration::from_secs(605),
            &Observation {
                fullscreen: Some("vlc.exe".into()),
                ..away(605)
            },
        );
        assert_eq!(g.state(), GateState::Stopping);
        assert_eq!(e.transition.unwrap().reason, "fullscreen app: vlc.exe");
    }

    #[test]
    fn unlock_counts_as_presence() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 605, away);
        g.tick(
            t0 + Duration::from_secs(605),
            &Observation {
                session_unlocked: true,
                ..away(605)
            },
        );
        assert_eq!(g.state(), GateState::Stopping);
    }

    #[test]
    fn pause_closes_and_blocks() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 605, away);
        g.set_paused(true);
        g.tick(t0 + Duration::from_secs(605), &away(605));
        assert_eq!(g.state(), GateState::Stopping);
        g.model_stopped(t0 + Duration::from_secs(605));
        run_secs(&mut g, t0, 606, 2000, away);
        assert_ne!(g.state(), GateState::Running);
        g.set_paused(false);
        run_secs(&mut g, t0, 2000, 2002, away);
        assert_eq!(g.state(), GateState::Running);
    }

    #[test]
    fn idle_returns_to_active_on_input_without_cooldown() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 700, |s| Observation {
            blocked_process: Some("r5apex.exe".into()),
            ..away(s)
        });
        assert_eq!(g.state(), GateState::Idle);
        g.tick(t0 + Duration::from_secs(700), &away(0));
        assert_eq!(g.state(), GateState::Active);
        // Never opened, so no cooldown afterwards.
        let ts = run_secs(&mut g, t0, 701, 1400, |s| away(s - 700));
        let open = ts.iter().find(|(_, t)| t.to == GateState::Running).unwrap();
        assert_eq!(open.0, 1301);
    }

    #[test]
    fn stale_gpu_quiet_time_is_forgotten_when_user_returns() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        // Away 590 s (inside the pre-warm window), then input at 590.
        run_secs(&mut g, t0, 0, 590, away);
        // From 590 on the GPU is busy until the user leaves again.
        let ts = run_secs(&mut g, t0, 590, 1300, |s| {
            let idle = s - 590;
            Observation {
                gpu_sample: Some(if s < 1150 { 80 } else { 1 }),
                ..away(idle)
            }
        });
        let open = ts.iter().find(|(_, t)| t.to == GateState::Running).unwrap();
        assert!(open.0 >= 1210, "quiet window restarted at 1150, opened at {}", open.0);
    }

    #[test]
    fn forced_run_opens_while_you_are_active_and_ends_on_time() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        run_secs(&mut g, t0, 0, 10, |_| away(0));
        assert_eq!(g.state(), GateState::Active);
        g.force(t0 + Duration::from_secs(10));
        // You keep typing; a busy GPU and a fullscreen app don't matter either.
        let busy = |_| Observation {
            gpu_sample: Some(90),
            fullscreen: Some("game.exe".into()),
            ..away(0)
        };
        let ts = run_secs(&mut g, t0, 10, 12, busy);
        assert_eq!(ts.last().unwrap().1.to, GateState::Running, "{ts:?}");
        // 15 minutes later the forced run ends and your presence closes it.
        let ts = run_secs(&mut g, t0, 12, 920, busy);
        let close = ts.iter().find(|(_, t)| t.to == GateState::Stopping).unwrap();
        assert_eq!(close.0, 910);
    }

    #[test]
    fn stopping_a_forced_run_closes_the_gate_while_you_are_active() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        g.force(t0);
        run_secs(&mut g, t0, 0, 3, |_| away(0));
        assert_eq!(g.state(), GateState::Running);
        g.cancel_force();
        let e = g.tick(t0 + Duration::from_secs(4), &away(0));
        assert_eq!(e.transition.unwrap().to, GateState::Stopping);
        assert!(!g.forced(t0 + Duration::from_secs(4)));
    }

    #[test]
    fn forced_run_still_respects_pause_and_low_ram() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        g.force(t0);
        let low = |_| Observation {
            free_ram_bytes: Some(1024 * 1024 * 1024),
            ..away(0)
        };
        run_secs(&mut g, t0, 0, 5, low);
        assert_ne!(g.state(), GateState::Running);
        run_secs(&mut g, t0, 5, 7, |_| away(0));
        assert_eq!(g.state(), GateState::Running);
        g.set_paused(true);
        let e = g.tick(t0 + Duration::from_secs(8), &away(0));
        assert_eq!(e.transition.unwrap().to, GateState::Stopping);
    }

    #[test]
    fn always_on_ignores_presence_but_not_games() {
        let t0 = Instant::now();
        let mut g = Gate::new(params());
        g.set_always_on(true);
        let ts = run_secs(&mut g, t0, 0, 3, |_| away(0));
        assert_eq!(ts.last().unwrap().1.to, GateState::Running, "{ts:?}");
        // A game starts: the gate closes, and opens again when it quits.
        let game = |s| Observation {
            blocked_process: (s < 20).then(|| "r5apex.exe".to_string()),
            ..away(0)
        };
        let ts = run_secs(&mut g, t0, 3, 25, game);
        assert_eq!(ts[0].1.to, GateState::Stopping);
        g.model_stopped(t0 + Duration::from_secs(3));
        let ts = run_secs(&mut g, t0, 25, 30, |_| away(0));
        assert_eq!(ts.last().unwrap().1.to, GateState::Running, "no cooldown: {ts:?}");
        // Switching it off while you're at the PC closes the gate.
        g.set_always_on(false);
        let e = g.tick(t0 + Duration::from_secs(31), &away(0));
        assert_eq!(e.transition.unwrap().to, GateState::Stopping);
    }

    #[test]
    fn blocker_display_is_readable() {
        let b = Blocker::UserActive {
            idle_for: Duration::from_secs(75),
            needed: Duration::from_secs(600),
        };
        assert_eq!(b.to_string(), "user active (idle 1m15s of 10m00s)");
        assert_eq!(fmt_dur(Duration::from_secs(3725)), "1h02m");
    }
}
