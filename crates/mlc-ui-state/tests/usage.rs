//! Usage in the store (docs/specs/usage.md §3, §5): the reducer, holds and spend read from the agents, the words of
//! the status bar, hold bar and header, the actions and the requests they send, an older mlcd that is never asked,
//! and the mock driving it all (gpui TestAppContext; mock turns run on real threads).

use futures::FutureExt;
use futures::channel::oneshot;
use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::usage::*;
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Wed Dec 16 2026, 12:00 UTC.
const NOW: u64 = 1_797_422_400_000;
const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;
const DAY: u64 = 24 * HOUR;
const UTC: Zone = Zone::Fixed(0);

/// Tests never touch the real data dir.
fn test_home() {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    let dir = HOME.get_or_init(|| tempfile::tempdir().expect("temp dir"));
    // SAFETY: every test of this binary sets the same value before it starts anything.
    unsafe { std::env::set_var("MLC_HOME", dir.path()) };
}

fn opts() -> MockOptions { MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 } }

fn demo_mock() -> MockSource {
    test_home();
    MockSource::with_options(opts())
}

fn mlcd(usage: bool) -> BuildInfo {
    let mut build = build::current("mlcd");
    if !usage {
        build.caps.retain(|c| c != build::caps::USAGE_V1);
    }
    build
}

// ───────────────────────────── the plain state ─────────────────────────────

/// The demo's agents in a bare state, connected to an mlcd with (or without) `usage.v1`, times in UTC.
fn state(usage: bool) -> StoreState {
    let agents = match demo_mock().handle(Request::ListAgents { category: None }) {
        Ok(Response::Agents(a)) => a,
        other => panic!("{other:?}"),
    };
    let mut s = StoreState::new();
    s.daemon_build = Some(mlcd(usage));
    s.usage.zone = UTC;
    for a in agents {
        s.apply(&Event::AgentUpserted(a));
    }
    s
}

fn win(id: &str, minutes: u32, pct: Option<f32>, status: LimitStatus, resets: Option<u64>, binding: bool) -> UsageWindow {
    UsageWindow { id: id.into(), label: window_label(id, Some(minutes)), used_pct: pct, status, resets_at_ms: resets, window_minutes: Some(minutes), binding }
}

fn report(provider: ProviderId, account: &str, meter: UsageMeter, observed_ms: u64) -> UsageReport {
    UsageReport { provider, account: account.into(), meter, source: MeterSource::Stream, observed_ms }
}

fn claude(windows: Vec<UsageWindow>, observed_ms: u64) -> UsageReport {
    report(ProviderId::ClaudeCode, SUBSCRIPTION, UsageMeter::Windows { windows }, observed_ms)
}

fn metered(spent: Option<u64>, credits: Option<(u64, Option<u64>)>) -> UsageMeter {
    UsageMeter::Metered {
        input_tokens: 1_284_000,
        output_tokens: 96_400,
        cached_tokens: 0,
        spent_micro_usd: spent,
        cost_source: CostSource::Estimate,
        credits_left_micro_usd: credits.map(|c| c.0),
        credit_limit_micro_usd: credits.and_then(|c| c.1),
    }
}

fn id_of(s: &StoreState, name: &str) -> AgentId { s.agents.values().find(|a| a.spec.name == name).map(|a| a.id).unwrap_or_else(|| panic!("agent {name}")) }

fn set_hold(s: &mut StoreState, agent: AgentId, hold: Option<UsageHold>) {
    let mut a = s.agents[&agent].clone();
    a.meta.hold = hold;
    s.apply(&Event::AgentUpserted(a));
}

fn limit_hold(until: Option<u64>, queued: usize) -> UsageHold {
    let mut h = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, NOW - 20 * MIN);
    h.window = Some("5-hour".into());
    h.until_ms = until;
    for _ in 0..queued {
        h.queue(MessageId::new());
    }
    h
}

fn xai() -> String { payer_name(&ProviderId::Xai) }

#[test]
fn a_report_replaces_its_account_and_an_older_one_is_ignored() {
    let mut s = state(true);
    assert!(s.can_usage() && !s.usage_known());
    let five = |pct| vec![win("five_hour", 300, Some(pct), LimitStatus::Allowed, Some(NOW + HOUR), true)];

    let rev = s.revision;
    s.apply(&Event::UsageChanged(claude(five(42.0), NOW)));
    assert!(s.revision > rev && s.usage.revision == s.revision && s.usage_known());
    let rev = s.revision;
    s.apply(&Event::UsageChanged(claude(five(42.0), NOW)));
    assert_eq!(s.revision, rev, "the same report is not news");
    s.apply(&Event::UsageChanged(claude(five(50.0), NOW - 1)));
    assert_eq!(s.revision, rev, "an older report is ignored");
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).and_then(|w| w.used_pct), Some(42.0));
    s.apply(&Event::UsageChanged(claude(five(50.0), NOW + 1)));
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).and_then(|w| w.used_pct), Some(50.0));

    // Another account of the same provider is kept beside it; the subscription is the one shown.
    s.apply(&Event::UsageChanged(report(ProviderId::ClaudeCode, "work", metered(Some(10), None), NOW + 5)));
    assert_eq!(s.usage.status.providers.len(), 2);
    assert_eq!(s.report_for(&ProviderId::ClaudeCode).map(|r| r.account.as_str()), Some(SUBSCRIPTION));
    assert_eq!(s.usage_report(&ProviderId::ClaudeCode, "work").map(|r| r.observed_ms), Some(NOW + 5));
    // Without a subscription, the account seen last.
    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "default", metered(None, None), NOW)));
    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "ci", metered(None, None), NOW + 9)));
    assert_eq!(s.report_for(&ProviderId::Xai).map(|r| r.account.as_str()), Some("ci"));
}

