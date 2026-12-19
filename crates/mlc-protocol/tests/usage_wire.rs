//! Usage on the wire (docs/specs/usage.md §3): every meter kind round-trips, older JSON still decodes, newer values
//! read leniently, zero values stay out of `AgentMeta`, and the capability is offered and named.

use mlc_protocol::build::caps;
use mlc_protocol::usage::{self, format_usd, parse_usd, pct_from_fraction, pct_from_percent, settings};
use mlc_protocol::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) -> serde_json::Value {
    let text = serde_json::to_string(v).unwrap();
    let back: T = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, v, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn windows_meter() -> UsageMeter {
    UsageMeter::Windows {
        windows: vec![
            UsageWindow {
                id: "five_hour".into(),
                label: "5-hour".into(),
                used_pct: pct_from_fraction(0.42),
                status: LimitStatus::Allowed,
                resets_at_ms: Some(1_766_160_000_000),
                window_minutes: Some(300),
                binding: true,
            },
            UsageWindow {
                id: "seven_day".into(),
                label: "weekly".into(),
                used_pct: None,
                status: LimitStatus::Warning,
                resets_at_ms: None,
                window_minutes: None,
                binding: false,
            },
        ],
    }
}

fn metered_meter() -> UsageMeter {
    UsageMeter::Metered {
        input_tokens: 12_000,
        output_tokens: 800,
        cached_tokens: 4_000,
        spent_micro_usd: Some(1_240_000),
        cost_source: CostSource::Provider,
        credits_left_micro_usd: Some(3_760_000),
        credit_limit_micro_usd: Some(5_000_000),
    }
}

fn unknown_meter() -> UsageMeter { UsageMeter::Unknown { turns_5h: 7, note: Some("no meter from this provider".into()) } }

fn hold() -> UsageHold {
    UsageHold {
        provider: ProviderId::ClaudeCode,
        account: usage::SUBSCRIPTION.into(),
        reason: HoldReason::LimitReached,
        window: Some("5-hour".into()),
        since_ms: 1_000,
        until_ms: Some(2_000),
        queued: vec![MessageId::new(), MessageId::new()],
        rehold_count: 1,
        note: None,
    }
}

#[test]
fn every_meter_kind_round_trips_alone_in_a_report_and_in_an_event() {
    for (meter, kind) in [(metered_meter(), "metered"), (windows_meter(), "windows"), (unknown_meter(), "unknown")] {
        let v = round_trip(&meter);
        assert_eq!(v["kind"], kind);
        let report = UsageReport { provider: ProviderId::OpenRouter, account: "main".into(), meter: meter.clone(), source: MeterSource::Stream, observed_ms: 5 };
        round_trip(&report);
        let frame = ServerFrame::Event { event: Event::UsageChanged(report.clone()) };
        let v = round_trip(&frame);
        assert_eq!(v["event"]["event"], "usage_changed");
        assert_eq!(v["event"]["data"]["meter"]["kind"], kind);
    }
    // Minimal JSON: optional fields may be missing.
    let m: UsageMeter = serde_json::from_value(json!({"kind": "metered", "input_tokens": 1, "output_tokens": 2, "cached_tokens": 0, "cost_source": "estimate"})).unwrap();
    assert!(matches!(m, UsageMeter::Metered { spent_micro_usd: None, cost_source: CostSource::Estimate, .. }));
    let m: UsageMeter = serde_json::from_value(json!({"kind": "windows", "windows": [{"id": "primary", "label": "5-hour", "status": "allowed"}]})).unwrap();
    assert_eq!(m.windows()[0].used_pct, None);
    assert!(!m.windows()[0].binding);
    let m: UsageMeter = serde_json::from_value(json!({"kind": "unknown", "turns_5h": 3})).unwrap();
    assert_eq!(m, UsageMeter::Unknown { turns_5h: 3, note: None });
}

#[test]
fn newer_words_read_leniently() {
    let w: UsageWindow = serde_json::from_value(json!({"id": "five_hour", "label": "5-hour", "status": "allowed_warning_v2"})).unwrap();
    assert_eq!(w.status, LimitStatus::Unknown);
    let w: UsageWindow = serde_json::from_value(json!({"id": "five_hour", "label": "5-hour"})).unwrap();
    assert_eq!(w.status, LimitStatus::Unknown, "a missing status is unknown");
    assert_eq!(serde_json::from_value::<LimitStatus>(json!("rejected")).unwrap(), LimitStatus::Rejected);
    assert_eq!(serde_json::from_value::<HoldReason>(json!("owner_vacation")).unwrap(), HoldReason::Other);
    assert_eq!(serde_json::from_value::<CostSource>(json!("invoice")).unwrap(), CostSource::None);
}

#[test]
fn agent_meta_without_usage_decodes_and_zero_usage_is_left_out() {
    // JSON an older daemon stored or sent.
    let old = json!({"parent": null, "depth": 0, "fired": null, "stats": {"turns": 2, "failed_turns": 0, "tool_calls": 1, "tool_errors": 0, "loops": 0, "compactions": 0, "avg_turn_ms": 10, "saved_tokens": 0}});
    let meta: AgentMeta = serde_json::from_value(old).unwrap();
    assert_eq!(meta.hold, None);
    assert!(meta.spend.is_zero());
    assert_eq!(meta.stats.turns, 2);

    let v = serde_json::to_value(AgentMeta::default()).unwrap();
    assert!(v.get("hold").is_none() && v.get("spend").is_none(), "{v}");

    let meta = AgentMeta { hold: Some(hold()), spend: AgentSpend { micro_usd: 1_240_000, estimated: true, turns: 4 }, ..Default::default() };
    let v = round_trip(&meta);
    assert_eq!(v["hold"]["reason"], "limit_reached");
    assert_eq!(v["spend"]["micro_usd"], 1_240_000);
    // Turns alone are worth keeping.
    let v = serde_json::to_value(AgentMeta { spend: AgentSpend { turns: 1, ..Default::default() }, ..Default::default() }).unwrap();
    assert_eq!(v["spend"]["turns"], 1);
    assert_eq!(AgentSpend { micro_usd: 1_240_000, estimated: true, turns: 4 }.label(), "$1.24 (est.)");

    // A hold from an older peer: the optional parts may be missing.
    let h: UsageHold = serde_json::from_value(json!({"provider": {"type": "claude_code"}, "account": "subscription", "reason": "spend_cap", "since_ms": 7})).unwrap();
    assert_eq!(h, UsageHold::new(ProviderId::ClaudeCode, "subscription", HoldReason::SpendCap, 7));
}

#[test]
fn the_usage_requests_and_answers_round_trip_with_their_defaults() {
    let a = AgentId::new();
    let requests = [
        (Request::UsageStatus { agent: None }, "usage_status"),
        (Request::UsageStatus { agent: Some(a) }, "usage_status"),
        (Request::RefreshUsage { provider: Some(ProviderId::OpenRouter) }, "refresh_usage"),
        (Request::ResumeHold { agent: Some(a), provider: None }, "resume_hold"),
        (Request::CancelHold { agent: None, provider: Some(ProviderId::ClaudeCode) }, "cancel_hold"),
        (Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(5_000_000) }, "set_spend_cap"),
        (Request::SetSpendCap { scope: CapScope::Agent(a), micro_usd: None }, "set_spend_cap"),
        (Request::SetSpendCap { scope: CapScope::Swarm(a), micro_usd: Some(1) }, "set_spend_cap"),
        (Request::SetPauseOnWarning { on: true, at_pct: Some(90) }, "set_pause_on_warning"),
    ];
    for (req, op) in requests {
        let v = round_trip(&ClientFrame { id: 1, request: req });
        assert_eq!(v["request"]["op"], op);
    }
    // The optional fields may be left out.
    for (text, want) in [
        (json!({"op": "usage_status"}), Request::UsageStatus { agent: None }),
        (json!({"op": "refresh_usage"}), Request::RefreshUsage { provider: None }),
        (json!({"op": "resume_hold"}), Request::ResumeHold { agent: None, provider: None }),
        (json!({"op": "cancel_hold"}), Request::CancelHold { agent: None, provider: None }),
        (json!({"op": "set_spend_cap", "scope": "default"}), Request::SetSpendCap { scope: CapScope::Default, micro_usd: None }),
        (json!({"op": "set_pause_on_warning", "on": false}), Request::SetPauseOnWarning { on: false, at_pct: None }),
    ] {
        assert_eq!(serde_json::from_value::<Request>(text).unwrap(), want);
    }
    assert_eq!(serde_json::to_value(CapScope::Agent(a)).unwrap(), json!({"agent": a.to_string()}));

    let mut caps = SpendCaps { default_micro_usd: Some(5_000_000), ..Default::default() };
    caps.set(&CapScope::Agent(a), Some(2_000_000));
    caps.set(&CapScope::Swarm(a), Some(20_000_000));
    let status = UsageStatus {
        providers: vec![
            UsageReport { provider: ProviderId::ClaudeCode, account: usage::SUBSCRIPTION.into(), meter: windows_meter(), source: MeterSource::Stream, observed_ms: 1 },
            UsageReport { provider: ProviderId::OpenRouter, account: "main".into(), meter: metered_meter(), source: MeterSource::Endpoint, observed_ms: 2 },
            UsageReport { provider: ProviderId::Custom("mock".into()), account: usage::SUBSCRIPTION.into(), meter: unknown_meter(), source: MeterSource::Estimate, observed_ms: 3 },
        ],
        agents: vec![AgentUsage { agent: a, spend: AgentSpend { micro_usd: 5_030_000, estimated: false, turns: 9 }, hold: Some(hold()), cap_micro_usd: caps.agent_cap(&a) }],
        caps,
        pause_on_warning: true,
        pause_at_pct: Some(90),
    };
    let v = round_trip(&ServerFrame::Response { id: 3, result: Ok(Response::Usage(status)) });
    assert_eq!(v["result"]["Ok"]["type"], "usage");
    assert_eq!(v["result"]["Ok"]["data"]["caps"]["agents"][a.to_string()], 2_000_000);
    // An empty status from a terse peer.
    let empty: UsageStatus = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty, UsageStatus::default());
}

