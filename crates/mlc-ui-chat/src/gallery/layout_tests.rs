//! The layout of the gallery at every pane size: the grid has as many columns as fit, the viewer's image fits its stage, and
//! the parts stay in order, apart and inside the pane, in the FIRST frame drawn at a new size as well as once the frames
//! have settled.

use gpui::{TestAppContext, WeakEntity};
use mlc_protocol::attachment::AttachmentSource;
use mlc_ui_kit::sweep::{Findings, Region, Rig, TOL, mount_pane, sizes};
use mlc_ui_kit::test_scene::a11y_on;

use super::viewer::fit_scale;
use super::*;
use crate::test_stage::{Script, across, agent, compare_frames, controls, flick, png, pump, refresh, start, text};

const WIDTHS: [f32; 8] = [1400., 1000., 700., 540., 480., 400., 352., 320.];
const HEIGHTS: [f32; 9] = [900., 700., 500., 420., 360., 300., 260., 230., 200.];

/// What the gallery shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    /// The grid, with images of this many authors.
    Grid(usize),
    /// Only the work of one agent, and an error of the last verdict.
    Work,
    /// Filters that leave nothing.
    Nothing,
    /// A project without images.
    Empty,
    /// The viewer: which image, and whether the reject note is open.
    Viewer(Image, bool),
    /// The viewer with the note open and an error.
    Error,
    /// The image in the viewer left the gallery.
    Gone,
}

/// Pictures of every shape. Two of them are larger than a thumbnail: the viewer decodes them in full.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Image {
    /// Without a prompt.
    Small,
    Wide,
    /// With a long prompt, and rejected with a long note.
    Tall,
}

impl Image {
    fn size(self) -> (u32, u32) {
        match self {
            Image::Small => (60, 40),
            Image::Wide => (450, 120),
            Image::Tall => (60, 450),
        }
    }
}

const LOOKS: [Look; 13] = [
    Look::Grid(1),
    Look::Grid(4),
    Look::Grid(16),
    Look::Work,
    Look::Nothing,
    Look::Empty,
    Look::Viewer(Image::Small, false),
    Look::Viewer(Image::Wide, false),
    Look::Viewer(Image::Tall, false),
    Look::Viewer(Image::Wide, true),
    Look::Viewer(Image::Tall, true),
    Look::Error,
    Look::Gone,
];

/// The staged project: its images, newest first, are small, wide, tall, small, ...
struct Project {
    category: CategoryId,
    /// Where all of them were made.
    room: Room,
    painter: AgentId,
}