#[test]
fn the_binding_window_is_the_marked_one_else_the_worst_and_a_passed_reset_comes_last() {
    let mut s = state(true);
    let five = win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW + HOUR), false);
    let week = win("seven_day", 10_080, Some(90.0), LimitStatus::Warning, Some(NOW + 2 * DAY), false);
    s.apply(&Event::UsageChanged(claude(vec![five.clone(), week.clone()], NOW)));
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).map(|w| w.label.as_str()), Some("weekly"), "the worst");
    let marked = UsageWindow { binding: true, ..five.clone() };
    s.apply(&Event::UsageChanged(claude(vec![marked, week.clone()], NOW + 1)));
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).map(|w| w.label.as_str()), Some("5-hour"), "the provider's pick");
    // The weekly window reset: nothing is known about it until the next turn, so the 5-hour one is shown.
    let passed = UsageWindow { resets_at_ms: Some(NOW - MIN), binding: true, ..week };
    s.apply(&Event::UsageChanged(claude(vec![five, passed.clone()], NOW + 2)));
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).map(|w| w.label.as_str()), Some("5-hour"));
    s.apply(&Event::UsageChanged(claude(vec![passed], NOW + 3)));
    assert_eq!(s.binding_window(&ProviderId::ClaudeCode, NOW).map(|w| w.label.as_str()), Some("weekly"), "better than nothing");
    assert!(s.binding_window(&ProviderId::OpenAi, NOW).is_none());
}

#[test]
fn the_status_bar_names_the_binding_window_its_use_and_its_reset() {
    let mut s = state(true);
    let friday = NOW + 2 * DAY + 2 * HOUR;
    s.apply(&Event::UsageChanged(claude(vec![win("seven_day", 10_080, Some(90.0), LimitStatus::Warning, Some(friday), true)], NOW)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude · weekly 90% · resets Fri 2:00 pm"));

    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW + 72 * MIN), true)], NOW + 1)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude · 5-hour 42% · resets 1:12 pm"));
    // The active chat's agent on that provider reads the same.
    let quill = id_of(&s, "Quill");
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, Some(quill), NOW).as_deref(), Some("Claude · 5-hour 42% · resets 1:12 pm"));

    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, None, LimitStatus::Allowed, Some(NOW + 72 * MIN), true)], NOW + 2)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude · 5-hour ok · resets 1:12 pm"), "no number given");
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(99.6), LimitStatus::Warning, None, true)], NOW + 3)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude · 5-hour 99%"), "100% only at the limit");
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW - HOUR), true)], NOW + 4)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude · 5-hour reset at 11:00 am"));

    let chatgpt = report(
        ProviderId::OpenAi,
        SUBSCRIPTION,
        UsageMeter::Windows { windows: vec![win("secondary", 10_080, Some(90.0), LimitStatus::Warning, Some(friday), false)] },
        NOW,
    );
    s.apply(&Event::UsageChanged(chatgpt));
    assert_eq!(s.meter_text(&ProviderId::OpenAi, None, NOW).as_deref(), Some("ChatGPT · weekly 90% · resets Fri 2:00 pm"));
    // Another provider's agent does not pick this provider's numbers.
    assert_eq!(s.meter_text(&ProviderId::OpenAi, Some(quill), NOW).as_deref(), Some("ChatGPT · weekly 90% · resets Fri 2:00 pm"));
}

#[test]
fn a_limit_reached_says_when_it_resets_or_when_its_agents_resume() {
    let mut s = state(true);
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(100.0), LimitStatus::Rejected, Some(NOW + 2 * HOUR), true)], NOW)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude: limit reached · resets 2:00 pm"));
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, None, LimitStatus::Rejected, None, true)], NOW + 1)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude: limit reached"));

    let quill = id_of(&s, "Quill");
    set_hold(&mut s, quill, Some(limit_hold(Some(NOW + 2 * HOUR), 0)));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, NOW).as_deref(), Some("Claude: limit reached · resumes 2:00 pm"));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, Some(quill), NOW).as_deref(), Some("Claude: limit reached · resumes 2:00 pm"));
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, Some(quill), NOW + 3 * HOUR).as_deref(), Some("Claude: limit reached · resuming now"));
}

#[test]
fn dollars_credits_and_the_estimate() {
    let mut s = state(true);
    let bolt = id_of(&s, "Bolt");
    let quill = id_of(&s, "Quill");
    let iris = id_of(&s, "Iris");
    assert_eq!(s.spend_of(bolt), AgentSpend { micro_usd: 4_620_000, estimated: true, turns: 37 }, "the mock's seed");
    assert_eq!(s.spend_text(bolt).as_deref(), Some("$4.62 (est.)"));
    s.usage.status.caps.set(&CapScope::Agent(bolt), Some(5_000_000));
    assert_eq!(s.cap_of(bolt), Some(5_000_000));
    assert_eq!(s.spend_text(bolt).as_deref(), Some("$4.62 of $5.00 (est.)"));
    assert_eq!(s.meter_text(&ProviderId::Xai, Some(bolt), NOW), Some(format!("{} · $4.62 of $5.00 (est.)", xai())));
    assert_eq!(s.spend_text(quill), None, "a subscription that spent nothing has no dollars");

    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "default", metered(Some(4_620_000), Some((3_760_000, Some(10_000_000)))), NOW)));
    assert_eq!(s.meter_text(&ProviderId::Xai, None, NOW), Some(format!("{} · $3.76 of $10.00 credits left", xai())));
    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "default", metered(Some(4_620_000), None), NOW + 1)));
    assert_eq!(s.meter_text(&ProviderId::Xai, None, NOW), Some(format!("{} · $4.62 spent (est.)", xai())), "what its agents spent");

    let mock = ProviderId::Custom("mock".into());
    assert_eq!(s.meter_text(&mock, Some(iris), NOW), None, "nothing known: the app shows tokens");
    s.apply(&Event::UsageChanged(report(mock.clone(), "default", UsageMeter::Unknown { turns_5h: 3, note: None }, NOW)));
    assert_eq!(s.meter_text(&mock, Some(iris), NOW).as_deref(), Some("mock · 3 turns in the last 5 h (estimate)"));
    s.apply(&Event::UsageChanged(report(mock.clone(), "default", UsageMeter::Unknown { turns_5h: 1, note: None }, NOW + 1)));
    assert_eq!(s.meter_text(&mock, None, NOW).as_deref(), Some("mock · 1 turn in the last 5 h (estimate)"));
}

