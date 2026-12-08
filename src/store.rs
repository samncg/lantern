//! The SQLite queue (`%APPDATA%\Lantern\lantern.db`).
//!
//! Item lifecycle: `pending → processing → triaged | failed → sent`, or
//! `muted` straight away when the sender is muted (kept for search only).
//! `(source, source_id)` is unique, so a toast or message seen twice is
//! stored once. Items left in `processing` (gate closed mid-batch, or a
//! crash) are put back to `pending`.

use crate::notify::digest::DigestItem;
use crate::pipeline::{Priority, Triage};
use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Longest body kept in the database (the prompt uses less).
const MAX_STORED_BODY: usize = 8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    OutlookToast,
    TeamsToast,
    OtherToast,
    GraphMail,
    GraphChat,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::OutlookToast => "toast:outlook",
            Source::TeamsToast => "toast:teams",
            Source::OtherToast => "toast:other",
            Source::GraphMail => "graph:mail",
            Source::GraphChat => "graph:chat",
        }
    }

    pub fn parse(s: &str) -> Source {
        match s {
            "toast:outlook" => Source::OutlookToast,
            "toast:teams" => Source::TeamsToast,
            "graph:mail" => Source::GraphMail,
            "graph:chat" => Source::GraphChat,
            _ => Source::OtherToast,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Source::OutlookToast => "Outlook",
            Source::TeamsToast => "Teams",
            Source::OtherToast => "Notification",
            Source::GraphMail => "Mail",
            Source::GraphChat => "Teams chat",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Source::OutlookToast | Source::GraphMail => "\u{1F4E7}", // 📧
            Source::TeamsToast | Source::GraphChat => "\u{1F4AC}",   // 💬
            Source::OtherToast => "\u{1F514}",                       // 🔔
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Processing,
    Triaged,
    Failed,
    Sent,
    Muted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Processing => "processing",
            Status::Triaged => "triaged",
            Status::Failed => "failed",
            Status::Sent => "sent",
            Status::Muted => "muted",
        }
    }

    fn parse(s: &str) -> Status {
        match s {
            "processing" => Status::Processing,
            "triaged" => Status::Triaged,
            "failed" => Status::Failed,
            "sent" => Status::Sent,
            "muted" => Status::Muted,
            _ => Status::Pending,
        }
    }
}

/// A rule added through the agent (on top of `[urgent]` in the config).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    UrgentKeyword,
    UrgentSender,
    MuteSender,
}

impl RuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleKind::UrgentKeyword => "urgent_keyword",
            RuleKind::UrgentSender => "urgent_sender",
            RuleKind::MuteSender => "mute_sender",
        }
    }

    pub fn parse(s: &str) -> Option<RuleKind> {
        Some(match s {
            "urgent_keyword" => RuleKind::UrgentKeyword,
            "urgent_sender" => RuleKind::UrgentSender,
            "mute_sender" => RuleKind::MuteSender,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    pub due_at: DateTime<Utc>,
    pub text: String,
}

/// An item with what the model made of it, for the agent's tools.
#[derive(Debug, Clone)]
pub struct Found {
    pub item: Item,
    pub priority: Option<String>,
    pub summary: Option<String>,
    pub deadline: Option<String>,
}

/// What the agent's `search_messages` tool asks for.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    /// Matched against the sender, subject, body and summary: results
    /// contain at least one word, most matching words first. Short and
    /// common words are ignored.
    pub words: Vec<String>,
    pub sender: Option<String>,
    /// Empty = every source.
    pub sources: Vec<Source>,
    pub since: Option<DateTime<Utc>>,
    pub limit: usize,
}

/// Words too common to search for.
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "you", "your", "my", "me", "is", "are", "was", "what", "where", "when",
    "who", "how", "did", "does", "do", "about", "any", "from", "with", "this", "that", "to", "of",
    "in", "on", "at", "an", "it", "or", "be", "message", "messages", "email", "emails",
];