/// A project with 24 images of `authors` agents. The approval of one waits to be sent.
fn project(cx: &mut TestAppContext, authors: usize) -> Project {
    cx.executor().allow_parking();
    let (store, stage) = start(cx);
    let atlas = agent(&store, cx, "Atlas");
    let category = atlas.category;
    // Names as long as people give them.
    let name = "concept-art-for-the-second-season-and-its-posters".to_owned();
    let Ok(Response::Channel(made)) = stage.mock.handle(Request::CreateChannel { category, name, kind: ChannelKind::Text, topic: None }) else {
        panic!("no channel")
    };
    let room = Room::channel(made.id);
    let spec = AgentSpec { name: "Painter-of-the-key-art-of-the-second-season".into(), ..atlas.spec };
    let Ok(Response::Agent(painter)) = stage.mock.handle(Request::SpawnAgent { category, spec, placement: AgentPlacement::Existing { room }, initial_prompt: None }) else {
        panic!("no agent")
    };
    pump(cx, |cx| store.read_with(cx, |s, _| s.channel(made.id).is_some() && s.agents.contains_key(&painter.id)));
    let mut script = Script::new(category, room);
    let agents: Vec<Author> = (0..authors).map(|n| Author::Agent(if n == 0 { painter.id } else { AgentId::new() })).collect();
    for i in 0..24 {
        let (kind, words) = match i % 3 {
            0 => (Image::Tall, "Prompt: a red card on a flat light background, ".repeat(20)),
            1 => (Image::Wide, "Prompt: a red card on a flat light background".to_owned()),
            _ => (Image::Small, String::new()),
        };
        let (w, h) = kind.size();
        // One pixel row more each time: no two images are the same file.
        let source = AttachmentSource::Bytes { name: format!("image-{i}.png"), data: png(w, h + i / 3) };
        let Ok(Response::Attachment(attachment)) = stage.mock.handle(Request::AddAttachment { category, source }) else { panic!("no attachment") };
        let mut parts = if words.is_empty() { Vec::new() } else { text(words) };
        parts.push(Part::Attachment { attachment });
        script.say(agents[i as usize % authors], parts);
    }
    stage.history(room, script.messages);
    store.update(cx, |s, cx| s.load_media(category, cx)).detach();
    pump(cx, |cx| store.read_with(cx, |s, _| s.media_items(category).len() >= 24));
    store.update(cx, |s, cx| {
        let id = |s: &AppStore, ix: usize| s.media_items(category)[ix].id().clone();
        let (approved, rejected) = (id(s, 8), id(s, 5));
        // A paused queue keeps the reject to itself: no agent answers in the middle of a test.
        s.pause_queue(room, true, cx);
        let note = "the light comes from the wrong side and the hands have six fingers, ".repeat(3);
        s.send_verdict(category, &rejected, Verdict::Rejected { note: Some(note) }, cx).unwrap();
        s.send_verdict(category, &approved, Verdict::Approved, cx).unwrap();
        assert_eq!(s.media_approvals_waiting(category), 1);
    });
    cx.run_until_parked();
    Project { category, room, painter: painter.id }
}

/// The gallery of `project` in a pane of 1000 by 700, with everything decoded that it draws.
fn mount<'a>(cx: &'a mut TestAppContext, project: &Project, look: Look) -> (Rig<'a>, WeakEntity<GalleryWidget>) {
    let state = json!({ "category": project.category.to_string() });
    let (mut rig, gallery) = mount_pane(cx, true, |window, cx| cx.new(|cx| GalleryWidget::new(state, window, cx)));
    rig.resize(1000., 700.);
    pump(rig.cx, |cx| gallery.read_with(cx, |g, _| g.visible().len() >= 24).unwrap());
    a11y_on(rig.cx);
    let error = "The verdict could not be sent, because the connection to the daemon was lost while it was on its way.";
    gallery
        .update(rig.cx, |g, cx| {
            match look {
                Look::Work => {
                    g.set_owner_filter(Some(project.painter), cx);
                    g.error = Some(error.into());
                }
                Look::Nothing => {
                    g.set_owner_filter(Some(AgentId::new()), cx);
                    assert!(g.visible().is_empty());
                }
                Look::Empty => (g.visible, g.counts) = (Vec::new(), [0; 4]),
                Look::Gone => {
                    let id = AttachmentId::parse(&"ab".repeat(32)).unwrap();
                    g.viewer = Some(Viewer { id, actual: false, full: None, full_error: None, token: 0 });
                }
                _ => {}
            }
            cx.notify();
        })
        .unwrap();
    if let Some((image, note)) = shown(look) {
        let wanted = image.size();
        gallery
            .update_in(rig.cx, |g, window, cx| {
                let ix = match image {
                    Image::Small => 3,
                    Image::Wide => 4,
                    Image::Tall => 5,
                };
                g.show(g.visible()[ix].clone(), cx);
                if note {
                    g.start_reject(window, cx);
                }
                g.error = (look == Look::Error).then(|| error.into());
            })
            .unwrap();
        let ready = |g: &GalleryWidget| {
            let id = g.viewer_image()?;
            let ((w, h), _) = g.image_facts(id)?;
            (w == wanted.0 && h >= wanted.1).then_some(())
        };
        pump(rig.cx, |cx| {
            cx.update(|cx| cx.refresh_windows());
            gallery.read_with(cx, |g, _| ready(g).is_some()).unwrap()
        });
    }
    // Nothing on screen is still to be decoded, and the focus is not in the view (else dropping it would draw again).
    pump(rig.cx, |cx| {
        cx.update(|cx| cx.refresh_windows());
        gallery.read_with(cx, |g, _| g.thumbs.values().all(|t| *t != ThumbState::Loading)).unwrap()
    });
    rig.cx.update(|window, cx| window.blur(cx));
    refresh(rig.cx);
    (rig, gallery)
}