#[test]
fn the_hold_bar_counts_down_and_counts_what_waits() {
    let mut s = state(true);
    let quill = id_of(&s, "Quill");
    assert_eq!(s.hold_text(quill, NOW), None);
    set_hold(&mut s, quill, Some(limit_hold(Some(NOW + 72 * MIN), 2)));
    assert_eq!(
        s.hold_text(quill, NOW).as_deref(),
        Some("Waiting for Claude's 5-hour limit · resumes at 1:12 pm (in 1 h 12 m) · 2 messages queued")
    );
    assert_eq!(s.hold_status(quill, NOW).as_deref(), Some("waiting for Claude's 5-hour limit · resumes at 1:12 pm"));
    assert_eq!(s.hold_label(quill, NOW).as_deref(), Some("waiting until 1:12 pm"));
    assert_eq!(
        s.hold_text(quill, NOW + 72 * MIN).as_deref(),
        Some("Waiting for Claude's 5-hour limit · resuming now · 2 messages queued")
    );
    assert_eq!(s.hold_label(quill, NOW + 73 * MIN).as_deref(), Some("resuming"));

    let mut tired = limit_hold(Some(NOW + HOUR), 1);
    tired.rehold_count = MAX_AUTO_REHOLDS;
    set_hold(&mut s, quill, Some(tired));
    assert_eq!(
        s.hold_text(quill, NOW).as_deref(),
        Some("Waiting for Claude's 5-hour limit · still refused after 3 tries: Resume now to try again · 1 message queued")
    );
    assert_eq!(s.hold_label(quill, NOW).as_deref(), Some("waiting for you"));
    let mut unnamed = limit_hold(None, 0);
    unnamed.window = None;
    set_hold(&mut s, quill, Some(unnamed));
    assert_eq!(s.hold_text(quill, NOW).as_deref(), Some("Waiting for Claude's limit · no reset time given: Resume now to try again"));
    // The window comes from the meter when the hold names none.
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(100.0), LimitStatus::Rejected, None, true)], NOW)));
    assert_eq!(s.hold_status(quill, NOW).as_deref(), Some("waiting for Claude's 5-hour limit"));

    set_hold(&mut s, quill, None);
    assert_eq!((s.hold_text(quill, NOW), s.hold_status(quill, NOW), s.hold_label(quill, NOW)), (None, None, None));
    assert!(s.held_agents().is_empty());
}

#[test]
fn a_pause_on_warning_and_a_cap_have_their_own_words() {
    let mut s = state(true);
    let atlas = id_of(&s, "Atlas");
    let friday = NOW + 2 * DAY + 2 * HOUR;
    let windows = vec![win("secondary", 10_080, Some(90.0), LimitStatus::Warning, Some(friday), false)];
    s.apply(&Event::UsageChanged(report(ProviderId::OpenAi, SUBSCRIPTION, UsageMeter::Windows { windows }, NOW)));
    let mut pause = UsageHold::new(ProviderId::OpenAi, SUBSCRIPTION, HoldReason::PauseOnWarning, NOW);
    pause.window = Some("weekly".into());
    pause.until_ms = Some(friday);
    set_hold(&mut s, atlas, Some(pause));
    assert_eq!(s.hold_text(atlas, NOW).as_deref(), Some("Paused at 90% of ChatGPT's weekly limit · resumes Fri 2:00 pm (in 2 d 2 h)"));
    assert_eq!(s.hold_status(atlas, NOW).as_deref(), Some("paused near ChatGPT's weekly limit · resumes Fri 2:00 pm"));
    assert_eq!(s.hold_label(atlas, NOW).as_deref(), Some("paused until Fri 2:00 pm"));
    assert_eq!(s.meter_text(&ProviderId::OpenAi, Some(atlas), NOW).as_deref(), Some("ChatGPT: paused near the limit · resumes Fri 2:00 pm"));

    let bolt = id_of(&s, "Bolt");
    let mut cap = UsageHold::new(ProviderId::Xai, "default", HoldReason::SpendCap, NOW);
    cap.note = Some(cap_notice(4_000_000, 4_620_000));
    cap.queue(MessageId::new());
    s.usage.status.caps.set(&CapScope::Agent(bolt), Some(4_000_000));
    set_hold(&mut s, bolt, Some(cap));
    assert_eq!(s.hold_text(bolt, NOW).as_deref(), Some("Stopped at its $4.00 cap ($4.62 spent) · 1 message queued"));
    assert_eq!(s.hold_status(bolt, NOW).as_deref(), Some("stopped at its $4.00 cap"));
    assert_eq!(s.hold_label(bolt, NOW).as_deref(), Some("stopped at its cap"));
    assert_eq!(s.meter_text(&ProviderId::Xai, Some(bolt), NOW), Some(format!("{}: stopped at its $4.00 cap", xai())));
    // Raised: Resume now continues it.
    s.usage.status.caps.set(&CapScope::Agent(bolt), Some(10_000_000));
    assert_eq!(
        s.hold_text(bolt, NOW).as_deref(),
        Some("Stopped at its dollar cap ($4.62 spent) · the cap is now $10.00: Resume now to continue · 1 message queued")
    );
    // Its swarm's cap, then raised.
    s.usage.status.caps.set(&CapScope::Agent(bolt), None);
    s.usage.status.caps.set(&CapScope::Swarm(bolt), Some(4_500_000));
    assert_eq!(s.swarm_root(bolt), bolt);
    assert_eq!(s.hold_text(bolt, NOW).as_deref(), Some("Stopped at its swarm's $4.50 cap ($4.62 spent) · 1 message queued"));
    s.usage.status.caps.set(&CapScope::Swarm(bolt), Some(8_000_000));
    assert!(s.hold_text(bolt, NOW).is_some_and(|t| t.contains("the cap is now $8.00: Resume now to continue")));
    s.usage.status.caps.set(&CapScope::Swarm(bolt), None);
    // No cap known (the status is not read yet): the daemon's note.
    s.usage.status.caps = SpendCaps::default();
    assert_eq!(s.hold_text(bolt, NOW).as_deref(), Some("Stopped at its $4.00 cap: $4.62 spent · 1 message queued"));
}

