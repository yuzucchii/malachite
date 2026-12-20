//! Settings → Models on the real `init` + `MalachiteRoot` (headless): cmd-7 opens it, the vision and audio helpers
//! list only the models that see or hear on their own route, choosing one (or Off, or Automatic) writes the setting
//! the daemon reads, a refused write says why and puts the control back, PDF text writes "extract"/"off", the
//! filters narrow the model table, favorites come first, an mlcd without helpers gets the controls switched off, and
//! the dialog's header fits eight pages. "The daemon" is the mock behind a wrapper that records every `SetSetting`
//! of the capability keys and can refuse them.
//!
//! The header is measured with the real advances of the embedded Geist and Phosphor fonts ([`geist::Fonts`]): the
//! test text system gives every letter the same width, which says nothing about whether the names fit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, point, px, size};
use mlc_protocol::capability::{HelperChoice, HelperModel};
use mlc_protocol::tuning::settings::{AUDIO_HELPER, FILE_TEXT, IMAGE_MAKER, VISION_HELPER};
use mlc_protocol::{BuildInfo, ProviderId, Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockSource, SourceEvent};
use serde_json::{Value, json};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-models-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

struct Daemon {
    mock: MockSource,
    /// Every `SetSetting` of the `capabilities.*` keys, in order.
    writes: Mutex<Vec<(String, Value)>>,
    refuse: AtomicBool,
    /// An mlcd from before `capabilities.v1` (no build info, so the store estimates).
    old: bool,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if let Request::SetSetting { key, value } = &request
            && key.starts_with("capabilities.")
        {
            if self.refuse.load(Ordering::SeqCst) {
                return Box::pin(async { Err("Internal: the settings table is read-only".to_string()) });
            }
            self.writes.lock().unwrap().push((key.clone(), value.clone()));
        }
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
    fn daemon_build(&self) -> Option<BuildInfo> { if self.old { None } else { self.mock.daemon_build() } }
}

impl Daemon {
    fn new() -> Arc<Self> { Self::build(false) }
    fn old() -> Arc<Self> { Self::build(true) }
    fn build(old: bool) -> Arc<Self> {
        Arc::new(Daemon { mock: MockSource::new(), writes: Mutex::new(Vec::new()), refuse: AtomicBool::new(false), old })
    }
    fn writes(&self, key: &str) -> Vec<Value> {
        self.writes.lock().unwrap().iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect()
    }
    /// What the table holds now.
    fn stored(&self, key: &str) -> Option<Value> {
        match futures::executor::block_on(self.mock.call(Request::GetSetting { key: key.into() })) {
            Ok(Response::Setting(v)) => v,
            other => panic!("GetSetting: {other:?}"),
        }
    }
}

fn model(provider: ProviderId, id: &str) -> Value { serde_json::to_value(HelperChoice::Model(HelperModel::new(provider, id))).unwrap() }

fn open<'a>(cx: &'a mut TestAppContext, daemon: &Arc<Daemon>, page: SettingsPage) -> (Entity<MalachiteRoot>, Entity<AppStore>, &'a mut VisualTestContext) {
    test_home();
    cx.executor().allow_parking();
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.connection.is_connected() && !s.categories.is_empty() && !s.models.is_empty() && s.harness_services().is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1500.), px(900.)));
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(page, w, cx));
    vcx.run_until_parked();
    (root, store, vcx)
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

/// Scroll the Models page until `selector` is inside it (rows below the fold are not hit by a click).
fn reveal(cx: &mut VisualTestContext, selector: &'static str) {
    for _ in 0..40 {
        cx.run_until_parked();
        let page = cx.debug_bounds("settings-page:models").expect("the Models page is open");
        let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
        let below = b.bottom() > page.bottom() - px(24.);
        let above = b.top() < page.top() + px(24.);
        if !below && !above {
            return;
        }
        // In the page's left margin: the page scrolls, not a list inside it.
        let at = point(page.left() + px(6.), page.center().y);
        let delta = if below { px(-120.) } else { px(120.) };
        cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Pixels(point(px(0.), delta)), touch_phase: TouchPhase::Moved, ..Default::default() });
    }
    panic!("`{selector}` cannot be scrolled into view");
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    reveal_if_models(cx, selector);
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

fn reveal_if_models(cx: &mut VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    if selector.starts_with("models:") {
        reveal(cx, selector);
    }
}

