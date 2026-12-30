//! The pane header: its buttons as preferences set them (default, customized, fullscreen), the
//! fullscreen button, the double-click option, the secondary click and the header editor, and the
//! collapse at every width (no control ever overlaps another or leaves the header), and what a widget puts there: its
//! context, its two buttons and the one menu behind "⋯".

mod support;

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyView, App, AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
    Render, SharedString, Styled as _, Window, div, point, px,
};
use mlc_ui_workspace::{
    AnyWidget, Axis, DockEvent, HeaderButton, KindTraits, LayoutSnapshot, MenuChoice, MenuGroup, PaneHeaderPrefs, PlacementStyle,
    TreeSnapshot, Widget, WidgetAction, WidgetControls, WidgetRegistry,
};
use serde_json::json;
use support::{Fixture, cmd, setup, snap};

/// Kinds as narrow as the dock allows (its own floor is 120 px).
fn kinds() -> Vec<(&'static str, &'static str, KindTraits)> {
    vec![("counted", "Counted", KindTraits { min_size: Some((100., 100.)), ..Default::default() })]
}

fn one_pane(titles: &[&str]) -> LayoutSnapshot {
    LayoutSnapshot::new(TreeSnapshot::tabs(titles.iter().map(|t| snap("counted", t)).collect()))
}

/// Static selector strings (the harness wants `'static`; a few test strings are fine to leak).
fn sel(selector: impl Into<String>) -> &'static str {
    Box::leak(selector.into().into_boxed_str())
}

fn bounds(f: &mut Fixture, selector: impl Into<String>) -> Option<Bounds<Pixels>> {
    f.vcx.debug_bounds(sel(selector))
}

fn pane(f: &mut Fixture, ix: usize) -> u64 {
    f.pane_ids()[ix].0
}

fn centre(f: &mut Fixture, selector: impl Into<String>) -> gpui::Point<Pixels> {
    let selector = selector.into();
    bounds(f, selector.clone()).unwrap_or_else(|| panic!("`{selector}` is not drawn")).center()
}

fn click(f: &mut Fixture, selector: impl Into<String>) {
    let at = centre(f, selector);
    f.vcx.simulate_click(at, Modifiers::none());
    f.vcx.run_until_parked();
}

fn double_click(f: &mut Fixture, at: gpui::Point<Pixels>) {
    let none = Modifiers::none();
    f.vcx.simulate_event(MouseDownEvent { position: at, modifiers: none, button: MouseButton::Left, click_count: 1, first_mouse: false });
    f.vcx.simulate_event(MouseUpEvent { position: at, modifiers: none, button: MouseButton::Left, click_count: 1 });
    f.vcx.simulate_event(MouseDownEvent { position: at, modifiers: none, button: MouseButton::Left, click_count: 2, first_mouse: false });
    f.vcx.simulate_event(MouseUpEvent { position: at, modifiers: none, button: MouseButton::Left, click_count: 2 });
    f.vcx.run_until_parked();
}

/// A key pressed and released (a keyboard click needs both).
fn press(f: &mut Fixture, key: &'static str) {
    let keystroke = gpui::Keystroke::parse(key).unwrap();
    f.vcx.simulate_event(gpui::KeyDownEvent { keystroke: keystroke.clone(), is_held: false, prefer_character_input: false });
    f.vcx.simulate_event(gpui::KeyUpEvent { keystroke });
    f.vcx.run_until_parked();
}

fn set_width(f: &mut Fixture, width: f32) {
    f.shell.update(f.vcx, |shell, cx| {
        shell.size.0 = px(width);
        cx.notify();
    });
    f.vcx.run_until_parked();
}

fn prefs(f: &mut Fixture) -> PaneHeaderPrefs {
    f.read(|d, _| d.header_prefs().clone())
}

/// Every button in the header, the arrows too (they are off until someone turns them on).
fn every_button() -> PaneHeaderPrefs {
    let mut prefs = PaneHeaderPrefs::default();
    for button in HeaderButton::ALL {
        prefs.set_visible(button, true);
    }
    prefs
}

fn set_prefs(f: &mut Fixture, prefs: PaneHeaderPrefs) {
    f.update(|d, _, cx| d.set_header_prefs(prefs, cx));
}

fn events(f: &mut Fixture) -> (Rc<RefCell<Vec<DockEvent>>>, gpui::Subscription) {
    f.record_events()
}

fn arrow(pane: u64, name: &str) -> String {
    format!("dock-arrow:{pane}:{name}")
}

/// Whether the control is drawn and lies inside the header.
fn drawn(f: &mut Fixture, selector: impl Into<String>) -> bool {
    bounds(f, selector).is_some()
}

// ── a widget with a toolbar of a chosen width ──────────────────────────────────────────────────

struct Bar(f32);

impl Render for Bar {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().flex_none().w(px(self.0)).h(px(24.))
    }
}

struct Tooled {
    bar: Entity<Bar>,
}

impl Widget for Tooled {
    fn kind(&self) -> SharedString {
        "tooled".into()
    }
    fn title(&self, _: &App) -> SharedString {
        "Tooled".into()
    }
    fn toolbar(&self) -> Option<AnyView> {
        Some(self.bar.clone().into())
    }
}

impl Render for Tooled {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full()
    }
}

fn register_tooled(f: &mut Fixture, tools: f32) {
    f.vcx.update(|_, cx| {
        cx.default_global::<WidgetRegistry>().register_with(
            "tooled",
            "Tooled",
            KindTraits { min_size: Some((100., 100.)), ..Default::default() },
            move |_, _, cx| AnyWidget::new(cx.new(|cx| Tooled { bar: cx.new(|_| Bar(tools)) })),
        );
    });
}

// ── a widget with controls ──────────────────────────────────────────────────────────────────────

type Log = Rc<RefCell<Vec<String>>>;

/// Three actions (one more than there are buttons), a "View" of two, and `many` entries more.
struct Listed {
    context: &'static str,
    grid: bool,
    many: usize,
    log: Log,
}

