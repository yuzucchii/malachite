//! The gallery (kind "gallery") wired into the app on the mock source: the palette's "Review generated images"
//! (`show_kind`) reuses one tab, "Show images" in the project and agent menus opens a gallery pinned to the
//! project (filtered to the agent), a pinned gallery's state survives the layout, and the titlebar offers
//! "Open Gallery" once when a project's first image arrives with no gallery showing it.

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::attachment::AttachmentSource;
use mlc_protocol::*;
use mlc_ui_app::MalachiteRoot;
use mlc_ui_chat::GalleryWidget;
use mlc_ui_state::{AppStore, MockOptions, MockSource, Surface};
use mlc_ui_workspace::{TabId, WidgetRegistry};
use serde_json::{Value, json};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-gallery-widget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

fn open_root(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, Entity<AppStore>, MockSource, &mut VisualTestContext) {
    test_home();
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| mlc_ui_app::init(Arc::new(src.clone()), cx));
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s: &AppStore, _| s.categories.len() == 2 && !s.agents.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    (root, store, src, vcx)
}

/// (tab id, saved state) of every gallery tab.
fn galleries(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> Vec<(TabId, Value)> {
    cx.update(|_, cx| {
        let dock = root.read(cx).dock().clone();
        dock.read(cx).tabs().into_iter().filter(|t| t.kind_str() == "gallery").map(|t| (t.id(), t.save_state(cx))).collect()
    })
}

fn gallery_widget(root: &Entity<MalachiteRoot>, tab: TabId, cx: &mut VisualTestContext) -> Entity<GalleryWidget> {
    cx.update(|_, cx| {
        let dock = root.read(cx).dock().read(cx);
        dock.tab(tab).and_then(|t| t.widget()).and_then(|w| w.downcast::<GalleryWidget>()).expect("a live gallery")
    })
}

fn menu(root: &Entity<MalachiteRoot>, target: Surface, cx: &mut VisualTestContext) -> Vec<&'static str> {
    cx.update(|window, cx| root.update(cx, |r, cx| r.open_menu(target, point(px(200.), px(200.)), window, cx)));
    cx.run_until_parked();
    root.read_with(cx, |r, _| r.menu_labels())
}

fn activate(root: &Entity<MalachiteRoot>, label: &str, cx: &mut VisualTestContext) {
    let done = cx.update(|window, cx| root.update(cx, |r, cx| r.activate_menu_item(label, window, cx)));
    assert!(done, "menu row {label:?} missing");
    cx.run_until_parked();
}

/// A tiny PNG (1×1, opaque); `salt` trails the end so each call can make a different image.
fn png(salt: u8) -> Vec<u8> {
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
        0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
        0xAE,
    ];
    let mut v = PNG.to_vec();
    v.extend_from_slice(&[0x42, 0x60, 0x82, salt]);
    v
}

/// Post an image into the first text channel of `cat` (as the person, straight to the mock) and wait for the feed.
fn post_image(src: &MockSource, store: &Entity<AppStore>, cat: CategoryId, salt: u8, cx: &mut VisualTestContext) {
    let before = store.read_with(cx, |s, _| s.media_items(cat).len());
    let room = store.read_with(cx, |s, _| Room::channel(s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Text).unwrap().id));
    let Ok(Response::Attachment(a)) =
        src.handle(Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: "sheet.png".into(), data: png(salt) } })
    else {
        panic!("no attachment")
    };
    src.handle(Request::PostMessage { room, text: "front view".into(), attachments: vec![a.id] }).unwrap();
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.media_items(cat).len() > before) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the image never reached the feed");
}

#[gpui::test]
fn the_gallery_is_a_registered_kind_and_the_palette_reuses_one_tab(cx: &mut TestAppContext) {
    let (root, _store, _src, cx) = open_root(cx);
    cx.update(|_, cx| assert!(cx.global::<WidgetRegistry>().contains("gallery")));
    assert!(galleries(&root, cx).is_empty(), "no gallery in the default layout");

    // "Review generated images" is a panel command for the kind.
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_kind("gallery", window, cx)));
    cx.run_until_parked();
    assert_eq!(galleries(&root, cx).len(), 1);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_kind("gallery", window, cx)));
    cx.run_until_parked();
    assert_eq!(galleries(&root, cx).len(), 1, "a second reveal shows the same tab");
}

#[gpui::test]
fn show_images_in_the_project_menu_pins_a_gallery_to_the_project(cx: &mut TestAppContext) {
    let (root, store, _src, cx) = open_root(cx);
    let (first, second) = store.read_with(cx, |s, _| (s.categories[0].id, s.categories[1].id));
    assert!(menu(&root, Surface::Project(second), cx).contains(&"Show images"));
    activate(&root, "Show images", cx);
    let all = galleries(&root, cx);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1["category"], json!(second.to_string()));
    let g = gallery_widget(&root, all[0].0, cx);
    assert_eq!(g.read_with(cx, |g, _| g.category()), Some(second));

    // The same project again reuses the tab; another project gets its own.
    menu(&root, Surface::Project(second), cx);
    activate(&root, "Show images", cx);
    assert_eq!(galleries(&root, cx).len(), 1);
    menu(&root, Surface::Project(first), cx);
    activate(&root, "Show images", cx);
    assert_eq!(galleries(&root, cx).len(), 2);

    // The pinned project is what the layout saves, so a restore shows the same project.
    cx.update(|_, cx| root.update(cx, |r, cx| r.save_now(cx)));
    let layout = cx.update(|_, cx| root.read(cx).dock().read(cx).snapshot(cx));
    let saved = serde_json::to_string(&layout).unwrap();
    assert!(saved.contains(&second.to_string()) && saved.contains("gallery"), "{saved}");
}

