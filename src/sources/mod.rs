//! Collectors and the single ingest point: dedupe into SQLite, wake the
//! model manager, and forward urgent matches immediately (no LLM needed).

pub mod graph;
pub mod toast;

use crate::config::UrgentConfig;
use crate::notify::Notifiers;
use crate::store::{NewItem, RuleKind, Store};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, info, warn};

/// `urgent.senders` / `urgent.keywords` from the config.
pub struct UrgentRules {
    senders: Vec<String>,
    keywords: Vec<String>,
}

impl UrgentRules {
    pub fn new(cfg: &UrgentConfig) -> Self {
        let norm = |v: &[String]| v.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
        Self {
            senders: norm(&cfg.senders),
            keywords: norm(&cfg.keywords),
        }
    }

    /// These rules plus the ones added through the chat agent.
    pub fn with_added(&self, added: &[(RuleKind, String)]) -> Self {
        let pick = |kind: RuleKind| added.iter().filter(move |(k, _)| *k == kind).map(|(_, v)| v.to_lowercase());
        let mut senders = self.senders.clone();
        senders.extend(pick(RuleKind::UrgentSender));
        let mut keywords = self.keywords.clone();
        keywords.extend(pick(RuleKind::UrgentKeyword));
        Self { senders, keywords }
    }

    /// The rule that matched, if any.
    pub fn matches(&self, item: &NewItem) -> Option<String> {
        let sender = item.sender.to_lowercase();
        let address = item.sender_address.as_deref().unwrap_or("").to_lowercase();
        if let Some(s) = self
            .senders
            .iter()
            .find(|s| sender.contains(s.as_str()) || address.contains(s.as_str()))
        {
            return Some(format!("sender \"{s}\""));
        }
        let text = format!("{}\n{}", item.title, item.body).to_lowercase();
        self.keywords
            .iter()
            .find(|k| contains_word(&text, k))
            .map(|k| format!("keyword \"{k}\""))
    }
}

/// The mute rule (added through the agent) that matches the sender.
pub fn muted_by(item: &NewItem, added: &[(RuleKind, String)]) -> Option<String> {
    let sender = item.sender.to_lowercase();
    let address = item.sender_address.as_deref().unwrap_or("").to_lowercase();
    added
        .iter()
        .filter(|(k, v)| *k == RuleKind::MuteSender && !v.is_empty())
        .map(|(_, v)| v.to_lowercase())
        .find(|v| sender.contains(v.as_str()) || address.contains(v.as_str()))
}

/// Whole-word match; a trailing plural "s" also counts ("exam" ~ "exams").
fn contains_word(hay: &str, word: &str) -> bool {
    hay.match_indices(word).any(|(i, _)| {
        let before_ok = !hay[..i].chars().next_back().is_some_and(char::is_alphanumeric);
        let mut rest = hay[i + word.len()..].chars();
        let after_ok = match rest.next() {
            None => true,
            Some('s') => !rest.next().is_some_and(char::is_alphanumeric),
            Some(c) => !c.is_alphanumeric(),
        };
        before_ok && after_ok
    })
}

/// Receives everything the collectors find.
pub struct Ingestor {
    store: Arc<Store>,
    notifiers: Arc<Notifiers>,
    rules: UrgentRules,
    max_per_hour: usize,
    preview_chars: usize,
    work: Arc<Notify>,
    recent_forwards: VecDeque<Instant>,
}

