//! Microsoft Graph source (optional): Outlook mail through a delta query and
//! Teams chats, using your own Entra app registration.
//!
//! - Delegated, read-only scopes only: `User.Read Mail.Read Chat.Read` (+
//!   `offline_access` for the refresh token). Lantern never sends, replies,
//!   moves, marks read or deletes anything: it only issues GET requests to
//!   Graph.
//! - Sign-in is the device code flow (`lantern graph-login`). The refresh
//!   token lives in Windows Credential Manager; access tokens only in memory.
//! - A consent or app-configuration error disables Graph with an explanation
//!   in the log and the tray; the toast source keeps running.

use crate::config::GraphConfig;
use crate::health::{HealthBoard, Level};
use crate::secrets::{self, Secret};
use crate::store::{NewItem, Source, Store};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

const LOGIN: &str = "https://login.microsoftonline.com";
const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const MAIL_DELTA_KEY: &str = "graph.mail.delta";
const CHAT_MARKS_KEY: &str = "graph.chat.watermarks";

pub fn scopes(cfg: &GraphConfig) -> String {
    let mut s = vec!["offline_access", "User.Read"];
    if cfg.mail {
        s.push("Mail.Read");
    }
    if cfg.teams {
        s.push("Chat.Read");
    }
    s.join(" ")
}

/// Why we can't get a token.
#[derive(Debug)]
pub enum AuthError {
    /// Your tenant or the app registration doesn't allow this: Graph is
    /// turned off until you change something.
    Consent(String),
    /// Signed out, expired or revoked: run `lantern graph-login` again.
    NeedsLogin(String),
    /// Network or server trouble: try again later.
    Transient(anyhow::Error),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Consent(m) | AuthError::NeedsLogin(m) => f.write_str(m),
            AuthError::Transient(e) => write!(f, "{e:#}"),
        }
    }
}