#[test]
fn held_agents_come_from_the_agents_longest_waiting_first() {
    let mut s = state(true);
    let (atlas, quill) = (id_of(&s, "Atlas"), id_of(&s, "Quill"));
    let meta = s.meta_revision;
    let mut later = limit_hold(Some(NOW + HOUR), 0);
    later.since_ms = NOW - MIN;
    set_hold(&mut s, quill, Some(later));
    assert!(s.meta_revision > meta, "the sidebar sees it");
    let mut earlier = UsageHold::new(ProviderId::OpenAi, SUBSCRIPTION, HoldReason::LimitReached, NOW - HOUR);
    earlier.until_ms = Some(NOW + HOUR);
    set_hold(&mut s, atlas, Some(earlier));
    assert_eq!(s.held_agents().iter().map(|a| a.id).collect::<Vec<_>>(), vec![atlas, quill]);
    assert!(s.is_held(quill) && s.hold_of(quill).is_some_and(|h| h.window.as_deref() == Some("5-hour")));
    set_hold(&mut s, atlas, None);
    assert_eq!(s.held_agents().iter().map(|a| a.id).collect::<Vec<_>>(), vec![quill]);
    assert!(!s.is_held(atlas));
}

#[test]
fn times_are_local_and_countdowns_round_up_to_the_minute() {
    assert_eq!(clock_text(NOW + 2 * HOUR, NOW, UTC), "2:00 pm");
    assert_eq!(clock_text(NOW - 12 * HOUR, NOW, UTC), "12:00 am");
    assert_eq!(clock_text(NOW, NOW, UTC), "12:00 pm");
    assert_eq!(clock_text(NOW + 2 * DAY + 2 * HOUR, NOW, UTC), "Fri 2:00 pm");
    assert_eq!(clock_text(NOW - DAY, NOW, UTC), "Tue 12:00 pm");
    assert_eq!(clock_text(NOW + 10 * DAY + 2 * HOUR, NOW, UTC), "Dec 26, 2:00 pm");
    assert_eq!(clock_text(NOW + 16 * DAY, NOW, UTC), "Jan 1, 12:00 pm");
    // East of UTC it is already Thursday 1:00 am.
    assert_eq!(clock_text(NOW + 4 * HOUR, NOW, Zone::Fixed(9 * 3600)), "Thu 1:00 am");
    assert_eq!(clock_text(NOW + 4 * HOUR, NOW, Zone::Fixed(-5 * 3600)), "11:00 am");

    assert_eq!(countdown_text(NOW + 72 * MIN, NOW), "in 1 h 12 m");
    assert_eq!(countdown_text(NOW + 45 * MIN, NOW), "in 45 m");
    assert_eq!(countdown_text(NOW + 44 * MIN + 1, NOW), "in 45 m");
    assert_eq!(countdown_text(NOW + 1, NOW), "in 1 m");
    assert_eq!(countdown_text(NOW + 2 * HOUR, NOW), "in 2 h");
    assert_eq!(countdown_text(NOW + 2 * DAY + 3 * HOUR, NOW), "in 2 d 3 h");
    assert_eq!(countdown_text(NOW + 2 * DAY, NOW), "in 2 d");
    assert_eq!(countdown_text(NOW, NOW), "now");
    assert_eq!(countdown_text(NOW - HOUR, NOW), "now");

    assert_eq!(payer_name(&ProviderId::ClaudeCode), "Claude");
    assert_eq!(payer_name(&ProviderId::OpenAi), "ChatGPT");
    assert_eq!(payer_name(&ProviderId::Custom("mock".into())), "mock");
    // The Mac's zone gives some offset within a day.
    assert!(Zone::Local.offset_secs(NOW).abs() <= 14 * 3600);
}

#[test]
fn the_next_change_is_the_next_countdown_minute_reset_or_midnight() {
    let mut s = state(true);
    assert_eq!(s.next_usage_change(NOW), None, "nothing counts down");
    s.apply(&Event::UsageChanged(claude(vec![win("seven_day", 10_080, Some(64.0), LimitStatus::Allowed, Some(NOW + 3 * DAY), true)], NOW)));
    assert_eq!(s.next_usage_change(NOW), Some(NOW + 12 * HOUR), "midnight turns \"Sat 12:00 pm\" into a nearer day");
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW + 5 * MIN), true)], NOW + 1)));
    assert_eq!(s.next_usage_change(NOW), Some(NOW + 5 * MIN), "the reset passes");
    let quill = id_of(&s, "Quill");
    set_hold(&mut s, quill, Some(limit_hold(Some(NOW + 72 * MIN + 30_000), 0)));
    assert_eq!(s.next_usage_change(NOW), Some(NOW + 30_000), "the countdown's next minute");
    assert_eq!(s.next_usage_change(NOW + 30_000), Some(NOW + 30_000 + MIN));
    assert_eq!(s.next_usage_change(NOW + 3 * HOUR), Some(NOW + 12 * HOUR), "\"reset at 1:12 pm\" becomes \"Wed 1:12 pm\" at midnight");
    set_hold(&mut s, quill, None);
    s.usage.status.providers.clear();
    assert_eq!(s.next_usage_change(NOW), None, "nothing shown");
}

