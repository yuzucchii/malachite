//! `DaemonsWidget` (`"daemons"`): the user's bash daemons
//! (`$MLC_HOME/daemons/*.bash`) with an enabled switch, running pid,
//! restart count, a restart button and the script path. Only enabled
//! daemons may run without an end.

use crate::format::{format_bytes, format_cores, state_label, truncate};
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FocusHandle, FontWeight, SharedString, Subscription, Window, div, px};
use mlc_protocol::subzero::{DaemonInfo, RestartPolicy};
use mlc_ui_kit::{Button, ButtonSize, Label, Switch, icons};
use mlc_ui_state::{AppStore, SubzeroLink};
use mlc_ui_theme::{ActiveTheme, Theme};
use mlc_ui_workspace::Widget;
use serde_json::Value;

pub struct DaemonsWidget {
    store: Entity<AppStore>,
    daemons: Vec<DaemonInfo>,
    link: SubzeroLink,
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
        Self { store, daemons, link, focus: cx.focus_handle(), _sub: sub }
    }

    /// Daemons currently listed (sorted by name).
    pub fn daemons(&self) -> &[DaemonInfo] { &self.daemons }

    fn render_daemon(&self, d: &DaemonInfo, t: &Theme) -> AnyElement {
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
        div()
            .id(SharedString::from(format!("sz-daemon-{name}")))
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if d.enabled { c.border_strong } else { c.border })
            .bg(c.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().text_color(c.text_muted).child(icons::GEAR))
                    .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(name.clone()))
                    .child(div().size(px(7.)).rounded_full().bg(status.1))
                    .child(div().text_size(t.metrics.text_xs).text_color(status.1).child(status.0))
                    .child(div().flex_1())
                    .child(
                        Switch::new(SharedString::from(format!("sz-daemon-enable-{name}")), d.enabled).on_change(move |on, _, cx| {
                            let name = n1.clone();
                            s1.update(cx, |s, cx| if *on { s.daemon_enable(name, cx) } else { s.daemon_disable(name, cx) }).detach();
                        }),
                    ),
            )
            .when_some(d.header.description.clone(), |el, desc| {
                el.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(desc))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .child(div().child(format!("{} restart{}", d.restarts, if d.restarts == 1 { "" } else { "s" })))
                    .child(div().child("·"))
                    .child(div().truncate().child(limits.join(" · ")))
                    .child(div().flex_1())
                    .child(
                        Button::subtle(SharedString::from(format!("sz-daemon-restart-{name}")), "Restart")
                            .icon(icons::REFRESH)
                            .size(ButtonSize::Xs)
                            .disabled(!d.enabled)
                            .tooltip(if d.enabled { "Restart the daemon" } else { "Enable the daemon first" })
                            .on_click(move |_, _, cx| s2.update(cx, |s, cx| s.daemon_restart(n2.clone(), cx)).detach()),
                    ),
            )
            .child(
                div()
                    .font_family(t.fonts.mono.clone())
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_faint)
                    .truncate()
                    .child(truncate(&d.path.display().to_string(), 120)),
            )
            .into_any_element()
    }
}

impl Render for DaemonsWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let cards: Vec<AnyElement> = self.daemons.iter().map(|d| self.render_daemon(d, &t)).collect();
        let enabled = self.daemons.iter().filter(|d| d.enabled).count();
        let notice = match &self.link {
            SubzeroLink::Connected => None,
            SubzeroLink::Unknown => Some("Connecting to sub-zero…".to_string()),
            SubzeroLink::Unavailable(r) => Some(format!("sub-zero not connected: {r}")),
        };
        div()
            .id("sz-daemons")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(c.background)
            .text_color(c.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(c.border)
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Daemons"))
                    .child(Label::faint(format!("{enabled} enabled")).small()),
            )
            .when_some(notice, |d, n| {
                d.child(div().px(px(12.)).py(px(6.)).text_size(t.metrics.text_xs).text_color(c.warning).child(n))
            })
            .child(
                div()
                    .id("sz-daemons-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(cards)
                    .when(self.daemons.is_empty(), |d| d.child(Label::muted("No daemons.")))
                    .child(
                        div()
                            .pt(px(4.))
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_faint)
                            .child("Daemons are bash scripts in daemons/. Only enabled daemons may run without an end."),
                    ),
            )
    }
}

impl Widget for DaemonsWidget {
    fn kind(&self) -> SharedString { "daemons".into() }
    fn title(&self, _cx: &App) -> SharedString { "Daemons".into() }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::GEAR.into()) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}
