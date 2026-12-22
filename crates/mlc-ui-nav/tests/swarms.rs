//! The agents of a workflow on the real nav widgets with the mock's demo run: one row under the orchestrator in the sidebar
//! and in the agents list and one group in the forum, a click lists them, and what is open is kept with the widget.

use gpui::{AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext, Window, div, px, size};
use mlc_protocol::AgentInfo;
use mlc_ui_nav::{AgentsWidget, ForumWidget, NavRow, SidebarWidget};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::Widget as _;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

struct Root {
    sidebar: Entity<SidebarWidget>,
    agents: Entity<AgentsWidget>,
    forum: Option<Entity<ForumWidget>>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let pane = |w: f32| div().w(px(w)).h_full().flex_none();
        div()
            .size_full()
            .flex()
            .child(pane(300.).child(self.sidebar.clone()))
            .child(pane(400.).child(self.agents.clone()))
            .children(self.forum.clone().map(|f| pane(400.).child(f)))
    }
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    cx.run_until_parked();
    // `debug_bounds` wants a name that lives as long as the program.
    let b = cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn a_swarm_folds_in_every_nav_widget(cx: &mut TestAppContext) {
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(src.clone(), cx);
        mlc_ui_nav::register(cx);
        store
    });
    let wait = |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&AppStore) -> bool| {
        for _ in 0..600 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what}");
    };
    wait(cx, "connected", &|s| !s.agents.is_empty() && s.workflows.loaded);
    let owner = store.read_with(cx, |s, _| s.agents.values().filter(|a| a.meta.parent.is_none() && a.room.thread.is_none()).min_by_key(|a| (a.created_ms, a.id)).unwrap().clone());
    let id = src.demo_workflow(owner.id).unwrap();
    let worker = |s: &AppStore| -> Vec<AgentInfo> { s.agents.values().filter(|a| a.meta.workflow.as_ref().is_some_and(|w| w.id == id)).cloned().collect() };
    wait(cx, "agents of the workflow", &|s| {
        let w = worker(s);
        !w.is_empty() && s.workflow(&id).is_some() && w.iter().all(|a| a.room.thread.is_some_and(|t| s.thread(a.room.channel, t).is_some()))
    });
    let workers = store.read_with(cx, |s, _| worker(s));
    let posts = workers[0].room.channel;
    store.update(cx, |s, cx| s.select_room(Some(owner.room), cx));

    let (root, vcx) = cx.add_window_view(|w, cx| Root {
        sidebar: cx.new(|cx| SidebarWidget::new(Value::Null, w, cx)),
        agents: cx.new(|cx| AgentsWidget::new(Value::Null, w, cx)),
        forum: Some(cx.new(|cx| ForumWidget::new(json!({"forum": posts.to_string()}), w, cx))),
    });
    vcx.simulate_resize(size(px(1100.), px(1400.)));
    vcx.run_until_parked();
    let (sidebar, forum) = root.read_with(vcx, |r, _| (r.sidebar.clone(), r.forum.clone().unwrap()));
    let listed = |cx: &mut VisualTestContext, swarm: bool| {
        cx.update(|_, cx| sidebar.read(cx).rows(cx)).into_iter().filter(|r| if swarm { matches!(r, NavRow::Swarm { .. }) } else { r.room().is_some_and(|room| workers.iter().any(|w| w.room == room)) }).count()
    };

    // Sidebar: right below the orchestrator's room.
    let rows = vcx.update(|_, cx| sidebar.read(cx).rows(cx));
    let at = rows.iter().position(|r| r.room() == Some(owner.room)).expect("the orchestrator's row");
    let NavRow::Swarm { label, collapsed, .. } = &rows[at + 1] else { panic!("no row of the workflow: {:?}", rows[at + 1]) };
    assert!(*collapsed && label.contains(&format!(": {} agent", workers.len())) && label.ends_with(" at work"), "{label}");
    assert_eq!((listed(vcx, true), listed(vcx, false)), (1, 0));
    click(vcx, &format!("nav-swarm-{id}"));
    assert_eq!(listed(vcx, false), workers.len());
    let saved = vcx.update(|_, cx| sidebar.read(cx).save_state(cx));
    assert_eq!(saved["open_workflows"], json!([id]));
    click(vcx, &format!("nav-swarm-{id}"));
    assert_eq!(listed(vcx, false), 0);

    // Agents list and forum: the same row, the same click.
    let first = workers[0].id;
    let shown = |cx: &mut VisualTestContext, selector: String| cx.debug_bounds(Box::leak(selector.into_boxed_str())).is_some();
    assert!(!shown(vcx, format!("agent-card-{first}")));
    click(vcx, &format!("agents-swarm-{id}"));
    assert!(shown(vcx, format!("agent-card-{first}")));
    click(vcx, &format!("agents-swarm-{id}"));
    assert!(!shown(vcx, format!("agent-card-{first}")));

    let card = format!("forum-card-{}", workers[0].room.thread.unwrap());
    assert!(!shown(vcx, card.clone()));
    click(vcx, &format!("forum-swarm-{id}"));
    assert!(shown(vcx, card.clone()));
    assert_eq!(vcx.update(|_, cx| forum.read(cx).save_state(cx))["open_workflows"], json!([id]));
    click(vcx, &format!("forum-swarm-{id}"));

    // The open room stays in sight in all three.
    store.update(vcx, |s, cx| s.select_room(Some(workers[0].room), cx));
    vcx.run_until_parked();
    assert_eq!(listed(vcx, false), 1);
    assert!(shown(vcx, card) && shown(vcx, format!("agent-card-{first}")));

    // It ends: the sidebar moves the row from the orchestrator to the forum of the posts.
    store.update(vcx, |s, cx| {
        s.select_room(Some(owner.room), cx);
        s.cancel_workflow(id.clone(), cx).detach();
    });
    for _ in 0..600 {
        vcx.run_until_parked();
        if store.read_with(vcx, |s, _| s.workflow(&id).unwrap().state.is_finished()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let rows = vcx.update(|_, cx| sidebar.read(cx).rows(cx));
    let at = |what: &dyn Fn(&NavRow) -> bool| rows.iter().position(what);
    let forum_at = at(&|r| matches!(r, NavRow::Forum { id, .. } if *id == posts)).unwrap();
    assert!(at(&|r| matches!(r, NavRow::Swarm { .. })).unwrap() > forum_at);
}
