//! Turns to build (docs/specs/pragma-engine.md §10.3). A swarm of forty agents that all run `cargo test` at once brings a
//! Mac to its knees, so the heavy commands of workflow agents ([`heavy`]), their checks included, take turns: as many at
//! once as [`cap`] says, first come first served. Other agents of the owner never wait.
//!
//! * A chat agent waits in `DaemonEnv::exec`, before the command's timeout begins ([`turn`]).
//! * Claude Code runs its commands itself: it waits for the answer to its permission request, and the slot comes back when
//!   its agent leaves the tool, when it stops, or after `SwarmTimes::build_slot` ([`lend`]).
//! * An agent has at most one slot, however many of its commands run: two of them would wait for each other's.
//! * While it waits its task says so, and [`waits`] is a sign of life.

use crate::core::Core;
use mlc_policy::SimpleCommand;
use mlc_protocol::pragma::PragmaSettings;
use mlc_protocol::tuning::settings;
use mlc_protocol::{AgentId, AgentState, Event};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;

/// How often who waits looks whether the owner changed the number.
const LOOK: Duration = Duration::from_secs(5);
/// Claude Code starts the command it was allowed within this, or it never does.
const BEGINS: Duration = Duration::from_secs(10);
/// What a task shows meanwhile.
pub(crate) const NOTE: &str = "waits for its turn to build";

// ───────────────────────────────── which commands ─────────────────────────────────

/// Does this command line compile, test or install something that takes the cores and memory of a build?
pub(crate) fn heavy(command: &str) -> bool { mlc_policy::parse(command).iter().any(is_heavy) }

fn is_heavy(c: &SimpleCommand) -> bool {
    let args: Vec<&str> = c.args().iter().map(String::as_str).collect();
    let has = |any: &[&str]| args.iter().any(|a| any.contains(a));
    // Asked about itself.
    if has(&["--version", "-version", "--help", "-h", "-V", "-vV"]) || args == ["-v"] {
        return false;
    }
    // The first words that are no options (nor an option's value).
    let valued: &[&str] = &["-C", "--config", "-Z", "--color", "--manifest-path", "--prefix", "--dir", "--cwd", "--filter", "-F", "-w", "--workspace", "-f", "-p", "--project-dir"];
    let mut words: Vec<&str> = Vec::new();
    let mut skip = false;
    for a in &args {
        if skip {
            skip = false;
        } else if a.starts_with('-') {
            skip = valued.contains(a) && words.is_empty();
        } else if !a.starts_with('+') {
            words.push(a);
        }
    }
    let first = words.first().copied().unwrap_or("");
    match c.name() {
        "cargo" => !matches!(
            first,
            "" | "fmt" | "metadata" | "tree" | "search" | "add" | "remove" | "rm" | "update" | "fetch" | "generate-lockfile" | "init" | "new" | "locate-project" | "pkgid" | "read-manifest" | "vendor" | "clean" | "login" | "logout" | "owner"
                | "yank" | "version" | "help" | "info" | "config" | "report"
        ),
        "rustc" | "clippy-driver" => !has(&["--print"]),
        "rustdoc" | "cargo-nextest" | "cargo-clippy" | "swiftc" => true,
        "xcodebuild" => !has(&["-list", "-showsdks", "-showBuildSettings", "-showdestinations", "-checkFirstLaunchStatus"]),
        "swift" => matches!(first, "build" | "test" | "run"),
        "make" | "gmake" => !has(&["-n", "--dry-run", "--just-print", "-p"]) && words != ["clean"],
        "ninja" => !has(&["-n", "-t"]) && words != ["clean"],
        "cmake" => !has(&["-E", "-P"]),
        "go" => matches!(first, "build" | "test" | "run" | "vet" | "install" | "generate"),
        "gradle" | "gradlew" | "mvn" | "mvnw" => words.iter().any(|w| !matches!(*w, "tasks" | "help" | "dependencies" | "projects" | "properties" | "wrapper" | "clean")),
        "tsc" => !has(&["--init", "--showConfig"]),
        "npm" | "pnpm" | "yarn" | "bun" => match first {
            // `yarn` alone installs.
            "" => c.name() == "yarn" && args.is_empty(),
            "install" | "i" | "ci" | "add" | "update" | "up" | "upgrade" | "dedupe" | "rebuild" | "test" | "t" | "tst" | "build" | "install-test" | "it" => true,
            "run" | "run-script" | "exec" | "x" | "dlx" => words.iter().skip(1).take(2).any(|w| heavy_script(w)),
            // A script or a tool by its name (`yarn typecheck`, `pnpm vitest`).
            "info" | "view" | "ls" | "list" | "why" | "outdated" | "audit" | "config" | "init" | "pack" | "version" | "prefix" | "root" | "bin" => false,
            _ => c.name() != "npm" && words.iter().take(2).any(|w| heavy_script(w)),
        },
        "npx" | "bunx" | "pnpx" => words.iter().take(2).any(|w| heavy_script(w)),
        _ => false,
    }
}