#[gpui::test]
fn show_images_in_the_agent_menu_filters_to_the_agent(cx: &mut TestAppContext) {
    let (root, store, _src, cx) = open_root(cx);
    let agent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.meta.fired.is_none()).cloned().unwrap());
    assert!(menu(&root, Surface::Agent(agent.id), cx).contains(&"Show images"));
    activate(&root, "Show images", cx);
    let all = galleries(&root, cx);
    assert_eq!(all.len(), 1);
    let g = gallery_widget(&root, all[0].0, cx);
    assert_eq!(g.read_with(cx, |g, _| (g.category(), g.owner_filter())), (Some(agent.category), Some(agent.id)));

    // The project's entry shows everyone again in the same tab.
    menu(&root, Surface::Project(agent.category), cx);
    activate(&root, "Show images", cx);
    assert_eq!(galleries(&root, cx).len(), 1);
    assert_eq!(g.read_with(cx, |g, _| (g.owner_filter(), g.author_filter())), (None, None));
}

#[gpui::test]
fn show_images_of_a_parent_lists_what_its_image_child_made(cx: &mut TestAppContext) {
    let (root, store, src, cx) = open_root(cx);
    let parent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.meta.fired.is_none()).cloned().unwrap());
    let cat = parent.category;
    // An image child in a room of its own; it posts the picture, the daemon relays it into the parent's room.
    let mut child = parent.clone();
    child.id = AgentId::new();
    child.room = Room::channel(ChannelId::new());
    child.spec.name = "nb".into();
    child.spec.model = "gemini-3.1-flash-image".into();
    child.created_ms += 1;
    child.meta.parent = Some(parent.id);
    child.meta.depth = parent.meta.depth + 1;
    src.emit(Event::AgentUpserted(child.clone()));
    let Ok(Response::Attachment(a)) =
        src.handle(Request::AddAttachment { category: cat, source: AttachmentSource::Bytes { name: "fox.png".into(), data: png(7) } })
    else {
        panic!("no attachment")
    };
    let msg = |room, author, at, text: &str| Message {
        id: MessageId::new(),
        category: cat,
        room,
        author,
        created_ms: at,
        parts: vec![Part::Text { text: text.into() }, Part::Attachment { attachment: a.clone() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    src.emit(Event::MessageCreated(msg(child.room, Author::Agent(child.id), 10, "Here.")));
    src.emit(Event::MessageCreated(msg(parent.room, Author::System, 20, "your helper finished: Here.\nPrompt: a fox")));
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.media_item(cat, &a.id).is_some_and(|i| i.copies.len() == 2)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(store.read_with(cx, |s, _| s.media_item(cat, &a.id).and_then(|i| i.author().copied())), Some(Author::Agent(child.id)));

    menu(&root, Surface::Agent(parent.id), cx);
    activate(&root, "Show images", cx);
    let all = galleries(&root, cx);
    let g = gallery_widget(&root, all[0].0, cx);
    assert!(g.read_with(cx, |g, _| g.visible().contains(&a.id)), "the parent's gallery lists its image child's picture");
}

#[gpui::test]
fn the_first_image_offers_open_gallery_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking(); // the agent that answers the image is a real thread
    let (root, store, src, cx) = open_root(cx);
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    assert_eq!(cx.update(|_, cx| root.read(cx).gallery_offer(cx)), None, "no images, no offer");

    post_image(&src, &store, cat, 1, cx);
    assert_eq!(cx.update(|_, cx| root.read(cx).gallery_offer(cx)), Some(cat));

    // Taking it opens the project's gallery; the offer is over, even when more images come.
    assert!(cx.update(|window, cx| root.update(cx, |r, cx| r.open_offered_gallery(window, cx))));
    cx.run_until_parked();
    let all = galleries(&root, cx);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1["category"], json!(cat.to_string()));
    assert_eq!(cx.update(|_, cx| root.read(cx).gallery_offer(cx)), None);
    let tab = all[0].0;
    cx.update(|window, cx| root.read(cx).dock().clone().update(cx, |d, cx| d.close_tab(tab, window, cx)));
    cx.run_until_parked();
    post_image(&src, &store, cat, 2, cx);
    assert_eq!(cx.update(|_, cx| root.read(cx).gallery_offer(cx)), None, "one offer per project and session");
    assert!(!cx.update(|window, cx| root.update(cx, |r, cx| r.open_offered_gallery(window, cx))));
}

#[gpui::test]
fn no_offer_while_a_gallery_shows_the_project(cx: &mut TestAppContext) {
    let (root, store, src, cx) = open_root(cx);
    let cat = store.read_with(cx, |s, _| s.categories[1].id);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_images(cat, None, window, cx)));
    cx.run_until_parked();
    post_image(&src, &store, cat, 3, cx);
    assert_eq!(cx.update(|_, cx| root.read(cx).gallery_offer(cx)), None);
}
