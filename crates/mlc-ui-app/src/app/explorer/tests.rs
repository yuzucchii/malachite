//! The files widget on the in-memory mock (headless GPUI), plus the test
//! source shared with the terminal tests.
use std::sync::Mutex;

use futures::FutureExt as _;
use futures::channel::mpsc;
use gpui::{TestAppContext, VisualTestContext};
use mlc_ui_state::{BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

use super::*;

type Answer = Box<dyn Fn(&Request) -> Option<Result<Response, String>> + Send + Sync>;

/// The demo mock under another name: it records every request and answers
/// the ones `answer` takes itself (the rest go to the mock).
pub(in crate::app) struct TestSource {
    pub mock: MockSource,
    name: &'static str,
    answer: Answer,
    log: Mutex<Vec<Request>>,
}

impl TestSource {
    pub fn new(name: &'static str, answer: impl Fn(&Request) -> Option<Result<Response, String>> + Send + Sync + 'static) -> Arc<Self> {
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(TestSource { mock, name, answer: Box::new(answer), log: Mutex::new(Vec::new()) })
    }

    /// The requests seen so far that `keep` accepts.
    pub fn requests(&self, keep: impl Fn(&Request) -> bool) -> Vec<Request> { self.log.lock().unwrap().iter().filter(|r| keep(r)).cloned().collect() }
}

impl DataSource for TestSource {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let answer = (self.answer)(&request);
        self.log.lock().unwrap().push(request.clone());
        match answer {
            Some(result) => futures::future::ready(result).boxed(),
            None => self.mock.call(request),
        }
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { self.name }
}

/// Theme, kit and the store on `source` (no `crate::init`: nothing here reads `MLC_HOME`).
pub(in crate::app) fn init_store(source: Arc<dyn DataSource>, cx: &mut TestAppContext) -> Entity<AppStore> {
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        AppStore::init(source, cx)
    });
    pump(cx, |cx| store.read_with(cx, |s, _| s.categories.len() >= 2));
    store
}

/// Run the app until `done` (real time passes too: the mock's and the
/// runner's threads wake the executor from outside).
pub(in crate::app) fn pump(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

pub(in crate::app) fn project(store: &Entity<AppStore>, name: &str, cx: &mut TestAppContext) -> CategoryId {
    store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == name).map(|c| c.id)).expect("demo project")
}

fn open<'a>(store: &Entity<AppStore>, state: Value, cx: &'a mut TestAppContext) -> (Entity<Explorer>, &'a mut VisualTestContext) {
    let store = store.clone();
    let (explorer, vcx) = cx.add_window_view(move |_, cx| Explorer::new(store, state, cx));
    vcx.run_until_parked();
    (explorer, vcx)
}

fn paths(explorer: &Entity<Explorer>, cx: &mut VisualTestContext) -> Vec<String> {
    explorer.read_with(cx, |e, _| e.rows.iter().map(|r| r.path.clone()).collect())
}

fn type_query(explorer: &Entity<Explorer>, query: &str, cx: &mut VisualTestContext) {
    explorer.update(cx, |e, cx| {
        e.searching = true;
        e.search.update(cx, |s, cx| s.set_text(query, cx));
    });
    cx.run_until_parked();
}

#[test]
fn literal_patterns_escape_regex_syntax() {
    assert_eq!(literal_pattern("a.b"), "(?i)a\\.b");
    assert_eq!(literal_pattern("fn main()"), "(?i)fn main\\(\\)");
    assert_eq!(literal_pattern("a.b(c"), r"(?i)a\.b\(c");
}