/// `%`, `_` and backslash are literal in a search word.
fn like_pattern(word: &str) -> String {
    let mut s = String::from("%");
    for c in word.chars() {
        if matches!(c, '%' | '_' | '\\') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('%');
    s
}

/// What a collector found.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub source: Source,
    pub source_id: String,
    pub sender: String,
    pub sender_address: Option<String>,
    pub title: String,
    pub body: String,
    pub received_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub source: Source,
    pub sender: String,
    pub sender_address: Option<String>,
    pub title: String,
    pub body: String,
    pub received_at: DateTime<Utc>,
    pub status: Status,
    pub attempts: u32,
}

pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_default()
}

const ITEM_COLUMNS: &str =
    "id, source, sender, sender_address, title, body, received_at, status, attempts";

fn item_from_row(r: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        source: Source::parse(&r.get::<_, String>(1)?),
        sender: r.get(2)?,
        sender_address: r.get(3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        received_at: parse_ts(&r.get::<_, String>(6)?),
        status: Status::parse(&r.get::<_, String>(7)?),
        attempts: r.get(8)?,
    })
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS items (
                 id              INTEGER PRIMARY KEY AUTOINCREMENT,
                 source          TEXT NOT NULL,
                 source_id       TEXT NOT NULL,
                 sender          TEXT NOT NULL,
                 sender_address  TEXT,
                 title           TEXT NOT NULL,
                 body            TEXT NOT NULL,
                 received_at     TEXT NOT NULL,
                 status          TEXT NOT NULL DEFAULT 'pending',
                 attempts        INTEGER NOT NULL DEFAULT 0,
                 priority        TEXT,
                 summary         TEXT,
                 action_needed   INTEGER,
                 deadline        TEXT,
                 error           TEXT,
                 urgent_forwarded INTEGER NOT NULL DEFAULT 0,
                 created_at      TEXT NOT NULL,
                 triaged_at      TEXT,
                 sent_at         TEXT,
                 UNIQUE (source, source_id)
             );
             CREATE INDEX IF NOT EXISTS items_status ON items (status, received_at);
             CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS rules (
                 kind       TEXT NOT NULL,
                 value      TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (kind, value)
             );
             CREATE TABLE IF NOT EXISTS reminders (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 due_at     TEXT NOT NULL,
                 text       TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 sent_at    TEXT,
                 UNIQUE (due_at, text)
             );",
        )
        .context("cannot initialise the database")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Insert unless already known. Returns the new row id.
    pub fn insert(&self, item: &NewItem) -> Result<Option<i64>> {
        let body: String = item.body.chars().take(MAX_STORED_BODY).collect();
        let db = self.db();
        let n = db.execute(
            "INSERT OR IGNORE INTO items
                (source, source_id, sender, sender_address, title, body, received_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                item.source.as_str(),
                item.source_id,
                item.sender,
                item.sender_address,
                item.title,
                body,
                ts(item.received_at),
                ts(Utc::now()),
            ],
        )?;
        Ok((n == 1).then(|| db.last_insert_rowid()))
    }

    /// Move up to `n` oldest pending items to `processing` and return them.
    pub fn claim_batch(&self, n: usize) -> Result<Vec<Item>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let items = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {ITEM_COLUMNS} FROM items WHERE status = 'pending'
                 ORDER BY received_at, id LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![n as i64], item_from_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for it in &items {
            tx.execute(
                "UPDATE items SET status = 'processing' WHERE id = ?1",
                params![it.id],
            )?;
        }
        tx.commit()?;
        Ok(items
            .into_iter()
            .map(|mut i| {
                i.status = Status::Processing;
                i
            })
            .collect())
    }

    /// Put interrupted items back in the queue. Nothing is lost.
    pub fn requeue_processing(&self) -> Result<usize> {
        Ok(self.db().execute(
            "UPDATE items SET status = 'pending' WHERE status = 'processing'",
            [],
        )?)
    }

    pub fn pending_count(&self) -> Result<usize> {
        let n: i64 = self.db().query_row(
            "SELECT COUNT(*) FROM items WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// (status, count) for every status present.
    pub fn counts(&self) -> Result<Vec<(Status, usize)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT status, COUNT(*) FROM items GROUP BY status")?;
        let rows = stmt.query_map([], |r| {
            Ok((Status::parse(&r.get::<_, String>(0)?), r.get::<_, i64>(1)? as usize))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Newest items first, for `lantern queue`.
    pub fn recent(&self, limit: usize) -> Result<Vec<Item>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM items ORDER BY received_at DESC, id DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![limit as i64], item_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn mark_urgent_forwarded(&self, id: i64) -> Result<()> {
        self.db().execute(
            "UPDATE items SET urgent_forwarded = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn mark_triaged(&self, id: i64, t: &Triage, tries: u32) -> Result<()> {
        self.db().execute(
            "UPDATE items SET status = 'triaged', priority = ?2, summary = ?3,
                 action_needed = ?4, deadline = ?5, error = NULL, triaged_at = ?6,
                 attempts = attempts + ?7
             WHERE id = ?1",
            params![
                id,
                t.priority.as_str(),
                t.summary,
                t.action_needed,
                t.deadline,
                ts(Utc::now()),
                tries
            ],
        )?;
        Ok(())
    }

    /// The model couldn't produce a usable answer: the item is still
    /// reported (sender and subject only), never silently dropped.
    pub fn mark_failed(&self, id: i64, error: &str, tries: u32) -> Result<()> {
        self.db().execute(
            "UPDATE items SET status = 'failed', error = ?2, triaged_at = ?3,
                 attempts = attempts + ?4
             WHERE id = ?1",
            params![id, error, ts(Utc::now()), tries],
        )?;
        Ok(())
    }

    /// Everything processed but not yet delivered, oldest first.
    pub fn digest_items(&self) -> Result<Vec<DigestItem>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, source, sender, title, received_at, status, priority, summary,
                    action_needed, deadline, triaged_at, urgent_forwarded
             FROM items WHERE status IN ('triaged', 'failed')
             ORDER BY received_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            let status = Status::parse(&r.get::<_, String>(5)?);
            let priority: Option<String> = r.get(6)?;
            let triage = match (status, priority.as_deref().and_then(Priority::parse)) {
                (Status::Triaged, Some(priority)) => Some(Triage {
                    priority,
                    summary: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    action_needed: r.get::<_, Option<bool>>(8)?.unwrap_or(false),
                    deadline: r.get(9)?,
                }),
                _ => None,
            };
            Ok(DigestItem {
                id: r.get(0)?,
                source: Source::parse(&r.get::<_, String>(1)?),
                sender: r.get(2)?,
                title: r.get(3)?,
                received_at: parse_ts(&r.get::<_, String>(4)?),
                processed_at: parse_ts(&r.get::<_, Option<String>>(10)?.unwrap_or_default()),
                triage,
                urgent_forwarded: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn mark_sent(&self, ids: &[i64]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let now = ts(Utc::now());
        for id in ids {
            tx.execute(
                "UPDATE items SET status = 'sent', sent_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Small persistent state: Graph delta links, chat watermarks, the last
    /// Discord command seen.
    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db()
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Delete delivered (and muted) items older than `days`, and old
    /// delivered reminders.
    pub fn purge_sent_older_than(&self, days: u32) -> Result<usize> {
        let cutoff = ts(Utc::now() - chrono::Duration::days(i64::from(days)));
        let db = self.db();
        db.execute(
            "DELETE FROM reminders WHERE sent_at IS NOT NULL AND sent_at < ?1",
            params![cutoff],
        )?;
        Ok(db.execute(
            "DELETE FROM items WHERE status IN ('sent', 'muted') AND sent_at < ?1",
            params![cutoff],
        )?)
    }

    /// The sender is muted: never triaged or reported, but still searchable.
    pub fn mark_muted(&self, id: i64) -> Result<()> {
        self.db().execute(
            "UPDATE items SET status = 'muted', sent_at = ?2 WHERE id = ?1",
            params![id, ts(Utc::now())],
        )?;
        Ok(())
    }

    fn found_from_row(r: &Row<'_>) -> rusqlite::Result<Found> {
        Ok(Found {
            item: item_from_row(r)?,
            priority: r.get(9)?,
            summary: r.get(10)?,
            deadline: r.get(11)?,
        })
    }

    pub fn search(&self, q: &SearchQuery) -> Result<Vec<Found>> {
        let mut args: Vec<String> = Vec::new();
        let text = "(sender || ' ' || COALESCE(sender_address, '') || ' ' || title || ' ' || body \
                    || ' ' || COALESCE(summary, ''))";
        let mut score = Vec::new();
        for w in q.words.iter().map(|w| w.trim().trim_matches(['?', '.', ',', '!', '"', '\''])) {
            if w.chars().count() < 2 || STOPWORDS.contains(&w.to_lowercase().as_str()) {
                continue;
            }
            args.push(like_pattern(w));
            score.push(format!(
                "(CASE WHEN {text} LIKE ?{} ESCAPE '\\' THEN 1 ELSE 0 END)",
                args.len()
            ));
        }
        let mut sql = format!(
            "SELECT {ITEM_COLUMNS}, priority, summary, deadline, {} AS score FROM items WHERE 1 = 1",
            if score.is_empty() { "0".to_string() } else { score.join(" + ") }
        );
        if !score.is_empty() {
            sql.push_str(" AND score > 0");
        }
        if let Some(s) = q.sender.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push(like_pattern(s));
            let n = args.len();
            sql.push_str(&format!(
                " AND (sender LIKE ?{n} ESCAPE '\\' OR COALESCE(sender_address, '') LIKE ?{n} ESCAPE '\\')"
            ));
        }
        if !q.sources.is_empty() {
            let list: Vec<String> = q.sources.iter().map(|s| format!("'{}'", s.as_str())).collect();
            sql.push_str(&format!(" AND source IN ({})", list.join(", ")));
        }
        if let Some(since) = q.since {
            args.push(ts(since));
            sql.push_str(&format!(" AND received_at >= ?{}", args.len()));
        }
        sql.push_str(&format!(
            " ORDER BY score DESC, received_at DESC, id DESC LIMIT {}",
            q.limit.clamp(1, 50)
        ));
        let db = self.db();
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), Self::found_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Found>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {ITEM_COLUMNS}, priority, summary, deadline FROM items WHERE id = ?1"),
                params![id],
                Self::found_from_row,
            )
            .optional()?)
    }

    pub fn rules(&self) -> Result<Vec<(RuleKind, String)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT kind, value FROM rules ORDER BY kind, value")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(k, v)| RuleKind::parse(&k).map(|k| (k, v)))
            .collect())
    }

    /// False if the rule already existed.
    pub fn add_rule(&self, kind: RuleKind, value: &str) -> Result<bool> {
        Ok(self.db().execute(
            "INSERT OR IGNORE INTO rules (kind, value, created_at) VALUES (?1, ?2, ?3)",
            params![kind.as_str(), value, ts(Utc::now())],
        )? == 1)
    }

    /// False if there was no such rule.
    pub fn remove_rule(&self, kind: RuleKind, value: &str) -> Result<bool> {
        Ok(self.db().execute(
            "DELETE FROM rules WHERE kind = ?1 AND value = ?2",
            params![kind.as_str(), value],
        )? == 1)
    }

    /// The id of the new (or identical existing) reminder.
    pub fn add_reminder(&self, due_at: DateTime<Utc>, text: &str) -> Result<i64> {
        let db = self.db();
        db.execute(
            "INSERT OR IGNORE INTO reminders (due_at, text, created_at) VALUES (?1, ?2, ?3)",
            params![ts(due_at), text, ts(Utc::now())],
        )?;
        Ok(db.query_row(
            "SELECT id FROM reminders WHERE due_at = ?1 AND text = ?2",
            params![ts(due_at), text],
            |r| r.get(0),
        )?)
    }

    /// Reminders not delivered yet, soonest first.
    pub fn pending_reminders(&self) -> Result<Vec<Reminder>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, due_at, text FROM reminders WHERE sent_at IS NULL ORDER BY due_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Reminder {
                id: r.get(0)?,
                due_at: parse_ts(&r.get::<_, String>(1)?),
                text: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn mark_reminder_sent(&self, id: i64) -> Result<()> {
        self.db().execute(
            "UPDATE reminders SET sent_at = ?2 WHERE id = ?1",
            params![id, ts(Utc::now())],
        )?;
        Ok(())
    }

    /// False if there is no such undelivered reminder.
    pub fn cancel_reminder(&self, id: i64) -> Result<bool> {
        Ok(self.db().execute(
            "DELETE FROM reminders WHERE id = ?1 AND sent_at IS NULL",
            params![id],
        )? == 1)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn new_item(source_id: &str, mins_ago: i64) -> NewItem {
        NewItem {
            source: Source::OutlookToast,
            source_id: source_id.to_string(),
            sender: "Alice Example".into(),
            sender_address: None,
            title: format!("Subject {source_id}"),
            body: "Body text".into(),
            received_at: Utc::now() - chrono::Duration::minutes(mins_ago),
        }
    }

    #[test]
    fn duplicates_are_ignored() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.insert(&new_item("a", 1)).unwrap().is_some());
        assert!(s.insert(&new_item("a", 1)).unwrap().is_none());
        let mut other = new_item("a", 1);
        other.source = Source::TeamsToast;
        assert!(s.insert(&other).unwrap().is_some(), "same id, other source");
        assert_eq!(s.pending_count().unwrap(), 2);
    }

    #[test]
    fn claims_oldest_first_and_requeues() {
        let s = Store::open_in_memory().unwrap();
        for (id, ago) in [("new", 1), ("old", 30), ("mid", 10)] {
            s.insert(&new_item(id, ago)).unwrap();
        }
        let batch = s.claim_batch(2).unwrap();
        let titles: Vec<_> = batch.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["Subject old", "Subject mid"]);
        assert!(batch.iter().all(|i| i.status == Status::Processing));
        assert_eq!(s.pending_count().unwrap(), 1);

        // Gate closes mid-batch: both go back, nothing lost.
        assert_eq!(s.requeue_processing().unwrap(), 2);
        assert_eq!(s.pending_count().unwrap(), 3);
        assert_eq!(s.claim_batch(10).unwrap().len(), 3);
    }

    #[test]
    fn long_bodies_are_capped() {
        let s = Store::open_in_memory().unwrap();
        let mut it = new_item("big", 1);
        it.body = "x".repeat(20_000);
        s.insert(&it).unwrap();
        let got = s.claim_batch(1).unwrap();
        assert_eq!(got[0].body.chars().count(), MAX_STORED_BODY);
    }

    #[test]
    fn kv_roundtrip() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.kv_get("k").unwrap(), None);
        s.kv_set("k", "1").unwrap();
        s.kv_set("k", "2").unwrap();
        assert_eq!(s.kv_get("k").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn counts_by_status() {
        let s = Store::open_in_memory().unwrap();
        for id in ["a", "b", "c"] {
            s.insert(&new_item(id, 1)).unwrap();
        }
        s.claim_batch(1).unwrap();
        let mut c = s.counts().unwrap();
        c.sort_by_key(|(st, _)| st.as_str());
        assert_eq!(c, vec![(Status::Pending, 2), (Status::Processing, 1)]);
    }

    #[test]
    fn triaged_and_failed_items_reach_the_digest_then_leave_it() {
        let s = Store::open_in_memory().unwrap();
        for id in ["a", "b", "c"] {
            s.insert(&new_item(id, 1)).unwrap();
        }
        let batch = s.claim_batch(3).unwrap();
        let t = Triage {
            priority: Priority::Urgent,
            summary: "Room changed".into(),
            action_needed: true,
            deadline: Some("2026-12-12".into()),
        };
        s.mark_triaged(batch[0].id, &t, 1).unwrap();
        s.mark_failed(batch[1].id, "not JSON", 2).unwrap();
        s.mark_urgent_forwarded(batch[0].id).unwrap();

        let d = s.digest_items().unwrap();
        assert_eq!(d.len(), 2, "the third item is still processing");
        assert_eq!(d[0].triage.as_ref(), Some(&t));
        assert!(d[0].urgent_forwarded);
        assert!(d[1].triage.is_none(), "failed item is listed without a summary");

        s.mark_sent(&[d[0].id, d[1].id]).unwrap();
        assert!(s.digest_items().unwrap().is_empty());
        assert_eq!(s.recent(5).unwrap().iter().filter(|i| i.status == Status::Sent).count(), 2);
        let attempts: Vec<u32> = s.recent(5).unwrap().iter().map(|i| i.attempts).collect();
        assert!(attempts.contains(&2));
        assert_eq!(s.purge_sent_older_than(1).unwrap(), 0, "fresh items are kept");
    }

    #[test]
    fn file_database_survives_reopen() {
        let path = std::env::temp_dir().join(format!("lantern-store-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let s = Store::open(&path).unwrap();
            s.insert(&new_item("persist", 1)).unwrap();
            s.claim_batch(1).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.requeue_processing().unwrap(), 1, "crash recovery");
        assert_eq!(s.recent(5).unwrap()[0].title, "Subject persist");
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn reminders_and_rules_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let at = Utc::now() + chrono::Duration::hours(1);
        let id = s.add_reminder(at, "Submit lab").unwrap();
        assert_eq!(s.add_reminder(at, "Submit lab").unwrap(), id, "same reminder twice is one");
        assert_eq!(s.pending_reminders().unwrap().len(), 1);
        s.mark_reminder_sent(id).unwrap();
        assert!(s.pending_reminders().unwrap().is_empty());
        assert!(!s.cancel_reminder(id).unwrap(), "already sent");

        assert!(s.add_rule(RuleKind::MuteSender, "x@y").unwrap());
        assert!(!s.add_rule(RuleKind::MuteSender, "x@y").unwrap());
        assert!(s.remove_rule(RuleKind::MuteSender, "x@y").unwrap());
        assert!(s.rules().unwrap().is_empty());
    }

    #[test]
    fn search_words_are_literal_and_ranked() {
        let s = Store::open_in_memory().unwrap();
        let mut a = new_item("a", 10);
        a.title = "Quiz 3 is 100% online".into();
        s.insert(&a).unwrap();
        let mut b = new_item("b", 5);
        b.title = "Quiz room".into();
        s.insert(&b).unwrap();
        let q = |w: &[&str]| {
            s.search(&SearchQuery { words: w.iter().map(|x| x.to_string()).collect(), limit: 10, ..Default::default() })
                .unwrap()
                .len()
        };
        assert_eq!(q(&["quiz"]), 2);
        assert_eq!(q(&["quiz", "online"]), 2, "any word matches");
        let best = s
            .search(&SearchQuery { words: vec!["room".into(), "quiz".into()], limit: 10, ..Default::default() })
            .unwrap();
        assert_eq!(best[0].item.title, "Quiz room", "most matching words first");
        assert_eq!(q(&["where", "is", "my", "online?"]), 1, "common words ignored");
        assert_eq!(q(&["100%"]), 1);
        assert_eq!(q(&["z%r"]), 0, "% is not a wildcard (else it would match \"Quiz room\")");
        assert_eq!(q(&[]), 2);
    }
}