/// The image in the viewer, and whether the note is open.
fn shown(look: Look) -> Option<(Image, bool)> {
    match look {
        Look::Viewer(image, note) => Some((image, note)),
        Look::Error => Some((Image::Wide, true)),
        _ => None,
    }
}

/// The tiles of the first row.
fn first_row(rig: &mut Rig) -> Vec<Region> {
    let tiles = rig.indexed("gallery-tile-", 24);
    let top = tiles.first().map_or(0., Region::top);
    tiles.into_iter().take_while(|t| (t.top() - top).abs() < TOL).collect()
}

const SECTIONS: [&str; 5] = ["gallery-notice", "gallery-grid", "gallery-bar", "gallery-stage", "gallery-foot"];
const FOOT: [&str; 4] = ["gallery-caption", "gallery-actions", "gallery-note", "gallery-error"];

/// Everything whose place a resize decides.
fn parts(rig: &mut Rig) -> Vec<Region> {
    let mut parts = rig.regions(&SECTIONS);
    parts.extend(rig.regions(&FOOT));
    parts.extend(rig.regions(&[VIEWER_IMAGE_SELECTOR, "gallery-prev", NEXT_SELECTOR]));
    parts.extend(first_row(rig));
    parts
}

fn check(rig: &mut Rig, case: &str, look: Look, natural: Option<(f32, f32)>, found: &mut Findings) {
    let root = rig.region("gallery-root").expect("the gallery is drawn");
    let sections = rig.regions(&SECTIONS);
    found.stacked(case, &sections);
    for s in &sections {
        found.inside(case, s, &root);
    }
    let controls = controls(rig);
    let least = match look {
        Look::Viewer(..) | Look::Error => 4,
        Look::Nothing | Look::Gone => 1,
        // The filters are in the pane header: here are only the tiles.
        Look::Grid(_) | Look::Work | Look::Empty => 0,
    };
    assert!(controls.len() >= least, "{case}: {} controls", controls.len());
    for control in &controls {
        across(found, case, control, &root);
    }

    if let (Some(error), Some(notice)) = (rig.region("gallery-error"), rig.region("gallery-notice")) {
        found.inside(case, &error, &notice);
        found.check("error", error.height() >= 20., || format!("{case}: {} has no room for a line", error.describe()));
    }
    assert_eq!(matches!(look, Look::Work | Look::Error), rig.region("gallery-error").is_some(), "{case}");
    if let Some(grid) = rig.region("gallery-grid") {
        found.check("room", grid.height() >= (root.height() * 0.3).min(120.), || format!("{case}: only {:.1} px are left for {}", grid.height(), grid.describe()));
        let row = first_row(rig);
        let fit = if matches!(look, Look::Nothing | Look::Empty) { 0 } else { columns_for(grid.width()) };
        found.check("columns", row.len() == fit, || format!("{case}: {} tiles in a row that has room for {fit}", row.len()));
        for tile in &row {
            across(found, case, tile, &grid);
        }
    }
    if let Some(words) = rig.region("gallery-empty") {
        let place = rig.region("gallery-grid").unwrap_or(root.clone());
        found.check("words", words.top() >= place.top() - TOL, || format!("{case}: {} starts above {}", words.describe(), place.describe()));
        assert!(matches!(look, Look::Empty | Look::Gone), "{case}");
    }
    if let Some(words) = rig.region("gallery-words") {
        let place = if look == Look::Gone { root.clone() } else { rig.region("gallery-grid").unwrap() };
        found.check("words", words.top() >= place.top() - TOL, || format!("{case}: {} starts above {}", words.describe(), place.describe()));
        // What is higher than its place scrolls: `the_way_out_of_an_empty_grid_can_be_scrolled_to`.
        let button = controls.iter().find(|c| ["[Show all]", "[Back to the grid]"].contains(&c.name.as_str())).expect("the way out");
        found.inside(case, button, &words);
    }

    if let Some(stage) = rig.region("gallery-stage") {
        // The dock gives the gallery 230 px at least; below that the stage still holds the arrows.
        let least = if root.height() < 230. { 30. } else { (root.height() * 0.2).min(80.) };
        found.check("room", stage.height() >= least, || format!("{case}: only {:.1} px are left for {}", stage.height(), stage.describe()));
        let middle = |r: &Region| ((r.left() + r.right()) / 2., (r.top() + r.bottom()) / 2.);
        let at = middle(&stage);
        for arrow in rig.regions(&["gallery-prev", NEXT_SELECTOR]) {
            found.inside(case, &arrow, &stage);
            found.check("arrow", (middle(&arrow).1 - at.1).abs() <= 1., || format!("{case}: {} is not in the middle of {}", arrow.describe(), stage.describe()));
        }
        if let (Some(image), Some(n)) = (rig.region(VIEWER_IMAGE_SELECTOR), natural) {
            let scale = fit_scale(n, (stage.width(), stage.height()));
            found.inside(case, &image, &stage);
            let off = (middle(&image).0 - at.0, middle(&image).1 - at.1);
            found.check("centered", off.0.abs() <= 1. && off.1.abs() <= 1., || format!("{case}: {} is not in the middle of {}", image.describe(), stage.describe()));
            found.check("fit", (image.width() - n.0 * scale).abs() <= 1. && (image.height() - n.1 * scale).abs() <= 1., || {
                format!("{case}: {} should be {:.1} x {:.1} in {}", image.describe(), n.0 * scale, n.1 * scale, stage.describe())
            });
            let used = (image.width() / stage.width()).max(image.height() / stage.height());
            found.check("fit", used >= 0.6, || format!("{case}: {} leaves most of {} empty", image.describe(), stage.describe()));
        }
        // What one presses for a verdict, and the note one types, are in view.
        let foot = rig.region("gallery-foot").unwrap();
        let rows = rig.regions(&FOOT);
        found.stacked(case, &rows);
        for row in rows.iter().chain(&rig.regions(&["gallery-bar"])) {
            found.check("line", row.height() >= 20., || format!("{case}: {} has no room for a line", row.describe()));
        }
        assert!(rig.region("gallery-note").is_some() == shown(look).unwrap().1, "{case}");
        for part in rig.regions(&["gallery-caption", APPROVE_SELECTOR, REJECT_SELECTOR, "gallery-note", REJECT_SEND_SELECTOR, "gallery-error"]) {
            found.inside(case, &part, &foot);
            found.inside(case, &part, &root);
        }
    }
}

