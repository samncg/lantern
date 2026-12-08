//! Discord DMs over the REST API only (no gateway connection).
//!
//! Every message is sent with `allowed_mentions: {parse: []}` (nothing can
//! ping) and `SUPPRESS_EMBEDS` (no link previews of untrusted URLs).

use super::{split_message, DISCORD_LIMIT};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::{debug, warn};

const API: &str = "https://discord.com/api/v10";
/// MessageFlags::SUPPRESS_EMBEDS
const SUPPRESS_EMBEDS: u64 = 1 << 2;

/// A message in the DM channel (from you or from the bot).
#[derive(Debug, Clone)]
pub struct DmMessage {
    pub id: u64,
    pub author_id: String,
    pub content: String,
}

/// Messages from `GET /channels/{id}/messages`, oldest first.
fn parse_messages(v: &Value) -> Vec<DmMessage> {
    let mut out: Vec<DmMessage> = v
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            Some(DmMessage {
                id: m.get("id")?.as_str()?.parse().ok()?,
                author_id: m.pointer("/author/id")?.as_str()?.to_string(),
                content: m.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect();
    out.sort_by_key(|m| m.id);
    out
}

pub struct Discord {
    http: reqwest::Client,
    token: String,
    user_id: String,
    api: String,
    dm_channel: OnceCell<String>,
}

impl Discord {
    pub fn new(token: String, user_id: String) -> Result<Self> {
        Self::with_api(token, user_id, API.to_string())
    }

    pub(super) fn with_api(token: String, user_id: String, api: String) -> Result<Self> {
        let http = crate::http::client_builder()
            // Discord asks bots to identify themselves this way.
            .user_agent(concat!("DiscordBot (lantern, ", env!("CARGO_PKG_VERSION"), ")"))
            .timeout(Duration::from_secs(20))
            .build()
            .context("cannot build the Discord HTTP client")?;
        Ok(Self {
            http,
            token,
            user_id,
            api,
            dm_channel: OnceCell::new(),
        })
    }

    async fn request(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}{}", self.api, path);
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", format!("Bot {}", self.token));
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if attempt < 4 => {
                    warn!("Discord request failed ({e}); retrying");
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                    continue;
                }
                Err(e) => return Err(e).context("cannot reach Discord"),
            };
            let status = resp.status();
            let header_retry = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<f64>().ok());
            let text = resp.text().await.unwrap_or_default();
            let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < 6 {
                let secs = json
                    .get("retry_after")
                    .and_then(Value::as_f64)
                    .or(header_retry)
                    .unwrap_or(1.0)
                    .clamp(0.05, 60.0);
                debug!(secs, "Discord rate limit; waiting");
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                continue;
            }
            if status.is_server_error() && attempt < 4 {
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                continue;
            }
            if status.is_success() {
                return Ok(json);
            }
            let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match (status, code) {
                (StatusCode::UNAUTHORIZED, _) => bail!(
                    "Discord rejected the bot token (401). Store a fresh one with `lantern set-secret discord-token`."
                ),
                (_, 40001) => bail!(
                    "Discord says the bot is not authorized for this (40001). Check that the token in                      Credential Manager belongs to this bot and that you share a server with it."
                ),
                (_, 50007) => bail!(
                    "Discord won't let the bot DM you (50007). Make sure you share a server with the bot \
                     and that \"Direct Messages\" from server members are allowed for that server."
                ),
                _ => bail!("Discord API error {status} (code {code}): {msg}"),
            }
        }
    }

    pub async fn dm_channel_id(&self) -> Result<String> {
        self.dm_channel
            .get_or_try_init(|| async {
                let v = self
                    .request(
                        Method::POST,
                        "/users/@me/channels",
                        Some(&json!({ "recipient_id": self.user_id })),
                    )
                    .await
                    .context("cannot open a DM channel with you")?;
                v.get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("Discord returned no DM channel id"))
            })
            .await
            .cloned()
    }

    /// Your Discord user id (the only account whose commands are obeyed).
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// DM messages newer than `after`, oldest first. With `None`, only the
    /// newest message (to start from "now").
    pub async fn messages_after(&self, after: Option<u64>) -> Result<Vec<DmMessage>> {
        let channel = self.dm_channel_id().await?;
        let path = match after {
            Some(a) => format!("/channels/{channel}/messages?limit=50&after={a}"),
            None => format!("/channels/{channel}/messages?limit=1"),
        };
        Ok(parse_messages(&self.request(Method::GET, &path, None).await?))
    }

    /// Send one message (≤ 2000 chars). Returns the message id.
    pub async fn send(&self, content: &str) -> Result<String> {
        let channel = self.dm_channel_id().await?;
        let body = json!({
            "content": content,
            "allowed_mentions": { "parse": [] },
            "flags": SUPPRESS_EMBEDS,
        });
        let v = self
            .request(Method::POST, &format!("/channels/{channel}/messages"), Some(&body))
            .await?;
        Ok(v.get("id").and_then(Value::as_str).unwrap_or("").to_string())
    }

    /// Send a long text as several messages, split at line boundaries.
    pub async fn send_long(&self, text: &str) -> Result<usize> {
        let parts = split_message(text, DISCORD_LIMIT);
        for p in &parts {
            self.send(p).await?;
        }
        Ok(parts.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn sends_with_mentions_disabled_and_embeds_suppressed() {
        let bodies = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let b = bodies.clone();
        let server = mock::start(move |m, path, body| {
            b.lock().unwrap().push((format!("{m} {path}"), body.to_string()));
            if path == "/users/@me/channels" {
                mock::reply(200, r#"{"id":"999"}"#)
            } else {
                mock::reply(200, r#"{"id":"1"}"#)
            }
        })
        .await;
        let d = Discord::with_api(
            "t0ken".into(),
            "123456789012345678".into(),
            format!("http://127.0.0.1:{}", server.port),
        )
        .unwrap();
        let text = (0..200).map(|i| format!("line {i} {}", "x".repeat(20))).collect::<Vec<_>>().join("\n");
        let n = d.send_long(&text).await.unwrap();
        assert!(n >= 3);

        let seen = bodies.lock().unwrap().clone();
        assert_eq!(seen[0].0, "POST /users/@me/channels", "DM channel opened once");
        assert_eq!(seen.iter().filter(|(p, _)| p.contains("/users/@me")).count(), 1);
        for (path, body) in &seen[1..] {
            assert_eq!(path, "POST /channels/999/messages");
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["allowed_mentions"]["parse"], json!([]));
            assert_eq!(v["flags"], json!(4));
            assert!(v["content"].as_str().unwrap().chars().count() <= 2000);
        }
    }

    #[tokio::test]
    async fn rate_limit_is_retried() {
        let n = Arc::new(Mutex::new(0));
        let c = n.clone();
        let server = mock::start(move |_m, path, _b| {
            if path == "/users/@me/channels" {
                return mock::reply(200, r#"{"id":"5"}"#);
            }
            let mut k = c.lock().unwrap();
            *k += 1;
            if *k == 1 {
                mock::reply(429, r#"{"message":"You are being rate limited.","retry_after":0.05,"global":false}"#)
            } else {
                mock::reply(200, r#"{"id":"77"}"#)
            }
        })
        .await;
        let d = Discord::with_api("t".into(), "1".into(), format!("http://127.0.0.1:{}", server.port)).unwrap();
        assert_eq!(d.send("hi").await.unwrap(), "77");
        assert_eq!(*n.lock().unwrap(), 2);
    }

    #[test]
    fn messages_parse_and_sort_oldest_first() {
        let v: Value = serde_json::from_str(
            r#"[{"id":"300","author":{"id":"42"},"content":"flush"},
                {"id":"200","author":{"id":"7"},"content":"hi"},
                {"id":"bad","author":{"id":"7"}}]"#,
        )
        .unwrap();
        let m = parse_messages(&v);
        assert_eq!(m.iter().map(|m| m.id).collect::<Vec<_>>(), vec![200, 300]);
        assert_eq!((m[1].author_id.as_str(), m[1].content.as_str()), ("42", "flush"));
    }

    #[tokio::test]
    async fn dm_refusal_explains_the_fix() {
        let server = mock::start(|_m, path, _b| {
            if path == "/users/@me/channels" {
                mock::reply(200, r#"{"id":"5"}"#)
            } else {
                mock::reply(403, r#"{"message":"Cannot send messages to this user","code":50007}"#)
            }
        })
        .await;
        let d = Discord::with_api("t".into(), "1".into(), format!("http://127.0.0.1:{}", server.port)).unwrap();
        let err = d.send("hi").await.unwrap_err().to_string();
        assert!(err.contains("share a server"), "{err}");
    }
}