impl Widget for Listed {
    fn kind(&self) -> SharedString {
        "listed".into()
    }
    fn title(&self, _: &App) -> SharedString {
        "Listed".into()
    }
    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let say = |what: &'static str| {
            let log = me.log.clone();
            move |_: &mut Window, _: &mut App| log.borrow_mut().push(what.to_string())
        };
        let view = |grid: bool| {
            let this = this.clone();
            move |_: &mut Window, cx: &mut App| {
                this.update(cx, |me, cx| {
                    me.grid = grid;
                    cx.notify();
                })
            }
        };
        WidgetControls {
            context: Some(me.context.into()),
            actions: vec![
                WidgetAction::new("w-search", "s", "Search", say("search")).keys("Ctrl+F"),
                WidgetAction::new("w-new", "n", "New agent", say("new")),
                WidgetAction::new("w-third", "t", "Third", say("third")),
            ],
            menu: vec![
                MenuGroup::new("View", vec![MenuChoice::choose("w-list", "List", !me.grid, view(false)), MenuChoice::choose("w-grid", "Grid", me.grid, view(true))]),
                MenuGroup::new("", (0..me.many).map(|i| MenuChoice::act(format!("w-more-{i}"), "m", format!("Entry {i}"), |_, _| {})).collect()),
            ],
        }
    }
}

impl Render for Listed {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full()
    }
}

/// A dock with one [`Listed`]; returns what its entries did.
fn listed<'a>(cx: &'a mut gpui::TestAppContext, context: &'static str, many: usize, width: f32) -> (Fixture<'a>, u64, Log) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::default(), width, 600.);
    let log = Log::default();
    let sink = log.clone();
    f.vcx.update(|_, cx| {
        cx.default_global::<WidgetRegistry>().register_with(
            "listed",
            "Listed",
            KindTraits { min_size: Some((100., 100.)), ..Default::default() },
            move |_, _, cx| {
                let log = sink.clone();
                AnyWidget::new(cx.new(|_| Listed { context, grid: false, many, log }))
            },
        );
    });
    f.update(|d, w, cx| {
        d.open_kind("listed", serde_json::Value::Null, None, w, cx);
    });
    let p = pane(&mut f, 0);
    (f, p, log)
}

fn menu_open(f: &mut Fixture) -> bool {
    let known = f.read(|d, _| d.pane_menu_pane()).is_some();
    assert_eq!(known, drawn(f, "pane-menu"), "what is open is drawn");
    known
}

#[gpui::test]
fn a_widgets_controls_are_in_the_one_row(cx: &mut gpui::TestAppContext) {
    let (mut f, p, log) = listed(cx, "malachite · Live", 0, 900.);
    let bar = bounds(&mut f, format!("dock-bar:{p}")).unwrap();
    let order = ["dock-tab:Listed".to_string(), format!("dock-context:{p}"), "w-search".into(), "w-new".into(), format!("dock-more:{p}"), format!("dock-fullscreen:{p}")];
    let all: Vec<_> = order.iter().map(|s| bounds(&mut f, s.clone()).unwrap_or_else(|| panic!("{s} is not drawn"))).collect();
    assert!(all.windows(2).all(|w| w[0].right() <= w[1].left() + px(0.51)), "{all:?}");
    assert!(all.iter().all(|b| b.top() >= bar.top() && b.bottom() <= bar.bottom()), "{all:?} in {bar:?}");
    assert!(!drawn(&mut f, "w-third"), "two buttons, no more");
    click(&mut f, "w-new");
    assert_eq!(*log.borrow(), ["new"]);
    assert!(!menu_open(&mut f));
}

#[gpui::test]
fn the_menu_has_everything_in_one_level_and_the_pane_at_the_end(cx: &mut gpui::TestAppContext) {
    let (mut f, p, log) = listed(cx, "malachite", 0, 900.);
    click(&mut f, format!("dock-more:{p}"));
    assert!(menu_open(&mut f));
    let order = ["w-third", "w-list", "w-grid", "pane-menu-fullscreen", "pane-menu-duplicate", "pane-menu-beside", "pane-menu-header", "pane-menu-close"];
    let tops: Vec<f32> = order.iter().map(|s| f32::from(bounds(&mut f, *s).unwrap_or_else(|| panic!("{s} is not in the menu")).top())).collect();
    assert!(tops.windows(2).all(|w| w[0] < w[1]), "{order:?} {tops:?}");
    // Under its button, the right edges in line.
    let (button, menu) = (bounds(&mut f, format!("dock-more:{p}")).unwrap(), bounds(&mut f, "pane-menu").unwrap());
    assert!(menu.top() >= button.bottom() && (menu.right() - button.right()).abs() < px(1.), "{menu:?} under {button:?}");
    // Every entry acts and closes the menu: none opens another one.
    click(&mut f, "w-third");
    assert_eq!(*log.borrow(), ["third"]);
    assert!(!menu_open(&mut f));
    click(&mut f, format!("dock-more:{p}"));
    click(&mut f, "w-grid");
    assert!(!menu_open(&mut f));
    // The editor of the header is not a menu, and it takes the place of this one.
    click(&mut f, format!("dock-more:{p}"));
    click(&mut f, "pane-menu-header");
    assert!(!menu_open(&mut f) && drawn(&mut f, "dock-header-editor"));
    f.keys("escape");
    click(&mut f, format!("dock-more:{p}"));
    click(&mut f, "pane-menu-close");
    assert!(f.tab_ids().is_empty());
}

#[gpui::test]
fn in_a_narrow_header_the_buttons_are_the_first_entries_and_the_menu_stays(cx: &mut gpui::TestAppContext) {
    let (mut f, p, log) = listed(cx, "a long context that has no room here at all", 0, 900.);
    let natural = bounds(&mut f, "dock-tab:Listed").unwrap().size.width;
    for width in (140..=900).rev().step_by(4) {
        set_width(&mut f, width as f32);
        let shown = assert_clean(&mut f, p, &format!("{width} px"));
        assert!(shown.contains(&"more".to_string()), "⋯ at {width} px");
        assert_eq!(drawn(&mut f, "w-search"), drawn(&mut f, "w-new"), "the buttons go together ({width} px)");
        // The context gives way before the title does.
        let title = bounds(&mut f, "dock-tab:Listed").unwrap();
        if drawn(&mut f, "w-search") {
            assert!(title.size.width >= natural - px(1.), "{width} px: the title is squeezed to {title:?}");
        }
    }
    assert!(!drawn(&mut f, "w-search"));
    click(&mut f, format!("dock-more:{p}"));
    let tops: Vec<f32> = ["w-search", "w-new", "w-third", "w-list"].iter().map(|s| f32::from(bounds(&mut f, *s).expect("in the menu").top())).collect();
    assert!(tops.windows(2).all(|w| w[0] < w[1]), "{tops:?}");
    click(&mut f, "w-search");
    assert_eq!(*log.borrow(), ["search"]);
}

