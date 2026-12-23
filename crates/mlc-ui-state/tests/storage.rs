//! Disk space in the store: asked for only when a page asks, kept current by `StorageChanged`, cleaned from one list, and
//! the mock's numbers add up like mlcd's.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::build::caps;
use mlc_protocol::storage::settings;
use mlc_protocol::*;
use mlc_ui_state::*;

/// The mock, with what was asked, a build that can be older, and an answer that can be held back.
struct Daemon {
    mock: MockSource,
    asked: Mutex<Vec<Request>>,
    old: bool,
    /// The next `Request::Storage` is answered when the test says so, with what was known when it was asked.
    hold: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    /// What the mock says, handed on after each call.
    heard: Mutex<mpsc::UnboundedReceiver<SourceEvent>>,
    /// To the store.
    link: Mutex<Option<mpsc::UnboundedSender<SourceEvent>>>,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::Storage { .. } | Request::PlanCleaning { .. } | Request::CleanStorage { .. } | Request::SetSetting { .. }) {
            self.asked.lock().unwrap().push(request.clone());
        }
        let hold = matches!(request, Request::Storage { .. }).then(|| self.hold.lock().unwrap().take()).flatten();
        let answer = futures::executor::block_on(self.mock.call(request));
        while let Ok(e) = self.heard.lock().unwrap().try_recv() {
            if matches!(e, SourceEvent::Event(_)) {
                self.send(e);
            }
        }
        Box::pin(async move {
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            answer
        })
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected)).unwrap();
        *self.link.lock().unwrap() = Some(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
    fn daemon_build(&self) -> Option<BuildInfo> {
        self.mock.daemon_build().map(|mut b| {
            b.caps.retain(|c| !self.old || c != caps::STORAGE_V1);
            b
        })
    }
}

impl Daemon {
    fn send(&self, e: SourceEvent) { self.link.lock().unwrap().as_ref().expect("the store listens").unbounded_send(e).unwrap(); }
}

fn start(cx: &mut TestAppContext, old: bool) -> (Arc<Daemon>, Entity<AppStore>) {
    let options = MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 };
    let mock = MockSource::with_options(options);
    let heard = Mutex::new(mock.events());
    let daemon = Arc::new(Daemon { mock, heard, asked: Mutex::default(), old, hold: Mutex::default(), link: Mutex::default() });
    let store = cx.update(|cx| AppStore::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.agents.len() >= 4 && s.daemon_build.is_some()) {
            return (daemon, store);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("the store never filled");
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn look(cx: &mut TestAppContext, store: &Entity<AppStore>) -> StorageStatus {
    let t = store.update(cx, |s, cx| s.refresh_storage(false, cx));
    run(cx, t).unwrap();
    now(cx, store)
}

fn now(cx: &mut TestAppContext, store: &Entity<AppStore>) -> StorageStatus { store.read_with(cx, |s, _| s.storage.status.clone().expect("known")) }

#[gpui::test]
fn nobody_is_asked_before_a_page_asks(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx, false);
    assert!(daemon.asked.lock().unwrap().is_empty() && store.read_with(cx, |s, _| s.storage.status.is_none()));
    look(cx, &store);
    assert!(matches!(daemon.asked.lock().unwrap()[..], [Request::Storage { refresh: false }]));

    // A new connection asks again: what mlcd counted meanwhile was not heard.
    daemon.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
    cx.run_until_parked();
    daemon.send(SourceEvent::Connection(ConnectionState::Connected));
    for _ in 0..500 {
        cx.run_until_parked();
        if daemon.asked.lock().unwrap().len() > 1 {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("not asked again after a reconnect");
}

#[gpui::test]
fn an_older_daemon_is_not_asked(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx, true);
    let t = store.update(cx, |s, cx| s.refresh_storage(true, cx));
    run(cx, t).unwrap();
    assert!(daemon.asked.lock().unwrap().is_empty());
    assert!(store.read_with(cx, |s, _| !s.can_storage() && s.storage.status.is_none()));
}

#[gpui::test]
fn a_late_answer_does_not_undo_an_event(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx, false);
    let (go, hold) = futures::channel::oneshot::channel();
    *daemon.hold.lock().unwrap() = Some(hold);
    let asked = store.update(cx, |s, cx| s.refresh_storage(false, cx));
    cx.run_until_parked();
    let newer = StorageStatus { bytes: 42, files: 1, ..Default::default() };
    daemon.send(SourceEvent::Event(Event::StorageChanged(newer.clone())));
    cx.run_until_parked();
    let revision = store.read_with(cx, |s, _| s.storage.revision);
    go.send(()).unwrap();
    run(cx, asked).unwrap();
    assert_eq!(now(cx, &store), newer);
    assert_eq!(store.read_with(cx, |s, _| s.storage.revision), revision);
}

