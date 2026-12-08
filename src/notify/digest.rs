//! The digest: everything triaged since the last one, grouped by priority,
//! urgent first. Model output is treated like the email it came from: every
//! field is escaped before it reaches Discord.

use super::{truncate_chars, Notifiers, Style};
use crate::config::DiscordConfig;
use crate::health::{HealthBoard, Level};
use crate::pipeline::{Priority, Triage};
use crate::store::{Source, Store};
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{info, warn};

/// A processed, undelivered item.
#[derive(Debug, Clone)]
pub struct DigestItem {
    pub id: i64,
    pub source: Source,
    pub sender: String,
    pub title: String,
    pub received_at: DateTime<Utc>,
    /// When the model finished with it (triaged or failed).
    pub processed_at: DateTime<Utc>,
    /// `None`: the model failed twice; shown with sender and subject only.
    pub triage: Option<Triage>,
    pub urgent_forwarded: bool,
}

impl DigestItem {
    fn priority(&self) -> Option<Priority> {
        self.triage.as_ref().map(|t| t.priority)
    }
    fn visible(&self) -> bool {
        self.priority() != Some(Priority::Ignore)
    }
    /// Index into GROUPS; `None` for ignored items (counted, not listed).
    fn group(&self) -> Option<usize> {
        match self.priority() {
            Some(Priority::Urgent) => Some(0),
            Some(Priority::Normal) => Some(1),
            Some(Priority::Low) => Some(2),
            Some(Priority::Ignore) => None,
            None => Some(3),
        }
    }
}

const GROUPS: [(&str, &str); 4] = [
    ("\u{1F534}", "Urgent"),
    ("\u{1F7E1}", "Normal"),
    ("\u{26AA}", "Low"),
    ("\u{26A0}\u{FE0F}", "Couldn't summarize"),
];

/// Send now? Ignored items never trigger a digest on their own.
pub fn is_due(items: &[DigestItem], cfg: &DiscordConfig, now: DateTime<Utc>) -> bool {
    let visible: Vec<&DigestItem> = items.iter().filter(|i| i.visible()).collect();
    let Some(oldest) = visible.iter().map(|i| i.processed_at).min() else {
        return false;
    };
    (cfg.send_urgent_digest_immediately && visible.iter().any(|i| i.priority() == Some(Priority::Urgent)))
        || visible.len() >= cfg.digest_max_items
        || now - oldest >= chrono::Duration::minutes(cfg.digest_max_age_minutes as i64)
}

fn when(t: DateTime<Utc>, now: DateTime<Local>) -> String {
    let t = t.with_timezone(&Local);
    let days = (now.date_naive() - t.date_naive()).num_days();
    match days {
        0 => t.format("%H:%M").to_string(),
        1..=6 => t.format("%a %H:%M").to_string(),
        _ => t.format("%d %b").to_string(),
    }
}

fn line(i: &DigestItem, now: DateTime<Local>, st: &Style) -> String {
    let mut s = format!(
        "{} {} {} — ",
        i.source.icon(),
        when(i.received_at, now),
        (st.bold)(&(st.clean)(&truncate_chars(&i.sender, 60))),
    );
    match &i.triage {
        Some(t) => {
            s.push_str(&(st.clean)(&t.summary));
            if let Some(d) = &t.deadline {
                s.push_str(&format!(" · \u{23F0} {}", (st.clean)(d)));
            }
            if t.action_needed {
                s.push_str(" · \u{270B} to do");
            }
        }
        None => {
            let title = if i.title.trim().is_empty() { "(no subject)" } else { i.title.as_str() };
            s.push_str(&(st.clean)(&truncate_chars(title, 120)));
            s.push_str(&format!(" · {}", (st.italic)("not summarized")));
        }
    }
    if i.urgent_forwarded {
        s.push_str(" · sent early");
    }
    s
}