/// Click the left or right half of the PDF text control (Extract text | Off).
fn click_file_text(cx: &mut VisualTestContext, off: bool) {
    reveal(cx, "models:file-text");
    let b = cx.debug_bounds("models:file-text").unwrap();
    let x = if off { b.left() + b.size.width * 0.75 } else { b.left() + b.size.width * 0.25 };
    cx.simulate_click(point(x, b.center().y), Modifiers::none());
    cx.run_until_parked();
}

fn known_vision(store: &Entity<AppStore>, cx: &mut VisualTestContext) -> Option<HelperChoice> {
    store.read_with(cx, |s, _| s.known_capability_settings().map(|k| k.vision.clone()))
}

#[gpui::test]
fn cmd_7_opens_the_models_page(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (root, _store, vcx) = open(cx, &daemon, SettingsPage::Usage);
    assert!(shown(vcx, "settings-page:usage") && shown(vcx, "settings-tab:models"));
    vcx.simulate_keystrokes("secondary-7");
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Models));
    assert!(shown(vcx, "settings-page:models") && !shown(vcx, "settings-page:usage"));
    for part in ["models:vision", "models:audio", "models:file-text", "models:web", "models:open-keys", "models:search", "cap-legend"] {
        assert!(shown(vcx, part), "{part}");
    }
    // The tab is there too, and the other shortcuts still work from here.
    click(vcx, "settings-tab:usage");
    assert!(shown(vcx, "settings-page:usage"));
    click(vcx, "settings-tab:models");
    assert!(shown(vcx, "settings-page:models"));
    vcx.simulate_keystrokes("secondary-5");
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Keys));
}

#[gpui::test]
fn the_helper_lists_offer_only_models_that_see_or_hear(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Models);
    click(vcx, "models:vision");
    assert!(shown(vcx, "models:vision:list"));
    assert!(shown(vcx, "models:vision:auto") && shown(vcx, "models:vision:off"));
    // Cheapest first: the priced Gemini Flash leads the models.
    assert!(shown(vcx, "models:vision:hosted:google-vertex/gemini-3.5-flash"));
    assert!(!shown(vcx, "models:vision:custom:mock/echo"), "echo reads text only");

    // The search narrows the list: both Groks match the word, only the one that sees is offered.
    vcx.simulate_input("grok");
    assert!(shown(vcx, "models:vision:xai/grok-4"));
    assert!(!shown(vcx, "models:vision:xai/grok-code-fast-1"), "Grok Code Fast cannot see images");
    assert!(!shown(vcx, "models:vision:auto"), "Automatic and Off are not search results");
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!shown(vcx, "models:vision:list"), "Escape closes the list");
    assert!(shown(vcx, "settings-page:models"), "and only the list");

    click(vcx, "models:vision");
    vcx.simulate_input("mock echo");
    assert!(shown(vcx, "models:vision:empty"));
    click(vcx, "models:vision");
    assert!(!shown(vcx, "models:vision:list"), "the button closes its list");

    // Audio: only Gemini Flash hears among the mock's models.
    click(vcx, "models:audio");
    assert!(shown(vcx, "models:audio:hosted:google-vertex/gemini-3.5-flash"));
    assert!(!shown(vcx, "models:audio:openai/gpt-5") && !shown(vcx, "models:audio:xai/grok-4"));
    assert!(daemon.writes.lock().unwrap().is_empty(), "looking writes nothing");
}

#[gpui::test]
fn choosing_a_helper_writes_the_setting(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    click(vcx, "models:vision");
    vcx.simulate_input("grok");
    click(vcx, "models:vision:xai/grok-4");
    let grok = model(ProviderId::Xai, "grok-4");
    assert_eq!(daemon.writes(VISION_HELPER), vec![grok.clone()]);
    assert_eq!(daemon.stored(VISION_HELPER), Some(grok));
    assert!(!shown(vcx, "models:vision:list"), "choosing closes the list");
    assert_eq!(known_vision(&store, vcx), Some(HelperChoice::Model(HelperModel::new(ProviderId::Xai, "grok-4"))));
    assert!(!shown(vcx, "models:note"));

    // Back to Automatic, with the keyboard: the list opens on the current choice; Home is Automatic.
    click(vcx, "models:vision");
    for _ in 0..12 {
        vcx.simulate_keystrokes("up");
    }
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(daemon.writes(VISION_HELPER).last(), Some(&json!("auto")));
    assert_eq!(known_vision(&store, vcx), Some(HelperChoice::Auto));

    // Choosing what is chosen writes nothing.
    click(vcx, "models:vision");
    click(vcx, "models:vision:auto");
    assert_eq!(daemon.writes(VISION_HELPER).len(), 2);
}