/// Map an OAuth error response to what the user has to do.
pub fn classify_oauth_error(v: &Value) -> AuthError {
    let error = v.get("error").and_then(Value::as_str).unwrap_or("");
    let codes: Vec<u64> = v
        .get("error_codes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let has = |c: u64| codes.contains(&c);
    let first_line = v
        .get("error_description")
        .and_then(Value::as_str)
        .and_then(|d| d.lines().next())
        .unwrap_or(error)
        .to_string();
    if has(65001) || has(65004) || has(90094) || has(90095) {
        AuthError::Consent(format!(
            "Microsoft Graph needs consent your account can't give ({first_line}). Your organization may \
             require an administrator to approve the app's read-only permissions. Ask IT, or set \
             sources.graph.enabled = false; Outlook/Teams notifications keep working without Graph."
        ))
    } else if has(50105) || has(53003) || has(530003) {
        AuthError::Consent(format!(
            "Your organization blocks this app for your account (assignment or Conditional Access): {first_line}"
        ))
    } else if has(700016) || error == "unauthorized_client" {
        AuthError::Consent(format!(
            "The app registration was not found in this tenant: check sources.graph.client_id and tenant ({first_line})"
        ))
    } else if has(7000218) || error == "invalid_client" {
        AuthError::Consent(format!(
            "Turn on \"Allow public client flows\" in the app registration (Authentication page) ({first_line})"
        ))
    } else if error == "invalid_grant" || error == "interaction_required" || error == "expired_token" {
        AuthError::NeedsLogin(format!(
            "Microsoft sign-in expired or was revoked ({first_line}); run `lantern graph-login` again"
        ))
    } else {
        AuthError::Transient(anyhow!("token request failed: {first_line}"))
    }
}

/// Where the refresh token lives (Credential Manager; in-memory in tests).
pub trait TokenStore: Send + Sync {
    fn get(&self) -> Result<Option<String>>;
    fn set(&self, token: &str) -> Result<()>;
}

pub struct CredentialStore;

impl TokenStore for CredentialStore {
    fn get(&self) -> Result<Option<String>> {
        secrets::get(Secret::GraphRefresh)
    }
    fn set(&self, token: &str) -> Result<()> {
        secrets::set(Secret::GraphRefresh, token)
    }
}

#[derive(Debug)]
pub enum GraphError {
    Auth(AuthError),
    /// 429/503/504: wait this long (Retry-After, or our backoff).
    Throttled(Option<Duration>),
    /// 403 on an endpoint: the account can't use this feature.
    Forbidden(String),
    /// 410: the saved delta link expired.
    Gone,
    Other(anyhow::Error),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GraphError::Auth(e) => write!(f, "{e}"),
            GraphError::Throttled(_) => f.write_str("throttled by Microsoft Graph; try again later"),
            GraphError::Forbidden(m) => write!(f, "access denied: {m}"),
            GraphError::Gone => f.write_str("sync state expired"),
            GraphError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<AuthError> for GraphError {
    fn from(e: AuthError) -> Self {
        GraphError::Auth(e)
    }
}

pub struct GraphClient {
    http: reqwest::Client,
    login: String,
    graph: String,
    client_id: String,
    tenant: String,
    scopes: String,
    tokens: Box<dyn TokenStore>,
    access: Option<(String, Instant)>,
}

impl GraphClient {
    pub fn new(cfg: &GraphConfig, tokens: Box<dyn TokenStore>) -> Result<Self> {
        Self::with_endpoints(cfg, tokens, LOGIN, GRAPH)
    }

    fn with_endpoints(cfg: &GraphConfig, tokens: Box<dyn TokenStore>, login: &str, graph: &str) -> Result<Self> {
        Ok(Self {
            http: crate::http::client_builder()
                .timeout(Duration::from_secs(60))
                .build()
                .context("cannot build the Graph HTTP client")?,
            login: login.into(),
            graph: graph.into(),
            client_id: cfg.client_id.trim().into(),
            tenant: cfg.tenant.trim().into(),
            scopes: scopes(cfg),
            tokens,
            access: None,
        })
    }

    fn token_url(&self) -> String {
        format!("{}/{}/oauth2/v2.0/token", self.login, self.tenant)
    }

    /// Device code sign-in. `show` receives Microsoft's instructions (URL +
    /// code) for the user. Stores the refresh token.
    pub async fn device_login(&mut self, show: impl Fn(&str)) -> Result<()> {
        let v: Value = self
            .http
            .post(format!("{}/{}/oauth2/v2.0/devicecode", self.login, self.tenant))
            .form(&[("client_id", self.client_id.as_str()), ("scope", self.scopes.as_str())])
            .send()
            .await
            .context("cannot reach login.microsoftonline.com")?
            .json()
            .await?;
        if v.get("error").is_some() {
            bail!("{}", classify_oauth_error(&v));
        }
        let device_code = v["device_code"].as_str().ok_or_else(|| anyhow!("no device_code"))?.to_string();
        show(v["message"].as_str().unwrap_or("Open https://microsoft.com/devicelogin and enter the code."));
        let mut interval = v["interval"].as_u64().unwrap_or(5).max(1);
        let deadline = Instant::now() + Duration::from_secs(v["expires_in"].as_u64().unwrap_or(900));
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if Instant::now() > deadline {
                bail!("the sign-in code expired; run `lantern graph-login` again");
            }
            let resp = self
                .http
                .post(self.token_url())
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", self.client_id.as_str()),
                    ("device_code", device_code.as_str()),
                ])
                .send()
                .await?;
            let v: Value = resp.json().await?;
            match v.get("error").and_then(Value::as_str) {
                None => return self.accept_tokens(&v),
                Some("authorization_pending") => {}
                Some("slow_down") => interval += 5,
                Some("authorization_declined") => bail!("sign-in was declined"),
                Some(_) => bail!("{}", classify_oauth_error(&v)),
            }
        }
    }

    fn accept_tokens(&mut self, v: &Value) -> Result<()> {
        let access = v["access_token"].as_str().ok_or_else(|| anyhow!("no access token"))?;
        let ttl = v["expires_in"].as_u64().unwrap_or(3600);
        self.access = Some((access.to_string(), Instant::now() + Duration::from_secs(ttl.saturating_sub(300))));
        if let Some(rt) = v["refresh_token"].as_str() {
            self.tokens.set(rt).context("cannot save the refresh token in Credential Manager")?;
        }
        Ok(())
    }

    async fn access_token(&mut self) -> Result<String, AuthError> {
        if let Some((t, exp)) = &self.access {
            if Instant::now() < *exp {
                return Ok(t.clone());
            }
        }
        let refresh = match self.tokens.get() {
            Ok(Some(t)) => t,
            Ok(None) => return Err(AuthError::NeedsLogin("not signed in: run `lantern graph-login`".into())),
            Err(e) => return Err(AuthError::Transient(e)),
        };
        let resp = self
            .http
            .post(self.token_url())
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", self.client_id.as_str()),
                ("refresh_token", refresh.as_str()),
                ("scope", self.scopes.as_str()),
            ])
            .send()
            .await
            .map_err(|e| AuthError::Transient(e.into()))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if v.get("error").is_some() || !status.is_success() {
            return Err(classify_oauth_error(&v));
        }
        self.accept_tokens(&v).map_err(AuthError::Transient)?;
        Ok(self.access.as_ref().map(|(t, _)| t.clone()).unwrap_or_default())
    }

    /// GET a Graph URL (absolute, or a path under /v1.0).
    pub async fn get(&mut self, url: &str, prefer: &[&str]) -> Result<Value, GraphError> {
        let url = if url.starts_with("http") { url.to_string() } else { format!("{}{url}", self.graph) };
        // Only follow links that stay on Graph (nextLink/deltaLink come from the API).
        if !url.starts_with(&self.graph) {
            return Err(GraphError::Other(anyhow!("refusing a non-Graph URL")));
        }
        for attempt in 0..2 {
            let token = self.access_token().await?;
            let mut req = self.http.get(&url).bearer_auth(&token);
            if !prefer.is_empty() {
                req = req.header("Prefer", prefer.join(", "));
            }
            let resp = req.send().await.map_err(|e| GraphError::Other(e.into()))?;
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            let msg = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match status {
                s if s.is_success() => return Ok(body),
                StatusCode::UNAUTHORIZED if attempt == 0 => {
                    self.access = None; // expired early or revoked: refresh once
                }
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
                    return Err(GraphError::Throttled(retry_after));
                }
                StatusCode::FORBIDDEN => return Err(GraphError::Forbidden(msg)),
                StatusCode::GONE => return Err(GraphError::Gone),
                s => return Err(GraphError::Other(anyhow!("Graph returned {s}: {msg}"))),
            }
        }
        Err(GraphError::Auth(AuthError::NeedsLogin(
            "Graph keeps rejecting the token; run `lantern graph-login` again".into(),
        )))
    }
}

