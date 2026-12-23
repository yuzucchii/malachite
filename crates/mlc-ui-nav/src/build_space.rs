//! Settings → Storage: how much space the builds of agents may take (docs/specs/build-store.md §6). Four levels, each with
//! what it would take on this Mac; what is there and what compressing really saved; and, folded away, the details for all
//! builds, one language or one project.
//!
//! * The row is an entity of its own: a page makes it when it opens ([`BuildSpace::new`]) and drops it when it closes. It
//!   asks the daemon for the state then, after every change (also one made in the terminal), and every two seconds while the store works on something.
//! * A number a level would take is an estimate from a sample of the real files and says so. The daemon is asked for one
//!   when it has none, or one older than a day.
//! * A refused choice is shown as it was, with the reason in one line (`builds:note`).
//! * Sizes are written in this Mac's region. What is read can be selected.
//! * A control that the Tab key reaches comes into view: the row scrolls the page it stands on.
//! * An mlcd without `builds.v1` has no row ([`BuildSpace::available`]).

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, px,
};
use mlc_protocol::buildstore::{BuildScope, LIMIT_SETTING, SETTINGS_PREFIX};
use mlc_protocol::{BuildEstimate, BuildLevel, BuildRule, BuildState, BuildStoreSettings, BuildsRequest, BuildsStatus, CategoryId, now_ms};
use mlc_ui_kit::region::size;
use mlc_ui_kit::{Button, ButtonSize, Collapsible, Radio, Select, SelectEvent, SelectOption, Spinner, Stop, select};
use mlc_ui_state::{AppStore, StoreEvent};
use mlc_ui_theme::ActiveTheme as _;
use serde_json::Value;

use crate::time::format_relative_long;

/// How often to look while the store compresses or deletes something.
const LOOK_AGAIN: Duration = Duration::from_secs(2);
/// Agents go on building: what was estimated yesterday is estimated anew.
const ESTIMATE_LASTS_MS: u64 = 24 * 60 * 60 * 1000;
/// Narrower than this, the number of a level stands under its words.
const CONTROL_W: f32 = 260.;
/// No choice of one's own.
const AS_BEFORE: &str = "";
const RESTORE: &str = "Agents get a compressed build back when they use it. For your terminal or the Finder: mlc storage builds restore <agent or folder>, or without a name for all.";

/// One of the choices under "Details".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Detail {
    Scope,
    Level,
    CompressAfter,
    DeleteAfter,
    Compression,
    Limit,
}

impl Detail {
    const ALL: [Detail; 6] = [Detail::Scope, Detail::Level, Detail::CompressAfter, Detail::DeleteAfter, Detail::Compression, Detail::Limit];

    fn title(self) -> &'static str {
        match self {
            Detail::Scope => "For",
            Detail::Level => "Level",
            Detail::CompressAfter => "Compress a build",
            Detail::DeleteAfter => "Delete a build",
            Detail::Compression => "Compression",
            Detail::Limit => "Limit for all builds together",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Detail::Scope => "A project's choice goes before a language's, and both go before the one for all builds.",
            Detail::Level => "What holds here instead of the level above.",
            Detail::CompressAfter => "How long after its last use.",
            Detail::DeleteAfter => "How long after its last use. Finished results stay, and the agent builds again when it needs to.",
            Detail::Compression => "Stronger takes much longer and saves a few percent more.",
            Detail::Limit => "Over it, builds of agents at rest are deleted, those unused the longest first.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Estimate,
    Compress,
    Save,
}

pub struct BuildSpace {
    store: Entity<AppStore>,
    status: Option<BuildsStatus>,
    /// What this row asked for and waits for.
    work: Option<Work>,
    note: Option<SharedString>,
    scope: BuildScope,
    open: bool,
    /// What the page scrolls with.
    scroll: ScrollHandle,
    details: [Entity<Select>; 6],
    /// Another look is due (only one at a time).
    looking: bool,
    _subscriptions: Vec<Subscription>,
}

impl BuildSpace {
    /// Whether the daemon has a build store.
    pub fn available(store: &AppStore) -> bool { store.can_compress_builds() }

