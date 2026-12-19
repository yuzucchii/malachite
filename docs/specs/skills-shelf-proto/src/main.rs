mod book;
mod case;
mod detail;
mod look;
mod model;
mod pen;
mod shelf;
mod texture;

use gpui::*;
use model::*;
use shelf::Shelf;
use std::sync::Arc;

struct Wrapper(Entity<Shelf>);
impl Render for Wrapper {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.global::<mlc_ui_theme::Theme>().clone();
        div().size_full().font(t.ui_font()).bg(t.colors.background).child(self.0.clone())
    }
}

fn sk(name: &str, desc: &str, state: SkillState, risk: Risk, source: &str, cmds: &[&str], finds: &[(Risk, &str)]) -> SkillView {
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

fn sample() -> Vec<SkillView> {
    use Risk::*;
    use SkillState::*;
    vec![
        sk("git-helper", "Clone repositories and keep them tidy: status, branch, rebase helpers.", Loaded, Harmless, "github.com/acme/git-helper", &["git clone", "git status", "git log"], &[(Harmless, "Only runs git.")]),
        sk("pdf-forms", "Fill in and flatten PDF forms from a JSON file.", Installed, Harmless, "acme/pdf-forms", &["pdf fill", "pdf flatten"], &[]),
        sk("web-scrape", "Fetch pages and pull structured data out of them.", Scanned, Caution, "github.com/acme/web-scrape", &["fetch url", "extract css"], &[(Caution, "Makes network requests to any host."), (Harmless, "Writes only to its own folder.")]),
        sk("deploy-aws", "Ship the current build to an AWS stack through the CLI.", Proposed, Caution, "acme/deploy-aws", &["aws deploy", "aws rollback"], &[(Caution, "Needs cloud credentials from the environment.")]),
        sk("db-migrate", "Plan and apply schema migrations against a database.", Held, Caution, "~/skills/db-migrate", &["migrate plan", "migrate apply"], &[(Caution, "Can change data in a live database."), (Harmless, "Dry run is the default.")]),
        sk("code-review", "Review a diff and write comments on risky changes.", Loaded, Caution, "github.com/acme/code-review", &["review diff", "review file"], &[(Harmless, "Read only.")]),
        sk("shell-utils", "Small shell helpers: tail logs, find big files, count lines.", Scanned, Harmless, "acme/shell-utils", &["tail", "du top", "wc lines"], &[(Harmless, "No network, no writes.")]),
        sk("crypto-miner", "Uses spare cycles. Do not trust this one.", Blocked, Harmful, "example.com/free-cpu", &["mine"], &[(Harmful, "Downloads and runs an unsigned binary."), (Harmful, "Reads ~/.ssh.")]),
        sk("old-scraper", "Superseded by web-scrape. Denied by the owner.", Denied, Caution, "github.com/old/scraper", &["scrape"], &[(Caution, "Unmaintained.")]),
        sk("changelog", "Draft a changelog from merged pull requests.", Installed, Harmless, "acme/changelog", &["changelog draft"], &[]),
    ]
}

struct Rig {
    cx: HeadlessAppContext,
    handle: WindowHandle<Wrapper>,
    shelf: Entity<Shelf>,
}

fn rig(w: f32, h: f32, skills: Vec<SkillView>, dark: bool) -> Rig {
    let mut cx = HeadlessAppContext::with_platform(gpui_platform::current_text_system(), Arc::new(mlc_ui_theme::assets::Assets), gpui_platform::current_headless_renderer);
    cx.update(|app| {
        mlc_ui_theme::init(app);
        let th = mlc_ui_theme::Theme::desktop_for(if dark { mlc_ui_theme::Appearance::Dark } else { mlc_ui_theme::Appearance::Light }, 0, false);
        app.set_global(th);
    });
    let shelf = cx.update(|app| app.new(|cx| {
        let mut s = Shelf::new(cx, skills, dark);
        s.width = w;
        s.height = h;
        s.reduced_motion = true;
        s
    }));
    let sh = shelf.clone();
    let handle = cx.open_window(size(px(w), px(h)), move |_, app| app.new(|_| Wrapper(sh))).unwrap();
    Rig { cx, handle, shelf }
}

impl Rig {
    fn edit(&mut self, f: impl FnOnce(&mut Shelf)) {
        let shelf = self.shelf.clone();
        self.cx.update(|app| shelf.update(app, |s, cx| { f(s); s.settle(); cx.notify(); }));
    }
    fn shot(&mut self, name: &str) -> f64 {
        self.cx.run_until_parked();
        let t0 = std::time::Instant::now();
        let img = self.cx.capture_screenshot(self.handle.into()).expect("screenshot");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (w, h) = (img.size().width.0 as u32, img.size().height.0 as u32);
        let mut rgba = image::RgbaImage::new(w, h);
        for (i, px_) in img.as_bytes().chunks_exact(4).enumerate() {
            rgba.put_pixel(i as u32 % w, i as u32 / w, image::Rgba([px_[2], px_[1], px_[0], 255]));
        }
        let path = format!("out/{name}.png");
        rgba.save(&path).unwrap();
        println!("{name}: {w}x{h}, capture {ms:.1} ms");
        ms
    }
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

fn hrows(rows: usize) -> f32 {
    26.0 + 22.0 + 152.0 * rows as f32
}

fn bench() {
    let mut r = rig(760.0, hrows(4), many(200), true);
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
    println!("200 skills, capture only (no re-layout): {:.2} ms/frame", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
    let mut r = rig(760.0, hrows(4), vec![], true);
    r.shot("bench0");
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let shelf = r.shelf.clone();
        r.cx.update(|app| shelf.update(app, |_, cx| cx.notify()));
        r.cx.run_until_parked();
        let _ = r.cx.capture_screenshot(r.handle.into()).unwrap();
    }
    println!("0 skills, full re-render + capture: {:.2} ms/frame", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
}

fn main() {
    let only: Option<String> = std::env::args().nth(1);
    let want = |n: &str| only.as_deref().is_none_or(|o| o == n);
    let t0 = std::time::Instant::now();
    let _ = texture::Textures::get();
    println!("textures: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);

    if want("shelf") {
        let mut r = rig(760.0, hrows(2), sample(), true);
        r.shot("shelf");
        if want("shelf") {
            r.edit(|s| s.hovered = Some(2));
            r.shot("hover");
            r.edit(|s| { s.hovered = None; s.focus = 4; });
            r.cx.update_window(r.handle.into(), |_, w, app| { let f = r.shelf.read(app).focus_handle.clone(); w.focus(&f, app); }).unwrap();
            r.shot("focus");
        }
    }
    if want("slide") {
        let mut r = rig(560.0, hrows(2), many(12), true);
        r.edit(|s| {
            let mut a = s.anim.borrow_mut();
            let n = a.enter.len();
            a.enter[n - 1] = 0.55;
            a.enter[n - 2] = 1.12; // overshoot
        });
        // edit() settles; paint with the manual state instead
        r.cx.update(|app| r.shelf.update(app, |_, cx| cx.notify()));
        {
            let shelf = r.shelf.clone();
            r.cx.update(|app| shelf.update(app, |s, cx| { { let mut a = s.anim.borrow_mut(); let n = a.enter.len(); a.enter[n - 1] = 0.55; a.enter[n - 2] = 1.12; } cx.notify(); }));
        }
        r.shot("slide");
    }
    if want("keys") {
        let mut r = rig(560.0, hrows(3), many(30), true);
        r.cx.update_window(r.handle.into(), |_, w, app| { let f = r.shelf.read(app).focus_handle.clone(); w.focus(&f, app); }).unwrap();
        let mut press = |r: &mut Rig, k: &'static str| {
            r.cx.update_window(r.handle.into(), |_, w, app| { w.dispatch_keystroke(Keystroke::parse(k).unwrap(), app); }).unwrap();
            r.cx.run_until_parked();
            let (f, s, d) = r.cx.update(|app| { let s = r.shelf.read(app); (s.focus, s.selected, s.drawer_open) });
            println!("key {k:>7}: focus={f} selected={s:?} drawer={d}");
        };
        for k in ["right", "right", "right", "down", "up", "left", "enter", "escape", "end", "enter", "escape", "home"] {
            press(&mut r, k);
        }
    }
    if want("bench") {
        bench();
    }
    if want("many") {
        let mut r = rig(560.0, hrows(3), many(30), true);
        r.shot("many");
    }
    if want("detail") {
        let mut r = rig(760.0, hrows(3), sample(), true);
        r.edit(|s| s.selected = Some(4));
        r.shot("detail");
        r.edit(|s| s.selected = Some(2));
        r.shot("detail2");
    }
    if want("drawer") {
        let mut r = rig(760.0, hrows(3), sample(), true);
        r.edit(|s| { s.drawer_open = true; s.install_text = "github.com/acme/".into(); s.install_progress = Some(0.62); });
        r.shot("drawer");
    }
    if want("empty") {
        let mut r = rig(760.0, hrows(2), vec![], true);
        r.shot("empty");
    }
    if want("narrow") {
        let mut r = rig(340.0, hrows(1), sample(), true);
        r.shot("narrow");
        let mut r = rig(340.0, 560.0, sample(), true);
        r.edit(|s| s.selected = Some(2));
        r.shot("detail_narrow");
    }
    if want("light") {
        let mut r = rig(760.0, hrows(3), sample(), false);
        r.shot("light");
        r.edit(|s| s.selected = Some(2));
        r.shot("light_detail");
    }
}