#[gpui::test]
fn hidden_widget_buttons_are_still_in_the_menu(cx: &mut gpui::TestAppContext) {
    let (mut f, p, _log) = listed(cx, "malachite", 0, 900.);
    let mut hidden = PaneHeaderPrefs::default();
    hidden.set_visible(HeaderButton::WidgetTools, false);
    set_prefs(&mut f, hidden);
    assert!(!drawn(&mut f, "w-search"));
    click(&mut f, format!("dock-more:{p}"));
    assert!(drawn(&mut f, "w-search") && drawn(&mut f, "w-new"));
}

#[gpui::test]
fn the_menu_works_from_the_keyboard(cx: &mut gpui::TestAppContext) {
    let (mut f, p, log) = listed(cx, "malachite", 0, 900.);
    click(&mut f, format!("dock-more:{p}"));
    // Third, List, Grid.
    f.keys("down down down enter");
    assert!(!menu_open(&mut f));
    click(&mut f, format!("dock-more:{p}"));
    f.keys("down enter");
    assert_eq!(*log.borrow(), ["third"]);
    // Escape and the close shortcut close the menu, not the view.
    for keys in ["escape".to_string(), cmd("w")] {
        click(&mut f, format!("dock-more:{p}"));
        assert!(menu_open(&mut f));
        f.keys(&keys);
        assert!(!menu_open(&mut f), "{keys}");
        assert_eq!(f.tab_ids().len(), 1, "{keys}: the view stays");
    }
    // The last entry is above the first.
    click(&mut f, format!("dock-more:{p}"));
    f.keys("up enter");
    assert!(f.tab_ids().is_empty(), "Close view");
}

#[gpui::test]
fn a_long_menu_scrolls_inside_the_window(cx: &mut gpui::TestAppContext) {
    let (mut f, p, _log) = listed(cx, "malachite", 80, 900.);
    let window = f.vcx.update(|w, _| w.viewport_size());
    click(&mut f, format!("dock-more:{p}"));
    let menu = bounds(&mut f, "pane-menu").unwrap();
    assert!(menu.top() >= px(0.) && menu.bottom() <= window.height && menu.right() <= window.width, "{menu:?} in {window:?}");
    let close = bounds(&mut f, "pane-menu-close");
    assert!(close.is_none_or(|b| b.top() >= menu.bottom()), "the end is not in sight yet");
    f.keys("end");
    let close = bounds(&mut f, "pane-menu-close").expect("scrolled to");
    assert!(close.top() >= menu.top() && close.bottom() <= menu.bottom(), "{close:?} in {menu:?}");
}

#[gpui::test]
fn a_hidden_tab_has_no_controls(cx: &mut gpui::TestAppContext) {
    let (mut f, p, _log) = listed(cx, "malachite", 0, 900.);
    f.update(|d, w, cx| {
        d.open_kind("counted", json!({"label": "c"}), Some(d.active_pane()), w, cx);
    });
    assert_eq!(f.pane_ids().len(), 1);
    assert!(!drawn(&mut f, "w-search") && !drawn(&mut f, format!("dock-context:{p}")));
    assert!(drawn(&mut f, format!("dock-more:{p}")), "the pane's own entries");
    click(&mut f, format!("dock-more:{p}"));
    assert!(!drawn(&mut f, "w-third") && drawn(&mut f, "pane-menu-close-group"));
}

// ── what a header shows ────────────────────────────────────────────────────────────────────────

#[gpui::test]
fn a_header_with_every_button_has_them_in_order(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    assert!(!drawn(&mut f, arrow(p, "left")) && drawn(&mut f, format!("dock-grip:{p}")), "no arrows until they are turned on");
    set_prefs(&mut f, every_button());
    let bar = bounds(&mut f, format!("dock-bar:{p}")).expect("the header is drawn");
    assert!((f32::from(bar.size.height) - 50.).abs() < 0.5, "the header is 50 px high: {bar:?}");
    let order = [
        format!("dock-grip:{p}"),
        "dock-tab:a #0".to_string(),
        arrow(p, "left"),
        arrow(p, "up"),
        arrow(p, "down"),
        arrow(p, "right"),
        format!("dock-fullscreen:{p}"),
        format!("dock-close:{p}"),
    ];
    let lefts: Vec<f32> = order.iter().map(|s| f32::from(bounds(&mut f, s.clone()).unwrap_or_else(|| panic!("{s} missing")).left())).collect();
    assert!(lefts.windows(2).all(|w| w[0] < w[1]), "left to right: {order:?} {lefts:?}");
    // One view and nothing of its own: no tools, no caret (the title is the switcher).
    assert!(!drawn(&mut f, format!("dock-tools:{p}")) && !drawn(&mut f, format!("dock-open:{p}")));
    // The close button is the last thing, 10 px from the edge.
    let close = bounds(&mut f, format!("dock-close:{p}")).unwrap();
    assert!((f32::from(bar.right() - close.right()) - 10.).abs() < 1.5, "{close:?} in {bar:?}");
}

#[gpui::test]
fn a_strip_of_two_views_shows_the_caret_and_the_chips_own_close(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 900., 600.);
    let p = pane(&mut f, 0);
    assert!(drawn(&mut f, format!("dock-open:{p}")), "a real strip has the caret");
    assert!(!drawn(&mut f, format!("dock-close:{p}")), "its close button is inside the active tab");
    let active = f.tab_ids()[0].0;
    assert!(drawn(&mut f, format!("dock-tab-close:{active}")));
    // Hiding Close hides the chip's too; the caret and fullscreen stay.
    let mut hidden = PaneHeaderPrefs::default();
    hidden.set_visible(HeaderButton::Close, false);
    set_prefs(&mut f, hidden);
    assert!(!drawn(&mut f, format!("dock-tab-close:{active}")));
    assert!(drawn(&mut f, format!("dock-open:{p}")) && drawn(&mut f, format!("dock-fullscreen:{p}")));
    // Three views collapse into the switcher: the caret goes, the header's own close comes.
    set_prefs(&mut f, PaneHeaderPrefs::default());
    f.update(|d, w, cx| {
        d.open_kind("counted", json!({"label": "c"}), None, w, cx);
    });
    assert!(!drawn(&mut f, format!("dock-open:{p}")));
    assert!(drawn(&mut f, format!("dock-close:{p}")), "a collapsed group closes from the header");
}

#[gpui::test]
fn the_tabbed_placement_style_keeps_the_caret_with_any_number_of_tabs(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b", "c", "d", "e"]), 900., 600.);
    let p = pane(&mut f, 0);
    assert!(!drawn(&mut f, format!("dock-open:{p}")), "five views are the switcher");
    f.update(|d, _, cx| d.set_placement(PlacementStyle::Tabbed, cx));
    assert!(drawn(&mut f, format!("dock-open:{p}")), "tabbed shows every tab and the caret after them");
    assert!(drawn(&mut f, "dock-tab:a #0"), "the shown tab is a chip of the strip");
}

