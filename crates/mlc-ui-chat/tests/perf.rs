//! Work bounds and timings of the chat on a long room (PERF package).
//!
//! The assertions are work bounds (rows built, messages scanned), never
//! wall-clock. The timings are printed (`--nocapture`) and recorded in
//! `docs/perf.md`. CPU side only: layout, prepaint and paint on the test
//! platform; no GPU.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{Entity, Focusable as _, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::*;
use mlc_ui_chat::{ChatWidget, perf};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

struct Rig {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
}

impl DataSource for Rig {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "perf" }
}

/// The perf counters are process-wide and the test harness runs tests in parallel: one test at a time, or a test counts
/// the rows another one builds.
static SERIAL: Mutex<()> = Mutex::new(());

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn body(i: usize) -> String {
    if i % 5 == 0 {
        format!("Message {i}. Here is the patch:\n\n```rust\nfn f{i}(x: u32) -> u32 {{\n    let y = x * {i};\n    y + 1\n}}\n```\n\nAnd a list:\n\n- one\n- two **bold**\n- three `code`")
    } else {
        format!("Message {i}. {}", "The quick brown fox jumps over the lazy dog and keeps going for a while. ".repeat(7))
    }
}

/// A room with `n` messages, opened in a 1000 x 800 window with a focused composer.
fn long_room(cx: &mut TestAppContext, n: usize) -> (Entity<AppStore>, Arc<Rig>, Room, Entity<ChatWidget>, &mut VisualTestContext) {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-perf-home");
    // SAFETY: every test in this binary sets the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rig = Arc::new(Rig { mock, seen: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rig.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    let cat = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id);
    let Ok(Response::Channel(ch)) =
        rig.mock.handle(Request::CreateChannel { category: cat, name: "long".into(), kind: ChannelKind::Text, topic: None })
    else {
        panic!("no channel")
    };
    pump(cx, &store, |s| s.channel(ch.id).is_some());
    let room = Room::channel(ch.id);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.simulate_resize(size(px(1000.), px(800.)));
    pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == mlc_ui_state::LoadState::Loaded));
    // Fill the loaded room the way the daemon does: one `MessageCreated` each.
    for i in 0..n {
        let author = if i % 3 == 0 { Author::Human } else { Author::System };
        rig.mock.emit(Event::MessageCreated(Message {
            id: MessageId::new(),
            category: cat,
            room,
            author,
            created_ms: 1_000_000 + i as u64 * 600_000,
            parts: vec![Part::Text { text: body(i) }],
            status: MessageStatus::Complete,
            place: Default::default(),
        }));
    }
    pump(vcx, &store, |s| s.messages(room).len() >= n);
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    vcx.update(|window, cx| {
        let fh = composer.read(cx).focus_handle(cx);
        window.focus(&fh, cx)
    });
    frame(vcx);
    (store, rig, room, chat, vcx)
}

fn frame(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p) as usize]
}

fn report(name: &str, mut ms: Vec<f64>, before: [u64; 4], after: [u64; 4]) {
    let n = ms.len() as f64;
    let d: Vec<u64> = after.iter().zip(before).map(|(a, b)| a - b).collect();
    println!(
        "PERF {name}: n={} p50={:.2}ms p95={:.2}ms max={:.2}ms | per op: chat renders {:.2}, rows rendered {:.1}, full row rebuilds {:.2}, messages scanned {:.0}",
        ms.len(),
        pct(&mut ms.clone(), 0.5),
        pct(&mut ms.clone(), 0.95),
        pct(&mut ms, 1.0),
        d[0] as f64 / n,
        d[1] as f64 / n,
        d[2] as f64 / n,
        d[3] as f64 / n
    );
}

const MESSAGES: usize = 2000;

#[gpui::test]
fn typing_in_a_long_room(cx: &mut TestAppContext) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_store, _rig, _room, _chat, vcx) = long_room(cx, MESSAGES);
    let before = perf::snapshot();
    let mut ms = Vec::new();
    for _ in 0..120 {
        let t = Instant::now();
        vcx.simulate_input("a");
        frame(vcx);
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let after = perf::snapshot();
    report("typing (120 keys, 2000-message room)", ms, before, after);
    // Typing never rebuilds the transcript's rows from the messages.
    assert_eq!(after[2] - before[2], 0, "keystrokes must not rebuild the rows");
}