    pub fn new(store: Entity<AppStore>, scroll: &ScrollHandle, cx: &mut Context<Self>) -> Self {
        let details = Detail::ALL.map(|d| cx.new(|cx| Select::new(Vec::new(), cx).field(d.title())));
        let mut subscriptions: Vec<Subscription> = Detail::ALL
            .iter()
            .zip(&details)
            .map(|(d, select)| {
                let d = *d;
                cx.subscribe(select, move |this: &mut Self, _, ev: &SelectEvent, cx| {
                    let SelectEvent::Changed(_, value) = ev;
                    this.chosen(d, value, cx);
                })
            })
            .collect();
        subscriptions.push(cx.subscribe(&store, |this: &mut Self, _, ev: &StoreEvent, cx| {
            if matches!(ev, StoreEvent::SettingChanged(key) if key.starts_with(SETTINGS_PREFIX)) {
                this.look(cx);
            }
        }));
        let mut this = Self { store, status: None, work: None, note: None, scope: BuildScope::All, open: false, scroll: scroll.clone(), details, looking: false, _subscriptions: subscriptions };
        this.look(cx);
        this
    }

    // ── asking and choosing ──

    fn look(&mut self, cx: &mut Context<Self>) {
        let answer = self.store.update(cx, |s, cx| s.builds(BuildsRequest::Status, cx));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(st) => {
                        let old = st.estimate.as_ref().is_none_or(|e| now_ms().saturating_sub(e.at_ms) > ESTIMATE_LASTS_MS);
                        let estimate = old && !st.builds.is_empty() && this.status.is_none();
                        this.known(st, cx);
                        if estimate {
                            this.run(Work::Estimate, BuildsRequest::Estimate, cx);
                        }
                    }
                    Err(e) => this.note = Some(format!("The builds could not be looked at: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn known(&mut self, st: BuildsStatus, cx: &mut Context<Self>) {
        let doing = st.doing.is_some();
        if self.status.as_ref() != Some(&st) {
            self.status = Some(st);
            self.show_details(cx);
            cx.notify();
        }
        if doing && !self.looking {
            self.looking = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(LOOK_AGAIN).await;
                let _ = this.update(cx, |this, cx| {
                    this.looking = false;
                    this.look(cx);
                });
            })
            .detach();
        }
    }

    fn run(&mut self, work: Work, what: BuildsRequest, cx: &mut Context<Self>) {
        let answer = self.store.update(cx, |s, cx| s.builds(what, cx));
        self.wait(work, answer, cx);
    }