/// The image maker sits next to the vision helper (autonomy.md §8.4): Automatic names what the daemon uses, the
/// list offers only models that make images, and choosing one writes `helpers.image_maker`.
#[gpui::test]
fn the_image_maker_is_chosen_next_to_the_vision_helper(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Models);
    let vision = vcx.debug_bounds("models:vision").expect("vision helper");
    let maker = vcx.debug_bounds("models:image-maker").expect("image maker");
    let audio = vcx.debug_bounds("models:audio").expect("audio helper");
    assert!(vision.top() < maker.top() && maker.top() < audio.top(), "vision, then the image maker, then audio");

    click(vcx, "models:image-maker");
    assert!(shown(vcx, "models:image-maker:list"));
    assert!(shown(vcx, "models:image-maker:auto") && shown(vcx, "models:image-maker:off"));
    assert!(shown(vcx, "models:image-maker:hosted:google-vertex/gemini-3.1-flash-image"));
    assert!(!shown(vcx, "models:image-maker:openai/gpt-5"), "GPT-5 doesn't make images");
    click(vcx, "models:image-maker:hosted:google-vertex/gemini-3.1-flash-image");
    let flash = model(ProviderId::Hosted("google-vertex".into()), "gemini-3.1-flash-image");
    assert_eq!(daemon.stored(IMAGE_MAKER), Some(flash));
    assert!(!shown(vcx, "models:image-maker:list"));
    assert!(!shown(vcx, "models:note"));

    click(vcx, "models:image-maker");
    click(vcx, "models:image-maker:off");
    assert_eq!(daemon.stored(IMAGE_MAKER), Some(json!("off")));
    assert!(daemon.writes.lock().unwrap().is_empty(), "the vision and audio helpers are untouched");
}

#[gpui::test]
fn off_writes_off(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    click(vcx, "models:audio");
    click(vcx, "models:audio:off");
    assert_eq!(daemon.writes(AUDIO_HELPER), vec![json!("off")]);
    assert_eq!(daemon.stored(AUDIO_HELPER), Some(json!("off")));
    assert_eq!(store.read_with(vcx, |s, _| s.harness_services().and_then(|h| h.audio_helper.clone())), None, "nobody transcribes now");

    // Down from Automatic is Off, for the vision helper too.
    click(vcx, "models:vision");
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert_eq!(daemon.writes(VISION_HELPER), vec![json!("off")]);
}

#[gpui::test]
fn a_refused_write_says_why_and_puts_the_control_back(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    daemon.refuse.store(true, Ordering::SeqCst);
    click(vcx, "models:vision");
    vcx.simulate_input("grok");
    click(vcx, "models:vision:xai/grok-4");
    assert!(shown(vcx, "models:note"), "the refusal is said");
    assert_eq!(daemon.stored(VISION_HELPER), None);
    assert_eq!(known_vision(&store, vcx), Some(HelperChoice::Auto));

    // The control went back: choosing Grok 4 again is a change, and it is written now.
    daemon.refuse.store(false, Ordering::SeqCst);
    click(vcx, "models:vision");
    vcx.simulate_input("grok");
    click(vcx, "models:vision:xai/grok-4");
    assert_eq!(daemon.writes(VISION_HELPER), vec![model(ProviderId::Xai, "grok-4")]);
    assert!(!shown(vcx, "models:note"), "a new write clears the note");

    // PDF text the same way.
    daemon.refuse.store(true, Ordering::SeqCst);
    click_file_text(vcx, true);
    assert!(shown(vcx, "models:note"));
    daemon.refuse.store(false, Ordering::SeqCst);
    click_file_text(vcx, true);
    assert_eq!(daemon.writes(FILE_TEXT), vec![json!("off")], "Off was shown as not taken, so it is a change");
}

