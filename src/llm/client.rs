//! HTTP client for llama-server's OpenAI-compatible API (loopback only).

use crate::config::LlmConfig;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// `GET /health` answered 200: model loaded.
    Ready,
    /// 503: still loading the model.
    Loading,
    /// Not listening yet, or another error.
    Down,
}

/// Why a chat request produced no answer.
#[derive(Debug)]
pub enum ChatError {
    /// llama-server is gone (killed because you came back, or crashed): the
    /// batch goes back to the queue and nothing counts against the item.
    Unavailable(anyhow::Error),
    /// This request failed (timeout, HTTP error, no content): counts as one
    /// failed try for the item.
    Failed(anyhow::Error),
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatError::Unavailable(e) => write!(f, "llama-server unavailable: {e:#}"),
            ChatError::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

pub struct LlmClient {
    http: reqwest::Client,
    base: String,
    temperature: f32,
    max_tokens: u32,
    /// `llm.extra_body`, merged into every chat request.
    extra: Map<String, Value>,
}

impl LlmClient {
    pub fn new(cfg: &LlmConfig) -> Result<Self> {
        let http = crate::http::client_builder()
            // Never route loopback traffic through a system proxy.
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(cfg.request_timeout_secs))
            .build()
            .context("cannot build the llama-server HTTP client")?;
        let extra = match serde_json::to_value(&cfg.extra_body)? {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        Ok(Self {
            http,
            base: cfg.base_url(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            extra,
        })
    }

    /// The request body: no tools, no streaming, output constrained to
    /// `schema` by llama-server's grammar sampler.
    pub fn chat_body(&self, system: &str, user: &str, schema_name: &str, schema: &Value) -> Value {
        let mut body = Map::new();
        // extra_body first, so it can never replace the fields below
        // (config validation also rejects those keys).
        body.extend(self.extra.clone());
        body.insert(
            "messages".into(),
            json!([
                { "role": "system", "content": system },
                { "role": "user", "content": user },
            ]),
        );
        body.insert("stream".into(), json!(false));
        body.insert("temperature".into(), json!(self.temperature));
        body.insert("max_tokens".into(), json!(self.max_tokens));
        body.insert(
            "response_format".into(),
            json!({
                "type": "json_schema",
                "json_schema": { "name": schema_name, "strict": true, "schema": schema },
            }),
        );
        Value::Object(body)
    }

    /// One chat completion; returns the assistant message text.
    pub async fn chat_json(
        &self,
        system: &str,
        user: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<String, ChatError> {
        let v = self.post_chat(&self.chat_body(system, user, schema_name, schema)).await?;
        v.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .filter(|c| !c.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| ChatError::Failed(anyhow!("llama-server returned no message content")))
    }

    /// The agent's request: a conversation plus tool definitions. The tools
    /// only describe what Lantern itself may run; the model can only ask.
    /// `require_tool`: the model must call a tool on this step (it otherwise
    /// tends to answer "nothing found" without looking).
    pub fn agent_body(
        &self,
        messages: &[Value],
        tools: &[Value],
        max_tokens: u32,
        require_tool: bool,
    ) -> Value {
        let mut body = Map::new();
        body.extend(self.extra.clone());
        body.insert("messages".into(), Value::Array(messages.to_vec()));
        body.insert("stream".into(), json!(false));
        body.insert("temperature".into(), json!(self.temperature));
        body.insert("max_tokens".into(), json!(max_tokens));
        // Small models loop on chat history ("Would you like me to…" ×20);
        // llama-server's DRY sampler penalises repeated sequences. Set by
        // llm.extra_body if you want other values.
        for (k, v) in [
            ("dry_multiplier", json!(0.8)),
            ("dry_allowed_length", json!(3)),
        ] {
            body.entry(k).or_insert(v);
        }
        if !tools.is_empty() {
            body.insert("tools".into(), Value::Array(tools.to_vec()));
            body.insert(
                "tool_choice".into(),
                json!(if require_tool { "required" } else { "auto" }),
            );
        }
        Value::Object(body)
    }

    /// One agent step; returns the assistant message (content and/or
    /// `tool_calls`).
    pub async fn chat_agent(
        &self,
        messages: &[Value],
        tools: &[Value],
        max_tokens: u32,
        require_tool: bool,
    ) -> Result<Value, ChatError> {
        let v = self
            .post_chat(&self.agent_body(messages, tools, max_tokens, require_tool))
            .await?;
        v.pointer("/choices/0/message")
            .cloned()
            .filter(Value::is_object)
            .ok_or_else(|| ChatError::Failed(anyhow!("llama-server returned no message")))
    }

    async fn post_chat(&self, body: &Value) -> Result<Value, ChatError> {
        let resp = self
            .http
            .post(format!("{}/v1/chat/completions", self.base))
            .json(body)
            .send()
            .await
            .map_err(classify)?;
        let status = resp.status();
        let text = resp.text().await.map_err(classify)?;
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Err(ChatError::Unavailable(anyhow!("model is loading or unloading (503)")));
        }
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            // llama-server's error messages describe the request, not its content.
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("no error message");
            return Err(ChatError::Failed(anyhow!(
                "llama-server returned {status}: {}",
                crate::notify::truncate_chars(msg, 200)
            )));
        }
        Ok(v)
    }