#[gpui::test]
fn customized_headers_follow_the_preferences_in_order_and_visibility(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    let x = |f: &mut Fixture, s: String| f32::from(bounds(f, s.clone()).unwrap_or_else(|| panic!("{s} missing")).left());

    // Fullscreen first, then close; the arrows, the grip hidden.
    let mut custom = PaneHeaderPrefs::default();
    for b in [HeaderButton::MoveLeft, HeaderButton::MoveUp, HeaderButton::MoveDown, HeaderButton::MoveRight, HeaderButton::DragGrip] {
        custom.set_visible(b, false);
    }
    for _ in 0..8 {
        custom.move_up(HeaderButton::Close);
    }
    set_prefs(&mut f, custom.clone());
    for gone in [format!("dock-grip:{p}"), arrow(p, "left"), arrow(p, "up"), arrow(p, "down"), arrow(p, "right")] {
        assert!(!drawn(&mut f, gone.clone()), "{gone} is hidden");
    }
    assert!(x(&mut f, format!("dock-close:{p}")) < x(&mut f, format!("dock-fullscreen:{p}")), "close moved before fullscreen");
    assert_eq!(prefs(&mut f), custom);

    // The saved layout does not carry them.
    let saved = f.read(|d, cx| d.snapshot(cx).to_json());
    assert!(saved.to_string().contains("\"counted\"") && !saved.to_string().contains("fullscreen"), "{saved}");
    // Back to the defaults.
    set_prefs(&mut f, PaneHeaderPrefs::default());
    assert!(drawn(&mut f, format!("dock-grip:{p}")) && !drawn(&mut f, arrow(p, "left")));
    assert!(x(&mut f, format!("dock-fullscreen:{p}")) < x(&mut f, format!("dock-close:{p}")));
}

#[gpui::test]
fn the_app_setting_the_preferences_is_not_an_edit_and_the_editor_is(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let (seen, _sub) = events(&mut f);
    let mut mine = PaneHeaderPrefs::default();
    mine.set_visible(HeaderButton::Fullscreen, false);
    set_prefs(&mut f, mine.clone());
    assert!(seen.borrow().is_empty(), "no event for what the app itself set: {:?}", seen.borrow());
    set_prefs(&mut f, mine);
    assert!(seen.borrow().is_empty());
    // A hand-made value is normalized.
    f.update(|d, _, cx| d.set_header_prefs(PaneHeaderPrefs { buttons: vec![(HeaderButton::Close, false)], double_click_fullscreen: false }, cx));
    assert_eq!(prefs(&mut f).buttons.len(), 9);
    assert!(!prefs(&mut f).is_visible(HeaderButton::Close));
}

// ── fullscreen ─────────────────────────────────────────────────────────────────────────────────

#[gpui::test]
fn the_fullscreen_button_fills_the_dock_and_puts_it_back(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "b")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 1000., 600.);
    let (a, b) = (pane(&mut f, 0), pane(&mut f, 1));
    let live = f.probe.live.get();
    assert!(drawn(&mut f, format!("dock-fullscreen:{a}")) && drawn(&mut f, format!("dock-fullscreen:{b}")));
    assert!(drawn(&mut f, format!("dock-fullscreen-glyph:{a}:enter")), "not fullscreen: the enter icon");

    click(&mut f, format!("dock-fullscreen:{b}"));
    assert_eq!(f.read(|d, _| d.maximized_pane()), Some(f.pane_ids()[1]));
    assert!(!drawn(&mut f, format!("dock-bar:{a}")), "only the fullscreen pane is drawn");
    assert_eq!(f.probe.live.get(), live, "the other widgets are kept");
    // Its header shows the way back: the exit state, wherever the pane is drawn now.
    assert!(drawn(&mut f, format!("dock-fullscreen:{b}")), "the exit button is always there");
    assert!(drawn(&mut f, format!("dock-fullscreen-glyph:{b}:exit")));
    assert!(!drawn(&mut f, format!("dock-fullscreen-glyph:{b}:enter")));
    let bar = bounds(&mut f, format!("dock-bar:{b}")).unwrap();
    assert!((f32::from(bar.size.width) - 1000.).abs() < 1., "it fills the dock: {bar:?}");

    click(&mut f, format!("dock-fullscreen:{b}"));
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
    assert!(drawn(&mut f, format!("dock-bar:{a}")), "the layout is back");
    assert!(drawn(&mut f, format!("dock-fullscreen-glyph:{b}:enter")));
    // Nothing about the layout changed.
    assert_eq!(f.panes(), vec![vec!["a #0"], vec!["b #0"]]);
}

