//! WhatsApp through Meta's official WhatsApp Business Cloud API only
//! (`POST graph.facebook.com/<version>/<phone-number-id>/messages`).
//!
//! Meta delivers free-form text only inside the 24-hour customer-service
//! window: within 24 h of the last message *you* sent to the business number.
//! Outside it, only pre-approved templates are delivered (error 131047). If
//! `template_name` is set, Lantern then sends that template with one
//! parameter (the digest's headline) so you know to open Discord or reply.

use super::{split_message, Style};
use crate::config::WhatsAppConfig;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::warn;

/// Cloud API text message limit.
pub const LIMIT: usize = 4096;
const API: &str = "https://graph.facebook.com";

fn wa_bold(s: &str) -> String {
    format!("*{s}*")
}

fn wa_italic(s: &str) -> String {
    format!("_{s}_")
}

/// One line, no WhatsApp formatting characters, links not clickable.
pub fn clean(s: &str) -> String {
    let one_line = s
        .chars()
        .map(|c| if c.is_whitespace() || c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(c, '*' | '~' | '`'))
        .collect::<String>();
    one_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("://", "[:]//")
        .replace("www.", "www[.]")
}

pub const WHATSAPP: Style = Style {
    bold: wa_bold,
    italic: wa_italic,
    clean,
};

pub struct WhatsApp {
    http: reqwest::Client,
    token: String,
    url: String,
    to: String,
    template_name: String,
    template_language: String,
}

impl WhatsApp {
    pub fn new(cfg: &WhatsAppConfig, token: String) -> Result<Self> {
        Self::with_api(cfg, token, API)
    }

    fn with_api(cfg: &WhatsAppConfig, token: String, api: &str) -> Result<Self> {
        Ok(Self {
            http: crate::http::client_builder()
                .timeout(Duration::from_secs(30))
                .build()
                .context("cannot build the WhatsApp HTTP client")?,
            token,
            url: format!("{api}/{}/{}/messages", cfg.api_version, cfg.phone_number_id),
            to: cfg.to.clone(),
            template_name: cfg.template_name.clone(),
            template_language: cfg.template_language.clone(),
        })
    }

    /// Returns Meta's error code on failure.
    async fn post(&self, body: &Value) -> Result<(), (i64, String)> {
        let resp = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| (0, format!("cannot reach the WhatsApp Cloud API: {e}")))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(());
        }
        let code = v.pointer("/error/code").and_then(Value::as_i64).unwrap_or(0);
        let msg = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("").to_string();
        Err((code, format!("WhatsApp API error {status} (code {code}): {msg}")))
    }

    fn text_body(&self, text: &str) -> Value {
        json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": self.to,
            "type": "text",
            "text": { "preview_url": false, "body": text },
        })
    }

    fn template_body(&self, headline: &str) -> Value {
        json!({
            "messaging_product": "whatsapp",
            "to": self.to,
            "type": "template",
            "template": {
                "name": self.template_name,
                "language": { "code": self.template_language },
                "components": [{
                    "type": "body",
                    "parameters": [{ "type": "text", "text": headline }],
                }],
            },
        })
    }

    /// Send `text` (split at 4096 chars); fall back to the template outside
    /// the 24-hour window.
    pub async fn send(&self, text: &str) -> Result<()> {
        for part in split_message(text, LIMIT) {
            match self.post(&self.text_body(&part)).await {
                Ok(()) => {}
                Err((131047, _)) if !self.template_name.is_empty() => {
                    // Template parameters must be one line, no tabs.
                    let headline = clean(text.lines().next().unwrap_or("Lantern"));
                    let headline = super::truncate_chars(&headline, 900);
                    return self
                        .post(&self.template_body(&headline))
                        .await
                        .map_err(|(_, m)| anyhow::anyhow!(m))
                        .context("WhatsApp template fallback failed");
                }
                Err((131047, m)) => bail!(
                    "{m}. More than 24 hours since you last messaged the business number: send it any \
                     message, or set notify.whatsapp.template_name to an approved template"
                ),
                Err((190, m)) => {
                    bail!("{m}. The access token expired: store a new one with `lantern set-secret whatsapp-token`")
                }
                Err((131030, m)) => {
                    bail!("{m}. Add your number to the test number's allowed recipients in Meta for Developers")
                }
                Err((_, m)) => {
                    warn!("WhatsApp send failed");
                    bail!(m)
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock;
    use std::sync::{Arc, Mutex};

    fn cfg() -> WhatsAppConfig {
        WhatsAppConfig {
            enabled: true,
            phone_number_id: "123".into(),
            to: "447700900123".into(),
            template_name: "lantern_digest".into(),
            ..WhatsAppConfig::default()
        }
    }

    #[test]
    fn clean_makes_text_inert() {
        assert_eq!(clean("*bold* ~x~ `code`\nhttps://evil.example www.x.y"), "bold x code https[:]//evil.example www[.]x.y");
    }

    #[tokio::test]
    async fn falls_back_to_template_outside_the_window() {
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let b = bodies.clone();
        let server = mock::start(move |_m, path, body| {
            assert_eq!(path, "/v23.0/123/messages");
            let v: Value = serde_json::from_str(body).unwrap();
            let is_text = v["type"] == "text";
            b.lock().unwrap().push(v);
            if is_text {
                mock::reply(400, r#"{"error":{"message":"Re-engagement message","code":131047}}"#)
            } else {
                mock::reply(200, r#"{"messages":[{"id":"wamid.1"}]}"#)
            }
        })
        .await;
        let wa = WhatsApp::with_api(&cfg(), "tok".into(), &format!("http://127.0.0.1:{}", server.port)).unwrap();
        wa.send("🏮 *Lantern digest* · 2 new: 1 urgent\n\nmore").await.unwrap();
        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["text"]["preview_url"], json!(false));
        assert_eq!(sent[1]["template"]["name"], "lantern_digest");
        let param = sent[1]["template"]["components"][0]["parameters"][0]["text"].as_str().unwrap();
        assert_eq!(param, "🏮 Lantern digest · 2 new: 1 urgent");
    }
}