    pub async fn health(&self) -> Health {
        let res = self
            .http
            .get(format!("{}/health", self.base))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => Health::Ready,
            Ok(r) if r.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => Health::Loading,
            _ => Health::Down,
        }
    }
}

fn classify(e: reqwest::Error) -> ChatError {
    // Connect errors first: on Windows a refused loopback connection can take
    // ~2 s and surface as a connect *timeout*. Only a timeout on a request the
    // server accepted counts against the item.
    if e.is_connect() {
        ChatError::Unavailable(anyhow::Error::new(e))
    } else if e.is_timeout() {
        ChatError::Failed(anyhow!("request timed out (llm.request_timeout_secs)"))
    } else {
        ChatError::Unavailable(anyhow::Error::new(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn health_maps_status_codes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let server = mock::start(move |_m, path, _b| {
            assert_eq!(path, "/health");
            match c.fetch_add(1, Ordering::SeqCst) {
                0 => mock::reply(503, r#"{"error":{"code":503,"message":"Loading model"}}"#),
                _ => mock::reply(200, r#"{"status":"ok"}"#),
            }
        })
        .await;
        let client = LlmClient::new(&server.llm_config()).unwrap();
        assert_eq!(client.health().await, Health::Loading);
        assert_eq!(client.health().await, Health::Ready);

        let down = LlmClient::new(&LlmConfig {
            port: 1,
            ..LlmConfig::default()
        })
        .unwrap();
        assert_eq!(down.health().await, Health::Down);
    }

    #[test]
    fn chat_body_merges_extra_body_without_overriding() {
        let cfg = LlmConfig {
            extra_body: toml::from_str("top_k = 20\n[chat_template_kwargs]\nenable_thinking = false\n")
                .unwrap(),
            ..LlmConfig::default()
        };
        let c = LlmClient::new(&cfg).unwrap();
        let b = c.chat_body("sys", "usr", "triage", &json!({"type": "object"}));
        assert_eq!(b["chat_template_kwargs"]["enable_thinking"], json!(false));
        assert_eq!(b["top_k"], json!(20));
        assert_eq!(b["stream"], json!(false));
        assert_eq!(b["response_format"]["type"], "json_schema");
        assert_eq!(b["response_format"]["json_schema"]["schema"]["type"], "object");
        assert_eq!(b["messages"][0]["role"], "system");
        assert!(b.get("tools").is_none());
    }

    #[tokio::test]
    async fn chat_errors_are_classified() {
        let server = mock::start(|_m, _p, body| {
            if body.contains("bad") {
                mock::reply(400, r#"{"error":{"code":400,"message":"invalid schema"}}"#)
            } else if body.contains("empty") {
                mock::reply(200, r#"{"choices":[{"message":{"content":""}}]}"#)
            } else {
                mock::reply(200, r#"{"choices":[{"message":{"role":"assistant","content":"{\"a\":1}"}}]}"#)
            }
        })
        .await;
        let c = LlmClient::new(&server.llm_config()).unwrap();
        let s = json!({});
        assert_eq!(c.chat_json("s", "ok", "t", &s).await.unwrap(), r#"{"a":1}"#);
        assert!(matches!(c.chat_json("s", "bad", "t", &s).await, Err(ChatError::Failed(_))));
        assert!(matches!(c.chat_json("s", "empty", "t", &s).await, Err(ChatError::Failed(_))));
        let down = LlmClient::new(&LlmConfig { port: 1, ..LlmConfig::default() }).unwrap();
        assert!(matches!(down.chat_json("s", "u", "t", &s).await, Err(ChatError::Unavailable(_))));
    }
}
