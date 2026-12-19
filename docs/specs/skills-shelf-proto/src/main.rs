//! Offscreen harness for `mlc_ui_kit::shelf`: renders the real shelf inside the real dock (`mlc-ui-workspace`), with
//! the real kit components around it, to PNGs in `out/` (HeadlessAppContext, Metal, no screen capture).
//!
//!   cargo run --release            # every scene
//!   cargo run --release -- dark    # one scene: dark light hover card card_light popover narrow narrow_card compare
//!                                  #            keys many bench empty
use gpui::prelude::*;
use gpui::*;
use mlc_ui_kit::shelf::{Finding, Shelf, ShelfRisk, ShelfState, SkillView};
use mlc_ui_kit::{Avatar, Badge, Button, ButtonSize, Chip, DotStatus, ItemView, ItemViewSwitch, StatusDot, TextInput, icons};
use mlc_ui_theme::{ActiveTheme as _, Appearance, Theme};
use mlc_ui_workspace::{AnyWidget, Axis, Dock, KindTraits, LayoutSnapshot, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Scenes copied (at 1x) into `png/`, the pictures the spec shows.
const KEEP: &[&str] = &["dark", "light", "hover", "card", "card_light", "popover", "narrow", "narrow_card", "compare_dark", "compare_light", "many", "empty"];

fn sk(name: &str, desc: &str, state: ShelfState, risk: ShelfRisk, source: &str, cmds: &[&str], finds: &[(ShelfRisk, &str)]) -> SkillView {
    SkillView {
        id: name.to_string().into(),
        name: name.to_string().into(),
        description: desc.to_string().into(),
        state,
        risk,
        source: source.to_string().into(),
        commands: cmds.iter().map(|c| c.to_string().into()).collect(),
        findings: finds.iter().map(|(r, t)| Finding { severity: *r, text: t.to_string().into() }).collect(),
    }
}

/// Nine skills in every state the shelf can show.
fn sample() -> Vec<SkillView> {
    use ShelfRisk::*;
    use ShelfState::*;
    vec![
        sk("git-helper", "Clone repositories and keep them tidy: status, branch and rebase helpers.", Loaded, Harmless, "github.com/acme/git-helper", &["/git-helper:clone", "/git-helper:status"], &[(Harmless, "Only runs git.")]),
        sk("pdf-forms", "Fill in and flatten PDF forms from a JSON file.", Installed, Harmless, "acme/pdf-forms", &["/pdf-forms:fill"], &[]),
        sk("web-scrape", "Fetch pages and pull structured data out of them.", Scanned, Caution, "github.com/acme/web-scrape", &["/web-scrape:fetch", "/web-scrape:extract"], &[(Caution, "Makes network requests to any host."), (Harmless, "Writes only to its own folder.")]),
        sk("deploy-aws", "Ship the current build to an AWS stack through the CLI.", Proposed, Caution, "acme/deploy-aws", &["/deploy-aws:ship"], &[(Caution, "Needs cloud credentials from the environment.")]),
        sk("db-migrate", "Plan and apply schema migrations against a database.", Held, Caution, "from working copy", &["/db-migrate:plan", "/db-migrate:apply"], &[(Caution, "Can change data in a live database."), (Harmless, "Dry run is the default.")]),
        sk("code-review", "Review a diff and write comments on risky changes.", Loaded, Caution, "github.com/acme/code-review", &["/code-review:diff"], &[(Harmless, "Read only.")]),
        sk("shell-utils", "Small shell helpers: tail logs, find big files, count lines.", Scanned, Harmless, "acme/shell-utils", &["/shell-utils:tail"], &[(Harmless, "No network, no writes.")]),
        sk("crypto-miner", "Uses spare cycles. Do not trust this one.", Blocked, Harmful, "example.com/free-cpu", &["/crypto-miner:mine"], &[(Harmful, "Downloads and runs an unsigned binary."), (Harmful, "Reads ~/.ssh.")]),
        sk("old-scraper", "Superseded by web-scrape. Denied by the owner.", Denied, Caution, "github.com/old/scraper", &["/old-scraper:scrape"], &[(Caution, "Unmaintained.")]),
    ]
}

fn many(n: usize) -> Vec<SkillView> {
    let base = sample();
    (0..n)
        .map(|i| {
            let mut s = base[i % base.len()].clone();
            if i >= base.len() {
                s.name = format!("{}-{}", s.name, i / base.len() + 1).into();
                s.id = s.name.clone();
            }
            s
        })
        .collect()
}

// ───────────────────────── the two widgets ─────────────────────────

/// Stand-in for the Skills panel: the header the real panel has (context row, chips, Add skill, view switch) over the shelf.
struct SkillsWidget {
    shelf: Entity<Shelf>,
    shown: usize,
}
impl Widget for SkillsWidget {
    fn kind(&self) -> SharedString {
        "skills".into()
    }
    fn title(&self, _: &App) -> SharedString {
        "Skills".into()
    }
    fn icon(&self, _: &App) -> Option<SharedString> {
        Some("\u{e596}".into())
    }
}
impl Render for SkillsWidget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let shelf = self.shelf.clone();
        let loaded = self.shown;
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .px(px(16.))
            .pt(px(4.))
            .pb(px(16.))
            .gap(px(12.))
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .text_color(t.colors.text)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(32.))
                    .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).text_color(t.colors.text_muted).child("Atlas"))
                    .child(Chip::new(format!("{loaded} loaded")).color(t.colors.success))
                    .child(Chip::new("1 waiting for you").color(t.colors.warning))
                    .child(div().flex_1())
                    .child(Button::primary("shelf-add", "Add skill").size(ButtonSize::Sm).icon(icons::PLUS))
                    .child(Button::subtle("mode-shelf", "Shelf").size(ButtonSize::Sm).selected(true))
                    .child(ItemViewSwitch::new("items", ItemView::List)),
            )
            .child(div().flex_1().min_h_0().child(shelf))
    }
}

