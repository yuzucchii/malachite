//! The compatibility banner: one row between the titlebar and the dock whenever the connected mlcd and this
//! app do not fit (docs/specs/updates.md §3.3, §9). It is a state, not a toast: it stays while the mismatch
//! stays and goes the moment a reconnect finds a daemon that fits.
//!
//! * What to say and which button to offer come from `StoreState::compat_banner`
//!   ([`mlc_ui_state::Banner`]); this module only draws it and wires the button:
//!   [`BannerAction::RestartDaemon`] → `AppStore::restart_daemon` (sub-zero restarts mlcd from the binary on
//!   disk), [`BannerAction::RelaunchUi`] → sub-zero restarts the UI (`AppStore::ui_apply` of the build that is
//!   current, which also re-runs the UI policy of §10.2), [`BannerAction::OpenUpdates`] → Settings → Updates &
//!   About.
//! * The root re-renders only when its [`super::status::StatusSnapshot`] changes, so the banner is part of it.
//! * Dismissal lasts for the session and for that very condition: it is forgotten when the connection comes
//!   back (a restarted daemon is judged anew; if it still does not fit the banner returns) and when the
//!   banner's content changes (a different problem deserves a new notice).
//! * While a button's request is running the button is replaced by its progress ("Restarting mlcd…"), and a
//!   refusal is shown in the banner itself, next to the problem it was meant to fix.
//!
//! Severity colours come from the theme (`warning` / `info`), the text stays in the normal ink colour on a
//! tinted row so it keeps its contrast in every theme.

use gpui::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, div, px,
};
use mlc_protocol::subzero::{UiBuild, UiOrigin};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, IconButton, icons};
use mlc_ui_state::{Banner, BannerAction, BannerSeverity, ConnectionState};
use mlc_ui_theme::{ActiveTheme as _, Theme};

use super::MalachiteRoot;
use super::settings::Page;

/// The banner's session state (on the root).
#[derive(Default)]
pub(super) struct BannerUi {
    /// The banner the person closed.
    dismissed: Option<Banner>,
    /// The button's request is running.
    working: Option<BannerAction>,
    /// The last refusal, shown until the next try or until the banner changes.
    failed: Option<String>,
    task: Option<Task<()>>,
    /// The connection state last seen (see [`BannerUi::connection`]).
    link: Option<ConnectionState>,
}

impl BannerUi {
    /// Start from the connection the store has now.
    pub(super) fn new(link: ConnectionState) -> Self { BannerUi { link: Some(link), ..Default::default() } }

    /// The connection changed (`StoreEvent::Connection`, seen for every event, so a drop and a return that the
    /// store reports in one batch still count): forget the dismissal and the last failure, the next daemon is
    /// judged anew. Returns whether anything was forgotten that changes what is on screen.
    pub(super) fn connection(&mut self, state: &ConnectionState) -> bool {
        if self.link.as_ref() == Some(state) {
            return false;
        }
        self.link = Some(state.clone());
        let showing_again = self.dismissed.is_some();
        self.reconnected();
        showing_again
    }

    fn reconnected(&mut self) {
        self.dismissed = None;
        self.failed = None;
        self.working = None;
        self.task = None;
    }

    /// Whether `banner` should be on screen.
    pub(super) fn shows(&self, banner: &Banner) -> bool {
        self.dismissed.as_ref() != Some(banner)
    }

    /// A different banner (or none) than before: drop what belonged to the old one.
    pub(super) fn follow(&mut self, banner: Option<&Banner>) {
        if self.dismissed.as_ref().is_some_and(|d| Some(d) != banner) {
            self.dismissed = None;
        }
        if banner.is_none() {
            self.failed = None;
            self.working = None;
            self.task = None;
        }
    }
}

/// The button's label and its a11y description.
fn action_label(action: BannerAction) -> Option<(&'static str, &'static str)> {
    Some(match action {
        BannerAction::RestartDaemon => ("Restart mlcd", "Restart mlcd so it runs the current build"),
        BannerAction::RelaunchUi => ("Relaunch the app", "Restart the app (sub-zero starts the default UI when your custom UI does not fit)"),
        BannerAction::OpenUpdates => ("Open Updates", "Open Settings, Updates and About"),
        BannerAction::None => return None,
    })
}