#[gpui::test]
fn the_fullscreen_button_works_from_the_keyboard_and_keeps_focus(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    // Focus the button (a press that ends elsewhere only focuses it), then Enter and Space toggle.
    let at = centre(&mut f, format!("dock-fullscreen:{p}"));
    let none = Modifiers::none();
    f.vcx.simulate_mouse_down(at, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(500.), px(300.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_up(point(px(500.), px(300.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert_eq!(f.read(|d, _| d.maximized_pane()), None, "a press that ends elsewhere is no click");
    press(&mut f, "enter");
    assert_eq!(f.read(|d, _| d.maximized_pane()), Some(f.pane_ids()[0]));
    press(&mut f, "space");
    assert_eq!(f.read(|d, _| d.maximized_pane()), None, "focus stayed on the button: it toggles back");
    press(&mut f, "enter");
    assert!(f.read(|d, _| d.maximized_pane()).is_some());
    // The existing shortcut still works and there is no new Escape binding: Escape does nothing here.
    f.keys("escape");
    assert!(f.read(|d, _| d.maximized_pane()).is_some(), "Escape never leaves fullscreen");
    f.keys("cmd-alt-m");
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
}

#[gpui::test]
fn a_hidden_fullscreen_button_leaves_the_shortcut_and_a_fullscreen_pane_always_shows_the_way_back(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    let mut hidden = PaneHeaderPrefs::default();
    hidden.set_visible(HeaderButton::Fullscreen, false);
    set_prefs(&mut f, hidden);
    assert!(!drawn(&mut f, format!("dock-fullscreen:{p}")));
    f.keys("cmd-alt-m");
    assert!(f.read(|d, _| d.maximized_pane()).is_some(), "the shortcut stays when the button is hidden");
    // Fullscreen (entered some other way): the exit button is there although the person hid the button.
    assert!(drawn(&mut f, format!("dock-fullscreen-glyph:{p}:exit")), "the way back is always shown");
    click(&mut f, format!("dock-fullscreen:{p}"));
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
    assert!(!drawn(&mut f, format!("dock-fullscreen:{p}")), "and hidden again once the pane is back");
    assert!(!prefs(&mut f).is_visible(HeaderButton::Fullscreen), "the preference itself never changed");
}

/// Two views side by side, "a" and "b"; "a" is the first pane.
fn side_by_side(cx: &mut gpui::TestAppContext, width: f32, height: f32) -> Fixture<'_> {
    let half = |label| (0.5, TreeSnapshot::tabs(vec![snap("counted", label)]));
    setup(cx, &kinds(), LayoutSnapshot::new(TreeSnapshot::split(Axis::Horizontal, vec![half("a"), half("b")])), width, height)
}

#[gpui::test]
fn a_view_that_is_opened_or_focused_beside_a_fullscreen_one_is_seen(cx: &mut gpui::TestAppContext) {
    let mut f = side_by_side(cx, 1000., 600.);
    let (a, b) = (f.pane_ids()[0], f.pane_ids()[1]);
    let other = f.tab_titled("b #0");
    let fill = |f: &mut Fixture| {
        f.update(|d, w, cx| d.focus_pane(a, w, cx));
        f.keys("cmd-alt-m");
        assert_eq!(f.read(|d, _| d.maximized_pane()), Some(a));
    };
    let seen = |f: &mut Fixture, how: &str| {
        let active = f.read(|d, _| d.active_pane());
        assert!(drawn(f, format!("dock-bar:{}", active.0)), "{how}: the pane with the focus is drawn");
        assert_ne!(active, a, "{how}");
        assert_eq!(f.read(|d, _| d.maximized_pane()), None, "{how}");
    };
    // One that is open already, in each way it can be asked for.
    fill(&mut f);
    f.update(|d, w, cx| d.activate_tab(other, w, cx));
    seen(&mut f, "its tab");
    fill(&mut f);
    f.update(|d, w, cx| d.focus_pane(b, w, cx));
    seen(&mut f, "its pane");
    // A new one, wherever new views open.
    for style in [PlacementStyle::Split, PlacementStyle::Carousel] {
        f.update(|d, _, cx| d.set_placement(style, cx));
        fill(&mut f);
        f.update(|d, w, cx| d.open_snapshot_placed(snap("counted", "new"), None, Some(mlc_ui_workspace::Direction::Right), w, cx));
        seen(&mut f, "a new view");
        assert_eq!(f.active_title().as_deref(), Some("new #0"));
        f.keys(&cmd("w"));
    }

    // A view that opens in the fullscreen pane is seen there: it stays fullscreen.
    f.update(|d, _, cx| d.set_placement(PlacementStyle::Split, cx));
    fill(&mut f);
    f.update(|d, w, cx| d.open_snapshot_placed(snap("counted", "tab"), None, None, w, cx));
    assert_eq!((f.read(|d, _| d.maximized_pane()), f.active_title().as_deref()), (Some(a), Some("tab #0")));
}

#[gpui::test]
fn an_arrow_that_has_no_room_is_dimmed(cx: &mut gpui::TestAppContext) {
    let mut f = side_by_side(cx, 1000., 600.);
    set_prefs(&mut f, every_button());
    let a = f.pane_ids()[0];
    let state = |f: &mut Fixture, name: &str| {
        let on = drawn(f, format!("dock-arrow-glyph:{}:{name}:on", a.0));
        assert_ne!(on, drawn(f, format!("dock-arrow-glyph:{}:{name}:off", a.0)), "one of the two");
        on
    };
    assert!(state(&mut f, "down") && state(&mut f, "right") && !state(&mut f, "left"));
    // Too low for two views on top of each other: the frame that draws it says so.
    f.shell.update(f.vcx, |shell, cx| {
        shell.size.1 = px(170.);
        cx.notify();
    });
    f.vcx.run_until_parked();
    assert!(!state(&mut f, "down") && state(&mut f, "right"), "beside each other they still fit");
    let before = f.read(|d, cx| d.snapshot(cx));
    click(&mut f, arrow(a.0, "down"));
    assert_eq!(f.read(|d, cx| d.snapshot(cx)), before);

    // Every arrow that looks usable does something, in one pane of several views too.
    f.update(|d, w, cx| d.open_snapshot_placed(snap("counted", "c"), Some(a), None, w, cx));
    assert!(!state(&mut f, "down") && !state(&mut f, "up") && state(&mut f, "right"));
    click(&mut f, arrow(a.0, "right"));
    assert_eq!(f.pane_ids().len(), 3);
}

// ── double-click ───────────────────────────────────────────────────────────────────────────────

#[gpui::test]
fn a_double_click_on_the_header_no_longer_fills_the_dock_unless_asked(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    assert!(!prefs(&mut f).double_click_fullscreen);
    let at = centre(&mut f, format!("dock-header:{p}"));
    double_click(&mut f, at);
    assert_eq!(f.read(|d, _| d.maximized_pane()), None, "the default is no fullscreen on a double-click");
    // A single click does nothing either way.
    let mut opt_in = PaneHeaderPrefs::default();
    opt_in.set_double_click_fullscreen(true);
    set_prefs(&mut f, opt_in);
    f.vcx.simulate_click(at, Modifiers::none());
    f.vcx.run_until_parked();
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
    double_click(&mut f, at);
    assert_eq!(f.read(|d, _| d.maximized_pane()), Some(f.pane_ids()[0]), "the old behaviour, on request");
    // And back.
    let at = centre(&mut f, format!("dock-header:{p}"));
    double_click(&mut f, at);
    assert_eq!(f.read(|d, _| d.maximized_pane()), None);
}

// ── secondary click and the editor ─────────────────────────────────────────────────────────────

#[gpui::test]
fn a_secondary_click_on_the_header_opens_the_panes_menu(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 900., 600.);
    let p = pane(&mut f, 0);
    click(&mut f, format!("dock-more:{p}"));
    let entries = ["fullscreen", "duplicate", "beside", "header", "close", "close-group"].map(|e| format!("pane-menu-{e}"));
    assert!(entries.iter().all(|e| drawn(&mut f, e.clone())), "what ⋯ opens");
    f.keys("escape");
    let at = centre(&mut f, format!("dock-header:{p}"));
    f.vcx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
    f.vcx.simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
    f.vcx.run_until_parked();
    assert!(entries.iter().all(|e| drawn(&mut f, e.clone())), "the same");
    let menu = bounds(&mut f, "pane-menu").unwrap();
    assert!((menu.left() - at.x).abs() < px(1.) && (menu.top() - at.y).abs() < px(1.), "at the pointer: {menu:?}");

    // An empty pane has no view to ask about: the editor opens.
    let mut empty = setup(cx, &kinds(), LayoutSnapshot::default(), 900., 600.);
    let p = pane(&mut empty, 0);
    let at = centre(&mut empty, format!("dock-header:{p}"));
    empty.vcx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
    empty.vcx.run_until_parked();
    assert_eq!(empty.read(|d, _| d.header_editor_pane()), Some(empty.pane_ids()[0]));
    assert!(drawn(&mut empty, "dock-header-editor"));
}

#[gpui::test]
fn the_editor_changes_every_header_at_once_and_announces_each_change(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "b")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 1200., 700.);
    let (a, b) = (pane(&mut f, 0), pane(&mut f, 1));
    let (seen, _sub) = events(&mut f);
    let pane_a = f.pane_ids()[0];
    assert!(f.update(|d, w, cx| d.open_header_editor(pane_a, w, cx)));
    assert_eq!(f.read(|d, _| d.header_editor_pane()), Some(pane_a));
    assert!(drawn(&mut f, "dock-header-editor") && drawn(&mut f, "dock-header-preview"));
    for button in HeaderButton::ALL {
        assert!(drawn(&mut f, format!("dock-editor:show:{}", button.key())), "a switch for {button:?}");
    }
    assert!(drawn(&mut f, "dock-editor:reset") && drawn(&mut f, "dock-editor:double-click"));
    assert!(!drawn(&mut f, "dock-editor:up:drag_grip"), "the grip has no move buttons: it stays at the left");
    assert!(drawn(&mut f, "dock-preview:fullscreen"), "the preview lists the shown buttons");

    // Hide Fullscreen: both headers lose it, the preview too, and the app is told.
    click(&mut f, "dock-editor:show:fullscreen");
    assert!(!drawn(&mut f, format!("dock-fullscreen:{a}")) && !drawn(&mut f, format!("dock-fullscreen:{b}")));
    assert!(!drawn(&mut f, "dock-preview:fullscreen"));
    assert!(!prefs(&mut f).is_visible(HeaderButton::Fullscreen));
    let last = |seen: &Rc<RefCell<Vec<DockEvent>>>| match seen.borrow().last() {
        Some(DockEvent::HeaderPrefsChanged(p)) => p.clone(),
        other => panic!("expected the prefs event, got {other:?}"),
    };
    assert_eq!(last(&seen), prefs(&mut f));
    assert_eq!(seen.borrow().len(), 1);

    // Move Close up: it now comes before the arrows' neighbour in the preview and the header.
    let x = |f: &mut Fixture, s: String| f32::from(bounds(f, s.clone()).unwrap_or_else(|| panic!("{s} missing")).left());
    for _ in 0..8 {
        if drawn(&mut f, "dock-editor:up:close") && f.read(|d, _| d.header_prefs().can_move_up(HeaderButton::Close)) {
            click(&mut f, "dock-editor:up:close");
        }
    }
    assert_eq!(f.read(|d, _| d.header_prefs().visible_right()[0]), HeaderButton::Close);
    assert!(x(&mut f, format!("dock-close:{a}")) > x(&mut f, format!("dock-grip:{a}")), "close leads the right-hand group, after the grip");
    assert!(drawn(&mut f, format!("dock-close:{b}")), "in every pane");
    click(&mut f, "dock-editor:down:close");
    assert!(f.read(|d, _| d.header_prefs().can_move_up(HeaderButton::Close)), "one place down, past a hidden arrow");

    // The double-click switch, then reset.
    click(&mut f, "dock-editor:double-click");
    assert!(prefs(&mut f).double_click_fullscreen);
    click(&mut f, "dock-editor:reset");
    assert!(prefs(&mut f).is_default());
    assert!(drawn(&mut f, format!("dock-fullscreen:{a}")));
    assert!(matches!(seen.borrow().last(), Some(DockEvent::HeaderPrefsChanged(p)) if p.is_default()));

    // Escape closes it and focus goes back to where it was.
    f.keys("escape");
    assert_eq!(f.read(|d, _| d.header_editor_pane()), None);
    assert!(!drawn(&mut f, "dock-header-editor"));
    click(&mut f, format!("dock-fullscreen:{a}"));
    assert!(f.read(|d, _| d.maximized_pane()).is_some(), "the headers work as before");
}

#[gpui::test]
fn the_editor_closes_on_done_outside_clicks_and_when_its_pane_goes(cx: &mut gpui::TestAppContext) {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![(0.5, TreeSnapshot::tabs(vec![snap("counted", "a")])), (0.5, TreeSnapshot::tabs(vec![snap("counted", "b")]))],
    ));
    let mut f = setup(cx, &kinds(), snapshot, 1200., 700.);
    let panes = f.pane_ids();
    f.update(|d, w, cx| d.open_header_editor(panes[0], w, cx));
    click(&mut f, "dock-editor:done");
    assert_eq!(f.read(|d, _| d.header_editor_pane()), None);

    f.update(|d, w, cx| d.open_header_editor(panes[1], w, cx));
    assert!(drawn(&mut f, "dock-header-editor"));
    // A press outside it (on the other pane's title) closes it.
    let at = centre(&mut f, "dock-tab:a #0");
    f.vcx.simulate_click(at, Modifiers::none());
    f.vcx.run_until_parked();
    assert_eq!(f.read(|d, _| d.header_editor_pane()), None);

    // Closing the pane it is under closes it too; a pane that is gone cannot open one.
    f.update(|d, w, cx| d.open_header_editor(panes[1], w, cx));
    f.update(|d, w, cx| d.close_pane(panes[1], w, cx));
    assert_eq!(f.read(|d, _| d.header_editor_pane()), None);
    assert!(!f.update(|d, w, cx| d.open_header_editor(panes[1], w, cx)));
}