#[gpui::test]
fn pdf_text_writes_extract_and_off(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    click_file_text(vcx, true);
    assert_eq!(daemon.writes(FILE_TEXT), vec![json!("off")]);
    assert_eq!(store.read_with(vcx, |s, _| s.harness_services().map(|h| h.file_text)), Some(false));
    click_file_text(vcx, false);
    assert_eq!(daemon.writes(FILE_TEXT), vec![json!("off"), json!("extract")]);
    assert_eq!(daemon.stored(FILE_TEXT), Some(json!("extract")));
    click_file_text(vcx, false);
    assert_eq!(daemon.writes(FILE_TEXT).len(), 2, "the tab that is on writes nothing");
}

#[gpui::test]
fn filters_and_search_narrow_the_table(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Models);
    reveal(vcx, "models:filter:vision");
    assert!(shown(vcx, "models:row:custom:mock/echo") && shown(vcx, "models:row:openai/gpt-5"));
    assert!(shown(vcx, "cap-image_in"), "every row has its badges");

    click(vcx, "models:filter:vision");
    assert!(!shown(vcx, "models:row:custom:mock/echo"), "echo cannot see");
    assert!(shown(vcx, "models:row:openai/gpt-5") && shown(vcx, "models:row:xai/grok-4"));
    click(vcx, "models:filter:audio");
    assert!(shown(vcx, "models:row:hosted:google-vertex/gemini-3.5-flash"));
    assert!(!shown(vcx, "models:row:openai/gpt-5"), "both filters apply");
    click(vcx, "models:clear");
    assert!(shown(vcx, "models:row:custom:mock/echo"), "Clear shows every model");

    click(vcx, "models:filter:free");
    assert!(shown(vcx, "models:empty") || !shown(vcx, "models:row:hosted:google-vertex/gemini-3.5-flash"), "a priced model is not free");
    click(vcx, "models:filter:free");

    // The search finds a provider's models.
    click(vcx, "models:search");
    vcx.simulate_input("xai");
    assert!(shown(vcx, "models:row:xai/grok-4") && shown(vcx, "models:row:xai/grok-code-fast-1"));
    assert!(!shown(vcx, "models:row:openai/gpt-5"));
}

#[gpui::test]
fn a_starred_model_comes_first(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    reveal(vcx, "models:row:xai/grok-4");
    let top = |cx: &mut VisualTestContext, s: &'static str| cx.debug_bounds(s).map(|b| b.top()).unwrap_or_else(|| panic!("`{s}` not rendered"));
    assert!(top(vcx, "models:row:openai/gpt-5-codex") < top(vcx, "models:row:xai/grok-4"));
    click(vcx, "models:favorite:xai/grok-4");
    assert!(store.read_with(vcx, |s, _| s.prefs.favorite_models.iter().any(|m| m == "grok-4")));
    vcx.run_until_parked();
    assert!(top(vcx, "models:row:xai/grok-4") < top(vcx, "models:row:openai/gpt-5-codex"), "favorites first");
}

#[gpui::test]
fn the_web_line_opens_the_keys_page(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (root, _store, vcx) = open(cx, &daemon, SettingsPage::Models);
    assert!(shown(vcx, "models:web"));
    click(vcx, "models:open-keys");
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Keys));
    assert!(shown(vcx, "settings-page:keys"));
}

#[gpui::test]
fn an_older_mlcd_gets_the_helpers_switched_off(cx: &mut TestAppContext) {
    let daemon = Daemon::old();
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Models);
    assert!(store.read_with(vcx, |s, _| s.capabilities_estimated()));
    assert!(shown(vcx, "models:outdated") && shown(vcx, "models:estimated"));
    click(vcx, "models:vision");
    assert!(!shown(vcx, "models:vision:list"), "nothing to choose from");
    click_file_text(vcx, true);
    assert!(daemon.writes.lock().unwrap().is_empty());
    // The table still works on the estimate.
    assert!(shown(vcx, "models:row:openai/gpt-5"));
}

/// The dialog's width where every tab shows its name (`NAMED_FROM` in `settings.rs`, zoom 0).
const NAMED_FROM: f32 = 1420.;
/// The window is the dialog plus 32 px on each side.
const MARGIN: f32 = 64.;

const TABS: [&str; 8] = [
    "settings-tab:usage",
    "settings-tab:providers",
    "settings-tab:keys",
    "settings-tab:models",
    "settings-tab:layout",
    "settings-tab:updates",
    "settings-tab:agents",
    "settings-tab:permissions",
];