fn natural(rig: &mut Rig, gallery: &WeakEntity<GalleryWidget>) -> Option<(f32, f32)> {
    gallery.read_with(rig.cx, |g, _| g.viewer_image().and_then(|id| g.image_facts(id)).map(|((w, h), _)| (w as f32, h as f32))).unwrap()
}

fn authors_of(look: Look) -> usize {
    match look {
        Look::Grid(n) => n,
        Look::Work | Look::Nothing | Look::Empty => 4,
        Look::Viewer(..) | Look::Error | Look::Gone => 1,
    }
}

#[gpui::test]
fn the_parts_of_the_gallery_stay_apart_and_in_the_pane_at_every_size(cx: &mut TestAppContext) {
    let mut found = Findings::default();
    for look in LOOKS {
        let project = project(cx, authors_of(look));
        for zoom in [0, 4] {
            cx.set_global(mlc_ui_theme::Theme::desktop(zoom, false));
            let (mut rig, gallery) = mount(cx, &project, look);
            let natural = natural(&mut rig, &gallery);
            assert_eq!(natural.is_some(), shown(look).is_some(), "{look:?}");
            for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
                rig.resize(w, h);
                check(&mut rig, &format!("{look:?} zoom {zoom} {w}x{h}"), look, natural, &mut found);
            }
        }
    }
    found.assert_clean("the gallery, settled");
}