/// Stand-in for an existing widget (the Agents list), built from the same kit pieces the real one uses.
struct AgentsWidget;
impl Widget for AgentsWidget {
    fn kind(&self) -> SharedString {
        "agents".into()
    }
    fn title(&self, _: &App) -> SharedString {
        "Agents".into()
    }
    fn icon(&self, _: &App) -> Option<SharedString> {
        Some(icons::AGENT.into())
    }
}
impl Render for AgentsWidget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let rows = [
            ("Atlas", "writes the server", DotStatus::Busy, Some("3 skills")),
            ("Quill", "docs and changelog", DotStatus::Idle, None),
            ("Bolt", "fixes the build", DotStatus::Waiting, Some("waiting for you")),
            ("Iris", "reviews pull requests", DotStatus::Idle, Some("1 skill")),
        ];
        let mut list = div().flex().flex_col().gap(px(4.));
        for (i, (name, role, status, chip)) in rows.into_iter().enumerate() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(t.metrics.row_height)
                    .px(px(10.))
                    .rounded(t.metrics.radius)
                    .when(i == 0, |d| d.bg(c.selected))
                    .child(Avatar::new(name).status(Some(status)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_size(t.metrics.text_base).font_weight(FontWeight::MEDIUM).text_color(c.text).child(name))
                            .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(role)),
                    )
                    .when_some(chip, |d, l| d.child(Chip::new(l).color(if l.contains("waiting") { c.warning } else { c.text_muted })))
                    .child(StatusDot::new(status)),
            );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .px(px(12.))
            .pt(px(4.))
            .pb(px(12.))
            .gap(px(8.))
            .font_family(t.fonts.ui.clone())
            .text_color(c.text)
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(32.))
                    .gap(px(6.))
                    .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).text_color(c.text_muted).child("Project: malachite"))
                    .child(Badge::count(4))
                    .child(div().flex_1())
                    .child(ItemViewSwitch::new("agents-items", ItemView::List)),
            )
            .child(list)
    }
}

// ───────────────────────── the rig ─────────────────────────

struct Shell {
    dock: Entity<Dock>,
    size: (f32, f32),
}
impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        div().w(px(self.size.0)).h(px(self.size.1)).font(t.ui_font()).bg(t.colors.sidebar).child(self.dock.clone())
    }
}

struct Rig {
    cx: HeadlessAppContext,
    handle: WindowHandle<Shell>,
    shelf: Entity<Shelf>,
    input: Entity<TextInput>,
}

