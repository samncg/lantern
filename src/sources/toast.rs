//! Outlook / Teams desktop toasts via
//! `Windows.UI.Notifications.Management.UserNotificationListener`.
//!
//! Verified on Windows 11 23H2: an unpackaged process can call
//! `GetAccessStatus` and `GetNotificationsAsync`, but subscribing to
//! `NotificationChanged` fails with 0x80070490 (Element not found) because
//! the event needs package identity. So Lantern polls the notification
//! center every `poll_seconds` instead of subscribing. No MSIX/sparse
//! package is needed. Toasts only carry a preview; that's what is stored.

use crate::config::ToastConfig;
use crate::health::{HealthBoard, Level};
use crate::store::{NewItem, Source};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

#[derive(Debug, Clone)]
pub struct ToastInfo {
    pub id: u32,
    pub app_name: String,
    pub aumid: String,
    pub created: DateTime<Utc>,
    pub texts: Vec<String>,
}

impl ToastInfo {
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.aumid, self.id, self.created.timestamp_millis())
    }
}

fn init_winrt() {
    // SAFETY: initialises WinRT for this thread; "already initialised" is fine.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

/// Windows FILETIME-style ticks (100 ns since 1601) → UTC.
pub fn from_winrt_ticks(ticks: i64) -> DateTime<Utc> {
    let unix_100ns = ticks - 116_444_736_000_000_000;
    DateTime::from_timestamp(
        unix_100ns.div_euclid(10_000_000),
        (unix_100ns.rem_euclid(10_000_000) * 100) as u32,
    )
    .unwrap_or_default()
}

/// Ask for access if the user hasn't decided yet.
pub fn ensure_access() -> Result<()> {
    init_winrt();
    let l = UserNotificationListener::Current().context("UserNotificationListener unavailable")?;
    let mut status = l.GetAccessStatus()?;
    if status == UserNotificationListenerAccessStatus::Unspecified {
        // Desktop apps are usually answered without a prompt; the call can
        // fail off a UI thread, and then the check below explains the fix.
        if let Ok(s) = l.RequestAccessAsync().and_then(|op| op.join()) {
            status = s;
        }
    }
    if status != UserNotificationListenerAccessStatus::Allowed {
        bail!(
            "Windows denies access to notifications (status {}). Turn on Settings → Privacy & \
             security → Notifications → \"Let apps access your notifications\", then restart Lantern.",
            status.0
        );
    }
    Ok(())
}

/// Every toast currently in the notification center.
pub fn read_all() -> Result<Vec<ToastInfo>> {
    init_winrt();
    let l = UserNotificationListener::Current()?;
    let list = l.GetNotificationsAsync(NotificationKinds::Toast)?.join()?;
    let n = list.Size()?;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let un = list.GetAt(i)?;
        match read_one(&un) {
            Ok(t) => out.push(t),
            Err(e) => debug!("skipping unreadable toast: {e}"),
        }
    }
    Ok(out)
}

fn read_one(un: &UserNotification) -> windows::core::Result<ToastInfo> {
    let app = un.AppInfo()?;
    let app_name = app
        .DisplayInfo()
        .and_then(|d| d.DisplayName())
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let aumid = app.AppUserModelId()?.to_string_lossy();
    let created = from_winrt_ticks(un.CreationTime()?.universal_time);
    let mut texts = Vec::new();
    let binding = un
        .Notification()
        .and_then(|n| n.Visual())
        .and_then(|v| v.GetBinding(&KnownNotificationBindings::ToastGeneric()?));
    if let Ok(b) = binding {
        let els = b.GetTextElements()?;
        for i in 0..els.Size()? {
            let t = els.GetAt(i)?.Text()?.to_string_lossy();
            if !t.trim().is_empty() {
                texts.push(t);
            }
        }
    }
    Ok(ToastInfo {
        id: un.Id()?,
        app_name,
        aumid,
        created,
        texts,
    })
}

/// Which configured app (if any) a toast belongs to.
pub fn classify(t: &ToastInfo, apps: &[String]) -> Option<Source> {
    let hay = format!("{} {}", t.app_name, t.aumid).to_lowercase();
    apps.iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| !a.is_empty())
        .find(|a| hay.contains(a.as_str()))
        .map(|a| {
            if a.contains("teams") {
                Source::TeamsToast
            } else if a.contains("outlook") {
                Source::OutlookToast
            } else {
                Source::OtherToast
            }
        })
}

/// Outlook: [sender, subject, preview…]. Teams: [sender or chat, message…].
pub fn to_new_item(t: &ToastInfo, source: Source) -> NewItem {
    let (sender, title, body) = match t.texts.as_slice() {
        [] => (t.app_name.clone(), String::new(), String::new()),
        [only] => (t.app_name.clone(), String::new(), only.clone()),
        [a, b] => (a.clone(), String::new(), b.clone()),
        [a, b, rest @ ..] => (a.clone(), b.clone(), rest.join("\n")),
    };
    NewItem {
        source,
        source_id: t.key(),
        sender,
        sender_address: None,
        title,
        body,
        received_at: t.created,
    }
}