/// A script of a `package.json`, or a tool of one, that builds or tests by its name.
fn heavy_script(name: &str) -> bool {
    let parts: Vec<&str> = name.split([':', '-', '_', '.', '/']).collect();
    // One that keeps running is no build, and would keep its slot for nothing.
    if parts.iter().any(|p| matches!(*p, "dev" | "start" | "serve" | "watch" | "preview" | "storybook")) {
        return false;
    }
    parts.iter().any(|p| ["build", "test", "check", "lint", "type", "compile", "bundle", "coverage", "verify", "tsc", "jest", "vitest", "webpack", "rollup", "e2e", "ci"].iter().any(|h| if h.len() > 3 { p.starts_with(h) } else { p == h }) || p.ends_with("test") || p.ends_with("tests"))
}

// ───────────────────────────────── how many ─────────────────────────────────

/// Builds at once: the owner's number (`agents.pragma.builds`), else what the cores and the memory can take.
pub(crate) fn cap(core: &Core) -> usize {
    match PragmaSettings::read(|k| if k == settings::PRAGMA_BUILDS { core.store.get_setting(k).ok().flatten() } else { None }).builds {
        Some(n) => usize::from(n).max(1),
        None => automatic(core.cfg.mac.cores(), core.cfg.mac.ram()),
    }
}

fn automatic(cores: usize, ram: u64) -> usize {
    const GB: u64 = 1 << 30;
    (cores / 4).min((ram.saturating_sub(4 * GB) / (5 * GB)) as usize).max(1)
}

/// The environment of a workflow agent's commands: its share of the cores, and nothing written to disk that only a
/// second build of the same person would use.
pub(crate) fn frugal_env(core: &Core) -> [(String, String); 3] {
    let jobs = (core.cfg.mac.cores() / cap(core)).max(1);
    [("CARGO_BUILD_JOBS".into(), jobs.to_string()), ("CARGO_INCREMENTAL".into(), "0".into()), ("CARGO_PROFILE_DEV_DEBUG".into(), "0".into())]
}

// ───────────────────────────────── the queue ─────────────────────────────────

struct Waiter {
    agent: AgentId,
    grant: oneshot::Sender<Slot>,
}

#[derive(Default)]
struct State {
    cap: usize,
    /// Who builds, and with how many commands.
    held: HashMap<AgentId, usize>,
    queue: VecDeque<Waiter>,
}

/// The build slots of one daemon.
#[derive(Default)]
struct Slots(Mutex<State>);

/// A turn to build. Dropping it gives it to the next.
pub(crate) struct Slot {
    slots: Arc<Slots>,
    agent: AgentId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut s = self.slots.0.lock();
            if let Some(n) = s.held.get_mut(&self.agent) {
                *n -= 1;
                if *n == 0 {
                    s.held.remove(&self.agent);
                }
            }
        }
        self.slots.advance();
    }
}

impl Slots {
    /// Hand out what is free, in the order it was asked for.
    fn advance(self: &Arc<Self>) {
        loop {
            let next = {
                let mut s = self.0.lock();
                // Their command was cancelled meanwhile.
                s.queue.retain(|w| !w.grant.is_closed());
                let free = s.held.len() < s.cap;
                let Some(i) = s.queue.iter().position(|w| free || s.held.contains_key(&w.agent)) else { return };
                let Some(w) = s.queue.remove(i) else { return };
                *s.held.entry(w.agent).or_default() += 1;
                w
            };
            // Without the lock: a slot nobody takes any more is dropped here, and comes back through `Drop`.
            let slot = Slot { slots: self.clone(), agent: next.agent };
            drop(next.grant.send(slot));
        }
    }

    fn resize(self: &Arc<Self>, cap: usize) {
        self.0.lock().cap = cap;
        self.advance();
    }