#[gpui::test]
fn the_first_frame_of_a_new_size_is_already_right(cx: &mut TestAppContext) {
    const STEPS: [((f32, f32), (f32, f32)); 5] =
        [((1000., 700.), (400., 700.)), ((400., 700.), (1000., 700.)), ((1000., 700.), (1000., 300.)), ((700., 260.), (700., 900.)), ((1400., 900.), (320., 230.))];
    let mut found = Findings::default();
    for look in LOOKS {
        let project = project(cx, authors_of(look));
        let settled = {
            let (mut rig, _gallery) = mount(cx, &project, look);
            STEPS.map(|(from, to)| {
                rig.resize(from.0, from.1);
                rig.resize(to.0, to.1);
                parts(&mut rig)
            })
        };
        for ((from, to), settled) in STEPS.into_iter().zip(settled) {
            // The view is gone after its first frame: a new one for every step.
            let (mut rig, _) = mount(cx, &project, look);
            rig.resize(from.0, from.1);
            rig.resize_first_frame(to.0, to.1);
            compare_frames(&format!("{look:?} {from:?} -> {to:?}"), &settled, &parts(&mut rig), &mut found);
        }
    }
    found.assert_clean("the gallery, first frame");
}

// ── in use ──

/// Presses the control with this accessible name, which has to be in view inside `place`.
#[track_caller]
fn press(rig: &mut Rig, name: &str, place: &str) {
    let place = rig.region(place).expect("its place is drawn");
    let all = controls(rig);
    let button = all.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no {name} among {all:?}"));
    let at = button.bounds.center();
    assert!(place.bounds.contains(&at), "{} is not in view in {}", button.describe(), place.describe());
    rig.cx.simulate_click(at, gpui::Modifiers::none());
    rig.cx.run_until_parked();
}

/// In the lowest pane the dock makes, the prompt and the second row of the buttons are a flick of the wheel
/// away, and work.
#[gpui::test]
fn what_gives_way_to_the_image_can_be_scrolled_to(cx: &mut TestAppContext) {
    let project = project(cx, 1);
    let (mut rig, _gallery) = mount(cx, &project, Look::Viewer(Image::Tall, false));
    rig.resize(320., 230.);
    let stage = rig.region("gallery-stage").unwrap();
    assert!(stage.height() >= 90., "{}", stage.describe());

    flick(&mut rig, "gallery-caption", -5000.);
    let (prompt, place) = (rig.region(CAPTION_SELECTOR).unwrap(), rig.region("gallery-caption").unwrap());
    assert!(prompt.height() > 100. && (prompt.bottom() - place.bottom()).abs() <= TOL, "{} ends where {} does", prompt.describe(), place.describe());

    flick(&mut rig, "gallery-actions", -34.);
    let open = "[Open in #concept-art-for-the-second-season-and-its-posters]";
    press(&mut rig, open, "gallery-actions");
    let selected = rig.cx.update(|_, cx| AppStore::global(cx).read(cx).selected_room);
    assert_eq!(selected, Some(project.room), "the room of the image is selected");
    assert_eq!(rig.region("gallery-stage").unwrap().bounds, stage.bounds, "and nothing of this moved the image");
}

/// The note takes the place of the prompt and the buttons in a low pane; with Esc they are back.
#[gpui::test]
fn the_note_has_its_place_in_the_lowest_pane(cx: &mut TestAppContext) {
    let project = project(cx, 1);
    let (mut rig, gallery) = mount(cx, &project, Look::Viewer(Image::Tall, false));
    rig.resize(320., 230.);
    press(&mut rig, "[Reject…]", "gallery-actions");
    assert!(gallery.read_with(rig.cx, |g, _| g.note_open()).unwrap());
    assert!(rig.region("gallery-note").is_some() && rig.region("gallery-actions").is_none());
    rig.cx.simulate_input("too dark");
    assert_eq!(gallery.read_with(rig.cx, |g, cx| g.note_input().read(cx).text().to_string()).unwrap(), "too dark");
    press(&mut rig, "[Cancel]", "gallery-note");
    assert!(rig.region("gallery-note").is_none() && rig.region("gallery-actions").is_some());
}