/// Plain text from Teams' HTML message bodies.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for t in chars.by_ref() {
                if t == '>' {
                    break;
                }
                tag.push(t);
            }
            let name: String = tag
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            if matches!(name.as_str(), "br" | "p" | "div" | "li" | "tr") {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    out.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|t| t.with_timezone(&Utc))
}

/// One message from a mail delta page; `None` for removals and skipped mail.
pub fn mail_item(m: &Value, skip_read: bool) -> Option<NewItem> {
    if m.get("@removed").is_some() {
        return None;
    }
    if skip_read && m.get("isRead").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let from = m.pointer("/from/emailAddress");
    let body = m
        .pointer("/body/content")
        .and_then(Value::as_str)
        .or_else(|| m.get("bodyPreview").and_then(Value::as_str))
        .unwrap_or("");
    let body = if m.pointer("/body/contentType").and_then(Value::as_str) == Some("html") {
        html_to_text(body)
    } else {
        body.to_string()
    };
    Some(NewItem {
        source: Source::GraphMail,
        source_id: m.get("id")?.as_str()?.to_string(),
        sender: from
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("(unknown sender)")
            .to_string(),
        sender_address: from.and_then(|f| f.get("address")).and_then(Value::as_str).map(str::to_string),
        title: m.get("subject").and_then(Value::as_str).unwrap_or("").to_string(),
        body,
        received_at: m.get("receivedDateTime").and_then(parse_time).unwrap_or_else(Utc::now),
    })
}

