//! Settings → *About* (docs/specs/updates.md §9): what runs here, where its data lives, what it is made of.
//!
//! * The head: the mark, the version and its signature, and "Copy details": the lines somebody needs in a bug report
//!   ([`details`]). They hold versions and the kind of computer; no name, no folder, no account and no key.
//! * What is running: the app, mlcd and sub-zero with how long they run, whether they fit each other, the system.
//! * This computer: the data folder and its size (a button leads to Storage).
//! * So far: a few counts out of the store. Nothing is asked for them.
//! * Credits: the license, the fonts with their license texts, and GPUI.
//! * One extra: a line about malachite, the mineral. It is another one on every visit and with every click on the mark,
//!   which takes another of the accents' colours.
//!
//! What it shows moves with the store's metadata and with `updates::PageState::watch`, like the page Updates.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{prelude::*, *};
use mlc_protocol::build::Compat;
use mlc_protocol::subzero::ProcOwner;
use mlc_protocol::{BuildInfo, Millis, now_ms};
use mlc_ui_kit::{ScrollExt as _, Tooltip, icons as ic, region, select};
use mlc_ui_state::StoreState;
use mlc_ui_theme::{Accent, ActiveTheme as _};

use super::super::MalachiteRoot;
use super::super::updates::{Tone, active_release, ago, fact, identity, section, signature_label, ui_line};
use super::{Act, Page, ROW_HEIGHT, ROW_INSET, Settings, button, cell, control, glyph, line, page_heading, page_scroll, stack, table};

/// Where GPUI comes from (`.gitmodules`).
const GPUI_URL: &str = "https://github.com/zed-industries/gpui";
/// How long "Copied" stays on the button.
const COPIED_FOR: Duration = Duration::from_secs(4);

/// True things about the mineral, one at a time.
const FACTS: [&str; 8] = [
    "Malachite is a copper carbonate. The copper is what makes it green.",
    "Its name comes from the Greek word for mallow, after the green of its leaves.",
    "Ground to a powder it is one of the oldest green pigments. In ancient Egypt it was worn as eye paint.",
    "It is soft for a stone, about 3.5 to 4 on the Mohs scale: a steel knife scratches it.",
    "Its bands are layers that grew one after another, each a slightly different green.",
    "It often grows beside azurite, a blue copper carbonate that can slowly turn into malachite.",
    "The Malachite Room of the Winter Palace in Saint Petersburg is lined with stone from the Urals.",
    "People dug for it in the copper mines of the Great Orme in Wales in the Bronze Age.",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Do {
    Copy,
    /// The mark was clicked: another line, another colour.
    Fact,
    Licenses,
    Gpui,
}

/// What the page needs besides the store.
#[derive(Default)]
pub(super) struct PageState {
    /// Which of [`FACTS`] is shown.
    fact: usize,
    /// How often the mark was clicked.
    clicks: usize,
    licenses: bool,
    copied: Option<Instant>,
    _copied: Option<Task<()>>,
}

/// One running program: what it is, and since when it runs.
fn running(build: Option<&BuildInfo>, connected: bool, since: Option<Millis>, now: Millis) -> String {
    if !connected {
        return "Not connected".into();
    }
    let version = build.map_or_else(|| "Version not reported".to_string(), identity);
    match since {
        Some(ms) => format!("{version} · started {}", ago(ms, now)),
        None => version,
    }
}

fn since(s: &StoreState, owner: &ProcOwner) -> Option<Millis> { s.subzero.procs.values().filter(|p| p.owner == *owner).map(|p| p.started_ms).min() }

/// The kind of computer. On Windows mlcd runs in a Linux of Malachite's own.
fn platform(demo: bool) -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    let arch = std::env::consts::ARCH;
    if cfg!(windows) && !demo { format!("{os} ({arch}), with mlcd in Linux (WSL)") } else { format!("{os} ({arch})") }
}

fn compat_line(s: &StoreState) -> (String, Tone) {
    match (s.compat(), s.connection.is_connected()) {
        (_, false) => ("Not connected".into(), Tone::Neutral),
        (Compat::Ok, true) => ("The app and mlcd fit each other".into(), Tone::Good),
        (other, true) => (other.summary("mlcd").unwrap_or_default(), Tone::Warn),
    }
}