#[gpui::test]
fn the_way_out_of_an_empty_grid_can_be_scrolled_to(cx: &mut TestAppContext) {
    let project = project(cx, 4);
    let (mut rig, gallery) = mount(cx, &project, Look::Nothing);
    rig.resize(320., 170.);
    let (words, grid) = (rig.region("gallery-words").unwrap(), rig.region("gallery-grid").unwrap());
    assert!(words.bottom() > grid.bottom() + 20., "{} does not fit {}", words.describe(), grid.describe());
    flick(&mut rig, "gallery-grid", -5000.);
    press(&mut rig, "[Show all]", "gallery-grid");
    assert_eq!(gallery.read_with(rig.cx, |g, _| g.visible().len()).unwrap(), 24);
}

/// The keys go by the columns that are on screen.
#[gpui::test]
fn the_keys_follow_the_columns_of_the_new_width(cx: &mut TestAppContext) {
    let project = project(cx, 1);
    let (mut rig, gallery) = mount(cx, &project, Look::Grid(1));
    gallery.update_in(rig.cx, |g, window, cx| window.focus(&g.focus, cx)).unwrap();
    let cursor = |rig: &mut Rig| gallery.read_with(rig.cx, |g, _| g.cursor.as_ref().and_then(|c| g.visible().iter().position(|v| v == c))).unwrap();
    rig.cx.simulate_keystrokes("right down");
    assert_eq!(cursor(&mut rig), Some(6), "six columns at 1000 px");
    rig.resize(400., 500.);
    rig.cx.simulate_keystrokes("down down down down");
    assert_eq!(cursor(&mut rig), Some(14), "two at 400 px");
    let (tile, grid) = (rig.region("gallery-tile-14").expect("it is in view"), rig.region("gallery-grid").unwrap());
    assert!(tile.top() >= grid.top() && tile.bottom() <= grid.bottom(), "{} in {}", tile.describe(), grid.describe());
}

/// The pane changed its width while the viewer was open: the grid comes back at the row that has the image now.
#[gpui::test]
fn closing_the_viewer_finds_its_image_in_the_grid_of_the_new_width(cx: &mut TestAppContext) {
    let project = project(cx, 1);
    let (mut rig, gallery) = mount(cx, &project, Look::Grid(1));
    gallery.update(rig.cx, |g, cx| g.show(g.visible()[20].clone(), cx)).unwrap();
    rig.resize(400., 500.);
    gallery.update(rig.cx, |g, cx| g.close_viewer(cx)).unwrap();
    rig.cx.run_until_parked();
    let (tile, grid) = (rig.region("gallery-tile-20").expect("it is in view"), rig.region("gallery-grid").unwrap());
    assert!(tile.top() >= grid.top() && tile.bottom() <= grid.bottom(), "{} in {}", tile.describe(), grid.describe());
}

/// Scrolled to the end of a long narrow grid, the first frame of a wide pane shows the end of a short wide one.
#[gpui::test]
fn a_scrolled_grid_is_filled_in_the_first_frame_of_a_wider_pane(cx: &mut TestAppContext) {
    let project = project(cx, 1);
    let (mut rig, _gallery) = mount(cx, &project, Look::Grid(1));
    rig.resize(320., 400.);
    flick(&mut rig, "gallery-grid", -9000.);
    assert!(rig.region("gallery-tile-23").is_some() && rig.region("gallery-tile-0").is_none(), "one column, at its end");
    rig.resize_first_frame(1000., 400.);
    let (last, grid) = (rig.region("gallery-tile-23").expect("the last tile is drawn"), rig.region("gallery-grid").unwrap());
    assert!(last.bottom() <= grid.bottom() && last.top() > grid.top(), "{} in {}", last.describe(), grid.describe());
}

