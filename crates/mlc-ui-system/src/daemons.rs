//! `DaemonsWidget` (`"daemons"`): the user's bash daemons
//! (`$MLC_HOME/daemons/*.bash`) with an enabled switch, running pid,
//! restart count and the script path; Restart and Copy path show while the
//! pointer is on the daemon. Only enabled daemons may run without an end.

use crate::format::{format_bytes, format_cores, state_label, truncate};
use crate::glyph;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, FontWeight, ScrollHandle, SharedString, Subscription, Window, div, px,
};
use mlc_protocol::subzero::{DaemonInfo, RestartPolicy};
use mlc_ui_kit::panel;
use mlc_ui_kit::{Button, ButtonSize, IconButton, ScrollExt, Switch, icons};
use mlc_ui_state::{AppStore, SubzeroLink};
use mlc_ui_theme::{ActiveTheme, Theme};
use mlc_ui_workspace::{MenuChoice, MenuGroup, Widget, WidgetControls};
use serde_json::Value;

pub struct DaemonsWidget {
    store: Entity<AppStore>,
    daemons: Vec<DaemonInfo>,
    link: SubzeroLink,
    /// Here and not in the element, so that the widget keeps its place when it fills the dock and comes back.
    scroll: ScrollHandle,
    focus: FocusHandle,
    _sub: Subscription,
}