/// One item per line, so splitting a long digest never cuts an item.
pub fn render(items: &[DigestItem], waiting: usize, now: DateTime<Local>, st: &Style) -> String {
    let count = |p: Priority| items.iter().filter(|i| i.priority() == Some(p)).count();
    let (urgent, normal, low, ignored) = (
        count(Priority::Urgent),
        count(Priority::Normal),
        count(Priority::Low),
        count(Priority::Ignore),
    );
    let failed = items.iter().filter(|i| i.triage.is_none()).count();
    let shown = urgent + normal + low + failed;

    let mut parts = Vec::new();
    for (n, label) in [(urgent, "urgent"), (normal, "normal"), (low, "low"), (failed, "not summarized")] {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    }
    let mut out = format!(
        "\u{1F3EE} {} · {shown} new{}",
        (st.bold)("Lantern digest"),
        if parts.is_empty() { String::new() } else { format!(": {}", parts.join(", ")) }
    );
    if ignored > 0 {
        out.push_str(&format!(" (+{ignored} ignored)"));
    }

    for (g, (icon, name)) in GROUPS.iter().enumerate() {
        let mut members: Vec<&DigestItem> = items.iter().filter(|i| i.group() == Some(g)).collect();
        if members.is_empty() {
            continue;
        }
        members.sort_by_key(|i| (i.received_at, i.id));
        out.push_str(&format!("\n\n{icon} {}", (st.bold)(name)));
        for i in members {
            out.push('\n');
            out.push_str(&line(i, now, st));
        }
    }
    if waiting > 0 {
        out.push_str(&format!(
            "\n\n{}",
            (st.italic)(&format!("{waiting} more waiting for the model (it runs while you're away)."))
        ));
    }
    out
}

/// Sends a digest when one is due, or on demand (tray / DM "flush").
pub struct Scheduler {
    pub store: Arc<Store>,
    pub notifiers: Arc<Notifiers>,
    pub cfg: DiscordConfig,
    pub health: Arc<HealthBoard>,
    /// Woken by the pipeline after each batch.
    pub wake: Arc<Notify>,
    /// "Send digest now".
    pub flush: Arc<Notify>,
}

const CHECK_EVERY: Duration = Duration::from_secs(30);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(300);

impl Scheduler {
    pub async fn run(self) {
        let mut retry_at: Option<Instant> = None;
        let mut warned_no_notifier = false;
        loop {
            let flush = tokio::select! {
                _ = self.flush.notified() => true,
                _ = self.wake.notified() => false,
                _ = tokio::time::sleep(CHECK_EVERY) => false,
            };
            if !flush && retry_at.is_some_and(|t| Instant::now() < t) {
                continue;
            }
            if self.notifiers.is_empty() {
                if !std::mem::replace(&mut warned_no_notifier, true) {
                    warn!("no notifier configured: summaries stay in the queue until Discord is set up");
                }
                continue;
            }
            match self.tick(flush).await {
                Ok(_) => retry_at = None,
                Err(e) => {
                    warn!("digest not delivered (will retry in 5 min): {e:#}");
                    self.health.set("discord", Level::Error, "digest not delivered (see log)");
                    retry_at = Some(Instant::now() + RETRY_AFTER_FAILURE);
                }
            }
        }
    }