#[gpui::test]
fn close_closes_the_editor_and_not_the_view_behind_it(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 1000., 600.);
    let p = f.pane_ids()[0];
    for keys in [cmd("w"), cmd("alt-w")] {
        f.update(|d, w, cx| d.open_header_editor(p, w, cx));
        assert!(drawn(&mut f, "dock-header-editor"));
        f.keys(&keys);
        assert_eq!(f.read(|d, _| d.header_editor_pane()), None, "{keys}");
        assert_eq!(f.panes(), vec![vec!["a #0", "Counted"]], "{keys}: the views are untouched");
    }
    f.keys(&cmd("w"));
    assert_eq!(f.panes()[0].len(), 1, "and then it closes the view");
}

// ── closing stays possible without the button ──────────────────────────────────────────────────

#[gpui::test]
fn a_hidden_close_button_leaves_the_menu_middle_click_and_the_shortcut(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b", "c"]), 900., 600.);
    let mut hidden = PaneHeaderPrefs::default();
    hidden.set_visible(HeaderButton::Close, false);
    set_prefs(&mut f, hidden);
    let p = pane(&mut f, 0);
    assert!(!drawn(&mut f, format!("dock-close:{p}")));
    // The menu still has it.
    let tab = centre(&mut f, "dock-tab:a #0");
    f.vcx.simulate_mouse_down(tab, MouseButton::Right, Modifiers::none());
    f.vcx.run_until_parked();
    assert!(drawn(&mut f, "pane-menu-close"));
    f.keys("escape");
    // Middle click and the keyboard close.
    let tab = centre(&mut f, "dock-tab:a #0");
    f.vcx.simulate_mouse_down(tab, MouseButton::Middle, Modifiers::none());
    f.vcx.run_until_parked();
    assert_eq!(f.tab_ids().len(), 2, "middle click closes");
    f.keys(&cmd("w"));
    assert_eq!(f.tab_ids().len(), 1, "the shortcut closes");
}

