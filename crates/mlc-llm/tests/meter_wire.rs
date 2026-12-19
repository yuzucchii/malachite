//! `ChatEvent::Meter` and `AgentEvent::Meter` (docs/specs/usage.md §3): the meter's own `kind` tag sits beside the
//! event's `type` tag, and every meter kind survives the trip.

use mlc_llm::{AgentEvent, ChatEvent};
use mlc_protocol::usage::{pct_from_percent, CostSource, LimitStatus, UsageMeter, UsageWindow};
use serde_json::json;

fn meters() -> Vec<UsageMeter> {
    let mut five = UsageWindow::new("primary", LimitStatus::Rejected);
    five.used_pct = pct_from_percent(100.0);
    five.resets_at_ms = Some(1_766_160_000_000);
    five.window_minutes = Some(300);
    five.binding = true;
    vec![
        UsageMeter::Windows { windows: vec![five, UsageWindow::new("secondary", LimitStatus::Allowed)] },
        UsageMeter::Metered {
            input_tokens: 10,
            output_tokens: 20,
            cached_tokens: 0,
            spent_micro_usd: Some(1_500),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: None,
            credit_limit_micro_usd: None,
        },
        UsageMeter::Unknown { turns_5h: 2, note: None },
    ]
}

#[test]
fn meters_ride_in_chat_and_agent_events() {
    for meter in meters() {
        let ev = ChatEvent::Meter(meter.clone());
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "meter", "{v}");
        assert!(v["kind"].is_string(), "{v}");
        assert_eq!(serde_json::from_value::<ChatEvent>(v).unwrap(), ev);

        let ev = AgentEvent::Meter(meter);
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["type"], "meter", "{v}");
        assert_eq!(serde_json::from_value::<AgentEvent>(v).unwrap(), ev);
    }
    // Hand-written JSON with an unknown status reads leniently.
    let ev: AgentEvent = serde_json::from_value(json!({"type": "meter", "kind": "windows", "windows": [{"id": "five_hour", "label": "5-hour", "status": "allowed_warning"}]})).unwrap();
    let AgentEvent::Meter(m) = ev else { panic!("{ev:?}") };
    assert_eq!(m.windows()[0].status, LimitStatus::Unknown);
}