/// The lines of "Copy details". Only versions and the kind of computer go in: everything here is public or says nothing
/// about the person, so it can be pasted into a bug report without reading it first.
fn details(s: &StoreState, subzero: Option<&BuildInfo>, demo: bool) -> String {
    let app = s.self_build();
    let build = |b: Option<&BuildInfo>, connected: bool| match b {
        _ if !connected => "not connected".to_string(),
        Some(b) => format!("{} · {} · api {}", identity(b), b.channel, b.api),
        None => "version not reported".into(),
    };
    [
        format!("Malachite {}", build(Some(app), true)),
        format!("mlcd {}", build(s.daemon_build.as_ref(), s.connection.is_connected())),
        format!("sub-zero {}", build(subzero, s.subzero.is_connected())),
        format!("Compatibility: {}", compat_line(s).0),
        format!("Release: {}", active_release(s).unwrap_or_else(|| signature_label(None))),
        format!("System: {}", platform(demo)),
    ]
    .join("\n")
}

/// `path` with the home folder as `~`: shorter, and a screenshot does not show the account's name.
fn short_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => PathBuf::from("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

/// `"1 agent"`, `"12 agents"`.
fn counted(n: u64, one: &str, many: &str) -> String { format!("{} {}", region::count(n), if n == 1 { one } else { many }) }

impl MalachiteRoot {
    /// The page was opened: another line about the mineral, and ask who sub-zero is and how large the data is.
    pub(super) fn about_opened(&mut self, cx: &mut Context<Self>) {
        self.updates_opened(cx);
        self.store.update(cx, |s, cx| s.refresh_storage(false, cx)).detach();
        if let Some(d) = self.settings.as_mut() {
            d.about = PageState { fact: (now_ms() / 1000) as usize % FACTS.len(), ..Default::default() };
        }
    }

    pub(super) fn about_action(&mut self, action: Do, _: &mut Window, cx: &mut Context<Self>) {
        let demo = self.is_demo(cx);
        let Some(d) = self.settings.as_mut() else { return };
        match action {
            Do::Copy => {
                cx.write_to_clipboard(ClipboardItem::new_string(details(self.store.read(cx), d.updates.subzero.as_ref(), demo)));
                d.about.copied = Some(Instant::now());
                d.about._copied = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(COPIED_FOR).await;
                    let _ = this.update(cx, |root, cx| {
                        if let Some(d) = root.settings.as_mut() {
                            d.about.copied = None;
                            cx.notify();
                        }
                    });
                }));
            }
            Do::Fact => {
                d.about.clicks += 1;
                d.about.fact = (d.about.fact + 1) % FACTS.len();
            }
            Do::Licenses => d.about.licenses = !d.about.licenses,
            Do::Gpui => cx.open_url(GPUI_URL),
        }
        cx.notify();
    }

    pub(super) fn about_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        let s = self.store.read(cx);
        page_scroll("about-body", inset, cx)
            .debug_selector(|| "settings-page:about".into())
            .child(page_heading("About", "What runs here, where it keeps your work and what it is made of.", cx))
            .child(self.about_head(d, s, cx))
            .child(section("What is running", self.about_running(d, s, cx), cx))
            .child(section("On this computer", self.about_computer(s, cx), cx))
            .child(section("So far", self.about_counts(s, cx), cx))
            .child(section("Credits", self.about_credits(d, cx), cx))
            .into_any_element()
    }

    /// The mark, the name, the version and its signature, "Copy details", and a line about the mineral.
    fn about_head(&self, d: &Settings, s: &StoreState, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let app = s.self_build();
        let signature = active_release(s).unwrap_or_else(|| signature_label(None));
        let copied = d.about.copied.is_some();
        // The accent in use first, then the others in turn.
        let start = Accent::ALL.iter().position(|a| *a == self.appearance.accent).unwrap_or(0);
        let tint = Accent::ALL[(start + d.about.clicks) % Accent::ALL.len()].color(t.appearance);
        let fact = FACTS[d.about.fact % FACTS.len()];
        table(c)
            .child(
                line()
                    .px(px(ROW_INSET))
                    .py(px(20.))
                    .gap(px(16.))
                    .child(
                        control("about-mark", "The Malachite mark. Click for another line about the mineral".into(), false, false, cx)
                            .debug_selector(|| "about:mark".into())
                            .size(px(72.))
                            .px_0()
                            .justify_center()
                            .rounded(px(16.))
                            .child(svg().path("mark.svg").size(px(48.)).text_color(tint))
                            .on_click(cx.listener(|root, _, w, cx| {
                                cx.stop_propagation();
                                root.settings_action(Act::About(Do::Fact), w, cx)
                            })),
                    )
                    .child(
                        cell()
                            .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::SEMIBOLD).child("Malachite"))
                            .child(select::words("about-version", format!("Version {} · {} channel", identity(app), app.channel)))
                            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(select::words("about-signature", signature))),
                    )
                    .child(
                        button("about-copy", if copied { "Copied" } else { "Copy details" }, if copied { ic::CHECK } else { ic::COPY }, false, Act::About(Do::Copy), cx)
                            .debug_selector(|| "about:copy".into())
                            .bg(c.hover)
                            .text_color(c.text)
                            .tooltip(Tooltip::text("Versions and the kind of computer, for a bug report. No names, folders or keys.")),
                    ),
            )
            .child(
                line()
                    .id("about-fact")
                    .debug_selector(|| "about:fact".into())
                    .role(Role::Status)
                    .aria_label(fact)
                    .min_h(px(46.))
                    .px(px(ROW_INSET))
                    .py(px(10.))
                    .gap(px(10.))
                    .border_t_1()
                    .border_color(c.border)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(glyph(ic::SPARK).text_size(px(15.)))
                    .child(div().flex_1().min_w_0().child(fact)),
            )
    }

    fn about_running(&self, d: &Settings, s: &StoreState, cx: &Context<Self>) -> Div {
        let c = &cx.theme().colors;
        let now = now_ms();
        let connected = s.connection.is_connected();
        let (compat, compat_tone) = compat_line(s);
        let stale = connected && s.daemon_is_stale();
        let mut mlcd = running(s.daemon_build.as_ref(), connected, since(s, &ProcOwner::Daemon("mlcd".into())), now);
        if stale {
            mlcd.push_str(" · older than the one installed");
        }
        let mlcd_tone = if stale || !connected { Tone::Warn } else { Tone::Neutral };
        let subzero = running(d.updates.subzero.as_ref(), s.subzero.is_connected(), since(s, &ProcOwner::SubZero), now);
        let release = s.update.installed.as_ref().map(|r| r.version.as_str());
        table(c)
            .child(fact(true, "Engine (mlcd)", mlcd, mlcd_tone, false, cx).child(self.restart_button(cx)))
            .when_some(d.updates.error.clone(), |v, error| {
                v.child(
                    line()
                        .id("about-error")
                        .role(Role::Alert)
                        .aria_label(error.clone())
                        .px(px(ROW_INSET))
                        .pb(px(10.))
                        .gap(px(8.))
                        .text_size(cx.theme().metrics.text_sm)
                        .text_color(c.danger)
                        .child(glyph(ic::WARNING))
                        .child(div().flex_1().min_w_0().child(error)),
                )
            })
            .child(fact(false, "Supervisor (sub-zero)", subzero, Tone::Neutral, false, cx))
            .child(fact(false, "Compatibility", compat, compat_tone, false, cx))
            .children(ui_line(&s.subzero.ui_builds, release).map(|ui| fact(false, "Interface", ui, Tone::Neutral, false, cx)))
    }

    fn about_computer(&self, s: &StoreState, cx: &Context<Self>) -> Div {
        let c = &cx.theme().colors;
        let demo = self.is_demo(cx);
        let status = s.storage.status.as_ref();
        // Where mlcd keeps it, as this computer names it. On Windows only mlcd knows the place.
        let folder = match status {
            _ if demo => None,
            Some(status) => Some(mlc_ui_state::local_path(&status.data_dir)),
            None => (!cfg!(windows)).then(mlc_protocol::paths::data_dir),
        };
        let folder = match folder {
            Some(path) => short_path(&path, std::env::home_dir().as_deref()),
            None if demo => "Nowhere: this is a preview with made-up data".into(),
            None => "Known once mlcd answers".into(),
        };
        let size = status.filter(|x| !demo && x.counted_ms.is_some()).map(|x| format!("{} in {}", region::size(x.bytes), counted(x.files, "file", "files")));
        table(c)
            .child(fact(true, "System", platform(demo), Tone::Neutral, false, cx))
            .child(
                fact(false, "Your data", folder, Tone::Neutral, false, cx)
                    .child(button("about-storage", "Storage", ic::DISK, false, Act::Page(Page::Storage), cx).debug_selector(|| "about:storage".into())),
            )
            .children(size.map(|size| fact(false, "Size", size, Tone::Neutral, false, cx)))
    }

    /// Counts the store has anyway. Messages are not among them: the store only holds the recent ones of open rooms.
    fn about_counts(&self, s: &StoreState, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let now = now_ms();
        let tokens: u64 = s.agents.values().map(|a| a.input_tokens.saturating_add(a.output_tokens)).fold(0, u64::saturating_add);
        let oldest = s.agents.values().min_by_key(|a| a.created_ms);
        let number = |value: String, label: &'static str| {
            stack()
                .flex_1()
                .min_w(px(110.))
                .gap(px(2.))
                .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::SEMIBOLD).child(value))
                .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(label))
        };
        let (agents, projects) = (s.agents.len() as u64, s.categories.len() as u64);
        table(c)
            .debug_selector(|| "about:counts".into())
            .child(
                line()
                    .flex_wrap()
                    .items_start()
                    .gap(px(16.))
                    .px(px(ROW_INSET))
                    .py(px(16.))
                    .child(number(region::count(projects), if projects == 1 { "project" } else { "projects" }))
                    .child(number(region::count(agents), if agents == 1 { "agent" } else { "agents" }))
                    .child(number(mlc_ui_nav::format_count(tokens), "tokens read and written")),
            )
            .children(oldest.map(|a| fact(false, "Oldest agent", format!("{}, made {}", a.spec.name, ago(a.created_ms, now)), Tone::Neutral, false, cx)))
    }

    fn about_credits(&self, d: &Settings, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let fonts = mlc_ui_theme::assets::LICENSES.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
        let open = d.about.licenses;
        table(c)
            .child(fact(true, "License", env!("CARGO_PKG_LICENSE"), Tone::Neutral, false, cx))
            .child(
                fact(false, "Drawn with", "GPUI, the interface library of the Zed editor", Tone::Neutral, false, cx).child(
                    button("about-gpui", "Open", ic::EXTERNAL, false, Act::About(Do::Gpui), cx)
                        .aria_label("Open GPUI's page")
                        .debug_selector(|| "about:gpui".into())
                        .tooltip(Tooltip::text(GPUI_URL)),
                ),
            )
            .child(
                fact(false, "Fonts", fonts, Tone::Neutral, false, cx).min_h(px(ROW_HEIGHT)).child(
                    button("licenses", if open { "Hide licenses" } else { "Font licenses" }, ic::INFO, open, Act::About(Do::Licenses), cx)
                        .debug_selector(|| "settings:licenses".into()),
                ),
            )
            .when(open, |v| {
                v.child(
                    stack()
                        .debug_selector(|| "settings:license-texts".into())
                        .max_h(px(220.))
                        .scroll_y("license-texts")
                        .gap(px(12.))
                        .p(px(ROW_INSET))
                        .border_t_1()
                        .border_color(c.border)
                        .bg(c.code_bg)
                        .text_size(t.metrics.text_xs)
                        .children(mlc_ui_theme::assets::LICENSES.iter().map(|(name, text)| {
                            stack()
                                .gap(px(4.))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(*name))
                                .child(div().font_family(t.fonts.mono.clone()).text_color(c.text_muted).child(*text))
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{identity, running, short_path};

    #[test]
    fn a_home_folder_is_not_named() {
        let home = Path::new("/home/ann");
        assert_eq!(short_path(&home.join("data"), Some(home)).replace('\\', "/"), "~/data");
        assert_eq!(short_path(Path::new("/data"), Some(home)), "/data");
        assert_eq!(short_path(Path::new("/data"), None), "/data");
    }

    #[test]
    fn a_program_says_its_version_and_since_when_it_runs() {
        let b = mlc_protocol::build::current("mlcd");
        let id = identity(&b);
        assert_eq!(running(Some(&b), true, Some(0), 7_200_000), format!("{id} · started 2 hours ago"));
        assert_eq!(running(Some(&b), true, None, 0), id);
        assert_eq!(running(Some(&b), false, Some(0), 0), "Not connected");
        assert_eq!(running(None, true, None, 0), "Version not reported");
    }
}