#[test]
fn the_tooltip_lists_every_meter_of_a_provider() {
    let mut s = state(true);
    let windows = vec![
        win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW + 2 * HOUR), true),
        win("seven_day", 10_080, Some(90.0), LimitStatus::Warning, Some(NOW + 2 * DAY + 2 * HOUR), false),
        win("seven_day_opus", 10_080, None, LimitStatus::Rejected, None, false),
    ];
    s.apply(&Event::UsageChanged(claude(windows, NOW - 3 * MIN)));
    assert_eq!(
        s.meter_lines(&ProviderId::ClaudeCode, NOW),
        vec![
            "5-hour: 42% used · resets 2:00 pm",
            "weekly: 90% used, near the limit · resets Fri 2:00 pm",
            "weekly (Opus): limit reached",
            "Updated 11:57 am",
        ]
    );
    let mut meter = metered(Some(1_240_000), Some((3_760_000, None)));
    if let UsageMeter::Metered { cached_tokens, .. } = &mut meter {
        *cached_tokens = 640_000;
    }
    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "default", meter, NOW)));
    assert_eq!(
        s.meter_lines(&ProviderId::Xai, NOW),
        vec![
            "1,284,000 tokens in · 96,400 out · 640,000 cached",
            "$1.24 spent (estimate from list prices)",
            "$3.76 credits left",
            "Updated 12:00 pm",
        ]
    );
    s.apply(&Event::UsageChanged(report(ProviderId::Xai, "ci", UsageMeter::Unknown { turns_5h: 2, note: Some("No usage reported.".into()) }, NOW)));
    let lines = s.meter_lines(&ProviderId::Xai, NOW);
    assert!(lines.contains(&"ci: 2 turns in the last 5 h (estimate)".to_string()) && lines.contains(&"ci: No usage reported.".to_string()), "{lines:?}");
    assert!(lines[0].starts_with("default: "), "several accounts are named");
}

#[test]
fn without_usage_v1_nothing_but_tokens_is_said() {
    let mut s = state(false);
    assert!(!s.can_usage());
    s.apply(&Event::UsageChanged(claude(vec![win("five_hour", 300, Some(42.0), LimitStatus::Allowed, Some(NOW + HOUR), true)], NOW)));
    let quill = id_of(&s, "Quill");
    let bolt = id_of(&s, "Bolt");
    set_hold(&mut s, quill, Some(limit_hold(Some(NOW + HOUR), 1)));
    assert!(!s.usage_known(), "the app keeps its own plan display");
    assert_eq!(s.meter_text(&ProviderId::ClaudeCode, Some(quill), NOW), None);
    assert!(s.meter_lines(&ProviderId::ClaudeCode, NOW).is_empty());
    assert_eq!((s.hold_text(quill, NOW), s.hold_status(quill, NOW), s.hold_label(quill, NOW)), (None, None, None));
    assert_eq!(s.spend_text(bolt), None);
    assert_eq!(s.next_usage_change(NOW), None);
    // A daemon that sent no build at all is the same.
    s.daemon_build = None;
    assert!(!s.can_usage());
}

#[test]
fn an_agent_waits_only_for_a_limit_of_its_own_account() {
    let mut s = state(true);
    let bolt = id_of(&s, "Bolt");
    // A second xAI agent on the "work" key hits that key's limit; Bolt runs on "personal".
    let mut pinned = s.agents[&bolt].clone();
    pinned.spec.tuning.key = Some("personal".into());
    s.apply(&Event::AgentUpserted(pinned));
    let mut other = s.agents[&bolt].clone();
    other.id = AgentId::new();
    other.spec.name = "Bolt Work".into();
    other.spec.tuning.key = Some("work".into());
    s.apply(&Event::AgentUpserted(other.clone()));
    let mut h = UsageHold::new(ProviderId::Xai, "work", HoldReason::LimitReached, NOW - 20 * MIN);
    h.until_ms = Some(NOW + 2 * HOUR);
    set_hold(&mut s, other.id, Some(h));
    let reached = format!("{}: limit reached · resumes 2:00 pm", xai());
    assert_eq!(s.meter_text(&ProviderId::Xai, Some(other.id), NOW), Some(reached.clone()), "its own hold");
    assert_eq!(s.meter_text(&ProviderId::Xai, None, NOW), Some(reached.clone()), "the provider as a whole");
    assert_ne!(s.meter_text(&ProviderId::Xai, Some(bolt), NOW), Some(reached.clone()), "another key's limit does not stop Bolt");
    // An agent on the same key waits for it too.
    let mut same = s.agents[&bolt].clone();
    same.spec.tuning.key = Some("work".into());
    s.apply(&Event::AgentUpserted(same));
    assert_eq!(s.account_of(bolt).as_deref(), Some("work"));
    assert_eq!(s.meter_text(&ProviderId::Xai, Some(bolt), NOW), Some(reached));
    // A subscription is one account.
    let quill = id_of(&s, "Quill");
    assert_eq!(s.account_of(quill).as_deref(), Some(SUBSCRIPTION));
}

// ───────────────────────────── the store ─────────────────────────────

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..2000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn ask<T: 'static>(cx: &mut TestAppContext, store: &Entity<AppStore>, f: impl FnOnce(&mut AppStore, &mut gpui::Context<AppStore>) -> Task<T>) -> T {
    let t = store.update(cx, f);
    run(cx, t)
}

fn is_usage(r: &Request) -> bool {
    matches!(
        r,
        Request::UsageStatus { .. }
            | Request::RefreshUsage { .. }
            | Request::ResumeHold { .. }
            | Request::CancelHold { .. }
            | Request::SetSpendCap { .. }
            | Request::SetPauseOnWarning { .. }
    )
}

/// The mock as an mlcd with or without `usage.v1`, writing down the usage requests; `gate` holds the next usage
/// answer until it is released.
struct Daemon {
    mock: MockSource,
    build: BuildInfo,
    asked: Mutex<Vec<Request>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Daemon {
    fn new(mock: MockSource, usage: bool) -> Arc<Daemon> { Arc::new(Daemon { mock, build: mlcd(usage), asked: Mutex::new(Vec::new()), gate: Mutex::new(None) }) }

    fn asked(&self) -> Vec<Request> { self.asked.lock().clone() }
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let usage = is_usage(&request);
        if usage {
            self.asked.lock().push(request.clone());
        }
        let answer = self.mock.call(request);
        match self.gate.lock().take() {
            Some(gate) if usage => async move {
                let _ = gate.await;
                answer.await
            }
            .boxed(),
            Some(gate) => {
                *self.gate.lock() = Some(gate);
                answer
            }
            None => answer,
        }
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "daemon" }
    fn daemon_build(&self) -> Option<BuildInfo> { Some(self.build.clone()) }
}

