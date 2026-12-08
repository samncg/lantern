//! Discord DM commands (`status`, `pause`, `resume`, `run`, `always on`,
//! `idle only`, `flush`, `help`, and `yes`/`no` for the agent's proposals).
//! Anything else is a question for the chat agent.
//!
//! Read by polling the DM channel over REST (no gateway connection). Only
//! messages from `notify.discord.user_id` count.

use super::{escape_markdown, Notifiers};
use crate::agent::Agent;
use crate::health::{HealthBoard, Level};
use crate::idle::GateStatus;
use crate::store::Store;
use crate::tray::Control;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{info, warn};

const CURSOR_KEY: &str = "discord.last_message_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Status,
    Pause,
    Resume,
    RunNow,
    StopRun,
    AlwaysOn,
    IdleOnly,
    Flush,
    Help,
    Yes,
    No,
    /// Not a command: a question for the agent.
    Unknown,
}

/// `None` for an empty message.
pub fn parse_command(text: &str) -> Option<Command> {
    let word = text
        .trim()
        .trim_start_matches(['/', '!'])
        .trim()
        .trim_end_matches(['.', '!'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    Some(match word.as_str() {
        "" => return None,
        "status" => Command::Status,
        "pause" => Command::Pause,
        "resume" => Command::Resume,
        "run" | "run now" | "start" => Command::RunNow,
        "stop" | "stop model" | "stop run" => Command::StopRun,
        "always on" | "alwayson" => Command::AlwaysOn,
        "idle only" | "always off" | "idle" => Command::IdleOnly,
        "flush" | "digest" => Command::Flush,
        "help" | "?" | "commands" => Command::Help,
        "yes" | "y" | "confirm" => Command::Yes,
        "no" | "n" | "discard" => Command::No,
        _ => Command::Unknown,
    })
}

const HELP: &str = "Commands: `status` · `pause` (the model won't run) · `resume` · \
                    `run` (start the model now, even while you use the PC) · `stop` (end the `run`) · \
                    `always on` / `idle only` · `flush` (send the digest now) · `help`\n\
                    Anything else is a question for me: ask about your messages, ask for a draft \
                    reply, or ask me to change alert rules or set a reminder.";

pub struct Commands {
    pub notifiers: Arc<Notifiers>,
    pub store: Arc<Store>,
    pub gate: watch::Receiver<GateStatus>,
    pub health: Arc<HealthBoard>,
    pub control: mpsc::UnboundedSender<Control>,
    pub poll: Duration,
    /// None when `agent.enabled = false`.
    pub agent: Option<Arc<Agent>>,
    /// Wakes the model manager when a question arrives.
    pub work: Arc<Notify>,
}

impl Commands {
    pub async fn run(self) {
        let Some(d) = self.notifiers.discord() else {
            return;
        };
        info!(poll_seconds = self.poll.as_secs(), "Discord DM commands enabled");
        let mut cursor: Option<u64> = self
            .store
            .kv_get(CURSOR_KEY)
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok());
        let mut failures = 0u32;
        let mut warned_empty = false;
        loop {
            match d.messages_after(cursor).await {
                Ok(msgs) => {
                    if failures > 0 {
                        self.health.set("discord commands", Level::Ok, "");
                    }
                    failures = 0;
                    if cursor.is_none() {
                        // First run: start after the newest message, so old
                        // messages are never executed.
                        cursor = Some(msgs.last().map_or(0, |m| m.id));
                        self.save(cursor);
                    } else {
                        for m in msgs {
                            cursor = Some(m.id);
                            self.save(cursor);
                            if m.author_id != d.user_id() {
                                continue; // the bot's own messages
                            }
                            if m.content.trim().is_empty() {
                                if !std::mem::replace(&mut warned_empty, true) {
                                    warn!(
                                        "your DM arrived without text; if this keeps happening, turn on \
                                         \"Message Content Intent\" for the bot (Developer Portal → Bot)"
                                    );
                                }
                                continue;
                            }
                            let Some(cmd) = parse_command(&m.content) else { continue };
                            info!(?cmd, "Discord command");
                            let reply = self.execute(cmd, &m.content);
                            if reply.is_empty() {
                                continue;
                            }
                            if let Err(e) = d.send_long(&reply).await {
                                warn!("cannot answer a Discord command: {e:#}");
                            }
                        }
                    }
                }
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures.is_multiple_of(30) {
                        warn!("cannot read Discord commands: {e:#}");
                    }
                    self.health
                        .set("discord commands", Level::Warn, "cannot read DMs (see log)");
                }
            }
            // Slow down while Discord is unreachable.
            tokio::time::sleep(self.poll * failures.clamp(1, 10)).await;
        }
    }

    fn save(&self, cursor: Option<u64>) {
        if let Some(c) = cursor {
            if let Err(e) = self.store.kv_set(CURSOR_KEY, &c.to_string()) {
                warn!("{e:#}");
            }
        }
    }

    /// The reply to send (empty: nothing to send now).
    pub fn execute(&self, cmd: Command, text: &str) -> String {
        let staged = self.agent.as_ref().is_some_and(|a| a.has_staged());
        match cmd {
            Command::Yes if staged => self.agent.as_ref().map(|a| a.confirm()).unwrap_or_default(),
            Command::No if staged => self.agent.as_ref().map(|a| a.discard()).unwrap_or_default(),
            Command::Yes | Command::No | Command::Unknown => self.ask(text),
            Command::RunNow => {
                let _ = self.control.send(Control::RunNow);
                let waiting = self.store.pending_count().unwrap_or(0)
                    + usize::from(self.agent.as_ref().is_some_and(|a| a.has_work()));
                format!(
                    "\u{1F680} Running the model now for up to the next few minutes, even while you use \
                     the PC ({waiting} thing(s) waiting). `stop` ends it."
                )
            }
            Command::StopRun => {
                let g = self.gate.borrow().clone();
                if !g.forced {
                    "Nothing to stop: the model isn't on a `run`.".into()
                } else {
                    let _ = self.control.send(Control::StopRun);
                    if g.always_on {
                        "\u{23F9}\u{FE0F} Stopped the `run`. Always-on mode is still on, so the model may \
                         keep running; send `idle only` to stop that too."
                            .into()
                    } else {
                        "\u{23F9}\u{FE0F} Stopped the `run`: the model unloads now, unless you've already \
                         been away long enough for it to run anyway."
                            .into()
                    }
                }
            }
            Command::AlwaysOn => {
                let _ = self.control.send(Control::AlwaysOn(true));
                "\u{1F7E2} Always on: the model now runs while you use the PC too. It still stops for \
                 games, fullscreen apps, a busy GPU or low RAM. `idle only` switches back."
                    .into()
            }
            Command::IdleOnly => {
                let _ = self.control.send(Control::AlwaysOn(false));
                "\u{1F319} Idle only: the model runs only while you're away again.".into()
            }
            Command::Status => self.status_text(),
            Command::Pause => {
                let _ = self.control.send(Control::Pause);
                "\u{23F8}\u{FE0F} Paused: the model won't run until you send `resume`.".into()
            }
            Command::Resume => {
                let _ = self.control.send(Control::Resume);
                "\u{25B6}\u{FE0F} Resumed: the model runs again while you're away.".into()
            }
            Command::Flush => {
                let ready = self
                    .store
                    .digest_items()
                    .map(|v| v.iter().filter(|i| i.triage.as_ref().is_none_or(|t| t.priority != crate::pipeline::Priority::Ignore)).count())
                    .unwrap_or(0);
                let waiting = self.store.pending_count().unwrap_or(0);
                let _ = self.control.send(Control::Flush);
                if ready > 0 {
                    format!("\u{1F4E8} Sending the digest now ({ready} item(s)).")
                } else {
                    format!("Nothing summarized yet; {waiting} item(s) waiting for the model.")
                }
            }
            Command::Help => HELP.into(),
        }
    }

    fn ask(&self, text: &str) -> String {
        let Some(agent) = &self.agent else {
            return format!("Unknown command. {HELP}");
        };
        let queued = agent.submit(text);
        self.work.notify_one();
        let g = self.gate.borrow().clone();
        if g.state == crate::idle::GateState::Running {
            if queued > 1 {
                format!("\u{1F4AD} Got it ({queued} questions waiting).")
            } else {
                String::new() // the answer follows shortly
            }
        } else if g.paused {
            "\u{1F4AD} Got it, but Lantern is paused: send `resume`, then `run` to answer now.".into()
        } else {
            "\u{1F4AD} Got it. I'll answer once your PC has been idle for a while; send `run` to \
             answer now."
                .into()
        }
    }

    fn status_text(&self) -> String {
        let g = self.gate.borrow().clone();
        let counts = self
            .store
            .counts()
            .map(|c| {
                c.iter()
                    .map(|(s, n)| format!("{n} {}", s.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|e| format!("unreadable ({e})"));
        let problems = self.health.problems();
        let mode = if g.always_on { "always on" } else { "idle only" };
        format!(
            "\u{1F3EE} **Lantern status**\nGate: {}\n{}\nMode: {mode}\nQueue: {}\nProblems: {}",
            escape_markdown(&g.summary()),
            escape_markdown(&g.detail()),
            if counts.is_empty() { "empty".into() } else { counts },
            if problems.is_empty() {
                "none".to_string()
            } else {
                escape_markdown(&problems.join(" | "))
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock;
    use std::sync::Mutex;

    #[test]
    fn parses_commands_leniently() {
        assert_eq!(parse_command(" Status "), Some(Command::Status));
        assert_eq!(parse_command("/pause"), Some(Command::Pause));
        assert_eq!(parse_command("!FLUSH"), Some(Command::Flush));
        assert_eq!(parse_command("resume"), Some(Command::Resume));
        assert_eq!(parse_command("delete all my mail"), Some(Command::Unknown));
        assert_eq!(parse_command("Always  On"), Some(Command::AlwaysOn));
        assert_eq!(parse_command("run!"), Some(Command::RunNow));
        assert_eq!(parse_command("Stop"), Some(Command::StopRun));
        assert_eq!(parse_command("idle only"), Some(Command::IdleOnly));
        assert_eq!(parse_command("Yes."), Some(Command::Yes));
        assert_eq!(parse_command("run the numbers on my grades"), Some(Command::Unknown));
        assert_eq!(parse_command("   "), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_owner_is_obeyed_and_old_messages_are_skipped() {
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let polls = Arc::new(Mutex::new(0usize));
        let (s2, p2) = (sent.clone(), polls.clone());
        let server = mock::start(move |method, path, body| {
            if path == "/users/@me/channels" {
                return mock::reply(200, r#"{"id":"9"}"#);
            }
            if method == "POST" {
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                s2.lock().unwrap().push(v["content"].as_str().unwrap().to_string());
                return mock::reply(200, r#"{"id":"1"}"#);
            }
            let mut p = p2.lock().unwrap();
            *p += 1;
            match *p {
                // First poll (limit=1): an old "pause" that must not run.
                1 => {
                    assert!(path.ends_with("limit=1"), "{path}");
                    mock::reply(200, r#"[{"id":"100","author":{"id":"1"},"content":"pause"}]"#)
                }
                2 => {
                    assert!(path.ends_with("after=100"), "{path}");
                    mock::reply(
                        200,
                        r#"[{"id":"102","author":{"id":"1"},"content":"status"},
                            {"id":"101","author":{"id":"666"},"content":"pause"}]"#,
                    )
                }
                _ => {
                    assert!(path.ends_with("after=102"), "{path}");
                    mock::reply(200, "[]")
                }
            }
        })
        .await;
        let store = Arc::new(Store::open_in_memory().unwrap());
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let (_gtx, gate) = watch::channel(GateStatus::initial(false));
        let cmds = Commands {
            notifiers: Arc::new(Notifiers::for_test(&format!("http://127.0.0.1:{}", server.port))),
            store: store.clone(),
            gate,
            health: Arc::new(HealthBoard::default()),
            control,
            poll: Duration::from_millis(50),
            agent: None,
            work: Arc::new(Notify::new()),
        };
        let task = tokio::spawn(cmds.run());
        let t = std::time::Instant::now();
        while *polls.lock().unwrap() < 4 && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        task.abort();
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "one reply, to the owner's status: {sent:?}");
        assert!(sent[0].starts_with("\u{1F3EE} **Lantern status**"));
        assert!(control_rx.try_recv().is_err(), "nobody paused Lantern");
        assert_eq!(store.kv_get(CURSOR_KEY).unwrap().as_deref(), Some("102"));
    }
}
