//! Inspect a turn, narrow its steps and jump back to the original content.
use super::*;
use gpui::{Div, FontWeight, Hsla};
use mlc_ui_kit::layout::row;
use mlc_ui_kit::{Button, ButtonSize, IconButton, Tooltip};
mod index;
pub(super) use index::Activity;
use index::{Filter, Line};

/// The steps keep this much of the tab, less in a low pane: the panel of the agent above them gives way.
const STEPS_MIN: f32 = 150.;
const STEPS_SHARE: f32 = 0.4;

fn icon(glyph: &'static str) -> Div {
    div()
        .flex_none()
        .font_family(icons::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(px(16.))
        .child(glyph)
}

struct Step {
    glyph: &'static str,
    color: Hsla,
    title: String,
    detail: String,
    state: &'static str,
}

impl Step {
    fn describe(kind: &TrajectoryKind, cx: &App) -> Option<Self> {
        let c = &cx.theme().colors;
        let (glyph, color, title, detail, state) = match kind {
            TrajectoryKind::Prompt { .. } => return None,
            TrajectoryKind::Tool {
                name,
                summary,
                status,
                output_preview,
                ..
            } => {
                let (color, state) = match status {
                    ToolStatus::Running => (c.accent, "Running"),
                    ToolStatus::Ok => (c.success, "Done"),
                    ToolStatus::Error => (c.danger, "Failed"),
                    ToolStatus::NoResult => (c.text_faint, "No result"),
                };
                let title = format!("{}  {}", parts::tool_label(name), summary);
                (
                    parts::tool_icon(name),
                    color,
                    title,
                    output_preview
                        .as_deref()
                        .map(model::first_line)
                        .unwrap_or_default()
                        .to_owned(),
                    state,
                )
            }
            TrajectoryKind::Commit {
                changeset,
                summary,
                files_changed,
            } => (
                icons::COMMIT,
                c.accent,
                summary.clone(),
                format!(
                    "{}  ·  {files_changed} {} changed",
                    changeset.short(),
                    if *files_changed == 1 { "file" } else { "files" }
                ),
                "Committed",
            ),
            TrajectoryKind::Context { summary, .. } => (icons::CONTEXT, c.info, "Context loaded".into(), summary.clone(), ""),
            TrajectoryKind::Permission { subject, resolution } => {
                let (color, state) = match resolution {
                    PermissionResolution::Pending => (c.warning, "Needs approval"),
                    PermissionResolution::Allowed { .. } => (c.success, "Allowed"),
                    PermissionResolution::Denied { .. } => (c.danger, "Denied"),
                };
                (icons::SHIELD, color, "Permission".into(), subject.clone(), state)
            }
            TrajectoryKind::TurnEnded { failed: Some(e) } => (icons::ERROR, c.danger, "Turn failed".into(), e.clone(), "Failed"),
            TrajectoryKind::TurnEnded { failed: None } => {
                (icons::STOP, c.text_muted, "Turn cancelled".into(), String::new(), "Cancelled")
            }
        };
        Some(Self {
            glyph,
            color,
            title,
            detail,
            state,
        })
    }
}

impl ChatWidget {
    pub(super) fn inspect_message(&mut self, msg: MessageId, cx: &mut Context<Self>) {
        let Some(index) = self.trajectory.iter().position(|step| step.msg_id == msg) else {
            return;
        };
        let first = self.trajectory[..=index]
            .iter()
            .rposition(|e| matches!(e.kind, TrajectoryKind::Prompt { .. }))
            .unwrap_or(0);
        self.activity.folded.remove(&self.trajectory[first].msg_id);
        self.activity.filter = Filter::All;
        self.activity.rebuild(&self.trajectory, &self.traj_list, false);
        if let Some(ix) = self
            .activity
            .rows
            .iter()
            .position(|line| matches!(line,Line::Heading{first:at,..} if *at==first))
        {
            self.traj_list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
        }
        self.set_tab(ChatTab::Trajectory, cx);
    }

    fn select_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        self.activity.select_filter(filter);
        self.activity.rebuild(&self.trajectory, &self.traj_list, true);
        cx.notify();
    }

    fn activity_controls(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let (hover, accent) = (c.hover, c.accent);
        let mut line = row().flex_none().w_full().gap(px(6.)).py(px(12.));
        for (n, filter, count) in self.activity.filters() {
            let active = self.activity.filter == filter;
            let glyph = match filter {
                Filter::All => icons::PULSE,
                Filter::Tools => icons::TOOL,
                Filter::Changes => icons::COMMIT,
                Filter::Review => icons::SHIELD,
            };
            let name = format!("{} · {count}", filter.name());
            line = line.child(
                row()
                    .id(("activity-filter", n))
                    .role(gpui::Role::Button)
                    .aria_label(name.clone())
                    .aria_toggled(active.into())
                    .tab_stop(true)
                    .focusable()
                    .cursor_pointer()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(move |d| d.border_color(accent))
                    .rounded(px(8.))
                    .px(px(if self.compact_header { 6. } else { 10. }))
                    .h(px(31.))
                    .gap(px(6.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .when(active, |d| d.bg(c.hover).font_weight(FontWeight::SEMIBOLD).text_color(c.text))
                    .when(!active, |d| d.hover(move |d| d.bg(hover)))
                    .when(self.compact_header, |d| d.child(icon(glyph)))
                    .when(!self.compact_header, |d| d.child(filter.name()))
                    .when(active && !self.compact_header, |d| {
                        d.child(
                            div()
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .child(count.to_string()),
                        )
                    })
                    .tooltip(Tooltip::text(name))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_filter(filter, cx))),
            );
        }
        let expand = self.activity.turns().all(|id| self.activity.folded.contains(&id));
        let history = self.room.and_then(|r| self.store.read(cx).history(r));
        let older = history.is_some_and(|h| h.has_more);
        let loading = history.is_some_and(|h| h.loading_older);
        line.child(div().flex_1())
            .when(older, |d| {
                d.child(
                    IconButton::new("activity-earlier", icons::UP)
                        .tooltip("Load earlier turns")
                        .disabled(loading)
                        .on_click(cx.listener(|this, _, _, cx| this.load_older(cx))),
                )
            })
            .when(self.activity.turns().next().is_some(), |d| {
                d.child(
                    IconButton::new("activity-fold", if expand { icons::EXPAND_ALL } else { icons::COLLAPSE_ALL })
                        .tooltip(if expand {
                            "Expand visible turns"
                        } else {
                            "Collapse visible turns"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let keys = this.activity.turns().collect::<Vec<_>>();
                            for id in keys {
                                if expand {
                                    this.activity.folded.remove(&id);
                                } else {
                                    this.activity.folded.insert(id);
                                }
                            }
                            this.activity.rebuild(&this.trajectory, &this.traj_list, false);
                            cx.notify();
                        })),
                )
            })
    }

    /// The tab in an area `height` high: the agent's panel, the filters and the steps. The panel is as high as it is where
    /// the steps have [`STEPS_MIN`] beside it, else it scrolls.
    pub(super) fn activity_view(&self, height: Pixels, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let steps_min = (height * STEPS_SHARE).min(px(STEPS_MIN));
        let area = column()
            .size_full()
            .children(self.performance.as_ref().map(|(_, panel)| {
                div()
                    .debug_selector(|| "activity-panel".into())
                    .flex_shrink(1.)
                    .min_h_0()
                    .w_full()
                    .scroll_y("activity-panel")
                    .child(div().pb(px(8.)).child(panel.clone()))
            }))
            .child(self.activity_controls(cx).debug_selector(|| "activity-controls".into()));
        if self.activity.rows.is_empty() {
            let filtered = self.activity.filter != Filter::All;
            return area
                .child(
                    column()
                        .flex_1()
                        .flex_shrink_0()
                        .min_h(steps_min)
                        .overflow_hidden()
                        .justify_center()
                        .items_center()
                        .gap(px(10.))
                        .child(icon(icons::PULSE).text_size(px(26.)).text_color(t.colors.text_faint))
                        .child(Label::muted(if filtered { "No matching steps" } else { "No tool calls or commits yet." }))
                        .child(
                            Button::ghost("trajectory-reset", if filtered { "Show all steps" } else { "Back to chat" })
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if filtered {
                                        this.select_filter(Filter::All, cx)
                                    } else {
                                        this.set_tab(ChatTab::Chat, cx)
                                    }
                                })),
                        ),
                )
                .into_any_element();
        }
        area.child(
            scroll_list(
                &self.traj_list,
                "chat-trajectory",
                cx.processor(|this, ix, _, cx| this.activity_row(ix, cx)),
            )
            .flex_1()
            .flex_shrink_0()
            .min_h(steps_min)
            .w_full(),
        )
        .into_any_element()
    }

    fn activity_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(line) = self.activity.rows.get(ix).copied() else {
            return div().into_any_element();
        };
        let index = match line {
            Line::Heading { first, .. } => first,
            Line::Step { index, .. } => index,
        };
        let (Some(entry), Some(room)) = (self.trajectory.get(index), self.room) else {
            return div().into_any_element();
        };
        let (id, part) = (entry.msg_id, entry.part_ix);
        let frame = div()
            .w_full()
            .min_w_0()
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                mlc_ui_state::show_menu(mlc_ui_state::Surface::Message(room, id), ev.position, w, cx)
            });
        let t = cx.theme();
        let c = &t.colors;
        let (hover, accent) = (c.hover, c.accent);
        let time = model::clock_time(entry.created_ms);
        if let Line::Heading {
            key, count, attention, ..
        } = line
        {
            let open = !self.activity.folded.contains(&key);
            let caption = match &entry.kind {
                TrajectoryKind::Prompt { text } => text.clone(),
                _ => "Earlier activity".into(),
            };
            let name = format!(
                "{} · {caption}",
                if count == 0 {
                    "Show in chat"
                } else if open {
                    "Collapse"
                } else {
                    "Expand"
                }
            );
            let button = row()
                .id(part_id("activity-heading", key, 0))
                .role(gpui::Role::Button)
                .aria_label(name.clone())
                .focusable()
                .tab_stop(true)
                .border_1()
                .border_color(gpui::transparent_black())
                .focus_visible(move |d| d.border_color(accent))
                .cursor_pointer()
                .flex_1()
                .rounded(px(10.))
                .px(px(8.))
                .py(px(8.))
                .gap(px(10.))
                .hover(move |d| d.bg(hover))
                .tooltip(Tooltip::text(name))
                .child(
                    icon(if count == 0 {
                        icons::CHAT
                    } else if open {
                        icons::CARET_DOWN
                    } else {
                        icons::CARET_RIGHT
                    })
                    .text_color(if attention { c.warning } else { c.text_muted }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_color(c.text)
                                .text_size(t.metrics.text_base)
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(caption),
                        )
                        .child(
                            div()
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .child(format!("{time}  ·  {count} {}", if count == 1 { "step" } else { "steps" })),
                        ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if count == 0 {
                        this.reveal_part(id, part, cx);
                        return;
                    }
                    if open {
                        this.activity.folded.insert(key);
                    } else {
                        this.activity.folded.remove(&key);
                    }
                    this.activity.rebuild(&this.trajectory, &this.traj_list, false);
                    cx.notify();
                }));
            return frame
                .py(px(8.))
                .child(
                    row()
                        .w_full()
                        .border_b_1()
                        .border_color(c.border)
                        .pb(px(6.))
                        .pr(px(9.))
                        .gap(px(6.))
                        .child(button)
                        .when(count > 0, |d| {
                            d.child(
                                IconButton::new(part_id("activity-source", id, 0), icons::CHAT)
                                    .tooltip("Show this turn in chat")
                                    .on_click(cx.listener(move |this, _, _, cx| this.reveal_part(id, part, cx))),
                            )
                        }),
                )
                .into_any_element();
        }
        let Some(step) = Step::describe(&entry.kind, cx) else {
            return div().into_any_element();
        };
        let author = self.store.read(cx).author_name(entry.author);
        let label = format!("Show in chat · {} · {} · {}", step.title, author, step.detail);
        let running = matches!(
            entry.kind,
            TrajectoryKind::Tool {
                status: ToolStatus::Running,
                ..
            }
        );
        let state = if let TrajectoryKind::Context { tokens, .. } = entry.kind {
            format!("{} tokens", model::compact_count(tokens as u64))
        } else {
            step.state.to_string()
        };
        let last = matches!(line, Line::Step { last: true, .. });
        frame
            .child(
                div()
                    .flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .pl(px(6.))
                    .child(
                        div()
                            .flex_none()
                            .w(px(30.))
                            .flex()
                            .flex_col()
                            .items_center()
                            .child(div().h(px(12.)).w(px(1.)).bg(c.border_strong))
                            .child(
                                row()
                                    .size(px(30.))
                                    .justify_center()
                                    .rounded_full()
                                    .bg(step.color.opacity(0.10))
                                    .when(running, |d| {
                                        d.child(mlc_ui_kit::Spinner::new(part_id(
                                            "trajectory-progress",
                                            id,
                                            part.unwrap_or_default(),
                                        )))
                                    })
                                    .when(!running, |d| d.child(icon(step.glyph).text_color(step.color))),
                            )
                            .when(!last, |d| d.child(div().w(px(1.)).flex_1().bg(c.border_strong))),
                    )
                    .child(
                        row()
                            .id(part_id("trajectory-step", id, part.unwrap_or(usize::MAX)))
                            .role(gpui::Role::Button)
                            .aria_label(label.clone())
                            .focusable()
                            .tab_stop(true)
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .focus_visible(move |d| d.border_color(accent))
                            .cursor_pointer()
                            .rounded(px(12.))
                            .gap(px(10.))
                            .px(px(10.))
                            .py(px(9.))
                            .flex_1()
                            .hover(move |d| d.bg(hover))
                            .tooltip(Tooltip::text(label))
                            .on_click(cx.listener(move |this, _, _, cx| this.reveal_part(id, part, cx)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(t.metrics.text_base)
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(step.title),
                                    )
                                    .when(!step.detail.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .truncate()
                                                .text_color(c.text_muted)
                                                .text_size(t.metrics.text_sm)
                                                .child(step.detail),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap(px(4.))
                                    .text_size(t.metrics.text_xs)
                                    .child(div().text_color(step.color).child(state))
                                    .when(!self.compact_header, |d| {
                                        d.child(
                                            div()
                                                .max_w(px(136.))
                                                .truncate()
                                                .text_color(c.text_faint)
                                                .child(format!("{author}  ·  {time}")),
                                        )
                                    }),
                            )
                            .child(icon(icons::CHEVRON_RIGHT).text_color(c.text_faint).text_size(px(13.))),
                    ),
            )
            .into_any_element()
    }
}