fn rig(w: f32, h: f32, skills: Vec<SkillView>, dark: bool, with_agents: bool) -> Rig {
    let mut cx = HeadlessAppContext::with_platform(gpui_platform::current_text_system(), Arc::new(mlc_ui_theme::assets::Assets), gpui_platform::current_headless_renderer);
    cx.update(|app| {
        mlc_ui_theme::init(app);
        mlc_ui_kit::init(app);
        mlc_ui_workspace::init(app);
        app.set_global(Theme::desktop_for(if dark { Appearance::Dark } else { Appearance::Light }, 0, false));
    });
    let n_loaded = skills.iter().filter(|s| s.state == ShelfState::Loaded).count();
    let (shelf, input) = cx.update(|app| {
        let input = app.new(|cx| TextInput::single_line(cx).field("Skill source").placeholder("https://github.com/owner/repo, owner/repo or a folder").mono(true));
        let shelf = app.new(|cx| {
            let mut s = Shelf::new(cx, skills, dark);
            s.reduced_motion = true;
            s.install_field = Some(input.clone().into());
            s
        });
        (shelf, input)
    });
    let slot: Rc<RefCell<Option<Entity<Shelf>>>> = Rc::new(RefCell::new(Some(shelf.clone())));
    cx.update(|app| {
        let reg = app.default_global::<WidgetRegistry>();
        let sh = slot.clone();
        reg.register_with("skills", "Skills", KindTraits::default(), move |_state, _w, cx| {
            let shelf = sh.borrow().clone().unwrap();
            AnyWidget::new(cx.new(|_| SkillsWidget { shelf, shown: n_loaded }))
        });
        reg.register_with("agents", "Agents", KindTraits::default(), |_s, _w, cx| AnyWidget::new(cx.new(|_| AgentsWidget)));
    });
    let snap = if with_agents {
        LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![(0.38, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("agents")])), (0.62, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("skills")]))],
        ))
    } else {
        LayoutSnapshot::new(TreeSnapshot::tabs(vec![WidgetSnapshot::kind("skills")]))
    };
    let handle = cx.open_window(size(px(w), px(h)), move |window, app| {
        let dock = app.new(|cx| Dock::from_snapshot(snap, window, cx));
        app.new(|_| Shell { dock, size: (w, h) })
    }).unwrap();
    Rig { cx, handle, shelf, input }
}

impl Rig {
    fn edit(&mut self, f: impl FnOnce(&mut Shelf)) {
        let shelf = self.shelf.clone();
        self.cx.update(|app| shelf.update(app, |s, cx| { f(s); s.settle(); cx.notify(); }));
    }
    fn focus_shelf(&mut self) {
        let shelf = self.shelf.clone();
        self.cx.update_window(self.handle.into(), |_, w, app| { let f = shelf.read(app).focus_handle.clone(); w.focus(&f, app); }).unwrap();
    }
    fn shot(&mut self, name: &str) -> f64 {
        // layout takes two frames: the shelf measures its area, then lays out to it
        for _ in 0..3 {
            self.cx.run_until_parked();
            let shelf = self.shelf.clone();
            self.cx.update(|app| shelf.update(app, |s, cx| { s.settle(); cx.notify(); }));
        }
        self.cx.run_until_parked();
        let t0 = std::time::Instant::now();
        let img = self.cx.capture_screenshot(self.handle.into()).expect("screenshot");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (w, h) = (img.size().width.0 as u32, img.size().height.0 as u32);
        let mut rgba = image::RgbaImage::new(w, h);
        for (i, p) in img.as_bytes().chunks_exact(4).enumerate() {
            rgba.put_pixel(i as u32 % w, i as u32 / w, image::Rgba([p[2], p[1], p[0], 255]));
        }
        rgba.save(format!("out/{name}.png")).unwrap();
        // The few committed pictures: half size (1x logical pixels), best compression, each well under 300 KB.
        if KEEP.contains(&name) {
            use image::ImageEncoder as _;
            let half = image::imageops::resize(&rgba, w / 2, h / 2, image::imageops::FilterType::Lanczos3);
            let file = std::fs::File::create(format!("png/{name}.png")).unwrap();
            image::codecs::png::PngEncoder::new_with_quality(std::io::BufWriter::new(file), image::codecs::png::CompressionType::Best, image::codecs::png::FilterType::Adaptive)
                .write_image(half.as_raw(), w / 2, h / 2, image::ExtendedColorType::Rgba8)
                .unwrap();
        }
        println!("{name}: {w}x{h}, capture {ms:.1} ms");
        ms
    }
}