// ── every width ────────────────────────────────────────────────────────────────────────────────

const CONTROLS: [&str; 6] = ["grip", "tools", "more", "open", "fullscreen", "close"];

/// Every control of the header drawn right now, as `(name, bounds)`, with the header's own bounds first.
fn controls(f: &mut Fixture, p: u64) -> (Bounds<Pixels>, Vec<(String, Bounds<Pixels>)>) {
    let bar = bounds(f, format!("dock-bar:{p}")).unwrap_or_else(|| panic!("no header"));
    let mut all = Vec::new();
    for name in CONTROLS {
        if let Some(b) = bounds(f, format!("dock-{name}:{p}")) {
            all.push((name.to_string(), b));
        }
    }
    for dir in ["left", "up", "down", "right"] {
        if let Some(b) = bounds(f, arrow(p, dir)) {
            all.push((format!("arrow-{dir}"), b));
        }
    }
    if let Some(b) = bounds(f, format!("dock-tabs:{p}")) {
        all.push(("title".to_string(), b));
    }
    (bar, all)
}

/// Nothing leaves the header and no two controls overlap.
fn assert_clean(f: &mut Fixture, p: u64, context: &str) -> Vec<String> {
    let (bar, all) = controls(f, p);
    let eps = px(0.51);
    for (name, b) in &all {
        assert!(
            b.left() >= bar.left() - eps && b.right() <= bar.right() + eps && b.top() >= bar.top() - eps && b.bottom() <= bar.bottom() + eps,
            "{context}: {name} {b:?} leaves the header {bar:?}"
        );
    }
    for (i, (a_name, a)) in all.iter().enumerate() {
        for (b_name, b) in &all[i + 1..] {
            assert!(
                a.right() <= b.left() + eps || b.right() <= a.left() + eps,
                "{context}: {a_name} {a:?} overlaps {b_name} {b:?}"
            );
        }
    }
    all.into_iter().map(|(name, _)| name).collect()
}

#[gpui::test]
fn no_control_overlaps_or_leaves_the_header_at_any_width(cx: &mut gpui::TestAppContext) {
    // One view, a strip of two, a collapsed group of five, five tabs side by side, and a widget with
    // wide tools: at every width from the dock's narrowest to 900 px.
    for (label, titles, placement) in [
        ("one view", vec!["a"], PlacementStyle::Split),
        ("two views", vec!["a", "b"], PlacementStyle::Split),
        ("five views", vec!["a", "b", "c", "d", "e"], PlacementStyle::Split),
        ("five tabs", vec!["a", "b", "c", "d", "e"], PlacementStyle::Tabbed),
    ] {
        let mut f = setup(cx, &kinds(), one_pane(&titles), 900., 500.);
        f.update(|d, _, cx| d.set_placement(placement, cx));
        let p = pane(&mut f, 0);
        for width in 120..=900 {
            set_width(&mut f, width as f32);
            let shown = assert_clean(&mut f, p, &format!("{label} at {width} px"));
            assert!(shown.contains(&"title".to_string()), "{label} at {width} px: the title is always there");
            // A single view or a collapsed group closes from the header, and that button is never dropped for width.
            if label == "one view" || label == "five views" {
                assert!(shown.contains(&"close".to_string()), "{label} at {width} px: the close button is never dropped for width");
            }
            if width < 300 {
                assert!(!shown.iter().any(|s| s.starts_with("arrow")), "{label} at {width} px: arrows need 300 px");
            }
        }
    }
}

#[gpui::test]
fn wide_widget_tools_give_way_before_the_title_and_the_close_button(cx: &mut gpui::TestAppContext) {
    for tools in [60., 180., 420.] {
        let mut f = setup(cx, &kinds(), LayoutSnapshot::default(), 900., 500.);
        register_tooled(&mut f, tools);
        set_prefs(&mut f, every_button());
        f.update(|d, w, cx| {
            d.open_kind("tooled", serde_json::Value::Null, None, w, cx);
        });
        let p = pane(&mut f, 0);
        for width in 120..=900 {
            set_width(&mut f, width as f32);
            let shown = assert_clean(&mut f, p, &format!("tools {tools} at {width} px"));
            assert!(shown.contains(&"close".to_string()), "tools {tools} at {width} px: close");
            // The tools are shown whole or not at all.
            if let Some(b) = bounds(&mut f, format!("dock-tools:{p}")) {
                assert!(f32::from(b.size.width) >= tools - 0.5, "tools {tools} at {width} px: clipped to {b:?}");
            }
        }
        // Wide enough for everything: all of it is there, the tools included.
        set_width(&mut f, 900.);
        assert!(drawn(&mut f, format!("dock-tools:{p}")) && drawn(&mut f, arrow(p, "left")) && drawn(&mut f, format!("dock-grip:{p}")));
        // Narrow: the arrows go first, then the tools, then the grip; the title and close stay.
        set_width(&mut f, 250.);
        assert!(!drawn(&mut f, arrow(p, "left")), "arrows go below 300 px");
    }
}