    /// A slot, now or when it is this agent's turn.
    fn ask(self: &Arc<Self>, agent: AgentId, cap: usize) -> oneshot::Receiver<Slot> {
        let (grant, slot) = oneshot::channel();
        {
            let mut s = self.0.lock();
            s.cap = cap;
            s.queue.push_back(Waiter { agent, grant });
        }
        self.advance();
        slot
    }

    fn waits(&self, agent: AgentId) -> bool { self.0.lock().queue.iter().any(|w| w.agent == agent && !w.grant.is_closed()) }
}

/// The slots of each daemon (tests run several in one process).
static ALL: Mutex<Vec<(Weak<Core>, Arc<Slots>)>> = Mutex::new(Vec::new());

fn slots(core: &Arc<Core>) -> Arc<Slots> {
    let mut all = ALL.lock();
    all.retain(|(c, _)| c.strong_count() > 0);
    if let Some((_, s)) = all.iter().find(|(c, _)| std::ptr::eq(c.as_ptr(), Arc::as_ptr(core))) {
        return s.clone();
    }
    let s = Arc::new(Slots::default());
    all.push((Arc::downgrade(core), s.clone()));
    s
}

/// Does this agent wait for its turn to build? That is a sign of life.
pub(crate) fn waits(core: &Core, agent: AgentId) -> bool {
    let mine = ALL.lock().iter().find(|(c, _)| std::ptr::eq(c.as_ptr(), core)).map(|(_, s)| s.clone());
    mine.is_some_and(|s| s.waits(agent))
}

/// The turn of `agent` to run `command`: waited for when the command is heavy and the agent works for a running workflow,
/// `None` when nobody has to wait for it. Keep it as long as the command runs.
pub(crate) async fn turn(core: &Arc<Core>, agent: AgentId, command: &str) -> Option<Slot> {
    if !crate::workflow::room::employs(core, agent) || !heavy(command) {
        return None;
    }
    let slots = slots(core);
    let mut slot = slots.ask(agent, cap(core));
    if let Ok(s) = slot.try_recv() {
        return Some(s);
    }
    let _said = crate::workflow::room::Noted::new(core, agent, NOTE);
    loop {
        tokio::select! {
            s = &mut slot => return s.ok(),
            _ = tokio::time::sleep(LOOK) => {
                if !crate::workflow::room::employs(core, agent) {
                    return None;
                }
                slots.resize(cap(core));
            }
        }
    }
}