/// Poll the notification center on a dedicated thread.
pub fn spawn(
    cfg: ToastConfig,
    tx: mpsc::UnboundedSender<NewItem>,
    health: Arc<HealthBoard>,
    shutdown: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    Ok(std::thread::Builder::new()
        .name("toast-listener".into())
        .spawn(move || run(cfg, tx, health, shutdown))?)
}

fn run(
    cfg: ToastConfig,
    tx: mpsc::UnboundedSender<NewItem>,
    health: Arc<HealthBoard>,
    shutdown: Arc<AtomicBool>,
) {
    if let Err(e) = ensure_access() {
        warn!("toast source disabled: {e:#}");
        health.set("toasts", Level::Error, "notification access denied (see log)");
        return;
    }
    info!(apps = ?cfg.apps, poll_seconds = cfg.poll_seconds, "toast listener started");
    health.set("toasts", Level::Ok, "");
    let max_age = chrono::Duration::hours(cfg.max_age_hours as i64);
    let mut seen: HashSet<String> = HashSet::new();
    let mut last_error_log: Option<Instant> = None;
    while !shutdown.load(Ordering::Relaxed) {
        match read_all() {
            Ok(toasts) => {
                health.set("toasts", Level::Ok, "");
                let now = Utc::now();
                let mut current = HashSet::with_capacity(toasts.len());
                for t in &toasts {
                    let key = t.key();
                    current.insert(key.clone());
                    if !seen.insert(key) {
                        continue;
                    }
                    let Some(source) = classify(t, &cfg.apps) else { continue };
                    if now - t.created > max_age {
                        continue;
                    }
                    if tx.send(to_new_item(t, source)).is_err() {
                        return; // app shutting down
                    }
                }
                // Only remember what's still in the notification center.
                seen.retain(|k| current.contains(k));
            }
            Err(e) => {
                health.set("toasts", Level::Warn, "cannot read notifications");
                if last_error_log.is_none_or(|t| t.elapsed() > Duration::from_secs(600)) {
                    warn!("cannot read notifications: {e:#}");
                    last_error_log = Some(Instant::now());
                }
            }
        }
        let until = Instant::now() + Duration::from_secs(cfg.poll_seconds);
        while Instant::now() < until && !shutdown.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(app: &str, aumid: &str, texts: &[&str]) -> ToastInfo {
        ToastInfo {
            id: 42,
            app_name: app.into(),
            aumid: aumid.into(),
            created: Utc::now(),
            texts: texts.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn classifies_outlook_and_teams_variants() {
        let apps = vec!["Outlook".to_string(), "Teams".to_string()];
        let cases = [
            ("Outlook", "Microsoft.Office.OUTLOOK.EXE.15", Some(Source::OutlookToast)),
            ("Outlook (new)", "Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows", Some(Source::OutlookToast)),
            ("Microsoft Teams", "MSTeams_8wekyb3d8bbwe!MSTeams", Some(Source::TeamsToast)),
            ("Mozilla Firefox", "FirefoxToast-308046B0AF4A39CB", None),
        ];
        for (app, aumid, want) in cases {
            assert_eq!(classify(&toast(app, aumid, &[]), &apps), want, "{app}");
        }
    }

    #[test]
    fn maps_toast_lines_to_fields() {
        let o = to_new_item(
            &toast("Outlook", "x", &["Prof. Smith", "Exam moved", "Room B12", "at 10:00"]),
            Source::OutlookToast,
        );
        assert_eq!((o.sender.as_str(), o.title.as_str()), ("Prof. Smith", "Exam moved"));
        assert_eq!(o.body, "Room B12\nat 10:00");
        let t = to_new_item(&toast("Teams", "x", &["Bob", "are you coming?"]), Source::TeamsToast);
        assert_eq!((t.sender.as_str(), t.title.as_str(), t.body.as_str()), ("Bob", "", "are you coming?"));
        assert!(o.source_id.starts_with("x|42|"));
    }

    #[test]
    fn winrt_ticks_convert() {
        // 2024-01-01T00:00:00Z
        let t = from_winrt_ticks(133_485_408_000_000_000);
        assert_eq!(t.to_rfc3339(), "2024-01-01T00:00:00+00:00");
    }

    #[test]
    fn real_notification_center_is_readable() {
        // Runs against this machine: proves the unpackaged API path works.
        init_winrt();
        let status = UserNotificationListener::Current().and_then(|l| l.GetAccessStatus());
        if status.ok() == Some(UserNotificationListenerAccessStatus::Allowed) {
            let toasts = read_all().expect("GetNotificationsAsync works without package identity");
            for t in toasts {
                assert!(!t.aumid.is_empty());
            }
        }
    }
}