/// Walks a header from wide to narrow and returns the groups in the order they were first missing.
fn collapse_order(f: &mut Fixture, p: u64, groups: &[&'static str]) -> Vec<&'static str> {
    let mut gone: Vec<&'static str> = Vec::new();
    for width in (120..=900).rev() {
        set_width(f, width as f32);
        let (_, all) = controls(f, p);
        for name in groups {
            let there = all.iter().any(|(n, _)| n == name || (*name == "arrows" && n.starts_with("arrow")));
            if !there && !gone.contains(name) {
                gone.push(name);
            }
        }
    }
    gone
}

#[gpui::test]
fn the_collapse_order_is_arrows_then_tools_then_grip_then_fullscreen(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::default(), 900., 500.);
    register_tooled(&mut f, 100.);
    f.update(|d, w, cx| {
        d.open_kind("tooled", serde_json::Value::Null, None, w, cx);
    });
    let p = pane(&mut f, 0);
    assert_eq!(collapse_order(&mut f, p, &["arrows", "tools", "grip", "fullscreen", "close"]), ["arrows", "tools", "grip", "fullscreen"]);
}

#[gpui::test]
fn in_a_strip_the_caret_goes_after_the_grip_and_fullscreen_is_kept(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 900., 500.);
    let p = pane(&mut f, 0);
    // The strip has no header close button, so fullscreen has room all the way down to 120 px.
    assert_eq!(collapse_order(&mut f, p, &["arrows", "grip", "open", "fullscreen"]), ["arrows", "grip", "open"]);
    assert!(drawn(&mut f, format!("dock-fullscreen:{p}")));
}

#[gpui::test]
fn text_zoom_does_not_change_what_fits(cx: &mut gpui::TestAppContext) {
    for zoom in [-2, 0, 4] {
        let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 900., 500.);
        f.vcx.update(|_, cx| cx.set_global(mlc_ui_theme::Theme::desktop(zoom, false)));
        let p = pane(&mut f, 0);
        for width in (120..=900).step_by(7) {
            set_width(&mut f, width as f32);
            assert_clean(&mut f, p, &format!("zoom {zoom} at {width} px"));
        }
    }
}

#[gpui::test]
fn arrows_leave_the_header_while_a_drag_is_out_and_come_back(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    set_prefs(&mut f, every_button());
    let p = pane(&mut f, 0);
    assert!(drawn(&mut f, arrow(p, "left")));
    let at = centre(&mut f, format!("dock-header:{p}"));
    let none = Modifiers::none();
    f.vcx.simulate_mouse_down(at, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(at + point(px(12.), px(0.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_move(at + point(px(40.), px(40.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert!(f.read(|d, _| d.dragged_pane()).is_some(), "the header drag started");
    assert!(!drawn(&mut f, arrow(p, "left")) && !drawn(&mut f, arrow(p, "right")), "no arrows while a drag is out");
    assert!(drawn(&mut f, format!("dock-close:{p}")) && drawn(&mut f, format!("dock-fullscreen:{p}")));
    assert_clean(&mut f, p, "during a drag");
    f.vcx.simulate_mouse_up(at + point(px(40.), px(40.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    assert!(drawn(&mut f, arrow(p, "left")), "they are back");
}

#[gpui::test]
fn the_editor_is_operable_from_the_keyboard(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a"]), 1000., 600.);
    let p = pane(&mut f, 0);
    let pane_id = f.pane_ids()[0];
    f.update(|d, w, cx| d.open_header_editor(pane_id, w, cx));
    let next = |f: &mut Fixture| {
        f.vcx.update(|w, cx| w.focus_next(cx));
        f.vcx.run_until_parked();
    };
    // Tab enters it: first the close button of the popover, then the first row's switch.
    next(&mut f);
    next(&mut f);
    assert_eq!(f.read(|d, _| d.header_editor_pane()), Some(pane_id), "tabbing inside keeps it open");
    assert!(drawn(&mut f, format!("dock-grip:{p}")));
    press(&mut f, "space");
    assert!(!prefs(&mut f).is_visible(HeaderButton::DragGrip), "Space on the focused switch toggles it");
    assert!(!drawn(&mut f, format!("dock-grip:{p}")));
    press(&mut f, "enter");
    assert!(prefs(&mut f).is_visible(HeaderButton::DragGrip), "and Enter does too");
    // Escape closes it from wherever focus is inside.
    f.keys("escape");
    assert_eq!(f.read(|d, _| d.header_editor_pane()), None);
}

#[gpui::test]
fn the_active_tab_of_a_long_strip_is_scrolled_into_view(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b", "c", "d", "e"]), 320., 500.);
    f.update(|d, _, cx| d.set_placement(PlacementStyle::Tabbed, cx));
    let p = pane(&mut f, 0);
    let region = bounds(&mut f, format!("dock-tabs:{p}")).expect("the strip");
    for ix in 0..5 {
        let tab = f.tab_ids()[ix];
        f.update(|d, w, cx| d.activate_tab(tab, w, cx));
        f.vcx.run_until_parked();
        let title = f.read(|d, cx| d.tab(tab).unwrap().title(cx).to_string());
        let chip = bounds(&mut f, format!("dock-tab:{title}")).unwrap_or_else(|| panic!("{title} is not drawn"));
        assert!(
            chip.left() >= region.left() - px(1.) && chip.right() <= region.right() + px(1.),
            "tab {ix} ({title}) {chip:?} is outside the strip {region:?}"
        );
    }
}

#[gpui::test]
fn shift_f10_on_the_focused_tab_opens_the_menu_under_the_header(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), one_pane(&["a", "b"]), 900., 600.);
    let p = pane(&mut f, 0);
    // Focus the active chip with a press that ends elsewhere (no click), then the menu key.
    let chip = centre(&mut f, "dock-tab:a #0");
    let none = Modifiers::none();
    f.vcx.simulate_mouse_down(chip, MouseButton::Left, none);
    f.vcx.simulate_mouse_move(point(px(500.), px(400.)), MouseButton::Left, none);
    f.vcx.simulate_mouse_up(point(px(500.), px(400.)), MouseButton::Left, none);
    f.vcx.run_until_parked();
    press(&mut f, "shift-f10");
    let bar = bounds(&mut f, format!("dock-bar:{p}")).unwrap();
    let position = bounds(&mut f, "pane-menu").expect("the keyboard opened the menu").origin;
    assert!(position.y >= bar.bottom() && position.x >= bar.left() && position.x <= bar.right(), "{position:?} is not under the header {bar:?}");
}