    fn wait(&mut self, work: Work, answer: gpui::Task<Result<BuildsStatus, String>>, cx: &mut Context<Self>) {
        self.work = Some(work);
        self.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.work = None;
                match answer {
                    Ok(st) => {
                        // Asked for, and yet it stays: why.
                        this.note = kept_words(&st.kept);
                        this.known(st, cx);
                    }
                    Err(e) => {
                        let what = match work {
                            Work::Estimate => "The estimate failed",
                            Work::Compress => "The builds were not compressed",
                            Work::Save => "This was not changed",
                        };
                        this.note = Some(format!("{what}: {e}").into());
                        // Part of it may have been written; and a list shows what holds, not what was refused.
                        this.show_details(cx);
                        this.look(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save(&mut self, writes: Vec<(&'static str, Value)>, cx: &mut Context<Self>) {
        if writes.is_empty() {
            return;
        }
        let answer = self.store.update(cx, |s, cx| s.set_builds(writes, cx));
        self.wait(Work::Save, answer, cx);
    }

    /// The level for all builds.
    fn choose_level(&mut self, level: BuildLevel, cx: &mut Context<Self>) {
        let Some(st) = &self.status else { return };
        if st.settings.level() == level {
            return;
        }
        let mut rule = st.settings.rule(&BuildScope::All);
        rule.choose(Some(level));
        let writes = st.settings.change(&BuildScope::All, rule);
        self.save(writes, cx);
    }

    fn chosen(&mut self, detail: Detail, value: &str, cx: &mut Context<Self>) {
        let Some(st) = &self.status else { return };
        let number = value.parse::<u32>().ok();
        let mut rule = st.settings.rule(&self.scope);
        match detail {
            Detail::Scope => {
                self.scope = scope_of(value);
                self.show_details(cx);
                cx.notify();
                return;
            }
            Detail::Limit => return self.save(vec![(LIMIT_SETTING, number.into())], cx),
            Detail::Level => rule.choose(value.parse().ok()),
            Detail::CompressAfter => rule.compress_after_min = number,
            Detail::DeleteAfter => rule.delete_after_days = number,
            Detail::Compression => rule.compression = number.and_then(|n| u8::try_from(n).ok()),
        }
        let writes = st.settings.change(&self.scope, rule);
        self.save(writes, cx);
    }

    /// Make the lists say what holds for the scope.
    fn show_details(&mut self, cx: &mut Context<Self>) {
        let Some(st) = &self.status else { return };
        let projects: Vec<(CategoryId, String)> = self.store.read(cx).categories.iter().map(|c| (c.id, c.name.clone())).collect();
        for (d, select) in Detail::ALL.iter().zip(&self.details) {
            let (options, now) = options(*d, st, &self.scope, &projects);
            select.update(cx, |s, cx| {
                if s.options() != options.as_slice() {
                    s.set_options(options, cx);
                }
                s.set_selected_value(&now, cx);
            });
        }
    }

    /// What holds for the scope, after all rules.
    fn level_here(&self) -> BuildLevel {
        let Some(st) = &self.status else { return BuildLevel::default() };
        st.settings.rule(&self.scope).level.unwrap_or(st.settings.level())
    }

    // ── what is drawn ──

    fn line(&self, id: impl Into<SharedString>, text: impl Into<SharedString>, cx: &App) -> Div {
        let (t, id) = (cx.theme(), id.into());
        let name = id.to_string();
        div().min_w_0().text_size(t.metrics.text_xs).line_height(t.metrics.text_xs * 1.5).text_color(t.colors.text_muted).debug_selector(move || name).child(select::words(id, text))
    }

    fn head(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (base, gap) = (t.metrics.text_base, t.metrics.gap);
        let words = div()
            .flex_1()
            .min_w(px(180.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(div().text_size(base).font_weight(FontWeight::MEDIUM).child("Builds of agents"))
            .child(self.line("builds:now", self.status.as_ref().map_or_else(|| "Looking at the builds…".into(), summary), cx));
        let compressing = self.work == Some(Work::Compress);
        let something = self.status.as_ref().is_some_and(|s| s.builds.iter().any(|b| b.state == BuildState::Plain));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(gap)
            .child(words)
            .when(something || compressing, |d| {
                d.child(
                    Stop::new(
                        "builds:compress",
                        &self.scroll,
                        Button::subtle("builds-compress", if compressing { "Compressing…" } else { "Compress now" })
                            .size(ButtonSize::Sm)
                            .disabled(self.work.is_some())
                            .tooltip("Compresses the builds of all agents at rest")
                            .on_click(cx.listener(|this, _, _, cx| this.run(Work::Compress, BuildsRequest::Compress { agent: None }, cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn levels(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (sm, muted, gap) = (t.metrics.text_sm, t.colors.text_muted, t.metrics.gap);
        let chosen = self.status.as_ref().map(|s| s.settings.level());
        let estimate = self.status.as_ref().and_then(|s| s.estimate.as_ref()).filter(|e| e.bytes[0] > 0);
        div()
            .id("builds-levels")
            .role(Role::RadioGroup)
            .aria_label("How much space builds may take")
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(BuildLevel::ALL.into_iter().enumerate().map(|(i, level)| {
                let me = cx.entity().downgrade();
                div()
                    .debug_selector(move || format!("builds:level:{level}"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(gap)
                    .child(
                        div().flex_1().min_w(px(200.)).child(
                            Stop::new(
                                format!("builds:choose:{level}"),
                                &self.scroll,
                                Radio::new(("builds-level", i), chosen == Some(level))
                                    .label(level.label())
                                    .detail(level.blurb())
                                    .disabled(self.status.is_none() || self.work == Some(Work::Save))
                                    .on_select(move |_, cx| {
                                        let _ = me.update(cx, |this, cx| this.choose_level(level, cx));
                                    }),
                            ),
                        ),
                    )
                    .when_some(estimate, |d, e| {
                        d.child(div().flex_none().pl(px(30.)).text_size(sm).text_color(muted).debug_selector(move || format!("builds:about:{level}")).child(format!("about {}", size(e.bytes[i]))))
                    })
            }))
            .into_any_element()
    }

    fn about(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let st = self.status.as_ref().filter(|s| !s.builds.is_empty())?;
        let running = self.work == Some(Work::Estimate);
        let text: SharedString = match st.estimate.as_ref().filter(|e| e.bytes[0] > 0) {
            Some(e) => estimate_words(e).into(),
            None if running => "".into(),
            None => "What each level would take is not estimated yet.".into(),
        };
        let gap = cx.theme().metrics.gap;
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(gap)
                .child(self.line("builds:estimate", text, cx).flex_1().min_w(px(180.)))
                .child(if running {
                    div().flex_none().child(Spinner::new("builds-estimating").label("Estimating…")).into_any_element()
                } else {
                    Stop::new(
                        "builds:estimate-again",
                        &self.scroll,
                        Button::ghost("builds-estimate", "Estimate again")
                            .size(ButtonSize::Sm)
                            .disabled(self.work.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.run(Work::Estimate, BuildsRequest::Estimate, cx))),
                    )
                    .into_any_element()
                })
                .into_any_element(),
        )
    }

    fn details(&self, cx: &mut Context<Self>) -> AnyElement {
        let me = cx.entity().downgrade();
        let mut rows = div().flex().flex_col().gap(px(12.)).pt(px(12.));
        for (d, select) in Detail::ALL.into_iter().zip(&self.details) {
            let shown = match d {
                Detail::Scope => true,
                Detail::Level => self.scope != BuildScope::All,
                // Nothing is compressed there, so there is nothing to choose about compressing.
                Detail::CompressAfter | Detail::Compression => self.level_here() != BuildLevel::Fastest,
                Detail::DeleteAfter => true,
                Detail::Limit => self.scope == BuildScope::All,
            };
            if !shown {
                continue;
            }
            let base = cx.theme().metrics.text_base;
            rows = rows.child(
                div()
                    .debug_selector(move || format!("builds:detail:{d:?}"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.))
                            .flex()
                            .flex_col()
                            .child(div().text_size(base).child(d.title()))
                            .child(self.line(format!("builds:detail:{d:?}:text"), d.text(), cx)),
                    )
                    .child(div().w(px(CONTROL_W)).max_w_full().flex_none().child(Stop::new(format!("builds:choose:{d:?}"), &self.scroll, select.clone()))),
            );
        }
        let base = cx.theme().metrics.text_base;
        div()
            .debug_selector(|| "builds:details".into())
            .text_size(base)
            .child(Stop::new(
                "builds:unfold",
                &self.scroll,
                Collapsible::text("builds-details", "Limits, times and projects").open(self.open).on_toggle(move |open, _, cx| {
                    let _ = me.update(cx, |this, cx| {
                        this.open = *open;
                        cx.notify();
                    });
                }),
            ))
            .when(self.open, |d| d.child(rows))
            .into_any_element()
    }
}

impl Render for BuildSpace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = cx.theme().colors.warning;
        div()
            .debug_selector(|| "builds:row".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(self.head(cx))
            .child(self.levels(cx))
            .children(self.about(cx))
            .when(self.status.as_ref().is_some_and(|s| s.compressed_from > 0), |d| d.child(self.line("builds:restore", RESTORE, cx)))
            .when_some(self.note.clone(), |d, note| d.child(self.line("builds:note", note, cx).text_color(warning)))
            .child(self.details(cx))
    }
}

// ── words and lists ──

fn summary(st: &BuildsStatus) -> SharedString {
    if st.builds.is_empty() {
        return "No agent has a build of 1 MB or more.".into();
    }
    let mut s = format!("They take {} now.", size(st.bytes()));
    if st.compressed_from > 0 {
        s += &format!(" Compressed: {} instead of {}, so {} saved.", size(st.compressed_to), size(st.compressed_from), size(st.saved()));
    }
    if let Some(d) = &st.doing {
        s += &format!(" Malachite {d}.");
    }
    s.into()
}

/// The first reason, and how many more there are.
fn kept_words(kept: &[String]) -> Option<SharedString> {
    let first = kept.first()?;
    Some(if kept.len() == 1 { first.clone().into() } else { format!("{first} And {} more stay as they are.", kept.len() - 1).into() })
}

fn estimate_words(e: &BuildEstimate) -> String {
    format!(
        "Estimates from {} of the real files, {}, with every agent at rest. What an agent uses is always there in full.",
        size(e.sampled),
        format_relative_long(now_ms(), e.at_ms)
    )
}

fn scope_value(scope: &BuildScope) -> String {
    match scope {
        BuildScope::All => "all".into(),
        BuildScope::Language(l) => format!("language:{l}"),
        BuildScope::Project(p) => format!("project:{p}"),
    }
}

fn scope_of(value: &str) -> BuildScope {
    match value.split_once(':') {
        Some(("language", l)) => BuildScope::Language(l.into()),
        Some(("project", p)) => p.parse().map(BuildScope::Project).unwrap_or_default(),
        _ => BuildScope::All,
    }
}

/// `after 10 minutes`, `after an hour`, `after 3 days`.
fn after_minutes(n: u32) -> String {
    match n {
        0 => "as soon as its agent rests".into(),
        1 => "after a minute".into(),
        60 => "after an hour".into(),
        1440 => "after a day".into(),
        n if n % 1440 == 0 => format!("after {} days", n / 1440),
        n if n % 60 == 0 => format!("after {} hours", n / 60),
        n => format!("after {n} minutes"),
    }
}

fn after_days(n: u32) -> String { after_minutes(n.saturating_mul(1440)) }

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// The entries of a list, and the value of the one that holds. A number from the terminal that is not among the usual ones is
/// listed too.
fn options(d: Detail, st: &BuildsStatus, scope: &BuildScope, projects: &[(CategoryId, String)]) -> (Vec<SelectOption>, String) {
    let s = &st.settings;
    let rule = s.rule(scope);
    let without = |rule: BuildRule| holds(s, scope, rule);
    let numbers = |usual: &[u32], now: Option<u32>, none: String, words: &dyn Fn(u32) -> String| {
        let mut all: Vec<u32> = usual.to_vec();
        all.extend(now);
        all.sort_unstable();
        all.dedup();
        let mut out = vec![SelectOption::new(AS_BEFORE, capital(&none))];
        out.extend(all.into_iter().map(|n| SelectOption::new(n.to_string(), capital(&words(n)))));
        (out, now.map_or_else(String::new, |n| n.to_string()))
    };
    match d {
        Detail::Scope => {
            let own = |scope: BuildScope, label: String| {
                let o = SelectOption::new(scope_value(&scope), label);
                let rule = s.rule(&scope);
                match rule.level {
                    Some(l) => o.detail(l.label()),
                    None if !rule.is_empty() => o.detail("own details"),
                    None => o,
                }
            };
            let mut out = vec![SelectOption::new("all", "All builds")];
            out.extend(st.languages.iter().map(|l| own(BuildScope::Language(l.clone()), format!("Language: {l}"))));
            out.extend(projects.iter().map(|(id, name)| own(BuildScope::Project(*id), format!("Project: {name}"))));
            (out, scope_value(scope))
        }
        Detail::Level => {
            let mut out = vec![SelectOption::new(AS_BEFORE, format!("{}, as for all builds", without(BuildRule::default()).level.label()))];
            out.extend(BuildLevel::ALL.map(|l| SelectOption::new(l.to_string(), l.label())));
            (out, rule.level.map_or_else(String::new, |l| l.to_string()))
        }
        Detail::CompressAfter => {
            let level = without(BuildRule { compress_after_min: None, ..rule.clone() }).compress_after_min.map_or_else(|| "never".into(), after_minutes);
            numbers(&[0, 10, 60, 360, 1440], rule.compress_after_min, format!("{level} (from the level)"), &after_minutes)
        }
        Detail::DeleteAfter => {
            let before = without(BuildRule { delete_after_days: None, ..rule.clone() });
            let none = match before.delete_after_days {
                Some(n) => format!("{}, as for all builds", after_days(n)),
                None if before.level == BuildLevel::Smallest => "when its agent stops".into(),
                None => "never".into(),
            };
            numbers(&[1, 7, 14, 30, 90], rule.delete_after_days, none, &after_days)
        }
        Detail::Compression => {
            let words = |n: u32| match n {
                1 => "1, fastest".to_string(),
                3 => "3, fast".into(),
                10 => "10, stronger".into(),
                19 => "19, strongest and very slow".into(),
                n => n.to_string(),
            };
            let level = without(BuildRule { compression: None, ..rule.clone() }).compression;
            numbers(&[1, 3, 6, 10, 19], rule.compression.map(u32::from), format!("{} (from the level)", words(level.into())), &words)
        }
        Detail::Limit => numbers(&[10, 20, 50, 100, 200], s.limit_gb, "no limit".into(), &|n| format!("{n} GB")),
    }
}

/// What would hold for `scope` with `rule` in it.
fn holds(s: &BuildStoreSettings, scope: &BuildScope, rule: BuildRule) -> mlc_protocol::BuildPolicy {
    let mut s = s.clone();
    // A language's rule is judged without a project, a project's without a language: which of them meet is only known per build.
    let (project, language) = match scope {
        BuildScope::All => {
            s.all = rule;
            (CategoryId::new(), "")
        }
        BuildScope::Language(l) => {
            s.languages.insert(l.clone(), rule);
            (CategoryId::new(), l.as_str())
        }
        BuildScope::Project(p) => {
            s.projects.insert(*p, rule);
            (*p, "")
        }
    };
    s.policy(project, language)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_says_what_the_level_does_and_keeps_a_number_from_the_terminal() {
        let project = CategoryId::new();
        let mut st = BuildsStatus { settings: BuildStoreSettings::default(), builds: vec![], compressed_from: 0, compressed_to: 0, estimate: None, doing: None, kept: vec![], languages: vec!["rust".into()] };
        st.settings.languages.insert("rust".into(), BuildRule { level: Some(BuildLevel::Small), compress_after_min: Some(25), ..Default::default() });
        let shown = |d, scope: &BuildScope| {
            let (o, now) = options(d, &st, scope, &[(project, "Demo".into())]);
            (o.iter().map(|o| o.label.to_string()).collect::<Vec<_>>(), now)
        };
        let rust = BuildScope::Language("rust".into());
        assert_eq!(shown(Detail::CompressAfter, &BuildScope::All).0[0], "After an hour (from the level)");
        let (labels, now) = shown(Detail::CompressAfter, &rust);
        assert_eq!((labels[0].as_str(), now.as_str()), ("As soon as its agent rests (from the level)", "25"));
        assert!(labels.contains(&"After 25 minutes".into()) && labels.contains(&"After 6 hours".into()), "{labels:?}");
        assert_eq!(shown(Detail::Level, &rust), (vec!["Balanced, as for all builds".into(), "Fastest".into(), "Balanced".into(), "Small".into(), "Smallest".into()], "small".into()));
        assert_eq!(shown(Detail::DeleteAfter, &rust).0[..2], ["Never".to_string(), "After a day".into()]);
        let (scopes, _) = options(Detail::Scope, &st, &rust, &[(project, "Demo".into())]);
        assert_eq!(scopes.iter().map(|o| (o.label.to_string(), o.detail.clone())).collect::<Vec<_>>(), [
            ("All builds".into(), None),
            ("Language: rust".into(), Some("Small".into())),
            ("Project: Demo".into(), None)
        ]);
        for s in [BuildScope::All, rust, BuildScope::Project(project)] {
            assert_eq!(scope_of(&scope_value(&s)), s);
        }
    }

    /// Smaller ones are not listed, so "no build" alone would be untrue.
    #[test]
    fn an_empty_list_says_from_what_size_builds_are_listed() {
        let st = BuildsStatus { settings: BuildStoreSettings::default(), builds: vec![], compressed_from: 0, compressed_to: 0, estimate: None, doing: None, kept: vec![], languages: vec![] };
        assert_eq!(summary(&st), "No agent has a build of 1 MB or more.");
    }
}