/// A resize is not a reason for the gallery to draw itself once more.
#[gpui::test]
fn resizing_never_makes_the_gallery_notify_itself(cx: &mut TestAppContext) {
    let project = project(cx, 4);
    for look in [Look::Grid(4), Look::Viewer(Image::Wide, false)] {
        let (mut rig, gallery) = mount(cx, &project, look);
        // Every tile was drawn once: none is decoded later.
        for (w, h) in [(1400., 900.), (320., 200.), (1000., 700.)] {
            rig.resize(w, h);
        }
        pump(rig.cx, |cx| gallery.read_with(cx, |g, _| g.thumbs.values().all(|t| *t != ThumbState::Loading)).unwrap());
        let entity = gallery.upgrade().unwrap();
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = count.clone();
        let _watch = rig.cx.update(|_, cx| cx.observe(&entity, move |_, _| seen.set(seen.get() + 1)));
        for (w, h) in [(700., 700.), (400., 420.), (320., 230.), (1400., 300.), (1000., 900.)] {
            rig.resize(w, h);
        }
        assert_eq!(count.get(), 0, "{look:?}");
    }
}

/// The filters, the size and the backdrop are in the pane header, which says what is left out.
#[gpui::test]
fn the_header_has_every_control(cx: &mut TestAppContext) {
    let project = project(cx, 4);
    let (rig, gallery) = mount(cx, &project, Look::Grid(4));
    let gallery = gallery.upgrade().unwrap();
    let controls = |rig: &mut Rig| {
        rig.cx.run_until_parked();
        let controls = rig.cx.update(|_, cx| GalleryWidget::controls(&gallery, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let press = |rig: &mut Rig, id: &str| {
        let run = controls(rig).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        rig.cx.update(|window, cx| run(window, cx));
    };
    let mut rig = rig;
    for status in StatusFilter::ALL.iter().rev() {
        press(&mut rig, &format!("gallery-status:{}", status.as_str()));
        assert_eq!(gallery.read_with(rig.cx, |g, _| g.status_filter()), *status);
        let said = controls(&mut rig).context.unwrap_or_default().contains(status.label());
        assert_eq!(said, *status != StatusFilter::All, "a filter is said in the header");
    }
    let author = gallery.read_with(rig.cx, |g, _| g.authors[1].0);
    press(&mut rig, "gallery-author:1");
    assert_eq!(gallery.read_with(rig.cx, |g, _| g.author_filter()), Some(author));
    press(&mut rig, "gallery-everyone");
    assert_eq!(gallery.read_with(rig.cx, |g, _| g.author_filter()), None);
    gallery.update(rig.cx, |g, cx| g.set_owner_filter(Some(project.painter), cx));
    assert!(controls(&mut rig).choice("gallery-owner").is_some_and(|c| c.chosen == Some(true)), "the work of one agent is one of the choices");
    press(&mut rig, "gallery-owner");
    assert_eq!(gallery.read_with(rig.cx, |g, _| g.owner_filter()), None);

    // One approval waits (see `project`).
    press(&mut rig, SEND_APPROVALS_SELECTOR);
    assert_eq!(gallery.read_with(rig.cx, |g, cx| g.approvals_waiting(cx)), 0);
    assert!(controls(&mut rig).run(SEND_APPROVALS_SELECTOR).is_none(), "nothing waits any more");

    gallery.update(rig.cx, |g, cx| g.show(g.visible()[2].clone(), cx));
    assert!(controls(&mut rig).context.unwrap().contains("3 of 24"));
    press(&mut rig, "gallery-actual");
    assert!(gallery.read_with(rig.cx, |g, _| g.viewer_actual_size()));
    press(&mut rig, "gallery-fit");
    assert!(!gallery.read_with(rig.cx, |g, _| g.viewer_actual_size()));
    for backdrop in Backdrop::ALL {
        press(&mut rig, &format!("gallery-backdrop:{}", backdrop.as_str()));
        assert_eq!(gallery.read_with(rig.cx, |g, _| g.backdrop()), backdrop);
    }
}
