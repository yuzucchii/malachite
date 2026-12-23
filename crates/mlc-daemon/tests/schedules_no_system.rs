//! A schedule without a target when the system category is off (any data dir
//! but the default one, or `MLC_SYSTEM_CATEGORY=0`, as here): its output goes
//! to `#schedules` of the oldest project, created on first use.

#![cfg(target_os = "macos")]

mod schedules_common;

use mlc_protocol::schedule::*;
use mlc_protocol::*;
use schedules_common::*;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcschedns").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_SYSTEM_CATEGORY", "0");
        }
        dir.canonicalize().unwrap()
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn untargeted_output_goes_to_the_oldest_project() {
    let mut env = Env::new(home()).await;
    let (d, c, mut events) = env.start_daemon().await;
    let first = env.project(&c, "first").await;
    let _second = env.project(&c, "second").await;
    let s = c.schedule_add(new_schedule("* * * * *", "echo fallback", ScheduleTarget::None, "fb")).await.unwrap();
    env.clock.set(at(10, 1));
    let m = system_message(&mut events, "echo fallback").await;
    assert_eq!(m.category, first.id);
    let ch = channels(&c, first.id).await.into_iter().find(|x| x.name == "schedules").expect("#schedules created");
    assert_eq!(m.room, Room::channel(ch.id));
    assert!(m.text().contains(&format!("Schedule {} **fb** ran: exit 0", s.id)), "{}", m.text());
    // The next run reuses the channel.
    env.clock.set(at(10, 2));
    let m = system_message(&mut events, "echo fallback").await;
    assert_eq!(m.room, Room::channel(ch.id));
    assert_eq!(channels(&c, first.id).await.iter().filter(|x| x.name == "schedules").count(), 1);
    drop(c);
    d.shutdown().await;
    env.shutdown_subzero().await;
}