/// One chat message, if it's a real message from someone else.
pub fn chat_item(chat_id: &str, topic: &str, m: &Value, me: &str) -> Option<NewItem> {
    if m.get("messageType").and_then(Value::as_str) != Some("message") {
        return None;
    }
    if !m.get("deletedDateTime").is_none_or(Value::is_null) {
        return None;
    }
    let user = m.pointer("/from/user");
    if user.and_then(|u| u.get("id")).and_then(Value::as_str) == Some(me) {
        return None;
    }
    let sender = user
        .or_else(|| m.pointer("/from/application"))
        .and_then(|u| u.get("displayName"))
        .and_then(Value::as_str)
        .unwrap_or("(unknown)")
        .to_string();
    let content = m.pointer("/body/content").and_then(Value::as_str).unwrap_or("");
    let body = if m.pointer("/body/contentType").and_then(Value::as_str) == Some("html") {
        html_to_text(content)
    } else {
        content.to_string()
    };
    Some(NewItem {
        source: Source::GraphChat,
        source_id: format!("{chat_id}|{}", m.get("id")?.as_str()?),
        sender,
        sender_address: None,
        title: topic.to_string(),
        body,
        received_at: m.get("createdDateTime").and_then(parse_time)?,
    })
}

fn iso(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub struct GraphSource {
    pub cfg: GraphConfig,
    pub client: GraphClient,
    pub store: Arc<Store>,
    pub tx: mpsc::UnboundedSender<NewItem>,
    pub health: Arc<HealthBoard>,
}

impl GraphSource {
    async fn poll_mail(&mut self) -> Result<usize, GraphError> {
        let saved = self.store.kv_get(MAIL_DELTA_KEY).map_err(GraphError::Other)?;
        let mut url = match saved.filter(|u| !u.is_empty()) {
            Some(u) => u,
            None => {
                let since = Utc::now() - chrono::Duration::hours(self.cfg.initial_lookback_hours as i64);
                let body = if self.cfg.fetch_full_body { ",body" } else { "" };
                format!(
                    "/me/mailFolders('Inbox')/messages/delta?$select=id,subject,from,receivedDateTime,isRead,bodyPreview{body}\
                     &$filter=receivedDateTime+ge+{}",
                    iso(since)
                )
            }
        };
        let prefer = ["outlook.body-content-type=\"text\"", "odata.maxpagesize=50"];
        let mut n = 0;
        loop {
            let page = match self.client.get(&url, &prefer).await {
                Err(GraphError::Gone) => {
                    // Sync state expired: start a fresh delta round.
                    warn!("Graph mail delta link expired; starting a new sync");
                    self.store.kv_set(MAIL_DELTA_KEY, "").map_err(GraphError::Other)?;
                    return Ok(n);
                }
                r => r?,
            };
            for m in page.get("value").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
                if let Some(item) = mail_item(m, self.cfg.skip_read) {
                    n += 1;
                    let _ = self.tx.send(item);
                }
            }
            if let Some(next) = page.get("@odata.nextLink").and_then(Value::as_str) {
                url = next.to_string();
            } else if let Some(delta) = page.get("@odata.deltaLink").and_then(Value::as_str) {
                self.store.kv_set(MAIL_DELTA_KEY, delta).map_err(GraphError::Other)?;
                return Ok(n);
            } else {
                return Err(GraphError::Other(anyhow!("Graph delta page without next or delta link")));
            }
        }
    }

    async fn poll_chats(&mut self, me: &str) -> Result<usize, GraphError> {
        let mut marks: BTreeMap<String, String> = self
            .store
            .kv_get(CHAT_MARKS_KEY)
            .map_err(GraphError::Other)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let default_mark = Utc::now() - chrono::Duration::hours(self.cfg.initial_lookback_hours as i64);
        let chats = self
            .client
            .get("/me/chats?$expand=lastMessagePreview&$orderby=lastMessagePreview/createdDateTime+desc&$top=50", &[])
            .await?;
        let mut n = 0;
        for c in chats.get("value").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            let Some(id) = c.get("id").and_then(Value::as_str) else { continue };
            let Some(last) = c.pointer("/lastMessagePreview/createdDateTime").and_then(parse_time) else {
                continue;
            };
            let mark = marks
                .get(id)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map_or(default_mark, |t| t.with_timezone(&Utc));
            if last <= mark {
                continue;
            }
            let topic = c.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
            let msgs = self
                .client
                .get(&format!("/me/chats/{id}/messages?$top=20&$orderby=createdDateTime+desc"), &[])
                .await?;
            for m in msgs.get("value").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
                let Some(created) = m.get("createdDateTime").and_then(parse_time) else { continue };
                if created <= mark {
                    continue;
                }
                if let Some(item) = chat_item(id, &topic, m, me) {
                    n += 1;
                    let _ = self.tx.send(item);
                }
            }
            marks.insert(id.to_string(), last.to_rfc3339());
        }
        self.store
            .kv_set(CHAT_MARKS_KEY, &serde_json::to_string(&marks).unwrap_or_default())
            .map_err(GraphError::Other)?;
        Ok(n)
    }

    pub async fn run(mut self) {
        let poll = Duration::from_secs(self.cfg.poll_seconds);
        let max_backoff = Duration::from_secs(self.cfg.max_backoff_seconds);
        let mut backoff = poll;
        let mut teams = self.cfg.teams;
        let mut me: Option<String> = None;
        info!(mail = self.cfg.mail, teams, poll_seconds = poll.as_secs(), "Graph source started");
        loop {
            let round: Result<(usize, usize), GraphError> = async {
                if me.is_none() {
                    let v = self.client.get("/me?$select=id", &[]).await?;
                    me = v.get("id").and_then(Value::as_str).map(str::to_string);
                }
                let mail = if self.cfg.mail { self.poll_mail().await? } else { 0 };
                let chats = match (teams, me.clone()) {
                    (true, Some(me)) => match self.poll_chats(&me).await {
                        Err(GraphError::Forbidden(m)) => {
                            warn!("Teams chats unavailable for this account ({m}); continuing with mail only");
                            teams = false;
                            0
                        }
                        r => r?,
                    },
                    _ => 0,
                };
                Ok((mail, chats))
            }
            .await;
            let wait = match round {
                Ok((mail, chats)) => {
                    if mail + chats > 0 {
                        debug!(mail, chats, "Graph: new items");
                    }
                    self.health.set("graph", Level::Ok, "");
                    backoff = poll;
                    poll
                }
                Err(GraphError::Auth(AuthError::Consent(m))) => {
                    error!("Microsoft Graph disabled: {m}");
                    self.health.set("graph", Level::Error, "disabled: consent/app setup (see log)");
                    return;
                }
                Err(GraphError::Auth(AuthError::NeedsLogin(m))) => {
                    error!("Microsoft Graph disabled: {m}");
                    self.health.set("graph", Level::Error, "sign in again: lantern graph-login");
                    return;
                }
                Err(GraphError::Forbidden(m)) => {
                    error!("Microsoft Graph disabled: access denied ({m}). Check the app's Mail.Read permission.");
                    self.health.set("graph", Level::Error, "disabled: access denied (see log)");
                    return;
                }
                Err(GraphError::Throttled(after)) => {
                    backoff = (backoff * 2).min(max_backoff);
                    let wait = after.unwrap_or(backoff);
                    warn!(secs = wait.as_secs(), "Graph is throttling; waiting");
                    self.health.set("graph", Level::Warn, "throttled by Microsoft");
                    wait
                }
                Err(e) => {
                    backoff = (backoff * 2).min(max_backoff);
                    let msg = match e {
                        GraphError::Auth(AuthError::Transient(e)) | GraphError::Other(e) => format!("{e:#}"),
                        _ => "unexpected".into(),
                    };
                    warn!(retry_secs = backoff.as_secs(), "Graph poll failed: {msg}");
                    self.health.set("graph", Level::Warn, "poll failed, retrying (see log)");
                    backoff
                }
            };
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock;
    use serde_json::json;
    use std::sync::Mutex;

    struct MemTokens(Mutex<Option<String>>);
    impl TokenStore for MemTokens {
        fn get(&self) -> Result<Option<String>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set(&self, t: &str) -> Result<()> {
            *self.0.lock().unwrap() = Some(t.into());
            Ok(())
        }
    }

    fn cfg() -> GraphConfig {
        GraphConfig {
            enabled: true,
            client_id: "00000000-0000-0000-0000-000000000001".into(),
            ..GraphConfig::default()
        }
    }

    #[test]
    fn scopes_are_read_only() {
        assert_eq!(scopes(&cfg()), "offline_access User.Read Mail.Read Chat.Read");
        let mail_only = GraphConfig { teams: false, ..cfg() };
        assert_eq!(scopes(&mail_only), "offline_access User.Read Mail.Read");
    }

    #[test]
    fn oauth_errors_are_classified() {
        let e = |code: u64, err: &str| {
            classify_oauth_error(&json!({"error": err, "error_codes": [code], "error_description": format!("AADSTS{code}: x\nTrace ID")}))
        };
        assert!(matches!(e(65001, "invalid_grant"), AuthError::Consent(_)));
        assert!(matches!(e(90094, "invalid_grant"), AuthError::Consent(_)));
        assert!(matches!(e(53003, "invalid_grant"), AuthError::Consent(_)));
        assert!(matches!(e(7000218, "invalid_client"), AuthError::Consent(_)));
        assert!(matches!(e(700082, "invalid_grant"), AuthError::NeedsLogin(_)));
        assert!(matches!(e(1, "temporarily_unavailable"), AuthError::Transient(_)));
        let AuthError::Consent(m) = e(65001, "invalid_grant") else { unreachable!() };
        assert!(m.contains("AADSTS65001: x") && !m.contains("Trace ID"));
    }

    #[test]
    fn html_becomes_text() {
        assert_eq!(
            html_to_text("<p>Hi <at id=\"0\">Bob</at>,</p><div>see&nbsp;you &amp; bye&lt;3</div><br>"),
            "Hi Bob,\nsee you & bye<3"
        );
    }

    #[test]
    fn mail_items_parse_and_skip() {
        let m = json!({"id":"AAA","subject":"Exam","isRead":false,"receivedDateTime":"2026-12-08T09:00:00Z",
            "from":{"emailAddress":{"name":"Prof","address":"prof@uni.example"}},
            "body":{"contentType":"text","content":"Room B12"}});
        let it = mail_item(&m, true).unwrap();
        assert_eq!((it.source_id.as_str(), it.sender.as_str(), it.body.as_str()), ("AAA", "Prof", "Room B12"));
        assert_eq!(it.sender_address.as_deref(), Some("prof@uni.example"));
        let read = json!({"id":"B","isRead":true});
        assert!(mail_item(&read, true).is_none());
        assert!(mail_item(&read, false).is_some());
        assert!(mail_item(&json!({"id":"C","@removed":{"reason":"deleted"}}), false).is_none());
    }

    #[test]
    fn chat_items_skip_own_system_and_deleted() {
        let msg = |from: &str, kind: &str| {
            json!({"id":"m1","messageType":kind,"createdDateTime":"2026-12-08T09:00:00Z","deletedDateTime":null,
                   "from":{"user":{"id":from,"displayName":"Bob"}},"body":{"contentType":"html","content":"<p>lunch?</p>"}})
        };
        let it = chat_item("c1", "Team", &msg("bob", "message"), "me").unwrap();
        assert_eq!((it.source_id.as_str(), it.body.as_str(), it.title.as_str()), ("c1|m1", "lunch?", "Team"));
        assert!(chat_item("c1", "", &msg("me", "message"), "me").is_none());
        assert!(chat_item("c1", "", &msg("bob", "systemEventMessage"), "me").is_none());
        let mut del = msg("bob", "message");
        del["deletedDateTime"] = json!("2026-12-08T10:00:00Z");
        assert!(chat_item("c1", "", &del, "me").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_rotates_token_follows_delta_pages_and_saves_link() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let graph_base = Arc::new(Mutex::new(String::new()));
        let (c, g) = (calls.clone(), graph_base.clone());
        let server = mock::start(move |method, path, body| {
            c.lock().unwrap().push(format!("{method} {path}"));
            let graph = g.lock().unwrap().clone();
            if path.ends_with("/oauth2/v2.0/token") {
                assert!(body.contains("grant_type=refresh_token") && body.contains("refresh_token=old"));
                assert!(body.contains("Mail.Read") && !body.contains(".Send") && !body.contains("ReadWrite"));
                return mock::reply(200, r#"{"access_token":"AT","refresh_token":"new","expires_in":3600}"#);
            }
            assert_eq!(method, "GET", "Graph is only ever read");
            if path.contains("/messages/delta?$select") {
                assert!(path.contains("$filter=receivedDateTime+ge+"), "{path}");
                return mock::reply(200, &json!({
                    "value": [{"id":"1","subject":"One","isRead":false,"receivedDateTime":"2026-12-08T09:00:00Z",
                               "from":{"emailAddress":{"name":"A","address":"a@x"}},"body":{"contentType":"text","content":"x"}}],
                    "@odata.nextLink": format!("{graph}/page2")
                }).to_string());
            }
            if path.ends_with("/page2") {
                return mock::reply(200, &json!({
                    "value": [{"id":"2","subject":"Two","isRead":true}],
                    "@odata.deltaLink": format!("{graph}/delta-token")
                }).to_string());
            }
            if path.ends_with("/delta-token") {
                return mock::reply(429, "{}");
            }
            mock::reply(404, "{}")
        })
        .await;
        let base = format!("http://127.0.0.1:{}", server.port);
        let graph = format!("{base}/v1.0");
        *graph_base.lock().unwrap() = graph.clone();
        let tokens = MemTokens(Mutex::new(Some("old".into())));
        let client = GraphClient::with_endpoints(&cfg(), Box::new(tokens), &base, &graph).unwrap();
        let store = Arc::new(Store::open_in_memory().unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut src = GraphSource {
            cfg: cfg(),
            client,
            store: store.clone(),
            tx,
            health: Arc::new(HealthBoard::default()),
        };
        assert_eq!(src.poll_mail().await.unwrap(), 1, "unread mail only (skip_read)");
        assert_eq!(rx.try_recv().unwrap().title, "One");
        assert_eq!(store.kv_get(MAIL_DELTA_KEY).unwrap().unwrap(), format!("{graph}/delta-token"));
        assert_eq!(src.client.tokens.get().unwrap().as_deref(), Some("new"), "rotated refresh token saved");

        // The next poll uses the saved delta link; 429 means "wait".
        assert!(matches!(src.poll_mail().await, Err(GraphError::Throttled(_))));
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.iter().filter(|c| c.contains("/token")).count(), 1, "access token reused");
    }

    #[tokio::test]
    async fn links_off_graph_are_refused() {
        let tokens = MemTokens(Mutex::new(Some("t".into())));
        let mut client =
            GraphClient::with_endpoints(&cfg(), Box::new(tokens), "http://127.0.0.1:9", "http://127.0.0.1:9/v1.0").unwrap();
        client.access = Some(("AT".into(), Instant::now() + Duration::from_secs(60)));
        assert!(matches!(client.get("https://evil.example/steal", &[]).await, Err(GraphError::Other(_))));
    }
}
