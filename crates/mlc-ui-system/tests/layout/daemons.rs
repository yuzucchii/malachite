//! The Daemons widget at every size: cards stay ordered and inside the pane, and the status line
//! wraps (the Restart button keeps its size) instead of squeezing or pushing it out.

use super::support::{self, Findings, Rig, TOL};
use super::pump;
use gpui::{AppContext as _, TestAppContext};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_system::*;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;


/// One daemon whose name, description, status and limits are all long.
pub(crate) fn long_daemon() -> DaemonInfo {
    DaemonInfo {
        name: "a-daemon-with-a-rather-long-name-for-the-layout".into(),
        path: "/Users/someone/Library/Application Support/malachite/daemons/a-daemon-with-a-rather-long-name-for-the-layout.bash".into(),
        enabled: true,
        header: DaemonHeader {
            description: Some("Serves the documentation preview of every project and rebuilds it whenever a file changes".into()),
            mem_bytes: Some(2 * 1024 * 1024 * 1024),
            cpu_cores: Some(2.0),
            restart: RestartPolicy::OnFailure,
        },
        running: None,
        restarts: 128,
        last_exit: Some(ProcState::Exited { code: Some(137), signal: None }),
        stale: false,
        binary: None,
    }
}

fn check_daemons(rig: &mut Rig<'_>, case: &str, found: &mut Findings) {
    let Some(root) = rig.region("sz-daemons") else {
        found.push("missing", format!("{case}: the daemons widget did not render"));
        return;
    };
    let cards = rig.indexed("sz-daemon-card-", 16);
    found.check("rows", !cards.is_empty(), || format!("{case}: no daemon card was drawn"));
    found.stacked(case, &cards);
    found.disjoint(case, &cards);
    for card in &cards {
        let ix = card.name.trim_start_matches("sz-daemon-card-").to_string();
        let c = format!("{case} daemon {ix}");
        // Vertically the widget scrolls; horizontally nothing leaves the pane.
        found.check("inside", card.left() >= root.left() - TOL && card.right() <= root.right() + TOL, || {
            format!("{c}: {} sticks out of {}", card.describe(), root.describe())
        });
        let parts = rig.regions(&[
            &format!("sz-daemon-head-{ix}"),
            &format!("sz-daemon-desc-{ix}"),
            &format!("sz-daemon-status-{ix}"),
            &format!("sz-daemon-path-{ix}"),
        ]);
        found.stacked(&c, &parts);
        for part in &parts {
            found.inside(&c, part, card);
        }
        // The status line: its pieces never collide and never leave it (the Restart button wraps
        // below the text when the card is narrow instead of being squeezed or pushed out).
        let status = rig.region(&format!("sz-daemon-status-{ix}")).unwrap();
        let pieces =
            rig.regions(&[&format!("sz-daemon-state-{ix}"), &format!("sz-daemon-restarts-{ix}"), &format!("sz-daemon-limits-{ix}"), &format!("sz-daemon-restart-{ix}")]);
        found.disjoint(&format!("{c} status"), &pieces);
        for piece in &pieces {
            found.inside(&format!("{c} status"), piece, &status);
            found.inside(&format!("{c} status"), piece, card);
        }
        // The Restart button keeps its size: it is wide enough for its icon and its label.
        if let Some(button) = rig.region(&format!("sz-daemon-restart-{ix}")) {
            found.check("squeezed", button.width() >= 80., || format!("{c}: the Restart button is squeezed to {:.1} px", button.width()));
        }
    }
}

#[gpui::test]
fn daemons_stay_ordered_at_every_size(cx: &mut TestAppContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_system::register(cx);
        store
    });
    pump(cx, &store, |st| st.subzero.is_connected() && st.subzero.daemons.len() >= 2);
    src.emit(Event::Subzero(SzEvent::DaemonChanged(long_daemon())));
    pump(cx, &store, |st| st.subzero.daemons.len() >= 3);

    let mut found = Findings::default();
    for host in ["pane", "cached", "dock"] {
        let mut rig = match host {
            "pane" => support::mount_pane(cx, false, |window, cx| cx.new(|cx| DaemonsWidget::new(Value::Null, window, cx))).0,
            "cached" => support::mount_pane(cx, true, |window, cx| cx.new(|cx| DaemonsWidget::new(Value::Null, window, cx))).0,
            _ => support::mount_dock(cx, "daemons", Value::Null).0,
        };
        let sizes = support::sizes(&[1000., 700., 520., 440., 360., 300., 240., 180.], &[800., 420., 240.]);
        for (w, h) in sizes.iter().copied().chain(sizes.iter().rev().copied()) {
            rig.resize(w, h);
            check_daemons(&mut rig, &format!("{host} {w}x{h}"), &mut found);
        }
    }
    found.assert_clean("the Daemons widget");
}