/// The header's tabs, refresh and close in a row, all inside the dialog; returns the tabs' widths.
fn header_fits(cx: &mut VisualTestContext, what: &str) -> Vec<f32> {
    cx.run_until_parked();
    let dialog = cx.debug_bounds("settings-dialog").expect("the dialog is open");
    let close = cx.debug_bounds("settings:close").expect("close");
    let refresh = cx.debug_bounds("settings:refresh").expect("refresh (the Models page has it)");
    let mut widths = Vec::new();
    let mut right = dialog.left();
    for tab in TABS {
        let b = cx.debug_bounds(tab).unwrap_or_else(|| panic!("{what}: `{tab}` not rendered"));
        assert!(b.left() >= right, "{what}: `{tab}` overlaps the tab before it");
        right = b.right();
        widths.push(f32::from(b.size.width));
    }
    assert!(right <= refresh.left(), "{what}: the last tab runs into the refresh button ({right:?} > {:?})", refresh.left());
    assert!(refresh.right() <= close.left(), "{what}: refresh and close overlap");
    assert!(close.right() <= dialog.right(), "{what}: the close button is cut off ({:?} > {:?})", close.right(), dialog.right());
    widths
}

#[gpui::test]
fn the_header_fits_eight_pages(cx: &mut TestAppContext) {
    // Real glyph widths: a second app on the same dispatcher, with the embedded fonts' advances.
    let mut cx = TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, Arc::new(geist::Fonts::new()));
    let daemon = Daemon::new();
    {
        let (root, _store, vcx) = open(&mut cx, &daemon, SettingsPage::Models);
        // Widest: every name shows (the demo's "Local preview" note is there too, the longest note).
        vcx.simulate_resize(size(px(1600.), px(900.)));
        let named = header_fits(vcx, "widest dialog");
        assert!(named.iter().all(|w| *w > 60.), "every tab shows its name: {named:?}");

        // Exactly where names start to show: still fits.
        vcx.simulate_resize(size(px(NAMED_FROM + MARGIN), px(900.)));
        let named = header_fits(vcx, "narrowest named dialog");
        assert!(named.iter().all(|w| *w > 60.), "named from {NAMED_FROM}: {named:?}");

        // One pixel narrower: only the open page keeps its name; the others are icons.
        vcx.simulate_resize(size(px(NAMED_FROM + MARGIN - 1.), px(900.)));
        let icons = header_fits(vcx, "icons");
        assert!(icons[3] > 60., "the open page (Models) keeps its name: {icons:?}");
        assert_eq!(icons.iter().filter(|w| **w < 45.).count(), 7, "the others are icons: {icons:?}");

        // The longest name open in a small window.
        root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Providers, w, cx));
        vcx.simulate_resize(size(px(900.), px(700.)));
        header_fits(vcx, "small window");

        // The largest text: names need more room than the widest dialog has, so only the open page keeps its name.
        root.update_in(vcx, |r, w, cx| r.zoom(4, w, cx));
        assert_eq!(root.read_with(vcx, |r, _| r.appearance().zoom), 4);
        vcx.simulate_resize(size(px(1600.), px(900.)));
        let icons = header_fits(vcx, "largest text, widest dialog");
        assert_eq!(icons.iter().filter(|w| **w < 45.).count(), 7, "{icons:?}");
        vcx.simulate_resize(size(px(900.), px(700.)));
        header_fits(vcx, "largest text, small window");
        root.update_in(vcx, |r, w, cx| r.zoom(0, w, cx));
    }
    cx.quit();
}