#[test]
fn usage_changed_is_global() {
    let report = UsageReport { provider: ProviderId::OpenAi, account: usage::SUBSCRIPTION.into(), meter: windows_meter(), source: MeterSource::Headers, observed_ms: 9 };
    assert_eq!(Event::UsageChanged(report).category(), None);
}

#[test]
fn the_usage_capability_is_offered_wanted_and_named() {
    assert_eq!(caps::USAGE_V1, "usage.v1");
    assert!(caps::DAEMON.contains(&caps::USAGE_V1));
    assert!(caps::UI_WANTS.contains(&caps::USAGE_V1));
    assert!(caps::CLI_WANTS.contains(&caps::USAGE_V1));
    assert_eq!(caps::describe(caps::USAGE_V1), Some("usage limits, spend and caps"));
    assert_eq!(build::API_LEVEL, 1, "additive: the epoch does not move");
    // A daemon from before usage: the CLI names what is missing.
    let old = BuildInfo { caps: caps::DAEMON.iter().filter(|c| **c != caps::USAGE_V1).map(|c| c.to_string()).collect(), ..build::current("mlcd") };
    let text = build::compat(&build::current("mlc"), &old).summary("mlcd").unwrap();
    assert!(text.contains("usage limits, spend and caps [usage.v1]"), "{text}");
}

