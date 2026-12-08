//! Tray icon on the main thread: colour = gate state, tooltip = reason,
//! menu = pause/resume, run now, always-on, flush, open config/logs, quit.

use crate::config;
use crate::health::{HealthBoard, Level};
use crate::idle::{GateState, GateStatus};
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT, WM_QUIT,
};

/// Requests from the tray or Discord DM commands to the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Pause,
    Resume,
    /// Start the model now, whatever the idle rules say (`idle.force_run_minutes`).
    RunNow,
    /// End a forced run now.
    StopRun,
    /// Always-on mode: run while you use the PC too (games still stop it).
    AlwaysOn(bool),
    Flush,
    Quit,
}

pub struct TrayCtx {
    pub gate_rx: watch::Receiver<GateStatus>,
    pub health: Arc<HealthBoard>,
    pub control: mpsc::UnboundedSender<Control>,
    pub shutdown: Arc<AtomicBool>,
    pub config_path: PathBuf,
}

pub fn run(ctx: TrayCtx) -> Result<()> {
    let status_item = MenuItem::new("Lantern: starting", false, None);
    let detail_item = MenuItem::new("", false, None);
    let health_item = MenuItem::new("All sources OK", false, None);
    let pause_item = MenuItem::new("Pause", true, None);
    let run_item = MenuItem::new("Run model now", true, None);
    let always_item = MenuItem::new("Always on: off", true, None);
    let flush_item = MenuItem::new("Send digest now", true, None);
    let config_item = MenuItem::new("Open config", true, None);
    let logs_item = MenuItem::new("Open logs folder", true, None);
    let quit_item = MenuItem::new("Quit Lantern", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &status_item,
        &detail_item,
        &health_item,
        &PredefinedMenuItem::separator(),
        &pause_item,
        &run_item,
        &always_item,
        &flush_item,
        &PredefinedMenuItem::separator(),
        &config_item,
        &logs_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])
    .context("cannot build tray menu")?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Lantern")
        .with_icon(state_icon(GateState::Active, false, Level::Ok)?)
        .build()
        .context("cannot create tray icon")?;

    let mut last_shown = String::new();
    let mut paused = false;
    let mut always_on = false;
    let mut forced = false;
    loop {
        // Pump Win32 messages for the tray's hidden window.
        let mut msg = MSG::default();
        // SAFETY: standard message loop on the thread that owns the window.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Drain icon events too, or the channel grows forever.
        while TrayIconEvent::receiver().try_recv().is_ok() {}
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == *pause_item.id() {
                let _ = ctx
                    .control
                    .send(if paused { Control::Resume } else { Control::Pause });
            } else if ev.id == *run_item.id() {
                let _ = ctx
                    .control
                    .send(if forced { Control::StopRun } else { Control::RunNow });
            } else if ev.id == *always_item.id() {
                let _ = ctx.control.send(Control::AlwaysOn(!always_on));
            } else if ev.id == *flush_item.id() {
                let _ = ctx.control.send(Control::Flush);
            } else if ev.id == *config_item.id() {
                crate::winutil::open_in_notepad(&ctx.config_path);
            } else if ev.id == *logs_item.id() {
                crate::winutil::open_folder(&config::log_dir());
            } else if ev.id == *quit_item.id() {
                let _ = ctx.control.send(Control::Quit);
            }
        }
        if ctx.shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }

        let st = ctx.gate_rx.borrow().clone();
        let worst = ctx.health.worst();
        let problems = ctx.health.problems();
        let shown = format!("{}|{:?}|{}|{}", st.summary(), worst, problems.join(";"), st.always_on);
        if shown != last_shown {
            last_shown = shown;
            paused = st.paused;
            always_on = st.always_on;
            forced = st.forced;
            run_item.set_text(if st.forced { "Stop model (end Run now)" } else { "Run model now" });
            let _ = tray.set_icon(Some(state_icon(st.state, st.paused, worst)?));
            let mut tip = format!("Lantern - {}", st.summary());
            if let Some(p) = problems.first() {
                tip.push('\n');
                tip.push_str(p);
            }
            let _ = tray.set_tooltip(Some(truncate(&tip, 127)));
            status_item.set_text(truncate(&st.summary(), 80));
            detail_item.set_text(truncate(&st.detail(), 80));
            health_item.set_text(if problems.is_empty() {
                "All sources OK".to_string()
            } else {
                truncate(&problems.join(" | "), 80)
            });
            pause_item.set_text(if st.paused { "Resume" } else { "Pause" });
            always_item.set_text(if st.always_on { "Always on: ON (click for idle-only)" } else { "Always on: off" });
        }

        // Sleep until a message arrives or 250 ms pass (~0% CPU).
        // SAFETY: no handles, just a timed wait on the message queue.
        unsafe {
            MsgWaitForMultipleObjects(None, false, 250, QS_ALLINPUT);
        }
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars - 1).collect();
        t.push('…');
        t
    }
}

/// A 32x32 filled circle; colour by state, red dot if something is broken.
fn state_icon(state: GateState, paused: bool, health: Level) -> Result<Icon> {
    let (r, g, b) = if paused {
        (80, 120, 220)
    } else {
        match state {
            GateState::Active => (130, 130, 130),
            GateState::Idle => (230, 170, 20),
            GateState::Running => (40, 180, 80),
            GateState::Stopping => (230, 90, 30),
        }
    };
    const N: i32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let d = (dx * dx + dy * dy).sqrt();
            let badge = health == Level::Error && {
                let bx = x as f32 - 25.0;
                let by = y as f32 - 25.0;
                (bx * bx + by * by).sqrt() <= 6.0
            };
            let px = if badge {
                [220, 30, 30, 255]
            } else if d <= 13.0 {
                [r, g, b, 255]
            } else if d <= 14.5 {
                [r / 2, g / 2, b / 2, 255]
            } else {
                [0, 0, 0, 0]
            };
            rgba.extend_from_slice(&px);
        }
    }
    Icon::from_rgba(rgba, N as u32, N as u32).context("bad tray icon")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_chars() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("ééééé", 3), "éé…");
    }

    #[test]
    fn icons_build_for_every_state() {
        for s in [GateState::Active, GateState::Idle, GateState::Running, GateState::Stopping] {
            state_icon(s, false, Level::Error).unwrap();
        }
    }
}