#[gpui::test]
fn the_page_fills_wide_and_small_dialogs(cx: &mut TestAppContext) {
    let mut cx = TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, Arc::new(geist::Fonts::new()));
    let daemon = Daemon::new();
    {
        let (_root, _store, vcx) = open(&mut cx, &daemon, SettingsPage::Models);
        for width in [1600., 900.] {
            vcx.simulate_resize(size(px(width), px(800.)));
            vcx.run_until_parked();
            let page = vcx.debug_bounds("settings-page:models").unwrap();
            let card = vcx.debug_bounds("models:web").expect("the web line spans its card");
            for part in ["models:vision", "models:audio", "models:file-text", "models:open-keys", "models:search", "models:count", "models:filter:free", "cap-legend"] {
                let b = vcx.debug_bounds(part).unwrap_or_else(|| panic!("{width}: `{part}`"));
                assert!(b.left() >= card.left() && b.right() <= card.right(), "{width}: `{part}` sticks out: {b:?} of {card:?}");
            }
            assert!(card.left() > page.left() && card.right() < page.right());
            // A model's row spans the table, its last badge inside it.
            let row = vcx.debug_bounds("models:row:openai/gpt-5").unwrap();
            assert_eq!((row.left(), row.right()), (card.left(), card.right()), "{width}: rows span the table");
            let star = vcx.debug_bounds("models:favorite:openai/gpt-5").unwrap();
            assert!(star.left() > row.left());
            let last = vcx.debug_bounds("cap-browser").unwrap();
            assert!(last.right() <= row.right() - px(8.), "{width}: the badges fit the row");
            // A helper's entries span its list.
            click(vcx, "models:vision");
            let list = vcx.debug_bounds("models:vision:list").unwrap();
            let auto = vcx.debug_bounds("models:vision:auto").unwrap();
            assert!(auto.size.width >= list.size.width - px(12.), "{width}: entries span the list: {auto:?} in {list:?}");
            click(vcx, "models:vision");
        }
    }
    cx.quit();
}

/// A text system with the real advances of the embedded fonts (no kerning, no shaping): enough to tell whether a row
/// of labels fits. Everything it does not need comes from gpui's `NoopTextSystem`.
mod geist {
    use std::borrow::Cow;

    use gpui::{
        Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem, Pixels, PlatformTextSystem,
        RenderGlyphParams, ShapedGlyph, ShapedGlyphs, ShapedRun, Size, TextRenderingMode, point, px, size,
    };
    use mlc_ui_theme::assets::{GEIST_MEDIUM, GEIST_MONO_REGULAR, GEIST_REGULAR, GEIST_SEMIBOLD, PHOSPHOR};

    /// One face: its units per em, vertical metrics, advances and character map (format 4).
    struct Face {
        upem: f32,
        ascent: f32,
        descent: f32,
        advances: Vec<u16>,
        data: &'static [u8],
        /// Offset of the format 4 subtable.
        cmap: usize,
    }

