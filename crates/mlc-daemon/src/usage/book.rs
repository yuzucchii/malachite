//! The book: the latest meter of each provider account, and the turns of the last 5 hours (docs/specs/usage.md §3).
//!
//! * A key's [`UsageMeter::Metered`] adds up what this mlcd saw (tokens, dollars); credits come from OpenRouter's
//!   `/key` and replace the earlier figure.
//! * A subscription's [`UsageMeter::Windows`] keeps the newest figure of each window.
//! * Without either, [`UsageMeter::Unknown`] counts the turns of the last 5 hours.
//!
//! Each change answers the new report, which the caller publishes as `Event::UsageChanged`.

use super::{Inner, Key};
use mlc_protocol::usage::{self, CostSource, MeterSource, UsageMeter, UsageReport, UsageWindow};
use std::collections::VecDeque;

/// Turns remembered per account, at most.
const MAX_TURNS: usize = 10_000;

/// Tokens of one meter.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}

fn empty_metered() -> UsageMeter {
    UsageMeter::Metered {
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        spent_micro_usd: None,
        cost_source: CostSource::None,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    }
}

/// Provider-reported and estimated dollars together are an estimate.
fn merge_cost(old: CostSource, new: CostSource) -> CostSource {
    match (old, new) {
        (CostSource::None, n) => n,
        (o, CostSource::None) => o,
        (CostSource::Provider, CostSource::Provider) => CostSource::Provider,
        _ => CostSource::Estimate,
    }
}

/// The account's report, made a [`UsageMeter::Metered`] one (an account that had only an estimate of turns).
fn metered_entry(g: &mut Inner, key: Key, source: MeterSource, now: u64) -> &mut UsageReport {
    let (provider, account) = key.clone();
    let r = g.book.entry(key).or_insert_with(|| UsageReport { provider, account, meter: empty_metered(), source, observed_ms: now });
    if !matches!(r.meter, UsageMeter::Metered { .. }) {
        r.meter = empty_metered();
    }
    r
}

/// Add one meter's tokens and dollars to the account.
pub(super) fn add_metered(g: &mut Inner, key: Key, tokens: Tokens, spent: Option<u64>, cost: CostSource, source: MeterSource, now: u64) -> Option<UsageReport> {
    if tokens.input == 0 && tokens.output == 0 && tokens.cached == 0 && spent.is_none() {
        return None;
    }
    let r = metered_entry(g, key, source, now);
    if let UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, .. } = &mut r.meter {
        *input_tokens = input_tokens.saturating_add(tokens.input);
        *output_tokens = output_tokens.saturating_add(tokens.output);
        *cached_tokens = cached_tokens.saturating_add(tokens.cached);
        if let Some(s) = spent {
            *spent_micro_usd = Some(spent_micro_usd.unwrap_or(0).saturating_add(s));
            *cost_source = merge_cost(*cost_source, cost);
        }
    }
    r.source = source;
    r.observed_ms = now;
    Some(r.clone())
}

/// The key's credit (what is left, the limit). `None` when nothing changed.
pub(super) fn set_credits(g: &mut Inner, key: Key, left: Option<u64>, limit: Option<u64>, source: MeterSource, now: u64) -> Option<UsageReport> {
    let r = metered_entry(g, key, source, now);
    let mut changed = false;
    if let UsageMeter::Metered { credits_left_micro_usd, credit_limit_micro_usd, .. } = &mut r.meter {
        changed = (*credits_left_micro_usd, *credit_limit_micro_usd) != (left, limit);
        *credits_left_micro_usd = left;
        *credit_limit_micro_usd = limit;
    }
    r.observed_ms = now;
    if changed {
        r.source = source;
        Some(r.clone())
    } else {
        None
    }
}

/// A subscription's windows: each window's newest figure, the others kept, except when the provider was asked
/// ([`MeterSource::Endpoint`]): it then names every window there is. `None` when nothing changed.
pub(super) fn merge_windows(g: &mut Inner, key: Key, windows: Vec<UsageWindow>, source: MeterSource, now: u64) -> Option<UsageReport> {
    if windows.is_empty() {
        return None;
    }
    let (provider, account) = key.clone();
    let r = g.book.entry(key).or_insert_with(|| UsageReport {
        provider,
        account,
        meter: UsageMeter::Windows { windows: Vec::new() },
        source,
        observed_ms: now,
    });
    let mut merged: Vec<UsageWindow> = match &r.meter {
        UsageMeter::Windows { windows } if source != MeterSource::Endpoint => windows.clone(),
        _ => Vec::new(),
    };
    let binding = windows.iter().any(|w| w.binding);
    for w in &mut merged {
        if binding {
            w.binding = false;
        }
    }
    for w in windows {
        match merged.iter_mut().find(|m| m.id == w.id) {
            Some(m) => *m = w,
            None => merged.push(w),
        }
    }
    merged.sort_by_key(|w| (w.window_minutes.unwrap_or(u32::MAX), w.id.clone()));
    let meter = UsageMeter::Windows { windows: merged };
    r.observed_ms = now;
    if r.meter == meter && r.source == source {
        return None;
    }
    r.meter = meter;
    r.source = source;
    Some(r.clone())
}