/// Claude Code may run a heavy command now, which nobody here sees end: the slot stays out until its agent leaves the
/// tool. Call it before the answer goes out.
pub(crate) fn lend(core: &Arc<Core>, agent: AgentId, slot: Slot) {
    let mut events = core.bus.subscribe();
    let state = move |core: &Core| core.agent_rt(agent).filter(|rt| rt.handle.is_alive()).map(|rt| rt.handle.info().state);
    let runs = |s: &AgentState| matches!(s, AgentState::RunningTool { .. });
    let mut begun = state(core).is_some_and(|s| runs(&s));
    let (weak, longest) = (Arc::downgrade(core), core.cfg.swarm.build_slot);
    tokio::spawn(async move {
        let _slot = slot;
        let end = tokio::time::Instant::now() + longest;
        let begins = (tokio::time::Instant::now() + BEGINS).min(end);
        loop {
            let ev = tokio::select! {
                ev = events.recv() => ev,
                _ = tokio::time::sleep_until(if begun { end } else { begins }) => return,
            };
            match ev {
                Ok(Event::AgentUpserted(i)) if i.id == agent => {
                    if runs(&i.state) {
                        begun = true;
                    } else if begun {
                        return;
                    }
                }
                Ok(Event::AgentRemoved { id, .. }) if id == agent => return,
                Ok(_) => {}
                // Something was missed: what is true now decides.
                Err(RecvError::Lagged(_)) => match weak.upgrade().and_then(|c| state(&c)) {
                    Some(s) if runs(&s) => begun = true,
                    _ => return,
                },
                Err(RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_tests_and_installs_are_heavy_and_questions_are_not() {
        for c in [
            "cargo test -p mlc-vcs",
            "cd crates/a && CARGO_TERM_COLOR=never cargo +nightly build --release 2>&1 | tail -20",
            "bash -lc 'cargo check'",
            "cargo --config x=1 clippy --workspace",
            "cargo test -v",
            "cargo my-alias",
            "rustc src/main.rs",
            "xcrun xcodebuild -scheme App build",
            "swift build",
            "swift test --filter Foo",
            "make",
            "make -j8 all",
            "ninja -C out",
            "cmake --build build",
            "go test ./...",
            "./gradlew assembleDebug",
            "mvn -q package",
            "tsc --noEmit",
            "npm ci",
            "npm run build",
            "npm --prefix web test",
            "npm run test:unit -- --run",
            "pnpm install --frozen-lockfile",
            "pnpm vitest run",
            "yarn",
            "yarn typecheck",
            "bun test",
            "npx tsc -p .",
            "npx playwright test",
            "time timeout 600 cargo nextest run",
        ] {
            assert!(heavy(c), "{c}");
        }
        for c in [
            "ls -la",
            "echo cargo test",
            "grep -rn 'cargo build' docs",
            "git commit -m 'make it build'",
            "cargo --version",
            "cargo fmt",
            "cargo metadata --format-version 1",
            "cargo",
            "rustc -vV",
            "rustc --print sysroot",
            "xcodebuild -list",
            "swift --version",
            "swift package describe",
            "make -n all",
            "make clean",
            "go env GOPATH",
            "go fmt ./...",
            "gradle tasks",
            "npm -v",
            "npm ls",
            "npm run dev",
            "npm start",
            "yarn dev",
            "yarn --version",
            "bun run server.ts",
            "npx prettier --write .",
            "npm run build:watch",
            "python3 -m http.server",
            "",
        ] {
            assert!(!heavy(c), "{c}");
        }
    }

    #[test]
    fn the_automatic_number_follows_cores_and_memory() {
        let gb = 1u64 << 30;
        assert_eq!(automatic(10, 16 * gb), 2);
        assert_eq!(automatic(8, 8 * gb), 1);
        assert_eq!(automatic(2, 4 * gb), 1);
        assert_eq!(automatic(1, 0), 1);
        assert_eq!(automatic(16, 64 * gb), 4);
        assert_eq!(automatic(24, 32 * gb), 5);
    }

    fn got(rx: &mut oneshot::Receiver<Slot>) -> Option<Slot> { rx.try_recv().ok() }

    #[test]
    fn first_come_first_served_and_nothing_is_lost() {
        let slots = Arc::new(Slots::default());
        let agents: Vec<AgentId> = (0..5).map(|_| AgentId::new()).collect();
        let mut asked: Vec<_> = agents.iter().map(|a| slots.ask(*a, 2)).collect();
        let (a, b) = (got(&mut asked[0]).expect("free"), got(&mut asked[1]).expect("free"));
        assert!(asked[2..].iter_mut().all(|r| got(r).is_none()));
        assert!(slots.waits(agents[2]) && !slots.waits(agents[0]));
        // A second command of an agent that builds does not wait: it would wait for itself.
        let again = got(&mut slots.ask(agents[0], 2)).expect("its own slot");
        drop(a);
        assert!(got(&mut asked[2]).is_none(), "its other command still runs");
        drop(again);
        let c = got(&mut asked[2]).expect("the next in line");
        // The fourth was cancelled while it waited: the fifth is next.
        let mut fifth = asked.pop().expect("five");
        drop(asked.pop());
        drop(b);
        let e = got(&mut fifth).expect("the one after it");
        // One that was granted and never looked at comes back too.
        let f = slots.ask(agents[3], 3);
        assert_eq!(slots.0.lock().held.len(), 3);
        drop(f);
        assert_eq!(slots.0.lock().held.len(), 2);
        drop((c, e));
        assert!(slots.0.lock().held.is_empty() && slots.0.lock().queue.is_empty());
    }

    #[test]
    fn a_new_number_counts_at_once() {
        let slots = Arc::new(Slots::default());
        let mut asked: Vec<_> = (0..4).map(|_| slots.ask(AgentId::new(), 1)).collect();
        let first = got(&mut asked[0]).expect("free");
        slots.resize(3);
        let more: Vec<Slot> = asked[1..].iter_mut().filter_map(got).collect();
        assert_eq!(more.len(), 2);
        // Fewer: nobody is stopped, and nobody starts until there is room again.
        slots.resize(1);
        drop(first);
        assert!(got(&mut asked[3]).is_none());
        drop(more);
        assert!(got(&mut asked[3]).is_some());
    }
}