/// The UI build to hand to sub-zero's `ApplyUiBuild`, which restarts the UI onto it (the existing way to ask
/// for a restart). A shipped build restarts as it is. A custom build that is current is left alone only when
/// there is no default build to go to: otherwise the restart goes to the newest default UI, because a custom
/// build that is too old for mlcd cannot be fixed by running it again (and applying it would record it as
/// explicitly accepted, which pins it against the release policy of §10.2). Custom builds are never deleted:
/// the one that was current becomes `previous` and can be applied again.
fn relaunch_target(builds: &[UiBuild]) -> Option<String> {
    let current = builds.iter().find(|b| b.current)?;
    if current.origin == UiOrigin::Shipped {
        return Some(current.id.clone());
    }
    let newest_default = builds.iter().filter(|b| b.origin == UiOrigin::Shipped).max_by_key(|b| b.created_ms);
    Some(newest_default.unwrap_or(current).id.clone())
}

/// What the button says while its request runs.
fn working_label(action: BannerAction) -> &'static str {
    match action {
        BannerAction::RestartDaemon => "Restarting mlcd…",
        BannerAction::RelaunchUi => "Relaunching…",
        BannerAction::OpenUpdates | BannerAction::None => "Working…",
    }
}

/// `(row background, border, icon)` for a severity.
fn tint(severity: BannerSeverity, t: &Theme) -> (Hsla, Hsla, Hsla, &'static str) {
    let c = &t.colors;
    match severity {
        BannerSeverity::Warning => (c.warning.opacity(0.16), c.warning.opacity(0.5), c.warning, icons::WARNING),
        BannerSeverity::Info => (c.info.opacity(0.14), c.info.opacity(0.45), c.info, icons::INFO),
    }
}

/// A selector wrapper so tests (and only tests) can find an element.
fn tagged(selector: &'static str) -> Div {
    div().flex_none().debug_selector(move || selector.into())
}