impl DaemonsWidget {
    pub fn new(_state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let (daemons, link) = {
            let s = store.read(cx);
            (s.subzero.daemons.clone(), s.subzero.link.clone())
        };
        // Notify only when the daemon list or the link changed.
        let sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            if s.subzero.daemons != this.daemons || s.subzero.link != this.link {
                this.daemons = s.subzero.daemons.clone();
                this.link = s.subzero.link.clone();
                cx.notify();
            }
        });
        Self { store, daemons, link, scroll: ScrollHandle::new(), focus: cx.focus_handle(), _sub: sub }
    }

    /// Daemons currently listed (sorted by name).
    pub fn daemons(&self) -> &[DaemonInfo] { &self.daemons }

    fn render_daemon(&self, ix: usize, d: &DaemonInfo, t: &Theme) -> AnyElement {
        let c = &t.colors;
        let name = d.name.clone();
        let (s1, s2) = (self.store.clone(), self.store.clone());
        let (n1, n2) = (name.clone(), name.clone());
        let status = match (&d.running, &d.last_exit) {
            (Some(k), _) => (format!("running · pid {}", k.pid), c.success),
            (None, Some(exit)) if d.enabled => (format!("not running ({})", state_label(exit)), c.warning),
            (None, Some(exit)) => (format!("stopped ({})", state_label(exit)), c.text_faint),
            (None, None) if d.enabled => ("starting…".into(), c.warning),
            (None, None) => ("stopped".into(), c.text_faint),
        };
        let restart = match d.header.restart {
            RestartPolicy::Always => "restart: always",
            RestartPolicy::OnFailure => "restart: on failure",
            RestartPolicy::Never => "restart: never",
        };
        let mut limits = Vec::new();
        if let Some(m) = d.header.mem_bytes {
            limits.push(format!("mem {}", format_bytes(m)));
        }
        if let Some(cpu) = d.header.cpu_cores {
            limits.push(format!("cpu {}", format_cores(cpu)));
        }
        limits.push(restart.to_string());
        let path = d.path.display().to_string();
        let copy = path.clone();
        let group = SharedString::from(format!("sz-daemon-{ix}"));
        div()
            .group(group.clone())
            .id(SharedString::from(format!("sz-daemon-{name}")))
            .debug_selector(move || format!("sz-daemon-card-{ix}"))
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(8.))
            .when(ix > 0, |el| el.pt(px(12.)).border_t_1().border_color(c.border))
            .child(
                div()
                    .debug_selector(move || format!("sz-daemon-head-{ix}"))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph(icons::DAEMON, px(16.)).text_color(if d.enabled { c.text_muted } else { c.text_faint }))
                    .child(div().flex_1().min_w_0().font_weight(FontWeight::SEMIBOLD).truncate().child(name.clone()))
                    .child(
                        Switch::new(SharedString::from(format!("sz-daemon-enable-{name}")), d.enabled)
                            .aria_label(format!("Enable {name}"))
                            .on_change(move |on, _, cx| {
                                let name = n1.clone();
                                s1.update(cx, |s, cx| if *on { s.daemon_enable(name, cx) } else { s.daemon_disable(name, cx) }).detach();
                            }),
                    ),
            )
            .when_some(d.header.description.clone(), |el, desc| {
                el.child(div().debug_selector(move || format!("sz-daemon-desc-{ix}")).text_size(t.metrics.text_sm).text_color(c.text_muted).child(desc))
            })
            .child(
                // One line when it fits; when the card is narrow the Restart button wraps below the
                // status instead of being squeezed (or pushed out of the card) by the text.
                div()
                    .debug_selector(move || format!("sz-daemon-status-{ix}"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_muted)
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(status.1))
                    .child(
                        // The longest piece of text: it ends in an ellipsis before it can leave the card.
                        div().debug_selector(move || format!("sz-daemon-state-{ix}")).min_w_0().truncate().text_color(status.1).child(status.0),
                    )
                    .child(div().flex_none().text_color(c.text_faint).child("·"))
                    .child(
                        div()
                            .debug_selector(move || format!("sz-daemon-restarts-{ix}"))
                            .flex_none()
                            .child(format!("{} restart{}", d.restarts, if d.restarts == 1 { "" } else { "s" })),
                    )
                    .child(div().flex_none().text_color(c.text_faint).child("·"))
                    .child(
                        div()
                            .debug_selector(move || format!("sz-daemon-limits-{ix}"))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(limits.join(" · ")),
                    )
                    .child(
                        div().debug_selector(move || format!("sz-daemon-restart-{ix}")).flex_none().child(
                            panel::row_actions(group.clone(), false).child(
                                Button::subtle(SharedString::from(format!("sz-daemon-restart-{name}")), "Restart")
                                    .icon(icons::REFRESH)
                                    .size(ButtonSize::Sm)
                                    .disabled(!d.enabled)
                                    .tooltip(if d.enabled { "Restart the daemon" } else { "Enable the daemon first" })
                                    .on_click(move |_, _, cx| s2.update(cx, |s, cx| s.daemon_restart(n2.clone(), cx)).detach()),
                            ),
                        ),
                    ),
            )
            .child(
                div()
                    .debug_selector(move || format!("sz-daemon-path-{ix}"))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pl(px(10.))
                    .pr(px(4.))
                    .py(px(2.))
                    .rounded(t.metrics.radius_sm)
                    .bg(c.code_bg)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .font_family(t.fonts.mono.clone())
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_muted)
                            .child(truncate(&path, 240)),
                    )
                    .child(
                        panel::row_actions(group, false).child(
                            IconButton::new(SharedString::from(format!("sz-daemon-copy-{name}")), icons::COPY)
                                .size(ButtonSize::Sm)
                                .tooltip("Copy script path")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))),
                        ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DaemonsWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let cards: Vec<AnyElement> = self.daemons.iter().enumerate().map(|(ix, d)| self.render_daemon(ix, d, &t)).collect();
        // What it says, and whether trying again may help.
        let notice = match &self.link {
            SubzeroLink::Connected => None,
            SubzeroLink::Unknown => Some(("Connecting to sub-zero…".to_string(), false)),
            SubzeroLink::Unavailable(r) => Some((format!("sub-zero not connected: {r}"), true)),
        };
        let store = self.store.clone();
        panel::body(cx)
            .debug_selector(|| "sz-daemons".into())
            .track_focus(&self.focus)
            .scroll_y("sz-daemons")
            .track_scroll(&self.scroll)
            .when_some(notice, |d, (n, again)| {
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .text_size(t.metrics.text_sm)
                        .text_color(c.warning)
                        .child(glyph(icons::WARNING, px(16.)))
                        .child(div().flex_1().min_w_0().child(mlc_ui_kit::select::words("sz-daemons-notice", n)))
                        .when(again, |d| {
                            d.child(
                                Button::subtle("sz-daemons-retry", "Try again")
                                    .icon(icons::REFRESH)
                                    .size(ButtonSize::Sm)
                                    .on_click(move |_, _, cx| store.update(cx, |s, cx| s.refresh_subzero(cx)).detach()),
                            )
                        }),
                )
            })
            .child(
                div().id("sz-daemons-list").debug_selector(|| "sz-daemons-list".into()).flex().flex_none().flex_col().gap(px(12.)).children(cards),
            )
            .map(|d| {
                if self.daemons.is_empty() {
                    let detail = "A daemon is a script that Malachite keeps running and starts again when it stops. To make one, open Processes: a process without an end has “Make daemon…”.";
                    d.child(panel::empty(icons::DAEMON, "No daemons yet", detail, cx))
                } else {
                    let words = "Daemons are bash scripts in daemons/. Only enabled daemons may run without an end.";
                    d.child(div().flex_none().pt(px(4.)).text_size(t.metrics.text_xs).text_color(c.text_faint).child(words))
                }
            })
    }
}

impl Widget for DaemonsWidget {
    fn kind(&self) -> SharedString { "daemons".into() }
    fn title(&self, _cx: &App) -> SharedString { "Daemons".into() }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::DAEMON.into()) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }

    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let enabled = me.daemons.iter().filter(|d| d.enabled).count();
        let context = (!me.daemons.is_empty()).then(|| format!("{enabled} of {} enabled", me.daemons.len()).into());
        let refresh = WidgetControls::on(this, |this, _, cx| this.store.update(cx, |s, cx| s.refresh_subzero(cx)).detach());
        let acts = vec![MenuChoice::act("sz-daemons-refresh", icons::REFRESH, "Refresh", refresh)];
        WidgetControls { context, actions: Vec::new(), menu: vec![MenuGroup::new("", acts)] }
    }
}