impl Ingestor {
    pub fn new(
        store: Arc<Store>,
        notifiers: Arc<Notifiers>,
        cfg: &UrgentConfig,
        work: Arc<Notify>,
    ) -> Self {
        Self {
            store,
            notifiers,
            rules: UrgentRules::new(cfg),
            max_per_hour: cfg.max_per_hour,
            preview_chars: cfg.preview_chars,
            work,
            recent_forwards: VecDeque::new(),
        }
    }

    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<NewItem>) {
        while let Some(item) = rx.recv().await {
            self.handle(item).await;
        }
    }

    async fn handle(&mut self, item: NewItem) {
        let id = match self.store.insert(&item) {
            Ok(Some(id)) => id,
            Ok(None) => return, // already queued earlier
            Err(e) => {
                error!("cannot queue item: {e:#}");
                return;
            }
        };
        let added = self.store.rules().unwrap_or_else(|e| {
            warn!("cannot read chat-added rules: {e:#}");
            Vec::new()
        });
        if muted_by(&item, &added).is_some() {
            info!(id, source = item.source.as_str(), "item from a muted sender kept for search only");
            if let Err(e) = self.store.mark_muted(id) {
                warn!("{e:#}");
            }
            return;
        }
        info!(id, source = item.source.as_str(), "queued new item");
        debug!(id, title = %item.title, "queued item title");
        self.work.notify_one();

        let Some(rule) = self.rules.with_added(&added).matches(&item) else {
            return;
        };
        let now = Instant::now();
        while self
            .recent_forwards
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(3600))
        {
            self.recent_forwards.pop_front();
        }
        if self.recent_forwards.len() >= self.max_per_hour {
            warn!(id, "urgent match not forwarded: urgent.max_per_hour reached");
            return;
        }
        if self.notifiers.is_empty() {
            warn!(id, "urgent match not forwarded: no notifier configured");
            return;
        }
        match self.notifiers.send_urgent(&item, &rule, self.preview_chars).await {
            Ok(()) => {
                self.recent_forwards.push_back(now);
                info!(id, rule = %rule, "urgent item forwarded");
                if let Err(e) = self.store.mark_urgent_forwarded(id) {
                    warn!("{e:#}");
                }
            }
            Err(e) => warn!(id, "urgent forward failed: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::new_item;

    fn rules(senders: &[&str], keywords: &[&str]) -> UrgentRules {
        UrgentRules::new(&UrgentConfig {
            senders: senders.iter().map(|s| s.to_string()).collect(),
            keywords: keywords.iter().map(|s| s.to_string()).collect(),
            ..UrgentConfig::default()
        })
    }

    #[test]
    fn keywords_match_whole_words_and_plurals() {
        let r = rules(&[], &["exam", "deadline"]);
        let mut it = new_item("1", 0);
        it.title = "Exam room changed".into();
        assert_eq!(r.matches(&it).as_deref(), Some("keyword \"exam\""));
        it.title = "Two exams next week".into();
        assert!(r.matches(&it).is_some());
        it.title = "For example, nothing".into();
        it.body = "examine the deadlines".into();
        assert_eq!(r.matches(&it).as_deref(), Some("keyword \"deadline\""));
        it.body = "examination".into();
        assert!(r.matches(&it).is_none());
    }

    #[test]
    fn senders_match_name_or_address() {
        let r = rules(&["prof. smith", "registry@uni.example"], &[]);
        let mut it = new_item("1", 0);
        it.sender = "Prof. Smith".into();
        assert!(r.matches(&it).is_some());
        it.sender = "Student Registry".into();
        it.sender_address = Some("Registry@Uni.Example".into());
        assert!(r.matches(&it).is_some());
        it.sender_address = None;
        assert!(r.matches(&it).is_none());
    }

    #[tokio::test]
    async fn chat_added_rules_mute_and_escalate() {
        use crate::llm::mock;
        use std::sync::Mutex;
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let s2 = sent.clone();
        let server = mock::start(move |_m, path, body| {
            if path == "/users/@me/channels" {
                return mock::reply(200, r#"{"id":"9"}"#);
            }
            s2.lock().unwrap().push(body.to_string());
            mock::reply(200, r#"{"id":"1"}"#)
        })
        .await;
        let store = Arc::new(Store::open_in_memory().unwrap());
        store.add_rule(RuleKind::MuteSender, "promo@shop").unwrap();
        store.add_rule(RuleKind::UrgentKeyword, "quiz").unwrap();
        let notifiers = Arc::new(Notifiers::for_test(&format!("http://127.0.0.1:{}", server.port)));
        let mut ing = Ingestor::new(store.clone(), notifiers, &UrgentConfig::default(), Arc::new(Notify::new()));

        let mut spam = new_item("s", 0);
        spam.sender_address = Some("Promo@Shop.example".into());
        spam.title = "URGENT exam sale".into();
        ing.handle(spam).await;
        let mut quiz = new_item("q", 0);
        quiz.title = "Quiz moved to Friday".into();
        ing.handle(quiz).await;

        assert_eq!(sent.lock().unwrap().len(), 1, "muted sender never forwarded; quiz is");
        assert!(sent.lock().unwrap()[0].contains("quiz"));
        assert_eq!(store.pending_count().unwrap(), 1, "muted item is not triaged");
        let found = store.search(&crate::store::SearchQuery { words: vec!["sale".into()], limit: 5, ..Default::default() }).unwrap();
        assert_eq!(found.len(), 1, "but it is searchable");
        assert_eq!(found[0].item.status, crate::store::Status::Muted);
    }

    #[tokio::test]
    async fn urgent_items_are_forwarded_once_and_rate_limited() {
        use crate::llm::mock;
        use std::sync::Mutex;
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let s2 = sent.clone();
        let server = mock::start(move |_m, path, body| {
            if path == "/users/@me/channels" {
                return mock::reply(200, r#"{"id":"9"}"#);
            }
            s2.lock().unwrap().push(body.to_string());
            mock::reply(200, r#"{"id":"1"}"#)
        })
        .await;
        let store = Arc::new(Store::open_in_memory().unwrap());
        let notifiers = Arc::new(Notifiers::for_test(&format!("http://127.0.0.1:{}", server.port)));
        let cfg = UrgentConfig {
            max_per_hour: 2,
            ..UrgentConfig::default()
        };
        let mut ing = Ingestor::new(store.clone(), notifiers, &cfg, Arc::new(Notify::new()));

        let mut urgent = new_item("u1", 0);
        urgent.title = "URGENT: @everyone exam moved".into();
        ing.handle(urgent.clone()).await;
        ing.handle(urgent).await; // duplicate toast: not stored, not re-sent
        ing.handle(new_item("plain", 0)).await;
        for i in 2..5 {
            let mut u = new_item(&format!("u{i}"), 0);
            u.title = "deadline today".into();
            ing.handle(u).await;
        }
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "first match + one more, then max_per_hour");
        let v: serde_json::Value = serde_json::from_str(&sent[0]).unwrap();
        let content = v["content"].as_str().unwrap();
        assert!(content.contains("\\@everyone"), "{content}");
        assert_eq!(v["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(store.pending_count().unwrap(), 5);
    }
}
