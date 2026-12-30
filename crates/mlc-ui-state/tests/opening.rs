//! What the store asks when the app opens, and what it waits for (docs/perf.md). An answer takes one round: `Held`
//! keeps every request until the test lets a round pass.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use gpui::{Entity, TestAppContext};
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;

type Answer = oneshot::Sender<Result<Response, String>>;

/// The mock daemon, one round trip away.
struct Held {
    mock: MockSource,
    held: Mutex<Vec<(Request, Answer)>>,
    subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
}

impl Held {
    fn new() -> Arc<Held> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Held { mock, held: Default::default(), subs: Default::default() })
    }

    /// One round: everything asked so far is answered, but what `slow` says stays unanswered.
    fn round(&self, cx: &mut TestAppContext, slow: impl Fn(&Request) -> bool) -> usize {
        let (stay, go): (Vec<_>, Vec<_>) = std::mem::take(&mut *self.held.lock()).into_iter().partition(|(r, _)| slow(r));
        self.held.lock().extend(stay);
        let n = go.len();
        for (request, tx) in go {
            let _ = tx.send(futures::executor::block_on(self.mock.call(request)));
        }
        cx.run_until_parked();
        n
    }

    fn asked(&self, what: impl Fn(&Request) -> bool) -> usize { self.held.lock().iter().filter(|(r, _)| what(r)).count() }

    fn send(&self, ev: SourceEvent) {
        for tx in self.subs.lock().iter() {
            let _ = tx.unbounded_send(ev.clone());
        }
    }
}

impl DataSource for Held {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let (tx, rx) = oneshot::channel();
        self.held.lock().push((request, tx));
        Box::pin(async move { rx.await.unwrap_or_else(|_| Err("dropped".into())) })
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "held" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

/// What looks at files, the network or a repository.
fn slow(r: &Request) -> bool { matches!(r, Request::AuthStatus | Request::ListModels { .. } | Request::PendingMerges { .. }) }

fn shown(cx: &mut TestAppContext, store: &Entity<AppStore>) -> bool {
    store.read_with(cx, |s, _| !s.categories.is_empty() && s.categories.iter().all(|c| !s.channels_of(c.id).is_empty()) && !s.agents.is_empty())
}

/// Rounds until the sidebar is there (at most 10).
fn open(cx: &mut TestAppContext, src: &Held, store: &Entity<AppStore>, slow: impl Fn(&Request) -> bool) -> usize {
    for n in 1..=10 {
        src.round(cx, &slow);
        if shown(cx, store) {
            return n;
        }
    }
    10
}

#[gpui::test]
fn the_sidebar_and_the_room_do_not_wait_for_models_sign_ins_or_merges(cx: &mut TestAppContext) {
    let src = Held::new();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    let rounds = open(cx, &src, &store, slow);
    println!("PERF open: rounds to the sidebar={rounds}, models still on their way");
    assert!(shown(cx, &store), "the sidebar waits for the slow answers");
    // Projects, their channels, the threads of their forums.
    assert_eq!(rounds, 3);

    let room = store.read_with(cx, |s, _| Room::channel(s.channels_of(s.categories[0].id).iter().find(|c| c.kind == ChannelKind::Text).unwrap().id));
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    src.round(cx, slow);
    assert!(store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));

    // They come late and are taken then.
    assert!(store.read_with(cx, |s, _| s.models.is_empty() && s.auth.is_empty()));
    let projects = store.read_with(cx, |s, _| s.categories.len());
    assert_eq!(src.asked(|r| matches!(r, Request::PendingMerges { .. })), projects, "each project once");
    src.round(cx, |_| false);
    assert!(store.read_with(cx, |s, _| !s.models.is_empty() && !s.auth.is_empty()));
}

#[gpui::test]
fn a_late_answer_of_an_older_connection_changes_nothing(cx: &mut TestAppContext) {
    let src = Held::new();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    open(cx, &src, &store, slow);
    let old = std::mem::take(&mut *src.held.lock());
    src.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
    src.send(SourceEvent::Connection(ConnectionState::Connected));
    cx.run_until_parked();
    for (request, tx) in old {
        let _ = tx.send(futures::executor::block_on(src.mock.call(request)));
    }
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.models.is_empty()), "the models of the daemon before");
    for _ in 0..5 {
        src.round(cx, |_| false);
    }
    assert!(store.read_with(cx, |s, _| !s.models.is_empty()));
}

/// Every wake of the store draws the window again.
#[gpui::test]
fn the_shelves_of_all_agents_wake_the_views_once(cx: &mut TestAppContext) {
    let src = Held::new();
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    cx.run_until_parked();
    let shelf = |r: &Request| matches!(r, Request::SkillList { .. });
    open(cx, &src, &store, shelf);
    for _ in 0..5 {
        src.round(cx, shelf);
    }
    let agents = store.read_with(cx, |s, _| s.agents.len());
    assert!(agents > 2);
    assert_eq!(src.asked(shelf), agents);

    let wakes = Rc::new(Cell::new(0));
    let n = wakes.clone();
    let _sub = cx.update(|cx| cx.observe(&store, move |_, _| n.set(n.get() + 1)));
    // Answers come one after the other.
    for (request, tx) in std::mem::take(&mut *src.held.lock()) {
        let _ = tx.send(futures::executor::block_on(src.mock.call(request)));
        cx.run_until_parked();
    }
    println!("PERF shelves of {agents} agents: wakes={}", wakes.get());
    assert_eq!(wakes.get(), 1);
    store.read_with(cx, |s, _| assert!(s.agents.keys().all(|a| s.shelf_known(*a))));
}