#[gpui::test]
fn streaming_into_a_long_room(cx: &mut TestAppContext) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (store, rig, room, _chat, vcx) = long_room(cx, MESSAGES);
    let id = MessageId::new();
    let category = store.read_with(vcx, |s, _| s.category_of_room(room).unwrap());
    rig.mock.emit(Event::MessageCreated(Message {
        id,
        category,
        room,
        author: Author::Human,
        created_ms: u64::MAX / 4,
        parts: vec![Part::Text { text: "start".into() }],
        status: MessageStatus::Streaming,
        place: Default::default(),
    }));
    frame(vcx);
    let before = perf::snapshot();
    let mut ms = Vec::new();
    for i in 0..200 {
        let t = Instant::now();
        rig.mock.emit(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: format!(" word{i}") } });
        frame(vcx);
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let after = perf::snapshot();
    report("streaming (200 deltas, 2000-message room)", ms, before, after);
}


#[gpui::test]
fn row_building_phases(cx: &mut TestAppContext) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (store, _rig, room, _chat, vcx) = long_room(cx, MESSAGES);
    let msgs: Vec<Message> = store.read_with(vcx, |s, _| s.messages(room).to_vec());
    let time = |f: &mut dyn FnMut()| {
        let t = Instant::now();
        for _ in 0..50 {
            f();
        }
        t.elapsed().as_secs_f64() * 1000.0 / 50.0
    };
    let rows = mlc_ui_chat::model::build_rows(&msgs, Some((false, false)));
    let segments = mlc_protocol::timeline::project(&msgs, 0);
    let traj = mlc_ui_chat::model::extract_trajectory(&msgs, &segments);
    let a = time(&mut || drop(mlc_ui_chat::model::build_rows(&msgs, Some((false, false)))));
    let b = time(&mut || drop(mlc_ui_chat::model::extract_trajectory(&msgs, &segments)));
    let c = time(&mut || drop(mlc_ui_chat::model::row_edits(&rows, &rows)));
    let edits = mlc_ui_chat::model::row_edits(&rows, &rows);
    let d = time(&mut || drop(mlc_ui_chat::model::changed_rows(&rows, &rows, &edits)));
    let e = time(&mut || assert!(traj == traj.clone()));
    println!("PERF phases (2000 msgs, {} rows): build_rows {a:.3}ms, extract_trajectory {b:.3}ms, row_edits {c:.3}ms, changed_rows {d:.3}ms, trajectory clone+eq {e:.3}ms", rows.len());
}

/// A drag over the transcript draws the chat once for every character the end moves by, with the rows on screen, like a
/// scroll does: it never builds the rows again and never looks at the rest of the room.
#[gpui::test]
fn selecting_in_a_long_room(cx: &mut TestAppContext) {
    use mlc_ui_kit::select::probe;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_store, _rig, _room, chat, vcx) = long_room(cx, MESSAGES);
    let rows = chat.read_with(vcx, |c, _| c.rows().len());
    let from = probe::before(vcx, "Message 1998");
    let before = perf::snapshot();
    let mut ms = Vec::new();
    vcx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::none());
    for i in 0..200 {
        let to = from + gpui::point(px((i * 37 % 600) as f32), px((i * 11 % 90) as f32 + 4.));
        let t = Instant::now();
        vcx.simulate_mouse_move(to, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.run_until_parked();
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let after = perf::snapshot();
    report("selecting (200 moves, 2000-message room)", ms, before, after);
    assert!(!probe::marked(vcx).is_empty());
    let per_move = |i: usize| (after[i] - before[i]) as f64 / 200.;
    assert_eq!((after[2] - before[2], after[3] - before[3]), (0, 0), "the rows are not built again, no message is looked at");
    assert!(per_move(0) <= 1.1 && per_move(1) <= 30., "one frame of the {rows} rows for a move: {} {}", per_move(0), per_move(1));
    // Moves that stay on the character draw nothing.
    let at = from + gpui::point(px(300.), px(40.));
    vcx.simulate_mouse_move(at, gpui::MouseButton::Left, gpui::Modifiers::none());
    vcx.run_until_parked();
    let before = perf::snapshot();
    for _ in 0..50 {
        vcx.simulate_mouse_move(at, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.run_until_parked();
    }
    assert_eq!(perf::snapshot(), before);
    vcx.simulate_mouse_up(at, gpui::MouseButton::Left, gpui::Modifiers::none());

    // Most of the room, from far above to its end.
    let end = probe::before(vcx, "Message 1998");
    vcx.simulate_click(end, gpui::Modifiers::none());
    let place = vcx.debug_bounds("chat-transcript").unwrap().center();
    for _ in 0..100 {
        vcx.simulate_event(mlc_ui_kit::test_scene::wheel(f32::from(place.x), f32::from(place.y), 3000.));
    }
    vcx.simulate_click(place, gpui::Modifiers::shift());
    let t = Instant::now();
    let text = probe::copied(vcx);
    println!("PERF copying {} KiB of a room, most of it not on screen: {:.1}ms", text.len() / 1024, t.elapsed().as_secs_f64() * 1000.0);
    assert!(text.len() > 300_000, "{}", text.len());
}
