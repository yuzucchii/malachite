//! The two lists that take the place of the Storage page's overview: who holds a type or a project's files, with the
//! largest things of each ([`Shares`]), and what a cleaning would remove ([`Cleaning`]): the list, one yes, the result.

use super::*;
use mlc_protocol::{CleanItem, CleanPlan, CleanReport, KeptItem, StorageItem, StorageShare};

/// What the (i) of a row asks for.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Whose {
    Kind(StorageKind),
    /// `category: None`: what belongs to no project.
    Project { category: Option<CategoryId>, name: SharedString },
}

impl Whose {
    fn title(&self) -> SharedString {
        match self {
            Whose::Kind(k) => k.label().into(),
            Whose::Project { name, .. } => name.clone(),
        }
    }
}

pub(super) struct Shares {
    whose: Whose,
    /// `None`: on its way.
    shares: Option<Result<Vec<StorageShare>, SharedString>>,
    /// Those whose largest things are shown.
    unfolded: Vec<bool>,
}

pub(super) struct Cleaning {
    what: CleanWhat,
    title: SharedString,
    text: SharedString,
    step: Step,
}

enum Step {
    Asking,
    Ready(CleanPlan),
    Removing(u64),
    Done(CleanReport),
    Failed(SharedString),
}

impl StoragePage {
    pub(super) fn show_shares(&mut self, whose: Whose, from: Option<SharedString>, w: &mut Window, cx: &mut Context<Self>) {
        let (kind, category) = match &whose {
            Whose::Kind(k) => (Some(*k), None),
            Whose::Project { category, .. } => (None, *category),
        };
        // mlcd takes no category as every one.
        let itself = matches!(whose, Whose::Project { category: None, .. });
        self.show(Open::Shares(Shares { whose, shares: None, unfolded: Vec::new() }), from, w, cx);
        let mine = self.opened;
        let answer = self.store.update(cx, |s, cx| s.storage_shares(kind, category, cx));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |p, cx| {
                let Some(Open::Shares(s)) = p.open.as_mut().filter(|_| p.opened == mine) else { return };
                let shares = answer.map_err(|e| SharedString::from(sentence(&e))).map(|mut v| {
                    v.retain(|s| !itself || s.category.is_none());
                    v
                });
                s.unfolded = shares.as_ref().map_or(Vec::new(), |v| (0..v.len()).map(|i| i == 0).collect());
                s.shares = Some(shares);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn show_cleaning(&mut self, what: CleanWhat, a: &StorageAdvice, w: &mut Window, cx: &mut Context<Self>) {
        let list = Cleaning { what, title: a.title.clone().into(), text: a.text.clone().into(), step: Step::Asking };
        self.show(Open::Cleaning(list), None, w, cx);
        self.ask_plan(cx);
    }

    fn step(&mut self, step: Step, cx: &mut Context<Self>) {
        if let Some(Open::Cleaning(c)) = &mut self.open {
            c.step = step;
        }
        cx.notify();
    }

    fn ask_plan(&mut self, cx: &mut Context<Self>) {
        let Some(Open::Cleaning(c)) = &self.open else { return };
        let (mine, what) = (self.opened, c.what);
        self.step(Step::Asking, cx);
        let plan = self.store.update(cx, |s, cx| s.plan_cleaning(what, cx));
        cx.spawn(async move |this, cx| {
            let plan = plan.await;
            let _ = this.update(cx, |p, cx| {
                if p.opened == mine {
                    p.step(plan.map_or_else(|e| Step::Failed(sentence(&e).into()), Step::Ready), cx);
                }
            });
        })
        .detach();
    }

    fn clean(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Open::Cleaning(Cleaning { step: Step::Ready(plan), .. })) = &self.open else { return };
        let (mine, id, bytes) = (self.opened, plan.id.clone(), plan.bytes);
        self.step(Step::Removing(bytes), cx);
        // The button that was pressed is gone.
        w.focus(&self.back, cx);
        let done = self.store.update(cx, |s, cx| s.clean_storage(id, cx));
        cx.spawn(async move |this, cx| {
            let done = done.await;
            let _ = this.update(cx, |p, cx| {
                // Whoever left the list meanwhile finds the result under the page.
                if p.opened == mine {
                    p.step(done.map_or_else(|e| Step::Failed(sentence(&e).into()), Step::Done), cx);
                }
            });
        })
        .detach();
    }

    // ── drawing ──

    pub(super) fn list_view(&mut self, width: f32, inset: f32, cx: &mut Context<Self>) -> AnyElement {
        let (title, words, content, footer) = match &self.open {
            Some(Open::Shares(s)) => (s.whose.title(), self.shares_words(s), self.shares_rows(s, cx), None),
            Some(Open::Cleaning(c)) => (c.title.clone(), c.text.clone(), cleaning_rows(&c.step, cx), self.cleaning_footer(&c.step, cx)),
            None => return div().into_any_element(),
        };
        let t = cx.theme();
        let c = t.colors.clone();
        let back = line()
            .id("storage-back")
            .debug_selector(|| "storage:back".into())
            .role(Role::Button)
            .aria_label("Back to Storage")
            .track_focus(&self.back)
            .flex_none()
            .h(px(28.))
            .gap(px(4.))
            .ml(px(-6.))
            .pl(px(5.))
            .pr(px(9.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(gpui::transparent_black())
            .cursor_pointer()
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .hover(move |s| s.bg(c.hover).text_color(c.text))
            .focus_visible(move |s| s.border_color(c.focus).text_color(c.text))
            .child(glyph(ic::CHEVRON_LEFT).text_size(px(14.)))
            .child("Storage")
            .on_click(cx.listener(|p, _, w, cx| {
                cx.stop_propagation();
                p.back(w, cx);
            }));
        let body = stack()
            .flex_none()
            .w_full()
            .max_w(px(MAX_WIDTH))
            .gap(px(14.))
            .child(line().flex_none().child(back))
            .child(page_heading(title, words, cx))
            .children(content);
        stack()
            .size_full()
            .debug_selector(|| "storage:list".into())
            .child(self.scroller("storage-list", &self.list_scroll, inset, cx).h_auto().flex_1().min_h_0().child(body))
            .children(footer.map(|f| {
                line()
                    .flex_none()
                    .justify_center()
                    .px(px(inset))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(cx.theme().colors.border)
                    .child(line().w(px(width)).justify_end().gap(px(8.)).children(f))
            }))
            .into_any_element()
    }

    fn shares_words(&self, s: &Shares) -> SharedString {
        match &s.shares {
            Some(Ok(v)) => format!("{} in {}.", size(v.iter().map(|s| s.bytes).sum()), files(v.iter().map(|s| s.files).sum())).into(),
            _ => " ".into(),
        }
    }

    fn shares_rows(&self, s: &Shares, cx: &Context<Self>) -> Vec<AnyElement> {
        let c = &cx.theme().colors;
        let card = match &s.shares {
            None => table(c).child(waiting("Looking…")),
            Some(Err(e)) => table(c).child(notice(ic::WARNING, e.clone(), cx)),
            Some(Ok(v)) if v.is_empty() => table(c).child(notice(ic::CHECK, "Nothing.", cx)),
            Some(Ok(v)) => {
                let project = matches!(s.whose, Whose::Project { .. });
                table(c).children(v.iter().enumerate().map(|(i, h)| self.share(i, h, s.unfolded[i], !project, cx)))
            }
        };
        vec![card.into_any_element()]
    }

    /// One holder, and its largest things when unfolded.
    fn share(&self, i: usize, h: &StorageShare, open: bool, name_project: bool, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let icon = match (h.category, h.agent) {
            (_, Some(_)) => ic::ROBOT,
            (Some(_), None) => ic::FOLDER,
            (None, None) => ic::LOGO,
        };
        let words = match h.category {
            Some(_) if name_project => format!("In {}, {}", h.project, files(h.files)),
            _ => files(h.files),
        };
        let (hover, accent) = (c.hover, c.focus);
        let head = line()
            .id(("storage-share", i))
            .role(Role::Button)
            .aria_label(format!("{}, {}", h.name, size(h.bytes)))
            .aria_expanded(open)
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .gap(px(12.))
            .pl(px(ROW_INSET))
            .pr(px(14.))
            .py(px(9.))
            .border_1()
            .border_color(gpui::transparent_black())
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.border_color(accent))
            .child(tile(icon, 28., 8., 17., c.hover, c.text_muted))
            .child(
                cell()
                    .gap(px(1.))
                    .child(div().truncate().font_weight(FontWeight::MEDIUM).child(h.name.clone()))
                    .child(div().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(words)),
            )
            .child(div().flex_none().text_color(c.text_muted).child(size(h.bytes)))
            .child(glyph(if open { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT }).text_size(px(14.)).text_color(c.text_muted))
            .on_click(cx.listener(move |p, _, _, cx| {
                cx.stop_propagation();
                if let Some(Open::Shares(s)) = &mut p.open
                    && let Some(open) = s.unfolded.get_mut(i)
                {
                    *open = !*open;
                    cx.notify();
                }
            }));
        stack()
            .when(i > 0, |d| d.border_t_1().border_color(c.border))
            .child(Stop::new(format!("storage:share:{i}"), &self.list_scroll, head))
            .when(open, |d| d.child(stack().pb(px(8.)).children(h.items.iter().enumerate().map(|(j, item)| held(i, j, item, &self.list_scroll, cx)))))
    }

    fn cleaning_footer(&self, step: &Step, cx: &Context<Self>) -> Option<Vec<AnyElement>> {
        let leave = |label: &'static str| {
            Button::subtle("storage-leave", label).on_click(cx.listener(|p, _, w, cx| {
                p.back(w, cx);
            }))
        };
        let wrap = |key: &'static str, b: Button| div().debug_selector(move || format!("storage:{key}")).child(b).into_any_element();
        match step {
            Step::Ready(plan) if !plan.items.is_empty() => {
                let label = format!("Remove and free {}", size(plan.bytes));
                Some(vec![
                    wrap("cancel", leave("Cancel")),
                    wrap("clean", Button::primary("storage-clean", label).on_click(cx.listener(|p, _, w, cx| p.clean(w, cx)))),
                ])
            }
            Step::Ready(_) | Step::Done(_) => Some(vec![wrap("cancel", leave("Done"))]),
            Step::Failed(_) => Some(vec![
                wrap("cancel", leave("Cancel")),
                wrap("again", Button::primary("storage-again", "Make a new list").on_click(cx.listener(|p, _, w, cx| {
                    w.focus(&p.back, cx);
                    p.ask_plan(cx);
                }))),
            ]),
            Step::Asking | Step::Removing(_) => None,
        }
    }
}

fn files(n: u64) -> String { plural(n as usize, "file") }

fn waiting(text: &'static str) -> Div { line().min_h(px(64.)).px(px(ROW_INSET)).child(Spinner::new("storage-wait").label(text)) }

/// One of the largest things of a holder.
fn held(i: usize, j: usize, item: &StorageItem, scroll: &ScrollHandle, cx: &App) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let path = mlc_ui_state::local_path(&item.path);
    let reveal = IconButton::new(SharedString::from(format!("storage-reveal-{i}-{j}")), ic::FOLDER_OPEN)
        .size(ButtonSize::Xs)
        .tooltip("Show in Finder")
        .on_click(move |_, _, cx| cx.reveal_path(&path));
    line()
        .debug_selector(move || format!("storage:item:{i}:{j}"))
        .min_h(px(32.))
        .gap(px(8.))
        // Under the holder's name.
        .pl(px(ROW_INSET + 40.))
        .pr(px(10.))
        .text_size(t.metrics.text_sm)
        .child(glyph(if item.folder { ic::FOLDER } else { ic::FILE }).text_size(px(15.)).text_color(c.text_muted))
        .child(div().flex_1().min_w_0().truncate().child(item.name.clone()))
        .child(div().flex_none().text_color(c.text_muted).child(size(item.bytes)))
        .child(Stop::new(format!("storage:reveal:{i}:{j}"), scroll, reveal))
}

fn cleaning_rows(step: &Step, cx: &App) -> Vec<AnyElement> {
    let t = cx.theme();
    let c = &t.colors;
    match step {
        Step::Asking => vec![table(c).child(waiting("Looking at what can go…")).into_any_element()],
        Step::Removing(bytes) => vec![
            table(c)
                .child(line().min_h(px(64.)).px(px(ROW_INSET)).child(Spinner::new("storage-wait").label(format!("Removing {}. It goes on when you leave this page.", size(*bytes)))))
                .into_any_element(),
        ],
        Step::Failed(e) => vec![table(c).child(notice(ic::WARNING, e.clone(), cx)).into_any_element()],
        Step::Ready(plan) => {
            let mut out = Vec::new();
            if plan.items.is_empty() {
                out.push(table(c).child(notice(ic::CHECK, "There is nothing to remove right now.", cx)).into_any_element());
            } else {
                let rows = plan.items.iter().enumerate().map(|(i, item)| goes(i, item, cx));
                out.push(table(c).debug_selector(|| "storage:goes".into()).children(rows).into_any_element());
            }
            out.extend(stays("These stay", &plan.kept, cx));
            out
        }
        Step::Done(r) => {
            let mut out = vec![table(c).debug_selector(|| "storage:done".into()).child(notice(ic::CHECK, done_words(r), cx)).into_any_element()];
            out.extend(stays("These stayed after all", &r.kept, cx));
            out
        }
    }
}

fn done_words(r: &CleanReport) -> String {
    if r.removed == 0 { "Nothing was removed.".into() } else { format!("{} removed, {} freed.", plural(r.removed as usize, "item"), size(r.bytes)) }
}

/// Name and owner, a sentence under them, the size at the right.
fn listed(i: usize, name: String, owner: String, words: String, bytes: u64, cx: &App) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let why = SharedString::from(format!("storage-why-{i}-{owner}-{name}"));
    line()
        .gap(px(12.))
        .px(px(ROW_INSET))
        .py(px(9.))
        .when(i > 0, |d| d.border_t_1().border_color(c.border))
        .child(
            cell()
                .gap(px(1.))
                .child(
                    line()
                        .gap(px(6.))
                        .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(name))
                        .child(div().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(owner)),
                )
                .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(select::words(why, words))),
        )
        .child(div().flex_none().text_color(c.text_muted).child(size(bytes)))
}

fn goes(i: usize, item: &CleanItem, cx: &App) -> Div {
    let last = item.last_active_ms.map(|at| format!(" The agent last worked {}.", format_relative_long(now_ms(), at))).unwrap_or_default();
    listed(i, item.name.clone(), item.owner.clone(), format!("{}{last}", item.again), item.bytes, cx)
}

fn stays(title: &'static str, kept: &[KeptItem], cx: &App) -> Option<AnyElement> {
    let rows = kept.iter().enumerate().map(|(i, k)| {
        let name = k.path.file_name().map_or_else(|| k.path.display().to_string(), |n| n.to_string_lossy().into_owned());
        // The folder of a whole working copy is named by an id.
        let name = if k.agent.is_some_and(|a| a.to_string() == name) { "Its files".into() } else { name };
        listed(i, name, k.owner.clone(), k.reason.clone(), k.bytes, cx)
    });
    let card = table(&cx.theme().colors).debug_selector(|| "storage:stays".into()).children(rows);
    (!kept.is_empty()).then(|| section(title, None::<Div>, card, cx).into_any_element())
}