fn connect(cx: &mut TestAppContext, src: Arc<dyn DataSource>) -> Entity<AppStore> {
    // Mock agents run on real threads and wake the store from there.
    cx.executor().allow_parking();
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.agents.len() >= 4 && s.agents.values().any(|a| a.spec.name == "Bolt"));
    store
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).cloned()).unwrap_or_else(|| panic!("agent {name}"))
}

/// The whole conversation of `room`, straight from the source.
fn history(src: &MockSource, room: Room) -> Vec<Message> {
    match src.handle(Request::History { room, before: None, limit: 100_000 }).unwrap() {
        Response::Messages(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

fn text_of(m: &Message) -> String {
    m.parts.iter().filter_map(|p| if let Part::Text { text } = p { Some(text.as_str()) } else { None }).collect()
}

fn send(src: &MockSource, room: Room, text: &str) {
    match src.handle(Request::SendMessage { room, text: text.into() }) {
        Ok(Response::Message(_)) => {}
        other => panic!("{other:?}"),
    }
}

#[gpui::test]
fn the_status_is_read_from_an_mlcd_with_usage_v1(cx: &mut TestAppContext) {
    let daemon = Daemon::new(demo_mock(), true);
    let store = connect(cx, daemon.clone());
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    assert_eq!(daemon.asked().last(), Some(&Request::UsageStatus { agent: None }));
    let bolt = agent(&store, cx, "Bolt");
    let now = now_ms();
    store.read_with(cx, |s, _| {
        assert!(s.usage.loaded && s.usage_known());
        assert_eq!(s.usage.status.caps.default_micro_usd, Some(25_000_000));
        assert!(!s.usage.status.pause_on_warning);
        let claude = s.meter_text(&ProviderId::ClaudeCode, None, now).unwrap();
        assert!(claude.starts_with("Claude · 5-hour 42% · resets "), "{claude}");
        let chatgpt = s.meter_text(&ProviderId::OpenAi, None, now).unwrap();
        assert!(chatgpt.starts_with("ChatGPT · weekly 90% · resets "), "{chatgpt}");
        assert_eq!(s.meter_text(&ProviderId::Xai, Some(bolt.id), now), Some(format!("{} · $4.62 of $5.00 (est.)", xai())));
        assert!(s.held_agents().is_empty(), "the demo's agents never wait");
        assert!(s.next_usage_change(now).is_some(), "its resets count down");
    });
}

#[gpui::test]
fn an_older_mlcd_is_never_asked_and_every_action_says_why(cx: &mut TestAppContext) {
    let daemon = Daemon::new(demo_mock(), false);
    let store = connect(cx, daemon.clone());
    let bolt = agent(&store, cx, "Bolt").id;
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()), "nothing to fetch is not a failure");
    let too_old = Err(mlc_client::USAGE_TOO_OLD.to_string());
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage(None, cx)), too_old);
    assert_eq!(ask(cx, &store, |s, cx| s.resume_hold(Some(bolt), None, cx)), too_old);
    assert_eq!(ask(cx, &store, |s, cx| s.cancel_hold(None, Some(ProviderId::ClaudeCode), cx)), too_old);
    assert_eq!(ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Default, Some(1_000_000), cx)), too_old);
    assert_eq!(ask(cx, &store, |s, cx| s.set_pause_on_warning(true, None, cx)), too_old);
    assert!(daemon.asked().is_empty(), "{:?}", daemon.asked());
    store.read_with(cx, |s, _| {
        assert!(!s.can_usage() && !s.usage_known() && !s.usage.loaded);
        assert_eq!(s.meter_text(&ProviderId::ClaudeCode, None, now_ms()), None);
        assert_eq!(s.last_error, None, "nothing was toasted");
    });
}

#[gpui::test]
fn actions_send_their_requests_and_keep_what_comes_back(cx: &mut TestAppContext) {
    let daemon = Daemon::new(demo_mock(), true);
    let store = connect(cx, daemon.clone());
    let (atlas, bolt) = (agent(&store, cx, "Atlas").id, agent(&store, cx, "Bolt").id);
    let before = daemon.asked().len();

    assert_eq!(ask(cx, &store, |s, cx| s.resume_hold(Some(atlas), None, cx)), Ok(()), "nothing to resume is fine");
    assert_eq!(ask(cx, &store, |s, cx| s.cancel_hold(None, Some(ProviderId::ClaudeCode), cx)), Ok(()));
    assert_eq!(ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Agent(bolt), Some(6_000_000), cx)), Ok(()));
    assert_eq!(ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Default, None, cx)), Ok(()));
    assert_eq!(ask(cx, &store, |s, cx| s.set_pause_on_warning(true, Some(90), cx)), Ok(()));
    assert_eq!(ask(cx, &store, |s, cx| s.set_pause_on_warning(true, Some(0), cx)), Err("Pick a percentage from 1 to 100.".into()));
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage(Some(ProviderId::Xai), cx)), Ok(()));
    assert_eq!(
        daemon.asked()[before..],
        [
            Request::ResumeHold { agent: Some(atlas), provider: None },
            Request::CancelHold { agent: None, provider: Some(ProviderId::ClaudeCode) },
            Request::SetSpendCap { scope: CapScope::Agent(bolt), micro_usd: Some(6_000_000) },
            Request::SetSpendCap { scope: CapScope::Default, micro_usd: None },
            Request::SetPauseOnWarning { on: true, at_pct: Some(90) },
            Request::RefreshUsage { provider: Some(ProviderId::Xai) },
        ]
    );
    store.read_with(cx, |s, _| {
        assert!(s.usage.loaded, "RefreshUsage answers with the status");
        assert_eq!(s.cap_of(bolt), Some(6_000_000));
        assert_eq!(s.cap_of(atlas), None, "the default cap is gone");
        assert!(s.usage.status.pause_on_warning && s.usage.status.pause_at_pct == Some(90));
        assert_eq!(s.last_error, None);
    });

    // A refused setting is only returned (the page shows it); a refused Resume is toasted too.
    let nobody = AgentId::new();
    let refused = ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Swarm(nobody), Some(1), cx)).unwrap_err();
    assert_eq!(refused, "agent not found", "without its code");
    assert_eq!(store.read_with(cx, |s, _| s.last_error.clone()), None);
    let refused = ask(cx, &store, |s, cx| s.resume_hold(Some(nobody), None, cx)).unwrap_err();
    assert_eq!(refused, "agent not found");
    assert_eq!(store.read_with(cx, |s, _| s.last_error.clone()).as_deref(), Some("agent not found"));
}

