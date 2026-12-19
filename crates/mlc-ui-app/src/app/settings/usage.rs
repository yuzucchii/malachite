//! The Usage page. Quota periods (demo) and input / output breakdowns share
//! the same account lanes. On the mock source: Cost (demo rates), Tokens and
//! Limits per demo subscription. On the daemon: tokens per provider as the
//! agents report them (`AgentInfo::input_tokens` / `output_tokens`); Claude
//! Code is marked as running on the user's subscription and no costs are shown.
//! The protocol has no historical or per-provider totals, so daemon figures
//! cover the agents that exist now and say so ("current agents"): a removed
//! agent's tokens are no longer counted.
use super::*;
use crate::app::accounts::{WindowUsage, local_minutes};
use mlc_ui_state::StoreState;

// Keep the ledger in microdollars. Round only the visible labels and
// retain exact amounts in the account tooltip and accessible description.
pub(super) fn display_amount(metric: Metric, n: u128) -> String {
    if metric != Metric::Cost {
        return grouped(n);
    }
    if (1..10_000).contains(&n) {
        return "<$0.01".into();
    }
    let cents = (n + 5_000) / 10_000;
    format!("${}.{:02}", grouped(cents / 100), cents % 100)
}

/// One account's figures, for either source.
struct Account {
    /// Demo subscription (pinnable to the status bar); `None` on the daemon.
    id: Option<usize>,
    provider: ProviderId,
    name: String,
    env: Option<&'static str>,
    tokens: (u128, u128),
    quota: Option<[WindowUsage; 2]>,
}

/// The demo subscriptions, per demo provider.
fn demo_accounts(s: &StoreState, book: &Accounts) -> Vec<(ProviderId, Vec<Account>)> {
    demo_providers()
        .into_iter()
        .map(|p| {
            let group = book
                .group(&p, None)
                .into_iter()
                .map(|plan| Account {
                    id: Some(plan.id),
                    provider: p.clone(),
                    name: plan.name.clone(),
                    env: Some(ENVIRONMENTS[plan.env]),
                    tokens: plan.tokens(s),
                    quota: plan.quota(),
                })
                .collect();
            (p, group)
        })
        .collect()
}

/// Daemon: one row per provider with an account or with agents; tokens of
/// the provider's current agents (removed agents are not counted).
fn daemon_accounts(s: &StoreState, book: &Accounts) -> Vec<(ProviderId, Vec<Account>)> {
    let mut providers: Vec<ProviderId> = Vec::new();
    for plan in &book.plans {
        if !providers.contains(&plan.provider) {
            providers.push(plan.provider.clone());
        }
    }
    let mut others: Vec<ProviderId> =
        s.agents.values().map(|a| a.spec.provider.clone()).filter(|p| !providers.contains(p)).collect();
    others.sort_by_key(|p| p.to_string());
    others.dedup();
    providers.extend(others);
    providers
        .into_iter()
        .map(|p| {
            let tokens = s
                .agents
                .values()
                .filter(|a| a.spec.provider == p)
                .fold((0u128, 0u128), |(i, o), a| (i + u128::from(a.input_tokens), o + u128::from(a.output_tokens)));
            let name = book.group(&p, None).first().map_or_else(|| "Not signed in".to_string(), |plan| plan.name.clone());
            (p.clone(), vec![Account { id: None, provider: p, name, env: None, tokens, quota: None }])
        })
        .collect()
}

struct Lane {
    value: String,
    fraction: f32,
    detail: String,
    reset: Option<String>,
}

impl Lane {
    fn quota(q: WindowUsage, clock: Option<u16>) -> Self {
        let left = q.remaining();
        let reset = q.reset_at(clock);
        Self {
            value: format!("{left}%"),
            fraction: f32::from(left) / 100.,
            detail: format!("{left}% left · {}% used · Resets {reset}", q.percent),
            reset: Some(q.countdown()),
        }
    }

    fn amount(metric: Metric, exact: String, part: u128, total: u128) -> Self {
        let fraction = part as f32 / total.max(1) as f32;
        Self {
            detail: format!("{exact} · {:.1}% of this account’s total", fraction * 100.),
            value: display_amount(metric, part),
            fraction,
            reset: None,
        }
    }

