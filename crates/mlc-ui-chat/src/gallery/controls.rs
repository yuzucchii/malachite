//! What the gallery puts in its pane header: the filters, the size and the backdrop, and the approvals that wait.

use gpui::{App, Entity};
use mlc_protocol::Author;
use mlc_ui_kit::{Backdrop, icons};
use mlc_ui_workspace::{MenuChoice, MenuGroup, WidgetAction, WidgetControls};

use super::{GalleryWidget, SEND_APPROVALS_SELECTOR, StatusFilter};

pub(super) fn of(this: &Entity<GalleryWidget>, cx: &App) -> WidgetControls {
    let me = this.read(cx);
    let store = me.store.read(cx);
    let Some(project) = me.category.and_then(|id| store.category(id)) else { return WidgetControls::default() };
    let only = me.owner.map(|o| format!("Work of {}", store.author_name(Author::Agent(o))));

    // In the title when the gallery stays with one project.
    let mut context: Vec<String> = me.pinned.is_none().then(|| project.name.clone()).into_iter().collect();
    if let Some(open) = &me.viewer {
        let count = me.visible.len();
        context.push(match me.visible.iter().position(|id| *id == open.id) {
            Some(ix) => format!("{} of {count}", ix + 1),
            None => format!("{count} images"),
        });
    }
    context.extend((me.status != StatusFilter::All).then(|| me.status.label().to_owned()));
    context.extend(only.clone().or_else(|| me.author.map(|a| store.author_name(a))));

    let mut menu = Vec::new();
    if let Some(open) = &me.viewer {
        let size = |id: &'static str, label: &'static str, key: &'static str, actual: bool| {
            let run = WidgetControls::on(this, move |this, _, cx| {
                this.set_actual(actual, cx);
            });
            MenuChoice::choose(id, label, open.actual == actual, run).keys(key)
        };
        menu.push(MenuGroup::new("View", vec![size("gallery-fit", "Fit the pane", "0", false), size("gallery-actual", "Actual size", "1", true)]));
    }
    let status = |(n, f): (usize, &StatusFilter)| {
        let f = *f;
        let run = WidgetControls::on(this, move |this, _, cx| this.set_status_filter(f, cx));
        MenuChoice::choose(format!("gallery-status:{}", f.as_str()), format!("{} ({})", f.label(), me.counts[n]), me.status == f, run)
    };
    menu.push(MenuGroup::new("Show", StatusFilter::ALL.iter().enumerate().map(status).collect()));
    if me.authors.len() > 1 || me.author.is_some() || me.owner.is_some() {
        let everyone = WidgetControls::on(this, |this, _, cx| this.set_author_filter(None, cx));
        let mut authors = vec![MenuChoice::choose("gallery-everyone", "Everyone", me.author.is_none() && me.owner.is_none(), everyone)];
        authors.extend(me.authors.iter().enumerate().map(|(n, (a, count))| {
            let a = *a;
            let run = WidgetControls::on(this, move |this, _, cx| this.set_author_filter(Some(a), cx));
            MenuChoice::choose(format!("gallery-author:{n}"), format!("{} ({count})", store.author_name(a)), me.author == Some(a), run)
        }));
        authors.extend(only.map(|label| MenuChoice::choose("gallery-owner", label, true, WidgetControls::on(this, |this, _, cx| this.set_owner_filter(None, cx)))));
        menu.push(MenuGroup::new("Made by", authors));
    }
    if me.viewer.is_some() {
        let backdrop = |b: Backdrop| {
            let run = WidgetControls::on(this, move |this, _, cx| this.set_backdrop(b, cx));
            let choice = MenuChoice::choose(format!("gallery-backdrop:{}", b.as_str()), b.label(), me.backdrop == b, run);
            // The key goes to the next one.
            if me.backdrop.next() == b { choice.keys("B") } else { choice }
        };
        menu.push(MenuGroup::new("Behind the image", Backdrop::ALL.into_iter().map(backdrop).collect()));
    }

    let send = match me.approvals_waiting(cx) {
        0 => None,
        1 => Some("Send 1 approval".to_owned()),
        n => Some(format!("Send {n} approvals")),
    };
    let send = send.map(|label| WidgetAction::new(SEND_APPROVALS_SELECTOR, icons::SEND, label, WidgetControls::on(this, |this, _, cx| this.send_approvals(cx))));
    WidgetControls { context: (!context.is_empty()).then(|| context.join(" · ").into()), actions: send.into_iter().collect(), menu }
}
