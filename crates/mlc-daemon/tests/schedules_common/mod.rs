//! Shared harness of `tests/schedules*.rs`: a real in-process sub-zero (with
//! a hand-driven schedule clock) and an in-process mlcd linked to it, both on
//! a temp data dir. Fired commands are short `/bin/bash -c` runs.

#![allow(dead_code)]

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::cron::CivilTime;
use mlc_protocol::schedule::*;
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_subzero::{Config, ManualClock, ScheduleClock, SubZero, SubZeroHandle};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

pub const WAIT: Duration = Duration::from_secs(30);

/// 2026-12-17 `h:m` UTC (local time = UTC here).
pub fn at(h: u32, m: u32) -> u64 { CivilTime::new(2026, 12, 17, h, m).to_unix(0) as u64 * 1000 }

pub struct Env {
    pub dir: PathBuf,
    pub clock: Arc<ManualClock>,
    pub sz: Option<SubZeroHandle>,
}

impl Env {
    /// A fresh dir under `home` and a running sub-zero at 10:00:30.
    pub async fn new(home: &std::path::Path) -> Env {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home).unwrap().keep();
        let clock = ManualClock::new(at(10, 0) + 30_000, 0);
        let mut env = Env { dir, clock, sz: None };
        env.start_subzero().await;
        env
    }

    pub fn sz_socket(&self) -> PathBuf { self.dir.join("sz.sock") }

    pub async fn start_subzero(&mut self) {
        let mut cfg = Config::for_tests(self.dir.join("h"));
        cfg.socket = self.sz_socket();
        cfg.schedule_clock = ScheduleClock::Manual(self.clock.clone());
        cfg.schedule_cwd = Some(self.dir.clone());
        self.sz = Some(SubZero::start(cfg).await.expect("sub-zero starts"));
    }

    pub fn config(&self) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.restore_agents = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.subzero_socket = Some(self.sz_socket());
        cfg
    }

    /// mlcd, subscribed, with its sub-zero link up (the proxy answers).
    pub async fn start_daemon(&self) -> (DaemonHandle, Client, broadcast::Receiver<Event>) {
        let d = tokio::time::timeout(WAIT, Daemon::start(self.config())).await.expect("start in time").expect("daemon starts");
        let c = Client::connect(d.socket_path(), "schedules-test").await.expect("client connects");
        let events = c.events();
        c.call(Request::Subscribe { category: None }).await.unwrap();
        let end = tokio::time::Instant::now() + WAIT;
        while c.schedule_list().await.is_err() {
            assert!(tokio::time::Instant::now() < end, "mlcd never linked to sub-zero");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        (d, c, events)
    }

    pub async fn undelivered(&self) -> Vec<ScheduleRun> {
        match self.sz.as_ref().unwrap().request(SzRequest::ScheduleUndelivered).await.unwrap() {
            SzResponse::ScheduleRuns(v) => v,
            other => panic!("{other:?}"),
        }
    }

    /// Wait until sub-zero's outbox is empty (mlcd acknowledged everything).
    pub async fn wait_acknowledged(&self) {
        let end = tokio::time::Instant::now() + WAIT;
        while !self.undelivered().await.is_empty() {
            assert!(tokio::time::Instant::now() < end, "runs never acknowledged: {:?}", self.undelivered().await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn shutdown_subzero(&mut self) {
        if let Some(sz) = self.sz.take() {
            tokio::time::timeout(WAIT, sz.shutdown()).await.expect("sub-zero shutdown in time");
        }
    }

    pub async fn project(&self, c: &Client, name: &str) -> Category {
        let root = self.dir.join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        match c.call(Request::CreateCategory { name: name.into(), root }).await.unwrap() {
            Response::Category(cat) => cat,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.sz.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub async fn channel(c: &Client, category: CategoryId, name: &str, kind: ChannelKind) -> Channel {
    match c.call(Request::CreateChannel { category, name: name.into(), kind, topic: None }).await.unwrap() {
        Response::Channel(ch) => ch,
        other => panic!("{other:?}"),
    }
}

pub async fn channels(c: &Client, category: CategoryId) -> Vec<Channel> {
    match c.call(Request::ListChannels { category }).await.unwrap() {
        Response::Channels(v) => v,
        other => panic!("{other:?}"),
    }
}

pub fn new_schedule(cron: &str, command: &str, target: ScheduleTarget, label: &str) -> NewSchedule {
    NewSchedule { cron: cron.into(), command: command.into(), target, label: label.into(), once_at_ms: None, when_text: None }
}

/// Next System message whose text contains `needle`.
pub async fn system_message(rx: &mut broadcast::Receiver<Event>, needle: &str) -> Message {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(Event::MessageCreated(m)) if m.author == Author::System && m.text().contains(needle) => return m,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("no system message containing {needle:?}"))
}

/// The System messages containing each of `needles` (in any order).
pub async fn system_messages(rx: &mut broadcast::Receiver<Event>, needles: &[&str]) -> Vec<Message> {
    let mut found: Vec<Option<Message>> = vec![None; needles.len()];
    let fut = async {
        while found.iter().any(Option::is_none) {
            match rx.recv().await {
                Ok(Event::MessageCreated(m)) if m.author == Author::System => {
                    if let Some(i) = needles.iter().position(|n| m.text().contains(n)) {
                        found[i] = Some(m);
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    if tokio::time::timeout(WAIT, fut).await.is_err() {
        panic!("system messages missing; found {:?}", found.iter().map(|m| m.as_ref().map(|m| m.text())).collect::<Vec<_>>());
    }
    found.into_iter().flatten().collect()
}

pub async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
        Response::Messages(v) => v,
        other => panic!("{other:?}"),
    }
}