    fn render(self, a: &Account, id: ElementId, pinned: bool, multiple: bool, tint: Hsla, cx: &Context<MalachiteRoot>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let mut label = format!("{} · {}", provider_label(&a.provider), a.name);
        if let Some(env) = a.env {
            label = format!("{label} · {env}");
        }
        let label = format!("{label} · {}", self.detail);
        let (accent, border) = (c.accent, c.border_strong);
        let fill = tint.opacity(0.30);
        let track = line()
            .absolute()
            .inset_0()
            .child(div().h_full().w(relative(self.fraction)).rounded(px(6.)).bg(fill))
            .child(div().flex_1().h_full().rounded_r(px(6.)).bg(pattern_slash(tint.opacity(0.15), 1., 6.)));
        let lane = line()
            .id(id)
            .relative()
            .flex_1()
            .min_w_0()
            .h(t.metrics.row_height.max(px(36.)))
            .rounded(px(7.))
            .overflow_hidden()
            .border_1()
            .border_color(if pinned { accent } else { transparent_black() })
            .bg(c.surface);
        let lane = match a.id {
            // Demo subscriptions pin to the status bar.
            Some(plan) => {
                let action = if pinned { "Unpin from status bar" } else { "Pin to status bar" };
                lane.role(Role::Button)
                    .aria_selected(pinned)
                    .aria_label(format!("{label} · {action}"))
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .tooltip(Tooltip::with_meta(label, action))
                    .hover(move |s| s.border_color(if pinned { accent } else { border }))
                    .focus_visible(move |s| s.border_color(accent))
                    .on_click(cx.listener(move |root, _, w, cx| root.settings_action(Act::Pin((!pinned).then_some(plan)), w, cx)))
            }
            None => lane.aria_label(label.clone()).tooltip(Tooltip::text(label)),
        };
        lane.child(track).child(
            line()
                .relative()
                .w_full()
                .px(px(9.))
                .gap(px(7.))
                .whitespace_nowrap()
                .text_size(t.metrics.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .when(pinned, |v| v.child(glyph(ic::PIN).text_color(c.accent)))
                .child(div().min_w_0().truncate().child(a.name.clone()))
                .when(multiple, |v| v.child(div().flex_none().child(self.value)))
                .child(spacer())
                .when(self.reset.is_none(), |v| {
                    v.child(div().flex_none().text_size(t.metrics.text_xs).child(format!("{:.1}%", self.fraction * 100.)))
                })
                .when_some(self.reset, |v, time| {
                    v.child(
                        line()
                            .flex_none()
                            .gap(px(4.))
                            .rounded(px(5.))
                            .px(px(6.))
                            .py(px(2.))
                            .text_size(t.metrics.text_xs)
                            .bg(c.background.opacity(0.9))
                            .child(glyph(ic::REFRESH).text_size(px(12.)))
                            .child(time),
                    )
                }),
        )
    }
}

impl MalachiteRoot {
    pub(super) fn usage_view(&self, d: &Settings, book: &Accounts, compact: bool, inset: f32, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let demo = book.is_demo();
        let metric = if demo { d.metric } else { Metric::Tokens };
        let limits = metric == Metric::Limits;
        let clock = if limits { local_minutes() } else { None };
        let sections = if demo { demo_accounts(s, book) } else { daemon_accounts(s, book) };
        let mut body = stack()
            .id("usage-content")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(inset))
            .pb(px(PAGE_VERTICAL))
            .gap(px(SECTION_GAP));
        if sections.is_empty() {
            body = body.child(table(c).child(notice(ic::USAGE, "No usage yet. Token counts appear here once your agents run.", cx)));
        }
        let mut all = Vec::new();
        for (i, (p, group)) in sections.iter().enumerate() {
            let tint = provider_tint(p, c);
            let figures: Vec<_> = if limits { Vec::new() } else { group.iter().map(|a| amounts(metric, a.tokens)).collect() };
            let decimals = (metric == Metric::Cost).then(|| precision(&figures));
            let summary = totals(&figures);
            all.push(summary);
            let heading = provider_heading(p, cx)
                .when(!demo && *p == ProviderId::ClaudeCode, |v| {
                    v.child(
                        div()
                            .id(("subscription-note", i))
                            .debug_selector(|| "settings:subscription-cost".into())
                            .px(px(8.))
                            .py(px(2.))
                            .mr(px(8.))
                            .rounded(px(5.))
                            .bg(c.hover)
                            .text_size(t.metrics.text_xs)
                            .text_color(c.text_muted)
                            .child("Subscription")
                            .tooltip(Tooltip::text("Claude Code runs on your own claude subscription: no per-token cost")),
                    )
                })
                .when(!limits && !group.is_empty(), |v| {
                    v.child(
                        line()
                            .gap(px(7.))
                            .text_size(t.metrics.text_sm)
                            .child(div().text_color(c.text_muted).child(if demo { "Total" } else { "Current agents" }))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(display_amount(metric, summary[2])))
                            .mr(px(8.)),
                    )
                })
                .child(
                    button(("configure", i), "Manage", ic::GEAR, false, Act::Manage(p.clone()), cx)
                        .aria_label(format!("Manage {}", provider_label(p))),
                );
            let mut section = stack().flex_none().gap(px(SECTION_INNER)).child(heading);
            if group.is_empty() {
                body = body.child(section.child(table(c).child(notice(ic::PLUG, "No subscriptions yet. Add one to track usage.", cx))));
                continue;
            }
            let quotas: Vec<_> = group.iter().map(|a| a.quota).collect();
            let labels = if limits { ["Weekly", "5 hours"] } else { ["Input", "Output"] };
            for (row, label) in labels.into_iter().enumerate() {
                let value = if limits {
                    let sum: usize = quotas.iter().flatten().map(|q| usize::from(q[1 - row].remaining())).sum();
                    format!("{}%", (sum + group.len() / 2) / group.len())
                } else {
                    display_amount(metric, summary[row])
                };
                let measure = stack()
                    .flex_none()
                    .w(px(if compact { 174. } else { 190. }))
                    .gap(px(2.))
                    .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::SEMIBOLD).child(label))
                    .child(
                        line()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(if value.len() > 10 { t.metrics.text_lg } else { t.metrics.text_xl + px(6.) })
                                    .line_height(t.metrics.text_xl + px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(value),
                            )
                            .when(limits, |v| {
                                v.child(
                                    div()
                                        .text_color(c.text_muted)
                                        .text_size(t.metrics.text_sm)
                                        .child(if group.len() > 1 { "avg. left" } else { "left" }),
                                )
                            }),
                    );
                let mut lanes = stack().flex_1().min_w_0().gap(px(6.));
                let columns = if compact { 1 } else { 2 };
                for (chunk, accounts) in group.chunks(columns).enumerate() {
                    let mut slots = line().gap(px(8.));
                    for (k, a) in accounts.iter().enumerate() {
                        let idx = columns * chunk + k;
                        let lane = match quotas[idx].filter(|_| limits) {
                            Some(q) => Lane::quota(q[1 - row], clock),
                            None => {
                                let parts = figures.get(idx).copied().unwrap_or_default();
                                Lane::amount(metric, values(parts, decimals)[row].clone(), parts[row], parts[2])
                            }
                        };
                        let id = ElementId::NamedInteger(if row == 0 { "account-first" } else { "account-second" }.into(), (i * 64 + idx) as u64);
                        let pinned = a.id.is_some() && a.id == book.pinned;
                        slots = slots.child(lane.render(a, id, pinned, group.len() > 1, tint, cx));
                    }
                    lanes = lanes.child(slots);
                }
                section = section.child(
                    line()
                        .flex_none()
                        .gap(px(12.))
                        .px(px(ROW_INSET))
                        .py(px(12.))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(c.border)
                        .child(measure)
                        .child(lanes),
                );
            }
            body = body.child(section);
        }
        let total = display_amount(metric, totals(&all)[2]);
        let (title, description, note) = match metric {
            Metric::Limits => (
                "Usage limits".to_string(),
                "Remaining quota and time until reset.",
                "Select an account to pin it to the status bar. Hover for the local reset time.".to_string(),
            ),
            Metric::Tokens if demo => (
                format!("{total} tokens"),
                "Input and output across all accounts.",
                "Bars show each account’s input and output as shares of its total tokens.".to_string(),
            ),
            Metric::Tokens => (
                format!("{total} tokens"),
                "Input and output of your current agents.",
                "Counts from the agents you have now, as they report them. A removed agent's tokens are not included. Claude Code runs on your own subscription, so no cost is shown.".to_string(),
            ),
            Metric::Cost => (
                format!("{total} estimated"),
                "Rounded to cents. Hover for exact amounts.",
                format!("Demo rates per million tokens · ${INPUT_RATE} input · ${OUTPUT_RATE} output. No charges apply."),
            ),
        };
        let mut heading = page_heading(title, description, cx);
        if demo {
            let mut modes = line().flex_none().gap(px(2.)).p(px(3.)).rounded(px(9.)).bg(c.surface);
            for (i, (m, label, key)) in [(Metric::Cost, "Cost", "cost"), (Metric::Tokens, "Tokens", "tokens"), (Metric::Limits, "Limits", "limits")]
                .into_iter()
                .enumerate()
            {
                modes = modes.child(
                    button(("metric", i), label, "", metric == m, Act::Metric(m), cx)
                        .debug_selector(move || format!("settings:metric:{key}"))
                        .w(px(if compact { 76. } else { 84. }))
                        .justify_center(),
                );
            }
            heading = heading.child(modes);
        }
        let header = stack().flex_none().px(px(inset)).pt(px(8.)).pb(px(16.)).child(heading);
        stack()
            .flex_1()
            .min_h_0()
            .debug_selector(|| "settings-page:usage".into())
            .child(header)
            .child(body)
            .child(
                line()
                    .flex_none()
                    .min_h(px(42.))
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(c.border)
                    .px(px(inset))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(glyph(ic::INFO))
                    .child(note),
            )
            .into_any_element()
    }
}