    fn u16_at(d: &[u8], at: usize) -> u16 { u16::from_be_bytes([d[at], d[at + 1]]) }
    fn i16_at(d: &[u8], at: usize) -> i16 { i16::from_be_bytes([d[at], d[at + 1]]) }
    fn u32_at(d: &[u8], at: usize) -> u32 { u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]) }

    impl Face {
        fn parse(data: &'static [u8]) -> Self {
            let tables = u16_at(data, 4) as usize;
            let table = |tag: &[u8; 4]| {
                (0..tables).map(|i| 12 + 16 * i).find(|r| &data[*r..*r + 4] == tag).map(|r| u32_at(data, r + 8) as usize).expect("font table")
            };
            let (head, hhea, hmtx, cmap) = (table(b"head"), table(b"hhea"), table(b"hmtx"), table(b"cmap"));
            let metrics = u16_at(data, hhea + 34) as usize;
            let advances = (0..metrics).map(|i| u16_at(data, hmtx + 4 * i)).collect();
            let subtables = u16_at(data, cmap + 2) as usize;
            let sub = (0..subtables)
                .map(|i| cmap + 4 + 8 * i)
                .find(|r| u16_at(data, *r) == 3 && u16_at(data, r + 2) == 1)
                .map(|r| cmap + u32_at(data, r + 4) as usize)
                .expect("a Windows Unicode BMP cmap");
            assert_eq!(u16_at(data, sub), 4, "cmap format 4");
            Face {
                upem: u16_at(data, head + 18) as f32,
                ascent: i16_at(data, hhea + 4) as f32,
                descent: i16_at(data, hhea + 6) as f32,
                advances,
                data,
                cmap: sub,
            }
        }

        fn glyph(&self, ch: char) -> Option<u16> {
            let c = u32::from(ch);
            if c > 0xFFFF {
                return None;
            }
            let (d, sub) = (self.data, self.cmap);
            let segs = u16_at(d, sub + 6) as usize / 2;
            let (ends, starts, deltas, ranges) = (sub + 14, sub + 16 + 2 * segs, sub + 16 + 4 * segs, sub + 16 + 6 * segs);
            let seg = (0..segs).find(|i| u16_at(d, ends + 2 * i) as u32 >= c)?;
            let start = u16_at(d, starts + 2 * seg) as u32;
            if start > c {
                return None;
            }
            let delta = u16_at(d, deltas + 2 * seg) as u32;
            let range = u16_at(d, ranges + 2 * seg) as usize;
            let glyph = if range == 0 {
                (c + delta) & 0xFFFF
            } else {
                let at = ranges + 2 * seg + range + 2 * (c - start) as usize;
                match u16_at(d, at) as u32 {
                    0 => 0,
                    g => (g + delta) & 0xFFFF,
                }
            };
            (glyph != 0).then_some(glyph as u16)
        }

        fn advance(&self, glyph: u16) -> f32 {
            let i = (glyph as usize).min(self.advances.len() - 1);
            self.advances[i] as f32
        }
    }

    pub struct Fonts {
        faces: [Face; 5],
    }

    impl Fonts {
        pub fn new() -> Self {
            Fonts { faces: [GEIST_REGULAR, GEIST_MEDIUM, GEIST_SEMIBOLD, GEIST_MONO_REGULAR, PHOSPHOR].map(Face::parse) }
        }

        fn face(&self, id: FontId) -> &Face { &self.faces[id.0.min(4)] }
    }

    impl PlatformTextSystem for Fonts {
        fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> anyhow::Result<()> { Ok(()) }

        fn all_font_names(&self) -> Vec<String> { vec!["Geist".into(), "Geist Mono".into(), "Phosphor".into()] }

        fn font_id(&self, font: &Font) -> anyhow::Result<FontId> {
            Ok(FontId(match font.family.as_ref() {
                "Phosphor" => 4,
                "Geist Mono" => 3,
                _ if font.weight.0 >= 550. => 2,
                _ if font.weight.0 >= 450. => 1,
                _ => 0,
            }))
        }

        fn font_metrics(&self, id: FontId) -> FontMetrics {
            let face = self.face(id);
            let mut m = NoopTextSystem.font_metrics(id);
            m.units_per_em = face.upem as u32;
            m.ascent = face.ascent;
            m.descent = face.descent;
            m
        }

        fn typographic_bounds(&self, id: FontId, glyph: GlyphId) -> anyhow::Result<Bounds<f32>> { NoopTextSystem.typographic_bounds(id, glyph) }

        fn advance(&self, id: FontId, glyph: GlyphId) -> anyhow::Result<Size<f32>> { Ok(size(self.face(id).advance(glyph.0 as u16), 0.)) }

        fn glyph_for_char(&self, id: FontId, ch: char) -> Option<GlyphId> { self.face(id).glyph(ch).map(|g| GlyphId(g as u32)) }

        fn glyph_raster_bounds(&self, _params: &RenderGlyphParams) -> anyhow::Result<Bounds<DevicePixels>> { Ok(Bounds::default()) }

        fn rasterize_glyph(&self, params: &RenderGlyphParams, bounds: Bounds<DevicePixels>) -> anyhow::Result<(Size<DevicePixels>, Vec<u8>)> {
            NoopTextSystem.rasterize_glyph(params, bounds)
        }

        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            let mut x = px(0.);
            let mut shaped = Vec::new();
            let mut at = 0;
            let mut first = None;
            for run in runs {
                let face = self.face(run.font_id);
                first.get_or_insert(face);
                let end = (at + run.len).min(text.len());
                let mut glyphs = Vec::new();
                for (i, ch) in text[at..end].char_indices() {
                    let glyph = face.glyph(ch).unwrap_or(0);
                    glyphs.push(ShapedGlyph { id: GlyphId(glyph as u32), position: point(x, px(0.)), index: at + i, is_emoji: false });
                    x += font_size * (face.advance(glyph) / face.upem);
                }
                shaped.push(ShapedRun { font_id: run.font_id, glyphs: ShapedGlyphs::from_vec(glyphs) });
                at = end;
            }
            let face = first.unwrap_or(&self.faces[0]);
            LineLayout {
                font_size,
                width: x,
                ascent: font_size * (face.ascent / face.upem),
                descent: font_size * (face.descent / face.upem),
                runs: shaped,
                len: text.len(),
            }
        }

        fn recommended_rendering_mode(&self, id: FontId, font_size: Pixels) -> TextRenderingMode { NoopTextSystem.recommended_rendering_mode(id, font_size) }
    }
}