#[gpui::test]
fn the_numbers_add_up(cx: &mut TestAppContext) {
    let (_daemon, store) = start(cx, false);
    let st = look(cx, &store);
    let disk = st.disk.clone().unwrap();
    assert_eq!(st.kinds.iter().map(|k| k.kind).collect::<Vec<_>>(), StorageKind::ALL);
    assert_eq!(st.bytes, st.kinds.iter().map(|k| k.bytes).sum::<u64>());
    assert_eq!(st.bytes, st.projects.iter().map(|p| p.bytes).sum::<u64>());
    assert_eq!(st.files, st.kinds.iter().map(|k| k.files).sum::<u64>());
    assert!(st.bytes < disk.used() && disk.free > 0);
    for k in &st.kinds {
        let t = store.update(cx, |s, cx| s.storage_shares(Some(k.kind), None, cx));
        assert_eq!(run(cx, t).unwrap().iter().map(|s| s.bytes).sum::<u64>(), k.bytes, "{:?}", k.kind);
    }
    let project = st.projects.iter().find(|p| p.category.is_some()).unwrap();
    let t = store.update(cx, |s, cx| s.storage_shares(None, project.category, cx));
    assert_eq!(run(cx, t).unwrap().iter().map(|s| s.bytes).sum::<u64>(), project.bytes);
}

#[gpui::test]
fn a_cleaning_frees_what_its_list_said_and_only_once(cx: &mut TestAppContext) {
    let (_daemon, store) = start(cx, false);
    let before = look(cx, &store);
    let t = store.update(cx, |s, cx| s.plan_cleaning(CleanWhat::Caches, cx));
    let plan = run(cx, t).unwrap();
    assert!(plan.bytes > 0 && plan.items.iter().all(|i| i.what == CleanWhat::Caches));
    assert_eq!(now(cx, &store).bytes, before.bytes, "a list removes nothing");

    let t = store.update(cx, |s, cx| s.clean_storage(plan.id.clone(), cx));
    let report = run(cx, t).unwrap();
    assert_eq!((report.bytes, report.removed as usize), (plan.bytes, plan.items.len()));
    let after = now(cx, &store);
    assert_eq!((after.bytes, after.last_clean), (before.bytes - plan.bytes, Some(report)));
    assert!(!after.advice.iter().any(|a| a.action == AdviceAction::Clean { what: CleanWhat::Caches }));

    let t = store.update(cx, |s, cx| s.clean_storage(plan.id, cx));
    assert!(run(cx, t).unwrap_err().contains("make a new one"));
    assert_eq!(now(cx, &store).bytes, after.bytes);
}

#[gpui::test]
fn the_switch_is_written_after_its_limits(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx, false);
    assert!(!look(cx, &store).auto.on, "off until the owner turns it on");
    daemon.asked.lock().unwrap().clear();
    let new = AutoClean { on: true, after_days: 7, below_gb: AutoClean::default().below_gb };
    let t = store.update(cx, |s, cx| s.set_auto_clean(new, cx));
    run(cx, t).unwrap();
    let written: Vec<String> = daemon.asked.lock().unwrap().iter().map(|r| if let Request::SetSetting { key, .. } = r { key.clone() } else { panic!("{r:?}") }).collect();
    assert_eq!(written, [settings::AFTER_DAYS, settings::AUTO]);
    let st = now(cx, &store);
    assert_eq!(st.auto, new);
    assert!(!st.advice.iter().any(|a| a.action == AdviceAction::CleanByItself), "it is on");
    // What mlcd refuses is an error and changes nothing.
    let t = store.update(cx, |s, cx| s.set_auto_clean(AutoClean { after_days: 0, ..new }, cx));
    assert!(run(cx, t).is_err());
    assert_eq!(now(cx, &store).auto, new);
}