#[gpui::test]
fn an_answer_never_rolls_back_a_report_pushed_while_it_was_on_its_way(cx: &mut TestAppContext) {
    let mock = demo_mock();
    let daemon = Daemon::new(mock.clone(), true);
    let store = connect(cx, daemon.clone());
    let (open, gate) = oneshot::channel();
    *daemon.gate.lock() = Some(gate);
    let task = store.update(cx, |s, cx| s.refresh_usage_status(cx));
    cx.run_until_parked();
    // While the answer (42%) waits, the daemon pushes a newer meter.
    let pushed = claude(vec![win("five_hour", 300, Some(57.0), LimitStatus::Allowed, Some(now_ms() + HOUR), true)], now_ms() + 1_000);
    mock.emit(Event::UsageChanged(pushed.clone()));
    pump(cx, &store, |s| s.usage_report(&ProviderId::ClaudeCode, SUBSCRIPTION).is_some());
    open.send(()).unwrap();
    assert_eq!(run(cx, task), Ok(()));
    store.read_with(cx, |s, _| {
        assert!(s.usage.loaded);
        assert_eq!(s.usage_report(&ProviderId::ClaudeCode, SUBSCRIPTION), Some(&pushed));
        assert!(s.usage_report(&ProviderId::OpenAi, SUBSCRIPTION).is_some(), "the rest of the answer is kept");
    });
    // Asked again later, the daemon's own (older) numbers win again: nothing was pushed since.
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    let pct = store.read_with(cx, |s, _| s.binding_window(&ProviderId::ClaudeCode, now_ms()).and_then(|w| w.used_pct));
    assert_eq!(pct, Some(42.0));
}

#[gpui::test]
fn the_mock_stops_an_agent_at_its_cap_and_resume_continues_it(cx: &mut TestAppContext) {
    let src = demo_mock();
    let store = connect(cx, Arc::new(src.clone()));
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    let bolt = agent(&store, cx, "Bolt");
    assert_eq!(ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Agent(bolt.id), Some(4_000_000), cx)), Ok(()));

    let before = history(&src, bolt.room).len();
    send(&src, bolt.room, "one more test run");
    pump(cx, &store, |s| s.hold_of(bolt.id).is_some_and(|h| h.queued.len() == 1));
    let now = now_ms();
    store.read_with(cx, |s, _| {
        assert_eq!(s.hold_of(bolt.id).map(|h| h.reason), Some(HoldReason::SpendCap));
        assert_eq!(s.hold_text(bolt.id, now).as_deref(), Some("Stopped at its $4.00 cap ($4.62 spent) · 1 message queued"));
        assert_eq!(s.held_agents().len(), 1);
    });
    let msgs = history(&src, bolt.room);
    assert_eq!(msgs.len(), before + 2, "the message and one notice");
    assert_eq!(msgs[before + 1].author, Author::System);
    assert!(text_of(&msgs[before + 1]).starts_with("Stopped at its $4.00 cap: $4.62 spent. Raise the cap"), "{}", text_of(&msgs[before + 1]));
    // A second message waits too, without a second notice.
    send(&src, bolt.room, "and another");
    pump(cx, &store, |s| s.hold_of(bolt.id).is_some_and(|h| h.queued.len() == 2));
    assert_eq!(history(&src, bolt.room).len(), before + 3);

    assert_eq!(ask(cx, &store, |s, cx| s.set_spend_cap(CapScope::Agent(bolt.id), Some(10_000_000), cx)), Ok(()));
    let text = store.read_with(cx, |s, _| s.hold_text(bolt.id, now_ms())).unwrap();
    assert!(text.contains("the cap is now $10.00: Resume now to continue"), "{text}");
    assert_eq!(ask(cx, &store, |s, cx| s.resume_hold(Some(bolt.id), None, cx)), Ok(()));
    pump(cx, &store, |s| !s.is_held(bolt.id) && s.spend_of(bolt.id).turns == 39);
    store.read_with(cx, |s, _| {
        assert!(s.spend_of(bolt.id).micro_usd > 4_620_000, "the turns cost something");
        let meter = s.meter_text(&ProviderId::Xai, Some(bolt.id), now_ms()).unwrap();
        assert!(meter.ends_with(" of $10.00 (est.)"), "{meter}");
        let tokens = match s.usage_report(&ProviderId::Xai, "default").map(|r| &r.meter) {
            Some(UsageMeter::Metered { input_tokens, .. }) => *input_tokens,
            other => panic!("{other:?}"),
        };
        assert!(tokens > 1_284_000, "the provider's meter moved");
    });
}