/// A backend that knows nothing about the account (its note is kept). Never replaces a real meter.
pub(super) fn note_unknown(g: &mut Inner, key: Key, note: Option<String>, now: u64) -> Option<UsageReport> {
    let turns = turns_5h(g.turns.get(&key), now);
    let (provider, account) = key.clone();
    let r = g.book.entry(key).or_insert_with(|| UsageReport {
        provider,
        account,
        meter: UsageMeter::Unknown { turns_5h: turns, note: None },
        source: MeterSource::Estimate,
        observed_ms: now,
    });
    let UsageMeter::Unknown { note: old, turns_5h } = &mut r.meter else { return None };
    if *old == note && *turns_5h == turns {
        return None;
    }
    *old = note;
    *turns_5h = turns;
    r.observed_ms = now;
    Some(r.clone())
}

fn turns_5h(ring: Option<&VecDeque<u64>>, now: u64) -> u32 {
    let since = now.saturating_sub(usage::TURNS_WINDOW_MS);
    ring.map_or(0, |r| u32::try_from(r.iter().filter(|t| **t > since).count()).unwrap_or(u32::MAX))
}

/// A turn started at `at`. Answers the account's estimate when that is all the account has.
pub(super) fn count_turn(g: &mut Inner, key: Key, at: u64, now: u64) -> Option<UsageReport> {
    let since = now.saturating_sub(usage::TURNS_WINDOW_MS);
    let ring = g.turns.entry(key.clone()).or_default();
    ring.push_back(at);
    while ring.front().is_some_and(|t| *t <= since) || ring.len() > MAX_TURNS {
        ring.pop_front();
    }
    let turns = turns_5h(Some(ring), now);
    match g.book.get_mut(&key) {
        Some(r) => match &mut r.meter {
            UsageMeter::Unknown { turns_5h, .. } => {
                *turns_5h = turns;
                r.observed_ms = now;
                Some(r.clone())
            }
            _ => None,
        },
        None => Some(estimate(key, turns, at)),
    }
}

fn estimate(key: Key, turns: u32, observed_ms: u64) -> UsageReport {
    UsageReport { provider: key.0, account: key.1, meter: UsageMeter::Unknown { turns_5h: turns, note: None }, source: MeterSource::Estimate, observed_ms }
}

