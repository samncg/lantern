//! Outbound notifications. Everything taken from an email or chat, and
//! everything the model wrote about it, is untrusted: it is made inert for
//! each channel (escaped for Discord markdown, de-formatted for WhatsApp).

pub mod commands;
pub mod digest;
pub mod discord;
#[cfg(feature = "whatsapp")]
pub mod whatsapp;

use crate::config::NotifyConfig;
use crate::health::{HealthBoard, Level};
use crate::secrets::{self, Secret};
use crate::store::NewItem;
use anyhow::{bail, Result};
use tracing::warn;

/// Discord's message length limit.
pub const DISCORD_LIMIT: usize = 2000;

/// How a channel formats text. `clean` makes untrusted text inert there.
pub struct Style {
    pub bold: fn(&str) -> String,
    pub italic: fn(&str) -> String,
    pub clean: fn(&str) -> String,
}

fn md_bold(s: &str) -> String {
    format!("**{s}**")
}

fn md_italic(s: &str) -> String {
    format!("_{s}_")
}

pub const DISCORD: Style = Style {
    bold: md_bold,
    italic: md_italic,
    clean: escape_markdown,
};

/// Every configured outbound channel.
pub struct Notifiers {
    discord: Option<discord::Discord>,
    #[cfg(feature = "whatsapp")]
    whatsapp: Option<whatsapp::WhatsApp>,
}

fn discord_from_config(cfg: &NotifyConfig, health: &HealthBoard) -> Option<discord::Discord> {
    let d = &cfg.discord;
    if d.user_id.is_empty() {
        health.set("discord", Level::Warn, "notify.discord.user_id not set");
        return None;
    }
    match secrets::get(Secret::Discord) {
        Ok(Some(token)) => match discord::Discord::new(token, d.user_id.clone()) {
            Ok(c) => {
                health.set("discord", Level::Ok, "");
                Some(c)
            }
            Err(e) => {
                warn!("Discord disabled: {e:#}");
                health.set("discord", Level::Error, "cannot set up the HTTP client");
                None
            }
        },
        Ok(None) => {
            health.set("discord", Level::Error, "no bot token (lantern set-secret discord-token)");
            None
        }
        Err(e) => {
            warn!("cannot read the Discord token: {e:#}");
            health.set("discord", Level::Error, "cannot read the bot token");
            None
        }
    }
}

#[cfg(feature = "whatsapp")]
fn whatsapp_from_config(cfg: &NotifyConfig, health: &HealthBoard) -> Option<whatsapp::WhatsApp> {
    if !cfg.whatsapp.enabled {
        return None;
    }
    match secrets::get(Secret::WhatsApp) {
        Ok(Some(token)) => match whatsapp::WhatsApp::new(&cfg.whatsapp, token) {
            Ok(w) => {
                health.set("whatsapp", Level::Ok, "");
                Some(w)
            }
            Err(e) => {
                warn!("WhatsApp disabled: {e:#}");
                health.set("whatsapp", Level::Error, "cannot set up the HTTP client");
                None
            }
        },
        Ok(None) => {
            health.set("whatsapp", Level::Error, "no token (lantern set-secret whatsapp-token)");
            None
        }
        Err(e) => {
            warn!("cannot read the WhatsApp token: {e:#}");
            health.set("whatsapp", Level::Error, "cannot read the token");
            None
        }
    }
}

impl Notifiers {
    /// Build from config + Credential Manager. Missing pieces disable that
    /// channel and show up in the tray's health line.
    pub fn from_config(cfg: &NotifyConfig, health: &HealthBoard) -> Self {
        Self {
            discord: discord_from_config(cfg, health),
            #[cfg(feature = "whatsapp")]
            whatsapp: whatsapp_from_config(cfg, health),
        }
    }