#[gpui::test]
fn lists_previews_outlines_and_searches_the_mock(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source.clone(), cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);

    // The listing: folders first, `crates` opened, README and Cargo.toml at the root.
    let rows = paths(&explorer, cx);
    assert!(rows.iter().any(|p| p == "README.md") && rows.iter().any(|p| p == "Cargo.toml"), "{rows:?}");
    assert!(rows.iter().any(|p| p == "crates/mlc-cli"), "crates is open: {rows:?}");
    let first_file = rows.iter().position(|p| p == "Cargo.toml").unwrap();
    assert!(rows.iter().position(|p| p == "crates").unwrap() < first_file);
    explorer.read_with(cx, |e, _| assert!(matches!(e.listing, Listing::Ready) && e.files.iter().any(|f| f.path == ".gitignore")));

    // Name search across collapsed folders, then the highlighted preview.
    type_query(&explorer, "MLC-CLIENT/SRC/LIB", cx);
    assert_eq!(paths(&explorer, cx), ["crates/mlc-client/src/lib.rs"]);
    explorer.update(cx, |e, cx| e.open(0, cx));
    pump_view(cx, |cx| explorer.read_with(cx, |e, _| e.preview.as_ref().is_some_and(|p| matches!(p.body, Body::Text(_)))));
    explorer.read_with(cx, |e, _| {
        let Some(Preview { body: Body::Text(code), .. }) = &e.preview else { unreachable!() };
        assert!(code.text.contains("pub struct Client"), "{}", code.text);
        let (line, spans) = code.line(0).unwrap();
        assert!(line.contains("struct Client") && !spans.is_empty(), "{line} is highlighted");
    });

    // The outline lists the file's symbols; picking one shows its line.
    explorer.update(cx, |e, cx| e.toggle_outline(cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| {
        let Some(Outline::Ready(symbols)) = e.preview.as_ref().and_then(|p| p.outline.as_ref()) else { panic!("no outline") };
        assert_eq!(symbols.iter().map(|s| (s.name.as_str(), s.line)).collect::<Vec<_>>(), [("Client", 1), ("status", 4)]);
    });
    explorer.update(cx, |e, cx| e.go_to_line(4, cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(e.preview.as_ref().is_some_and(|p| p.outline.is_none() && p.line == Some(4))));

    // A binary file and a missing one.
    explorer.update(cx, |e, cx| e.open_preview("crates/mlc-ui-theme/assets/icon.png".into(), None, cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(matches!(e.preview.as_ref().unwrap().body, Body::Binary(size) if size > 0)));
    explorer.update(cx, |e, cx| e.open_preview("nope.rs".into(), None, cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(matches!(&e.preview.as_ref().unwrap().body, Body::Failed(e) if e.contains("nope.rs"))));

    // Contents search (debounced) lists matching lines; Enter previews at the hit.
    explorer.update(cx, |e, cx| {
        e.preview = None;
        e.contents = true;
        e.search.update(cx, |s, cx| s.clear(cx));
    });
    type_query(&explorer, "report.contains", cx);
    explorer.read_with(cx, |e, _| assert!(e.grep.loading, "waits for the typing pause"));
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
    let (path, line) = explorer.read_with(cx, |e, _| {
        assert!(!e.grep.loading && e.grep.error.is_none());
        let row = e.rows.first().expect("a hit").clone();
        (row.path, row.hit.expect("a line").0)
    });
    assert_eq!(path, "crates/mlc-cli/tests/cli.rs");
    let grep = source.requests(|r| matches!(r, Request::Grep { .. }));
    assert!(matches!(&grep[..], [Request::Grep { pattern, limit: GREP_LIMIT, .. }] if pattern == r"(?i)report\.contains"), "{grep:?}");
    explorer.update(cx, |e, cx| e.open(0, cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| {
        let preview = e.preview.as_ref().unwrap();
        assert_eq!((preview.path.as_str(), preview.line), (path.as_str(), Some(line)));
        assert!(matches!(&preview.body, Body::Text(code) if code.line(line as usize - 1).unwrap().0.contains("report.contains")));
    });
    type_query(&explorer, "no such text anywhere", cx);
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(e.rows.is_empty() && !e.grep.loading));

    // Saved state keeps the pin and the dotfiles choice.
    explorer.read_with(cx, |e, cx| assert_eq!(e.save_state(cx), json!({ "hidden": true, "category": id.to_string() })));
}

/// Like [`pump`] inside a window.
fn pump_view(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

#[gpui::test]
fn follows_the_selection_and_hides_dotfiles(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let web = project(&store, "website", cx);
    let (explorer, cx) = open(&store, json!({ "category": web.to_string(), "hidden": false }), cx);
    let rows = paths(&explorer, cx);
    assert!(rows.iter().any(|p| p == "package.json") && rows.iter().any(|p| p == "prisma/schema.prisma"), "{rows:?}");
    assert!(!rows.iter().any(|p| p.starts_with('.')), "dotfiles hidden: {rows:?}");
    explorer.update(cx, |e, cx| {
        e.show_hidden = true;
        e.rebuild(cx);
    });
    assert!(paths(&explorer, cx).iter().any(|p| p.starts_with('.')));
    // Unpinned, it shows the selected project (or asks for one).
    let unpinned = cx.new(|cx| Explorer::new(store.clone(), json!({}), cx));
    cx.run_until_parked();
    let selected = store.read_with(cx, |s, _| effective_category(s, None));
    unpinned.read_with(cx, |e, cx| {
        assert_eq!(e.category(), selected);
        assert!(e.save_state(cx).get("category").is_none());
    });
}

#[gpui::test]
fn an_older_mlcd_shows_files_as_unsupported(cx: &mut TestAppContext) {
    let source = TestSource::new("daemon", |r| matches!(r, Request::ListFiles { .. }).then(|| Err("unsupported request: ListFiles".to_owned())));
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    assert!(!store.read_with(cx, |s, _| s.can(ManageAction::ListFiles)));
    explorer.read_with(cx, |e, _| assert!(e.rows.is_empty() && !matches!(e.listing, Listing::Failed(_))));
}

#[gpui::test]
fn listing_errors_show_inline_and_retry(cx: &mut TestAppContext) {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let failing = fail.clone();
    let source = TestSource::new("mock", move |r| {
        (matches!(r, Request::ListFiles { .. }) && failing.load(std::sync::atomic::Ordering::SeqCst)).then(|| Err("Internal: disk on fire".to_owned()))
    });
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    explorer.read_with(cx, |e, _| assert!(matches!(&e.listing, Listing::Failed(m) if m.contains("disk on fire"))));
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    explorer.update(cx, |e, cx| e.load_files(cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(matches!(e.listing, Listing::Ready) && !e.rows.is_empty()));
}

#[gpui::test]
fn the_branch_picker_lists_a_branch_and_previews_from_it(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source.clone(), cx);
    let id = project(&store, "malachite", cx);
    let Ok(Response::Branches(branches)) = source.mock.handle(Request::Branches { category: id }) else { panic!("branches") };
    let Some(branch) = branches.into_iter().map(|b| b.name).find(|n| n != MAIN) else { panic!("the demo has agent branches") };
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    let controls = |cx: &mut VisualTestContext| cx.update(|_, cx| Explorer::controls(&explorer, cx));
    let chosen = |controls: &WidgetControls| {
        let group = controls.menu.iter().find(|g| g.title == "Branch").expect("a group of branches");
        group.items.iter().filter(|i| i.chosen == Some(true)).map(|i| i.label.to_string()).collect::<Vec<_>>()
    };
    let before = controls(cx);
    assert_eq!(chosen(&before), [MAIN]);
    explorer.update(cx, |e, cx| e.open_preview("README.md".into(), None, cx));
    let pick = before.run(&format!("file-branch:{branch}")).expect("the branch is in the menu");
    cx.update(|window, cx| pick(window, cx));
    cx.run_until_parked();
    let after = controls(cx);
    assert_eq!(chosen(&after), [branch.as_str()]);
    assert_eq!(after.context.as_deref(), Some(branch.as_str()), "the header says which branch it is");
    assert!(after.actions.iter().find(|a| a.id == "file-outline").unwrap().disabled, "the outline is of main");
    let on_branch = |r: &Request| match r {
        Request::ListFiles { branch: Some(b), .. } | Request::ReadFile { branch: Some(b), .. } => *b == branch,
        _ => false,
    };
    assert_eq!(source.requests(on_branch).len(), 2, "the listing and the preview come from the branch");
    explorer.read_with(cx, |e, cx| {
        assert!(matches!(e.listing, Listing::Ready) && !e.files.is_empty());
        assert!(matches!(e.preview.as_ref().unwrap().body, Body::Text(_)));
        assert_eq!(e.save_state(cx)["branch"], json!(branch));
    });
    // A restored branch that is gone falls back to main.
    let (restored, cx) = open(&store, json!({ "category": id.to_string(), "branch": "gone/away" }), &mut cx.cx);
    restored.read_with(cx, |e, _| assert!(e.branch.is_none() && matches!(e.listing, Listing::Ready)));
}

/// A preview that was opened at a line is read on from there. Somebody commits: the file is read again, and the line at the
/// top of the view stays there, also when lines came in above it and others changed below it. A line chosen from the outline is still gone to.
#[gpui::test]
fn a_commit_does_not_move_the_preview_that_is_read(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let added = Arc::new(AtomicUsize::new(0));
    let above = added.clone();
    let source = TestSource::new("mock", move |r| match r {
        Request::ReadFile { .. } => {
            let new = (0..above.load(Ordering::SeqCst)).map(|i| format!("new {i}\n"));
            let changed = |i| if i == 290 { format!(", with {} above", above.load(Ordering::SeqCst)) } else { String::new() };
            let text: String = new.chain((1..=300).map(|i| format!("line {i}{}\n", changed(i)))).collect();
            Some(Ok(Response::FileContents(FileContents { path: "notes.txt".into(), branch: None, size: text.len() as u64, text: Some(text), truncated: false })))
        }
        _ => None,
    });
    let store = init_store(source.clone(), cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    cx.simulate_resize(gpui::size(px(500.), px(500.)));
    explorer.update(cx, |e, cx| e.open_preview("notes.txt".into(), Some(200), cx));
    pump_view(cx, |cx| explorer.read_with(cx, |e, _| e.preview.as_ref().is_some_and(|p| matches!(p.body, Body::Text(_)))));
    cx.run_until_parked();
    let scroll = explorer.read_with(cx, |e, _| e.preview.as_ref().unwrap().scroll.clone());
    // The text of the line at the top of the view, and how far it is scrolled out of it.
    let top = |cx: &mut VisualTestContext| {
        let (ix, offset) = scroll.0.borrow().base_handle.logical_scroll_top();
        explorer.read_with(cx, |e, _| {
            let Some(Preview { body: Body::Text(code), .. }) = &e.preview else { panic!("no text") };
            (code.line(ix).unwrap().0.to_owned(), offset)
        })
    };
    let opened: usize = top(cx).0.trim_start_matches("line ").parse().unwrap();
    assert!((170..200).contains(&opened), "it opened at line 200, in the middle: {opened}");
    let middle = scroll.0.borrow().base_handle.bounds().center();
    cx.simulate_event(gpui::ScrollEvent { position: middle, delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1507.))), ..Default::default() });
    let reading = top(cx);
    assert!(reading.0.trim_start_matches("line ").parse::<usize>().unwrap() < opened - 50, "{reading:?}");

    let reads = |source: &TestSource| source.requests(|r| matches!(r, Request::ReadFile { .. })).len();
    for lines in [0, 7, 2] {
        let before = reads(&source);
        added.store(lines, Ordering::SeqCst);
        source.mock.emit(mlc_protocol::Event::Committed {
            category: id,
            changeset: mlc_protocol::ChangesetInfo {
                id: ChangesetId([before as u8; 32]),
                parents: vec![],
                author: mlc_protocol::Author::Human,
                branch: MAIN.into(),
                message: "a commit".into(),
                created_ms: mlc_protocol::now_ms(),
                files_changed: 1,
            },
        });
        pump_view(cx, |cx| reads(&source) > before && explorer.read_with(cx, |e, _| e.preview.as_ref().is_some_and(|p| p._task.is_none())));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert_eq!(top(cx), reading, "with {lines} new lines above");
    }
    explorer.update(cx, |e, cx| e.go_to_line(250, cx));
    cx.run_until_parked();
    assert_ne!(top(cx), reading);
}

#[gpui::test]
fn keyboard_and_menus(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "website", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    cx.update(|window, cx| window.focus(&explorer.read(cx).search.focus_handle(cx), cx));
    let rows = paths(&explorer, cx);
    let prisma = rows.iter().position(|p| p == "prisma").unwrap();
    assert!(rows.contains(&"prisma/schema.prisma".to_owned()), "prisma opens first: {rows:?}");
    // Down moves the cursor; Left on an open folder closes it, Right opens it again.
    explorer.update(cx, |e, _| e.cursor = Some(prisma));
    cx.simulate_keystrokes("left");
    assert!(!paths(&explorer, cx).contains(&"prisma/schema.prisma".to_owned()));
    cx.simulate_keystrokes("right");
    assert!(paths(&explorer, cx).contains(&"prisma/schema.prisma".to_owned()));
    cx.simulate_keystrokes("right");
    assert_eq!(explorer.read_with(cx, |e, _| e.cursor), Some(prisma + 1), "Right enters the folder");
    cx.simulate_keystrokes("left");
    assert_eq!(explorer.read_with(cx, |e, _| e.cursor), Some(prisma), "Left goes back to the parent");
    cx.simulate_keystrokes("home down");
    assert_eq!(explorer.read_with(cx, |e, _| e.cursor), Some(1));
    // Enter on a file previews it; Escape goes back.
    let readme = paths(&explorer, cx).iter().position(|p| p == "README.md").unwrap();
    explorer.update(cx, |e, _| e.cursor = Some(readme));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(explorer.read_with(cx, |e, _| e.preview.as_ref().map(|p| p.path.clone())), Some("README.md".into()));
    // Every menu renders.
    for target in [MenuTarget::Preview, MenuTarget::Row(0), MenuTarget::Row(readme), MenuTarget::Panel] {
        if target != MenuTarget::Preview {
            cx.simulate_keystrokes("escape");
        }
        explorer.update(cx, |e, cx| {
            e.menu = Some((gpui::point(px(40.), px(40.)), target));
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(explorer.read_with(cx, |e, _| e.menu.is_none()), "Escape closes the menu first");
    }
    assert!(explorer.read_with(cx, |e, _| e.preview.is_none()));
    // Cmd-F opens the search; Escape closes it.
    cx.simulate_keystrokes("secondary-f");
    assert!(explorer.read_with(cx, |e, _| e.searching));
    cx.simulate_keystrokes("p r i s m a");
    assert!(paths(&explorer, cx).iter().all(|p| p.contains("prisma")));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    explorer.read_with(cx, |e, cx| assert!(!e.searching && e.search.read(cx).is_empty()));
}

/// Everything that was in the bar is in the header or its one menu, and the body starts with the files. A search field is
/// there only while somebody searches.
#[gpui::test]
fn the_header_has_every_control(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "website", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    let controls = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let controls = cx.update(|_, cx| Explorer::controls(&explorer, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let run = |id: &str, cx: &mut VisualTestContext| {
        let run = controls(cx).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        cx.update(|window, cx| run(window, cx));
    };
    assert!(cx.debug_bounds("file-search").is_none(), "no bar in the body");
    for (id, left) in [("collapse-all", false), ("expand-all", true)] {
        run(id, cx);
        assert_eq!(paths(&explorer, cx).iter().any(|p| p == "prisma/schema.prisma"), left, "{id}");
    }
    run("show-dotfiles", cx);
    assert!(!paths(&explorer, cx).iter().any(|p| p.starts_with('.')));
    assert_eq!(controls(cx).context.as_deref(), Some("no dotfiles"), "what is hidden is said");
    run("show-dotfiles", cx);
    for id in ["reload-files", "show-changes", "open-in-terminal"] {
        assert!(controls(cx).run(id).is_some(), "{id}");
    }
    run("show-search", cx);
    assert!(controls(cx).actions[0].selected && cx.debug_bounds("file-search").is_some());
    run("show-search", cx);
    assert!(!controls(cx).actions[0].selected && cx.debug_bounds("file-search").is_none());
    // A file: its outline is a button, and what its menu had is in the one menu.
    explorer.update(cx, |e, cx| e.open_preview("README.md".into(), None, cx));
    let shown = controls(cx);
    assert_eq!(shown.actions.iter().map(|a| a.id.as_ref()).collect::<Vec<_>>(), ["show-search", "file-outline"]);
    for id in ["copy-path", "copy-contents", "show-symbols", "show-changes", "open-in-terminal"] {
        assert!(shown.run(id).is_some(), "{id}");
    }
    run("copy-path", cx);
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("README.md"));
}

/// Shift+F10 / the Menu key open the selected row's menu under that row (the
/// panel's menu inside the panel without one), wherever the pointer is; a
/// right-click keeps the pointer's position.
#[gpui::test]
fn keyboard_menus_anchor_at_the_row_not_the_pointer(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "website", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    cx.update(|window, cx| window.focus(&explorer.read(cx).search.focus_handle(cx), cx));
    let mouse = gpui::point(px(3.), px(3.));
    cx.simulate_mouse_move(mouse, None, gpui::Modifiers::none());
    let row = 2;
    explorer.update(cx, |e, cx| {
        e.cursor = Some(row);
        cx.notify();
    });
    cx.run_until_parked();
    // The row as laid out (the list's bounds are unscrolled; add its offset).
    let bounds = explorer.read_with(cx, |e, _| {
        let list = e.scroll.0.borrow().base_handle.clone();
        let offset = list.offset();
        list.bounds_for_item(row).map(|b| gpui::Bounds::new(b.origin + offset, b.size)).expect("the row was laid out")
    });
    for keys in ["shift-f10", "menu"] {
        cx.simulate_keystrokes(keys);
        let (position, target) = explorer.read_with(cx, |e, _| e.menu).expect("a menu");
        assert_eq!(target, MenuTarget::Row(row), "{keys}");
        assert_ne!(position, mouse, "{keys}: not at the pointer");
        assert!(position.x > bounds.left() && position.x < bounds.right(), "{keys}: {position:?} not on {bounds:?}");
        assert!((position.y - bounds.bottom()).abs() < px(1.), "{keys}: {position:?} not under {bounds:?}");
        cx.simulate_keystrokes("escape");
        assert!(explorer.read_with(cx, |e, _| e.menu.is_none()));
    }

    // No selected row: the panel's menu, inside the panel.
    explorer.update(cx, |e, cx| {
        e.cursor = None;
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-f10");
    let (position, target) = explorer.read_with(cx, |e, _| e.menu).expect("a menu");
    let panel = explorer.read_with(cx, |e, _| e.panel_bounds.get()).expect("the panel was laid out");
    assert_eq!(target, MenuTarget::Panel);
    assert!(panel.contains(&position) && position != mouse, "{position:?} not in {panel:?}");
    cx.simulate_keystrokes("escape");

    // A right-click opens the row's menu at the pointer.
    let click = bounds.center();
    cx.simulate_mouse_down(click, gpui::MouseButton::Right, gpui::Modifiers::none());
    assert_eq!(explorer.read_with(cx, |e, _| e.menu), Some((click, MenuTarget::Row(row))));
}

/// An mlcd without `ReadFile` / `Outline` gets one-line notes in the preview,
/// not the raw "unsupported request" error, and the outline button is off.
#[gpui::test]
fn an_older_mlcd_explains_previews_and_outlines(cx: &mut TestAppContext) {
    let source = TestSource::new("daemon", |r| {
        matches!(r, Request::ReadFile { .. } | Request::Outline { .. }).then(|| Err("unsupported request".to_owned()))
    });
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    explorer.update(cx, |e, cx| e.open_preview("README.md".into(), None, cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(matches!(&e.preview.as_ref().unwrap().body, Body::Failed(m) if m == NO_READ_FILE)));
    explorer.update(cx, |e, cx| e.toggle_outline(cx));
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(matches!(e.preview.as_ref().unwrap().outline.as_ref(), Some(Outline::Failed(m)) if m == NO_OUTLINE)));
    assert!(!store.read_with(cx, |s, _| s.can(ManageAction::ReadFile) || s.can(ManageAction::Outline)));
}

/// "Copy contents" asks for up to the daemon's 8 MiB bound and says when the
/// copy is cut, the file is binary or the read failed.
#[gpui::test]
fn copy_contents_reads_up_to_the_bound_and_says_what_happened(cx: &mut TestAppContext) {
    let reply: Arc<Mutex<Result<Response, String>>> = Arc::new(Mutex::new(Err("unset".into())));
    let answer = reply.clone();
    let source = TestSource::new("mock", move |r| matches!(r, Request::ReadFile { .. }).then(|| answer.lock().unwrap().clone()));
    let store = init_store(source.clone(), cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    let contents = |text: Option<&str>, size: u64, truncated: bool| {
        Ok(Response::FileContents(FileContents { path: "big.lock".into(), branch: None, text: text.map(str::to_owned), size, truncated }))
    };
    let copy = |result: Result<Response, String>, cx: &mut VisualTestContext| {
        *reply.lock().unwrap() = result;
        cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
        explorer.update(cx, |e, cx| e.copy_contents("big.lock".into(), cx));
        cx.run_until_parked();
        let clipboard = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        let notice = explorer.read_with(cx, |e, _| e.notice.as_ref().map(|n| (n.text.to_string(), n.error)));
        (clipboard, notice)
    };

    let (clipboard, notice) = copy(contents(Some("first part"), 12 * 1024 * 1024 + 512 * 1024, true), cx);
    assert_eq!(clipboard, "first part");
    assert_eq!(notice, Some(("Copied only the first 8 MiB of big.lock: the file is 12.5 MiB.".into(), false)));
    let reads = source.requests(|r| matches!(r, Request::ReadFile { .. }));
    assert!(reads.iter().all(|r| matches!(r, Request::ReadFile { max_bytes: Some(MAX_READ_FILE_LIMIT), .. })), "{reads:?}");

    assert_eq!(copy(contents(Some("all of it"), 9, false), cx), ("all of it".into(), None), "a whole copy needs no notice");
    assert_eq!(copy(contents(None, 300, false), cx), ("before".into(), Some(("big.lock is a binary file: nothing was copied.".into(), false))));
    assert_eq!(copy(Err("Internal: disk on fire".into()), cx), ("before".into(), Some(("Could not copy big.lock: Internal: disk on fire".into(), true))));
    // The notice renders in the list and in the preview, and can be dismissed.
    explorer.update(cx, |e, cx| e.open_preview("README.md".into(), None, cx));
    cx.run_until_parked();
    explorer.update(cx, |e, cx| {
        e.notice = None;
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(mib(MAX_READ_FILE_LIMIT), "8 MiB");

    // An answer that arrives once another project is shown leaves no notice there.
    let other = store.read_with(cx, |s, _| s.categories.iter().map(|c| c.id).find(|c| *c != id)).unwrap();
    *reply.lock().unwrap() = Err("Internal: late".into());
    explorer.update(cx, |e, cx| {
        e.copy_contents("big.lock".into(), cx);
        e.pinned = Some(other);
        e.sync(cx);
    });
    cx.run_until_parked();
    explorer.read_with(cx, |e, _| assert!(e.category() == Some(other) && e.notice.is_none()));
}

/// The terminal runs in the project folder on disk: on a branch, "Open in
/// terminal" is off for files and folders (they may not be there).
#[gpui::test]
fn open_in_terminal_is_off_on_a_branch(cx: &mut TestAppContext) {
    let source = TestSource::new("mock", |_| None);
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    let file = ("crates/mlc-cli/src/main.rs".to_owned(), true);
    let folder = ("crates/mlc-cli".to_owned(), false);
    explorer.update(cx, |e, _| {
        assert_eq!(e.terminal_folder(Some(&file)).as_deref(), Some("crates/mlc-cli/src"));
        assert_eq!(e.terminal_folder(Some(&folder)).as_deref(), Some("crates/mlc-cli"));
        assert_eq!(e.terminal_folder(None).as_deref(), Some(""));
        e.branch = Some("agent/x".into());
        assert_eq!(e.terminal_folder(Some(&file)), None);
        assert_eq!(e.terminal_folder(Some(&folder)), None);
        assert_eq!(e.terminal_folder(None).as_deref(), Some(""), "the project folder itself is fine");
    });
    // The menu renders with the item off.
    explorer.update(cx, |e, cx| {
        e.menu = Some((gpui::point(px(40.), px(40.)), MenuTarget::Row(0)));
        cx.notify();
    });
    cx.run_until_parked();
}

/// The lines of a previewed file are selected and copied as they are in the file: tabs, the end of a line that is shown
/// cut, lines that are not on screen, no line numbers.
#[gpui::test]
fn a_file_is_copied_as_it_is(cx: &mut TestAppContext) {
    use mlc_ui_kit::select::probe::*;
    let long = "x".repeat(5000);
    let file: String = format!("fn first() {{\n\tlet a = 1;\n\n}}\n// {long}\n") + &(0..200).map(|i| format!("\tline {i}\n")).collect::<String>();
    let answer = file.clone();
    let source = TestSource::new("mock", move |request| match request {
        Request::ReadFile { path, .. } => Some(Ok(Response::FileContents(FileContents { path: path.clone(), branch: None, text: Some(answer.clone()), size: 10, truncated: false }))),
        _ => None,
    });
    let store = init_store(source, cx);
    let id = project(&store, "malachite", cx);
    let (explorer, cx) = open(&store, json!({ "category": id.to_string() }), cx);
    explorer.update(cx, |e, cx| e.open_preview("src/a.rs".into(), None, cx));
    pump_view(cx, |cx| explorer.read_with(cx, |e, _| e.preview.as_ref().is_some_and(|p| matches!(p.body, Body::Text(_)))));
    let (from, to) = (before(cx, "first"), behind(cx, "let"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "first() {\n\tlet");
    // The number belongs to its line.
    let line = place(cx, "let a");
    clicks(cx, gpui::point(px(30.), line.center().y), 3);
    assert_eq!(copied(cx), "\tlet a = 1;");
    clicks(cx, line.center(), 1);
    press(cx, "a");
    assert_eq!(copied(cx), file.trim_end_matches('\n'));
}
