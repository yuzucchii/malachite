//! Selected text in the whole app: the chat in its dock pane, the context menu and the Edit menu's actions.

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::*;
use mlc_ui_app::MalachiteRoot;
use mlc_ui_kit::select::probe::*;
use mlc_ui_state::{MockOptions, MockSource};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-select-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

/// The app with its default layout; the chat on screen ends with a message of `words`.
fn open<'a>(cx: &'a mut TestAppContext, words: &str) -> (gpui::Entity<MalachiteRoot>, &'a mut VisualTestContext) {
    test_home();
    let source = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| mlc_ui_app::init(source.clone(), cx));
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.categories.len() == 2 && !s.agents.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (root, cx) = cx.add_window_view(MalachiteRoot::new);
    cx.simulate_resize(gpui::size(px(1400.), px(900.)));
    cx.run_until_parked();
    let (category, room) = store.read_with(cx, |s, _| {
        let channel = s.categories.iter().flat_map(|c| s.channels_of(c.id)).find(|c| c.kind == ChannelKind::Text).expect("a text channel");
        (channel.category, Room::channel(channel.id))
    });
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
    source.emit(Event::MessageCreated(Message {
        id: MessageId::new(),
        category,
        room,
        author: Author::Human,
        created_ms: u64::MAX / 4,
        parts: vec![Part::Text { text: words.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }));
    cx.run_until_parked();
    (root, cx)
}

#[gpui::test]
fn a_right_click_offers_copy_and_the_menu_copies(cx: &mut TestAppContext) {
    let (root, cx) = open(cx, "Zebras and quaggas.\n\n```\nlet quagga = 1;\n```");
    let (from, to) = (before(cx, "Zebras"), behind(cx, "quaggas"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "Zebras and quaggas");
    cx.simulate_mouse_down(from, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(from, MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    let labels = root.read_with(cx, |r, _| r.menu_labels());
    assert!(labels[0] == "Copy" && labels.contains(&"Copy message"), "{labels:?}");
    // The first row of the menu, with the mouse. (It opens where the click was.)
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("old".into()));
    let row = mlc_ui_kit::test_scene::a11y_pos(cx, "Copy").expect("the menu row");
    clicks(cx, point(px(row.0 + 20.), px(row.1 + 8.)), 1);
    cx.run_until_parked();
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("Zebras and quaggas"));
    assert!(!root.read_with(cx, |r, _| r.is_menu_open()));
    assert_eq!(copied(cx), "Zebras and quaggas", "and it is still selected");
    // On code: its own rows, below.
    let at = place(cx, "quagga =").origin + point(px(4.), px(6.));
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    let labels = root.read_with(cx, |r, _| r.menu_labels());
    assert_eq!(&labels[..2], ["Copy", "Copy code"]);
}

#[gpui::test]
fn clicks_on_the_text_reach_what_they_are_for(cx: &mut TestAppContext) {
    let (_, cx) = open(cx, "Zebras and [quaggas](https://example.com/quagga).");
    let link = place(cx, "quaggas").center();
    clicks(cx, link, 1);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/quagga"));
    // The Edit menu's "Select All" and "Copy" are the same as the keys.
    let words = place(cx, "Zebras").center();
    clicks(cx, words, 1);
    cx.update(|window, _| window.activate_window());
    cx.dispatch_action(mlc_ui_kit::input::SelectAll);
    cx.dispatch_action(mlc_ui_kit::input::Copy);
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("Zebras and quaggas."));
    // What is typed next goes into the message box, and nothing is selected any more.
    cx.simulate_input("x");
    assert!(marked(cx).is_empty());
}