#[test]
fn dollars_format_and_parse_at_the_edges() {
    assert_eq!(format_usd(0), "$0.00");
    assert_eq!(format_usd(1), "$0.000001");
    assert_eq!(format_usd(3_000), "$0.003");
    assert_eq!(format_usd(5_000_000), "$5.00");
    assert_eq!(format_usd(1_240_000), "$1.24");
    assert_eq!(parse_usd("$0"), Some(0));
    assert_eq!(parse_usd("$0.000001"), Some(1));
    assert_eq!(parse_usd("$5"), Some(5_000_000));
    assert_eq!(parse_usd("5.00"), Some(5_000_000));
    assert_eq!(parse_usd("0.5"), Some(500_000));
    for garbage in ["", "five", "$-1", "5..0", "1.2.3", "$5x", "0x10", "∞"] {
        assert_eq!(parse_usd(garbage), None, "{garbage:?}");
    }
    assert_eq!(pct_from_fraction(0.03), Some(3.0));
    assert_eq!(pct_from_percent(250.0), Some(100.0));
    assert_eq!(settings::CAPS, "usage.caps");
    assert_eq!(settings::PAUSE_ON_WARNING, "usage.pause_on_warning");
    assert_eq!(settings::PAUSE_AT_PCT, "usage.pause_at_pct");
    assert_eq!(settings::hold(&ProviderId::OpenAi, "subscription"), "usage.hold.openai.subscription");
}