#[gpui::test]
fn the_showcase_waits_for_claudes_limit_and_resume_starts_the_window_over(cx: &mut TestAppContext) {
    test_home();
    let src = MockSource::with_seed(opts(), MockSeed::Showcase);
    let store = connect(cx, Arc::new(src.clone()));
    pump(cx, &store, |s| s.held_agents().len() == 1);
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    let quill = agent(&store, cx, "Quill");
    let now = now_ms();
    store.read_with(cx, |s, _| {
        assert_eq!(s.held_agents()[0].id, quill.id);
        let bar = s.hold_text(quill.id, now).unwrap();
        // "resumes at 1:12 pm", or "resumes Tue 12:44 am" when that is after midnight.
        assert!(bar.starts_with("Waiting for Claude's 5-hour limit · resumes ") && bar.ends_with("(in 1 h 12 m)"), "{bar}");
        let meter = s.meter_text(&ProviderId::ClaudeCode, Some(quill.id), now).unwrap();
        assert!(meter.starts_with("Claude: limit reached · resumes "), "{meter}");
        let bolt = s.agents.values().find(|a| a.spec.name == "Bolt").unwrap().id;
        assert_eq!(s.spend_text(bolt).as_deref(), Some("$4.62 of $5.00 (est.)"), "an API agent near its cap");
    });

    send(&src, quill.room, "pick up the parser");
    pump(cx, &store, |s| s.hold_of(quill.id).is_some_and(|h| h.queued.len() == 1));
    let bar = store.read_with(cx, |s, _| s.hold_text(quill.id, now_ms())).unwrap();
    assert!(bar.ends_with(" · 1 message queued"), "{bar}");
    let notice = history(&src, quill.room).last().map(text_of).unwrap();
    // "Resumes at 1:12 pm.", or "Resumes Tue 12:44 am." when that is after midnight.
    assert!(notice.starts_with("Paused: Claude's 5-hour limit. Resumes "), "{notice}");

    let tokens = quill.input_tokens;
    assert_eq!(ask(cx, &store, |s, cx| s.resume_hold(Some(quill.id), None, cx)), Ok(()));
    pump(cx, &store, |s| !s.is_held(quill.id) && s.agents[&quill.id].input_tokens > tokens);
    pump(cx, &store, |s| s.meter_text(&ProviderId::ClaudeCode, Some(quill.id), now_ms()).is_some_and(|t| t.starts_with("Claude · 5-hour 3% · resets ")));

    // Cancel: what waits is dropped and the agent does not run.
    let mut hold = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::Other, now_ms());
    hold.note = Some("Waiting for the owner".into());
    src.set_hold(quill.id, Some(hold));
    pump(cx, &store, |s| s.is_held(quill.id));
    send(&src, quill.room, "not now");
    pump(cx, &store, |s| s.hold_of(quill.id).is_some_and(|h| h.queued.len() == 1));
    assert_eq!(store.read_with(cx, |s, _| s.hold_text(quill.id, now_ms())).as_deref(), Some("Waiting for the owner · 1 message queued"));
    let tokens = store.read_with(cx, |s, _| s.agents[&quill.id].input_tokens);
    assert_eq!(ask(cx, &store, |s, cx| s.cancel_hold(Some(quill.id), None, cx)), Ok(()));
    pump(cx, &store, |s| !s.is_held(quill.id));
    std::thread::sleep(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.agents[&quill.id].input_tokens), tokens, "the cancelled message did not run");
}

#[gpui::test]
fn pause_on_warning_holds_a_subscription_agent_near_its_limit(cx: &mut TestAppContext) {
    let src = demo_mock();
    let store = connect(cx, Arc::new(src.clone()));
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    let atlas = agent(&store, cx, "Atlas");
    assert_eq!(ask(cx, &store, |s, cx| s.set_pause_on_warning(true, None, cx)), Ok(()));
    send(&src, atlas.room, "keep going");
    pump(cx, &store, |s| s.is_held(atlas.id));
    store.read_with(cx, |s, _| {
        assert_eq!(s.hold_of(atlas.id).map(|h| h.reason), Some(HoldReason::PauseOnWarning));
        let bar = s.hold_text(atlas.id, now_ms()).unwrap();
        assert!(bar.starts_with("Paused at 90% of ChatGPT's weekly limit · resumes "), "{bar}");
    });
    // Resume lets it go on until the window resets.
    let tokens = atlas.input_tokens;
    assert_eq!(ask(cx, &store, |s, cx| s.resume_hold(Some(atlas.id), None, cx)), Ok(()));
    pump(cx, &store, |s| !s.is_held(atlas.id) && s.agents[&atlas.id].input_tokens > tokens);
    let tokens = store.read_with(cx, |s, _| s.agents[&atlas.id].input_tokens);
    send(&src, atlas.room, "and the next step");
    pump(cx, &store, |s| s.agents[&atlas.id].input_tokens > tokens);
    assert!(!store.read_with(cx, |s, _| s.is_held(atlas.id)));
}

#[gpui::test]
fn a_finished_turn_moves_its_providers_meter(cx: &mut TestAppContext) {
    let src = demo_mock();
    let store = connect(cx, Arc::new(src.clone()));
    assert_eq!(ask(cx, &store, |s, cx| s.refresh_usage_status(cx)), Ok(()));
    let iris = agent(&store, cx, "Iris");
    let mock = ProviderId::Custom("mock".into());
    assert_eq!(store.read_with(cx, |s, _| s.meter_text(&mock, Some(iris.id), now_ms())).as_deref(), Some("mock · 3 turns in the last 5 h (estimate)"));
    send(&src, iris.room, "hello");
    pump(cx, &store, |s| s.meter_text(&mock, Some(iris.id), now_ms()).as_deref() == Some("mock · 4 turns in the last 5 h (estimate)"));
    assert!(store.read_with(cx, |s, _| s.spend_of(iris.id).is_zero()), "the mock provider is free");
}

#[gpui::test]
fn a_lagged_event_reads_the_usage_again(cx: &mut TestAppContext) {
    let src = demo_mock();
    let daemon = Daemon::new(src.clone(), true);
    let store = connect(cx, daemon.clone());
    pump(cx, &store, |s| s.usage.loaded);
    let before = daemon.asked().iter().filter(|r| matches!(r, Request::UsageStatus { .. })).count();
    // Events were dropped (a `UsageChanged` among them, perhaps): the store asks again, like for everything else.
    src.emit(Event::Lagged { skipped: 12 });
    pump(cx, &store, |_| daemon.asked().iter().filter(|r| matches!(r, Request::UsageStatus { .. })).count() > before);
    // An older mlcd is still never asked.
    let old = Daemon::new(demo_mock(), false);
    let store = connect(cx, old.clone());
    old.mock.emit(Event::Lagged { skipped: 3 });
    cx.run_until_parked();
    assert!(old.asked().is_empty(), "{:?}", old.asked());
    assert!(store.read_with(cx, |s, _| !s.usage_known()));
}