fn bench() {
    let mut r = rig(760., 520., many(200), true, false);
    r.shot("bench200");
    let n = 60;
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let shelf = r.shelf.clone();
        r.cx.update(|app| shelf.update(app, |_, cx| cx.notify()));
        r.cx.run_until_parked();
        let _ = r.cx.capture_screenshot(r.handle.into()).unwrap();
    }
    println!("200 skills, full re-render + capture: {:.2} ms/frame", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let _ = r.cx.capture_screenshot(r.handle.into()).unwrap();
    }
    println!("200 skills, capture only: {:.2} ms/frame", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
    let mut r = rig(340., 520., many(200), true, false);
    r.shot("bench200-narrow");
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let shelf = r.shelf.clone();
        r.cx.update(|app| shelf.update(app, |_, cx| cx.notify()));
        r.cx.run_until_parked();
        let _ = r.cx.capture_screenshot(r.handle.into()).unwrap();
    }
    println!("200 skills narrow (one row of 200), full re-render + capture: {:.2} ms/frame", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
}

fn main() {
    let only: Option<String> = std::env::args().nth(1);
    let want = |n: &str| only.as_deref().is_none_or(|o| o == n);
    std::fs::create_dir_all("out").unwrap();
    std::fs::create_dir_all("png").unwrap();
    if want("dark") {
        let mut r = rig(760., 420., sample(), true, false);
        r.shot("dark");
    }
    if want("light") {
        let mut r = rig(760., 420., sample(), false, false);
        r.shot("light");
    }
    if want("hover") {
        let mut r = rig(760., 420., sample(), true, false);
        r.edit(|s| s.hovered = Some(2));
        r.shot("hover");
        r.edit(|s| { s.hovered = None; s.focus = 4; });
        r.focus_shelf();
        r.shot("focus");
    }
    if want("card") {
        let mut r = rig(760., 520., sample(), true, false);
        r.edit(|s| s.selected = Some(4));
        r.shot("card");
        r.edit(|s| s.selected = Some(2));
        r.shot("card_scanned");
        r.edit(|s| s.selected = Some(7));
        r.shot("card_blocked");
    }
    if want("card_light") {
        let mut r = rig(760., 520., sample(), false, false);
        r.edit(|s| s.selected = Some(4));
        r.shot("card_light");
    }
    if want("popover") {
        let mut r = rig(760., 520., sample(), true, false);
        r.edit(|s| { s.drawer_open = true; s.install_progress = None; });
        r.shot("popover");
        let inp = r.input.clone();
        r.cx.update(|app| inp.update(app, |i, cx| i.set_text("github.com/acme/pdf-forms", cx)));
        r.edit(|s| s.install_progress = Some(0.5));
        r.shot("popover_busy");
    }
    if want("narrow") {
        let mut r = rig(340., 400., sample(), true, false);
        r.shot("narrow");
        r.edit(|s| s.selected = Some(4));
        r.shot("narrow_card");
    }
    if want("empty") {
        let mut r = rig(760., 300., vec![], true, false);
        r.shot("empty");
    }
    if want("compare") {
        let mut r = rig(1200., 440., sample(), true, true);
        r.shot("compare_dark");
        let mut r = rig(1200., 440., sample(), false, true);
        r.shot("compare_light");
    }
    if want("keys") {
        let mut r = rig(560., 420., many(30), true, false);
        r.focus_shelf();
        let press = |r: &mut Rig, k: &'static str| {
            r.cx.update_window(r.handle.into(), |_, w, app| { w.dispatch_keystroke(Keystroke::parse(k).unwrap(), app); }).unwrap();
            r.cx.run_until_parked();
            let (f, s, d) = r.cx.update(|app| { let s = r.shelf.read(app); (s.focus, s.selected, s.drawer_open) });
            println!("key {k:>7}: focus={f} selected={s:?} drawer={d}");
        };
        for k in ["right", "right", "right", "down", "up", "left", "enter", "escape", "end", "enter", "escape", "home"] {
            press(&mut r, k);
        }
    }
    if want("many") {
        let mut r = rig(760., 520., many(40), true, false);
        r.shot("many");
    }
    if only.as_deref() == Some("bench") {
        bench();
    }
}