/// Every account's latest report (an account with only turns gets the estimate), in a stable order.
pub(super) fn reports(g: &Inner, now: u64) -> Vec<UsageReport> {
    let mut out: Vec<UsageReport> = g
        .book
        .iter()
        .map(|(key, r)| {
            let mut r = r.clone();
            if let UsageMeter::Unknown { turns_5h, .. } = &mut r.meter {
                *turns_5h = self::turns_5h(g.turns.get(key), now);
            }
            r
        })
        .collect();
    for (key, ring) in &g.turns {
        if g.book.contains_key(key) {
            continue;
        }
        let turns = turns_5h(Some(ring), now);
        if turns > 0 {
            out.push(estimate(key.clone(), turns, ring.back().copied().unwrap_or(now)));
        }
    }
    out.sort_by(|a, b| (a.provider.to_string(), &a.account).cmp(&(b.provider.to_string(), &b.account)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::ProviderId;
    use mlc_protocol::usage::{LimitStatus, SUBSCRIPTION};

    const NOW: u64 = 1_800_000_000_000;

    fn key(p: ProviderId, a: &str) -> Key { (p, a.to_string()) }

    #[test]
    fn a_keys_meters_add_up_and_mixed_dollars_are_an_estimate() {
        let mut g = Inner::default();
        let k = key(ProviderId::OpenRouter, "default");
        let r = add_metered(&mut g, k.clone(), Tokens { input: 100, output: 10, cached: 50 }, Some(400), CostSource::Provider, MeterSource::Stream, NOW).unwrap();
        assert!(matches!(r.meter, UsageMeter::Metered { input_tokens: 100, spent_micro_usd: Some(400), cost_source: CostSource::Provider, .. }));
        let r = add_metered(&mut g, k.clone(), Tokens { input: 20, output: 5, cached: 0 }, Some(100), CostSource::Estimate, MeterSource::Estimate, NOW + 1).unwrap();
        match r.meter {
            UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, .. } => {
                assert_eq!((input_tokens, output_tokens, cached_tokens, spent_micro_usd), (120, 15, 50, Some(500)));
                assert_eq!(cost_source, CostSource::Estimate);
            }
            other => panic!("{other:?}"),
        }
        // Tokens without a price add tokens only.
        let r = add_metered(&mut g, k.clone(), Tokens { input: 1, output: 1, cached: 0 }, None, CostSource::None, MeterSource::Estimate, NOW + 2).unwrap();
        assert!(matches!(r.meter, UsageMeter::Metered { input_tokens: 121, spent_micro_usd: Some(500), cost_source: CostSource::Estimate, .. }));
        assert!(add_metered(&mut g, k.clone(), Tokens::default(), None, CostSource::None, MeterSource::Stream, NOW).is_none());
        // Credits replace, and an unchanged credit is no news.
        assert!(set_credits(&mut g, k.clone(), Some(4_000_000), Some(10_000_000), MeterSource::Endpoint, NOW).is_some());
        assert!(set_credits(&mut g, k.clone(), Some(4_000_000), Some(10_000_000), MeterSource::Endpoint, NOW).is_none());
        let r = set_credits(&mut g, k, Some(3_000_000), Some(10_000_000), MeterSource::Endpoint, NOW).unwrap();
        assert!(matches!(r.meter, UsageMeter::Metered { credits_left_micro_usd: Some(3_000_000), input_tokens: 121, .. }));
    }

    #[test]
    fn a_subscriptions_windows_keep_the_newest_figure_of_each() {
        let mut g = Inner::default();
        let k = key(ProviderId::ClaudeCode, SUBSCRIPTION);
        let mut five = UsageWindow::new("five_hour", LimitStatus::Allowed);
        five.used_pct = Some(42.0);
        five.window_minutes = Some(300);
        five.binding = true;
        let mut week = UsageWindow::new("seven_day", LimitStatus::Allowed);
        week.window_minutes = Some(10_080);
        assert!(merge_windows(&mut g, k.clone(), vec![week.clone(), five.clone()], MeterSource::Stream, NOW).is_some());
        assert!(merge_windows(&mut g, k.clone(), vec![five.clone()], MeterSource::Stream, NOW + 1).is_none(), "the same figure is no news");
        week.used_pct = Some(91.0);
        week.status = LimitStatus::Warning;
        week.binding = true;
        let r = merge_windows(&mut g, k.clone(), vec![week.clone()], MeterSource::Stream, NOW + 2).unwrap();
        let w = r.meter.windows();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].id.as_str(), w[0].used_pct, w[0].binding), ("five_hour", Some(42.0), false));
        assert_eq!((w[1].id.as_str(), w[1].status, w[1].binding), ("seven_day", LimitStatus::Warning, true));
        // Asked, the provider names every window there is: the others are gone.
        let r = merge_windows(&mut g, k, vec![week], MeterSource::Endpoint, NOW + 3).unwrap();
        assert_eq!((r.meter.windows().len(), r.source), (1, MeterSource::Endpoint));
    }

    #[test]
    fn turns_of_the_last_five_hours_are_the_estimate_when_nothing_else_is_known() {
        let mut g = Inner::default();
        let k = key(ProviderId::Custom("mock".into()), "default");
        let old = NOW - usage::TURNS_WINDOW_MS - 1;
        assert!(count_turn(&mut g, k.clone(), old, old).is_some());
        let r = count_turn(&mut g, k.clone(), NOW - 1_000, NOW).unwrap();
        assert!(matches!(r.meter, UsageMeter::Unknown { turns_5h: 1, .. }), "the turn older than 5 hours is gone: {r:?}");
        count_turn(&mut g, k.clone(), NOW, NOW);
        let all = reports(&g, NOW);
        assert_eq!(all.len(), 1);
        assert!(matches!(all[0].meter, UsageMeter::Unknown { turns_5h: 2, .. }));
        assert_eq!(all[0].source, MeterSource::Estimate);
        // Hours later the estimate is empty and the account is not listed.
        assert!(reports(&g, NOW + usage::TURNS_WINDOW_MS + 1).is_empty());
        // A real meter wins over the estimate, and a note of a backend that knows nothing does not replace it.
        add_metered(&mut g, k.clone(), Tokens { input: 5, output: 5, cached: 0 }, None, CostSource::None, MeterSource::Stream, NOW);
        assert!(count_turn(&mut g, k.clone(), NOW, NOW).is_none());
        assert!(note_unknown(&mut g, k, Some("no data".into()), NOW).is_none());
    }
}