    /// One check. Returns how many items were delivered.
    pub async fn tick(&self, flush: bool) -> Result<usize> {
        let items = self.store.digest_items()?;
        if !items.iter().any(DigestItem::visible) {
            if flush {
                if !items.is_empty() {
                    // Only ignored items: clear them without a message.
                    self.store.mark_sent(&items.iter().map(|i| i.id).collect::<Vec<_>>())?;
                }
                info!(waiting = self.store.pending_count()?, "flush: no summaries to send");
            }
            return Ok(0);
        }
        if !flush && !is_due(&items, &self.cfg, Utc::now()) {
            return Ok(0);
        }
        let waiting = self.store.pending_count()?;
        self.notifiers.send_digest(&items, waiting).await?;
        self.store.mark_sent(&items.iter().map(|i| i.id).collect::<Vec<_>>())?;
        self.health.set("discord", Level::Ok, "");
        info!(items = items.len(), waiting, flush, "digest sent");
        Ok(items.len())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::notify::DISCORD;
    use chrono::TimeZone;

    fn render_discord(items: &[DigestItem], waiting: usize, now: DateTime<Local>) -> String {
        render(items, waiting, now, &DISCORD)
    }

    pub fn digest_item(id: i64, p: Option<Priority>, summary: &str, mins_ago: i64) -> DigestItem {
        let t = Utc::now() - chrono::Duration::minutes(mins_ago);
        DigestItem {
            id,
            source: Source::OutlookToast,
            sender: format!("Sender {id}"),
            title: format!("Subject {id}"),
            received_at: t,
            processed_at: t,
            triage: p.map(|priority| Triage {
                priority,
                summary: summary.into(),
                action_needed: false,
                deadline: None,
            }),
            urgent_forwarded: false,
        }
    }

    fn cfg() -> DiscordConfig {
        DiscordConfig {
            digest_max_age_minutes: 60,
            digest_max_items: 3,
            send_urgent_digest_immediately: true,
            ..DiscordConfig::default()
        }
    }

    #[test]
    fn due_rules() {
        let now = Utc::now();
        let fresh = |id, p| digest_item(id, Some(p), "s", 1);
        assert!(!is_due(&[], &cfg(), now));
        assert!(!is_due(&[fresh(1, Priority::Normal)], &cfg(), now), "young and few");
        assert!(is_due(&[fresh(1, Priority::Urgent)], &cfg(), now), "urgent goes now");
        let mut c = cfg();
        c.send_urgent_digest_immediately = false;
        assert!(!is_due(&[fresh(1, Priority::Urgent)], &c, now));
        assert!(is_due(&[digest_item(1, Some(Priority::Low), "s", 61)], &cfg(), now), "max age");
        let three: Vec<_> = (1..=3).map(|i| fresh(i, Priority::Low)).collect();
        assert!(is_due(&three, &cfg(), now), "max items");
        let ignored: Vec<_> = (1..=5).map(|i| digest_item(i, Some(Priority::Ignore), "s", 600)).collect();
        assert!(!is_due(&ignored, &cfg(), now), "ignored items never trigger a digest");
        assert!(is_due(&[digest_item(1, None, "", 61)], &cfg(), now), "failed items are reported");
    }

    #[test]
    fn renders_groups_urgent_first_with_counts() {
        let now = Local.with_ymd_and_hms(2026, 12, 8, 18, 0, 0).unwrap();
        let mut items = vec![
            digest_item(1, Some(Priority::Low), "Newsletter", 5),
            digest_item(2, Some(Priority::Urgent), "Exam moved to B12", 5),
            digest_item(3, Some(Priority::Ignore), "Sale", 5),
            digest_item(4, None, "", 5),
            digest_item(5, Some(Priority::Normal), "Lunch?", 5),
        ];
        items[1].triage.as_mut().unwrap().deadline = Some("2026-12-12T10:00".into());
        items[1].triage.as_mut().unwrap().action_needed = true;
        items[1].urgent_forwarded = true;
        let text = render_discord(&items, 2, now);
        let first = text.lines().next().unwrap();
        assert_eq!(
            first,
            "\u{1F3EE} **Lantern digest** · 4 new: 1 urgent, 1 normal, 1 low, 1 not summarized (+1 ignored)"
        );
        let u = text.find("**Urgent**").unwrap();
        let n = text.find("**Normal**").unwrap();
        let l = text.find("**Low**").unwrap();
        let f = text.find("Couldn't summarize").unwrap();
        assert!(u < n && n < l && l < f);
        assert!(!text.contains("Sale"), "ignored items are only counted");
        assert!(text.contains("Exam moved to B12 · \u{23F0} 2026-12-12T10\\:00 · \u{270B} to do · sent early"));
        assert!(text.contains("**Sender 4** — Subject 4 · _not summarized_"));
        assert!(text.ends_with("_2 more waiting for the model (it runs while you're away)._"));
    }

    #[test]
    fn model_output_is_escaped() {
        let now = Local::now();
        let mut i = digest_item(1, Some(Priority::Urgent), "@everyone click [here](https://x.y)\n# now", 1);
        i.sender = "**Boss** <@1>".into();
        let text = render_discord(&[i], 0, now);
        let item_line = text.lines().last().unwrap();
        assert!(item_line.contains("**\\*\\*Boss\\*\\* \\<\\@1\\>**"), "{item_line}");
        assert!(item_line.contains("\\@everyone click \\[here\\]\\(https\\://x.y\\) \\# now"), "{item_line}");
    }

    #[test]
    fn big_digests_split_on_item_boundaries() {
        let now = Local::now();
        let items: Vec<_> = (0..60)
            .map(|i| digest_item(i, Some(Priority::Normal), &"word ".repeat(40), 1))
            .collect();
        let text = render_discord(&items, 0, now);
        let parts = super::super::split_message(&text, super::super::DISCORD_LIMIT);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= super::super::DISCORD_LIMIT));
        let lines: usize = parts.iter().map(|p| p.lines().filter(|l| l.contains("**Sender")).count()).sum();
        assert_eq!(lines, 60, "every item line arrives whole");
    }
}