    #[cfg(test)]
    pub fn for_test(discord_api: &str) -> Self {
        Self {
            discord: Some(discord::Discord::with_api("t".into(), "1".into(), discord_api.into()).unwrap()),
            #[cfg(feature = "whatsapp")]
            whatsapp: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        #[cfg(feature = "whatsapp")]
        if self.whatsapp.is_some() {
            return false;
        }
        self.discord.is_none()
    }

    pub fn discord(&self) -> Option<&discord::Discord> {
        self.discord.as_ref()
    }

    /// Render per channel and send everywhere. Succeeds if at least one
    /// channel delivered (the others' errors are logged), so a broken
    /// secondary channel can't cause repeats on the working one.
    async fn fan_out(&self, render: impl Fn(&Style) -> String) -> Result<()> {
        let mut delivered = 0;
        let mut errors: Vec<String> = Vec::new();
        if let Some(d) = &self.discord {
            match d.send_long(&render(&DISCORD)).await {
                Ok(_) => delivered += 1,
                Err(e) => errors.push(format!("Discord: {e:#}")),
            }
        }
        #[cfg(feature = "whatsapp")]
        if let Some(w) = &self.whatsapp {
            match w.send(&render(&whatsapp::WHATSAPP)).await {
                Ok(()) => delivered += 1,
                Err(e) => errors.push(format!("WhatsApp: {e:#}")),
            }
        }
        if delivered == 0 {
            if errors.is_empty() {
                bail!("no notifier configured");
            }
            bail!("{}", errors.join("; "));
        }
        for e in errors {
            warn!("{e}");
        }
        Ok(())
    }

    pub async fn send_digest(&self, items: &[digest::DigestItem], waiting: usize) -> Result<()> {
        let now = chrono::Local::now();
        self.fan_out(|st| digest::render(items, waiting, now, st)).await
    }

    /// Forward an urgent match right away, without the model.
    pub async fn send_urgent(&self, item: &NewItem, rule: &str, preview_chars: usize) -> Result<()> {
        self.fan_out(|st| urgent_text(item, rule, preview_chars, st)).await
    }
}

/// Cut to at most `max` characters, marking the cut with "…".
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// The urgent fallback message: a raw preview, every untrusted field made
/// inert (truncated first, then cleaned, so a cut can't split an escape).
pub fn urgent_text(item: &NewItem, rule: &str, preview_chars: usize, st: &Style) -> String {
    let inert = |s: &str, max: usize| (st.clean)(&truncate_chars(s, max));
    let when = item.received_at.with_timezone(&chrono::Local).format("%H:%M");
    let mut out = format!(
        "\u{1F6A8} {} · {} {} · {when} · matched {}\n{} {}",
        (st.bold)("Urgent"),
        item.source.icon(),
        item.source.label(),
        inert(rule, 120),
        (st.bold)("From:"),
        inert(&item.sender, 120),
    );
    if let Some(addr) = item.sender_address.as_deref().filter(|a| !a.is_empty()) {
        out.push_str(&format!(" ({})", inert(addr, 120)));
    }
    if !item.title.trim().is_empty() {
        out.push_str(&format!("\n{} {}", (st.bold)("Subject:"), inert(&item.title, 200)));
    }
    let preview = inert(&item.body, preview_chars);
    if !preview.is_empty() {
        out.push_str(&format!("\n> {preview}"));
    }
    out
}

/// Make untrusted text inert inside a Discord message: one line, no control
/// characters, markdown/mention syntax escaped.
pub fn escape_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut last_space = false;
    for c in s.chars() {
        if c.is_whitespace() || c.is_control() {
            if !last_space && !out.is_empty() {
                out.push(' ');
            }
            last_space = true;
            continue;
        }
        last_space = false;
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '<' | '>' | '#' | '[' | ']' | '(' | ')' | '@' | ':'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Split into messages of at most `limit` characters, preferring line breaks.
/// Never ends a chunk on an unpaired escape backslash.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for line in text.lines() {
        let line_len = line.chars().count();
        let needed = if cur.is_empty() { line_len } else { cur_len + 1 + line_len };
        if needed <= limit {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(line);
            cur_len = needed;
            continue;
        }
        if !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        if line_len <= limit {
            cur.push_str(line);
            cur_len = line_len;
        } else {
            // One overlong line: hard split on character boundaries.
            let chars: Vec<char> = line.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let mut end = (i + limit).min(chars.len());
                if end < chars.len() {
                    let slashes = chars[i..end].iter().rev().take_while(|c| **c == '\\').count();
                    if slashes % 2 == 1 {
                        end -= 1;
                    }
                }
                let piece: String = chars[i..end].iter().collect();
                if end == chars.len() {
                    cur_len = piece.chars().count();
                    cur = piece;
                } else {
                    parts.push(piece);
                }
                i = end;
            }
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_mentions_and_markdown() {
        assert_eq!(escape_markdown("@everyone"), "\\@everyone");
        assert_eq!(escape_markdown("<@123456>"), "\\<\\@123456\\>");
        assert_eq!(escape_markdown("**bold** _it_ ~~s~~"), "\\*\\*bold\\*\\* \\_it\\_ \\~\\~s\\~\\~");
        assert_eq!(escape_markdown("||spoiler||"), "\\|\\|spoiler\\|\\|");
        assert_eq!(escape_markdown("[click](https://x.y)"), "\\[click\\]\\(https\\://x.y\\)");
        assert_eq!(escape_markdown("`code`"), "\\`code\\`");
        assert_eq!(escape_markdown("a\\b"), "a\\\\b");
    }

    #[test]
    fn collapses_lines_and_control_chars() {
        assert_eq!(escape_markdown("  line1\r\n# line2\t\u{7}x  "), "line1 \\# line2 x");
        assert_eq!(escape_markdown("> quote"), "\\> quote");
    }

    #[test]
    fn split_respects_limit_and_keeps_all_text() {
        let lines: Vec<String> = (0..300).map(|i| format!("line {i} with some text")).collect();
        let text = lines.join("\n");
        let parts = split_message(&text, DISCORD_LIMIT);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= DISCORD_LIMIT));
        assert_eq!(parts.join("\n"), text);
    }

    #[test]
    fn split_hard_cuts_an_overlong_line_safely() {
        let long = "ab\\*".repeat(1000); // 4000 chars, escapes everywhere
        let parts = split_message(&long, 2000);
        assert!(parts.iter().all(|p| p.chars().count() <= 2000));
        for p in &parts[..parts.len() - 1] {
            let slashes = p.chars().rev().take_while(|c| *c == '\\').count();
            assert_eq!(slashes % 2, 0, "chunk ends inside an escape");
        }
        assert_eq!(parts.concat(), long);
    }

    #[test]
    fn urgent_preview_is_escaped_and_truncated() {
        let mut it = crate::store::tests::new_item("x", 0);
        it.sender = "Eve <@123> **boss**".into();
        it.sender_address = Some("eve@evil.example".into());
        it.title = "[Click](https://evil.example) ||now||".into();
        it.body = format!("@everyone\n# header\n{}", "y".repeat(1000));
        let msg = urgent_text(&it, "keyword \"now\"", 100, &DISCORD);
        assert!(msg.contains("**From:** Eve \\<\\@123\\> \\*\\*boss\\*\\* (eve\\@evil.example)"), "{msg}");
        assert!(msg.contains("**Subject:** \\[Click\\]\\(https\\://evil.example\\) \\|\\|now\\|\\|"), "{msg}");
        let quote = msg.lines().last().unwrap();
        assert!(quote.starts_with("> \\@everyone \\# header yyy"), "one quoted line: {quote}");
        assert!(quote.ends_with('…'));
        assert!(msg.lines().count() == 4, "untrusted newlines can't add lines: {msg}");
        assert!(msg.chars().count() < DISCORD_LIMIT);
    }

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate_chars("héllo", 5), "héllo");
        assert_eq!(truncate_chars("héllo wörld", 6), "héllo…");
    }

    #[test]
    fn short_text_is_one_part() {
        assert_eq!(split_message("hi\nthere", 2000), vec!["hi\nthere".to_string()]);
        assert!(split_message("", 2000).is_empty());
    }
}