impl MalachiteRoot {
    /// The banner row, or `None` when there is nothing to say (or the person closed it).
    pub(super) fn render_compat_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let banner = self.status.banner.as_ref().filter(|b| self.banner.shows(b))?;
        let t = cx.theme();
        let c = &t.colors;
        let (bg, border, ink, icon) = tint(banner.severity, t);
        let working = self.banner.working;
        let mut message: SharedString = banner.message.clone().into();
        if let Some(failed) = &self.banner.failed {
            message = format!("{} It did not work: {failed}", banner.message).into();
        }
        let button = action_label(banner.action).map(|(label, description)| {
            let action = banner.action;
            let busy = working == Some(action);
            tagged("compat-banner:action").child(
                Button::new("compat-banner-action", if busy { working_label(action) } else { label })
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .disabled(working.is_some())
                    .tooltip(description)
                    .on_click(cx.listener(move |root, _, window, cx| root.compat_action(action, window, cx))),
            )
        });
        Some(
            div()
                .id("compat-banner")
                .debug_selector(|| "compat-banner".into())
                .role(match banner.severity {
                    BannerSeverity::Warning => Role::Alert,
                    BannerSeverity::Info => Role::Status,
                })
                .aria_label(message.clone())
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .min_h(px(40.))
                .px(px(12.))
                .py(px(6.))
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .text_size(t.metrics.text_sm)
                .text_color(c.text)
                .child(div().flex_none().font_family(icons::FONT).text_size(px(18.)).text_color(ink).child(icon))
                .child(div().flex_1().min_w_0().font_weight(FontWeight::MEDIUM).child(message))
                .children(button)
                .child(tagged("compat-banner:dismiss").child(
                    IconButton::new("compat-banner-dismiss", icons::CLOSE).tooltip("Dismiss this notice").on_click(cx.listener(
                        |root, _, _, cx| root.dismiss_compat_banner(cx),
                    )),
                ))
                .into_any_element(),
        )
    }

    /// Close the banner for this session (it returns on the next connect while the condition holds).
    pub(super) fn dismiss_compat_banner(&mut self, cx: &mut Context<Self>) {
        if let Some(banner) = self.status.banner.clone() {
            self.banner.dismissed = Some(banner);
            cx.notify();
        }
    }

    /// The banner's button (also what "open Updates" and friends map to).
    pub fn compat_action(&mut self, action: BannerAction, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if self.banner.working.is_some() {
            return;
        }
        let task = match action {
            BannerAction::OpenUpdates => {
                self.open_settings(Page::Updates, window, cx);
                return;
            }
            BannerAction::None => return,
            BannerAction::RestartDaemon => self.store.update(cx, |s, cx| s.restart_daemon(cx)),
            BannerAction::RelaunchUi => {
                let current = relaunch_target(&self.store.read(cx).subzero.ui_builds);
                match current {
                    Some(id) => self.store.update(cx, |s, cx| s.ui_apply(id, cx)),
                    None => {
                        self.banner.failed = Some("sub-zero has no UI build to restart; quit and open Malachite again.".into());
                        cx.notify();
                        return;
                    }
                }
            }
        };
        self.banner.working = Some(action);
        self.banner.failed = None;
        self.banner.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |root, cx| {
                root.banner.working = None;
                // A restart that worked drops the connection and the banner goes with the next daemon.
                root.banner.failed = result.err();
                cx.notify();
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn banner(message: &str) -> Banner {
        Banner { message: message.into(), severity: BannerSeverity::Warning, action: BannerAction::RestartDaemon }
    }

    #[test]
    fn a_dismissal_covers_that_banner_only() {
        let mut ui = BannerUi::default();
        let (a, b) = (banner("a"), banner("b"));
        assert!(ui.shows(&a));
        ui.dismissed = Some(a.clone());
        assert!(!ui.shows(&a) && ui.shows(&b));
        ui.follow(Some(&a));
        assert!(!ui.shows(&a), "still the same problem");
        ui.follow(Some(&b));
        assert!(ui.shows(&a), "a different problem forgets the dismissal");
    }

    #[test]
    fn the_end_of_the_problem_and_a_reconnect_reset_the_session_state() {
        let mut ui = BannerUi { dismissed: Some(banner("a")), failed: Some("no".into()), ..Default::default() };
        ui.follow(None);
        assert!(ui.dismissed.is_none() && ui.failed.is_none());
        let mut ui = BannerUi::new(ConnectionState::Connected);
        ui.dismissed = Some(banner("a"));
        ui.failed = Some("no".into());
        ui.working = Some(BannerAction::RestartDaemon);
        assert!(!ui.connection(&ConnectionState::Connected), "the same state is not news");
        assert!(ui.dismissed.is_some());
        assert!(ui.connection(&ConnectionState::Disconnected { error: "gone".into() }), "a dismissal was forgotten");
        assert!(ui.dismissed.is_none() && ui.failed.is_none() && ui.working.is_none());
        assert!(!ui.connection(&ConnectionState::Connected), "nothing left to forget");
    }

    fn build(id: &str, origin: UiOrigin, created_ms: u64, current: bool) -> UiBuild {
        UiBuild {
            id: id.into(),
            path: std::path::PathBuf::from("/b").join(id),
            created_ms,
            status: mlc_protocol::subzero::UiBuildStatus::Good,
            current,
            previous: false,
            note: None,
            origin,
            built_against: None,
            release: None,
            behind_release: None,
        }
    }

    #[test]
    fn a_relaunch_restarts_the_shipped_ui_and_leaves_a_custom_one_for_the_default() {
        assert_eq!(relaunch_target(&[]), None);
        assert_eq!(relaunch_target(&[build("a", UiOrigin::Shipped, 1, false)]), None, "nothing is current");
        let shipped = [build("old", UiOrigin::Shipped, 1, false), build("new", UiOrigin::Shipped, 5, true)];
        assert_eq!(relaunch_target(&shipped).as_deref(), Some("new"), "a shipped build restarts as it is");
        let custom = [build("mine", UiOrigin::Staged, 9, true), build("old", UiOrigin::Shipped, 1, false), build("new", UiOrigin::Shipped, 5, false)];
        assert_eq!(relaunch_target(&custom).as_deref(), Some("new"));
        assert_eq!(relaunch_target(&custom[..1]).as_deref(), Some("mine"), "no default to go to: restart the custom one");
    }

    #[test]
    fn every_action_has_a_label_except_none() {
        for a in [BannerAction::RestartDaemon, BannerAction::RelaunchUi, BannerAction::OpenUpdates] {
            let (label, description) = action_label(a).unwrap();
            assert!(!label.is_empty() && !description.is_empty());
            assert!(working_label(a).ends_with('…'));
        }
        assert!(action_label(BannerAction::None).is_none());
    }
}
