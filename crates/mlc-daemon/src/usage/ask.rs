//! Asking a subscription what is used (docs/specs/usage.md §4), for the providers that can be asked without spending any
//! of it ([`mlc_llm::Backend::usage`]). The answer comes before any agent worked, after a restart of mlcd, and when the
//! subscription is used somewhere else.

use super::{Key, SUBSCRIPTION, book_windows, check_pause, early, inner, is_subscription, now};
use crate::core::Core;
use mlc_llm::{Backend, LlmResult};
use mlc_protocol::usage::{MeterSource, UsageMeter};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;

/// By itself, a provider is asked this often.
const EVERY_MS: u64 = 10 * 60_000;
/// A provider that starts a program to answer may take this long.
const TIMEOUT: Duration = Duration::from_secs(30);

fn subscriptions(core: &Core, only: Option<&ProviderId>) -> Vec<(ProviderId, Backend)> {
    let backends = core.backends.read();
    backends.iter().filter(|(p, _)| is_subscription(p) && only.is_none_or(|o| o == *p)).map(|(p, b)| (p.clone(), b.clone())).collect()
}

/// Ask `only`, or every subscription, and book the answers. Answers what went wrong, per provider.
pub(super) async fn ask(core: &Arc<Core>, only: Option<&ProviderId>) -> Vec<(ProviderId, String)> {
    let asked = subscriptions(core, only).into_iter().map(|(provider, backend)| {
        let core = core.clone();
        async move {
            let turn = inner(&core).asking.entry(provider.clone()).or_default().clone();
            let _turn = turn.lock().await;
            inner(&core).asked.insert(provider.clone(), now(&core));
            let answer: LlmResult<Option<UsageMeter>> = match tokio::time::timeout(TIMEOUT, backend.usage()).await {
                Ok(a) => a,
                Err(_) => return Some((provider, "no answer in time".to_string())),
            };
            match answer {
                Ok(Some(UsageMeter::Windows { windows })) if !windows.is_empty() => {
                    let key: Key = (provider, SUBSCRIPTION.into());
                    book_windows(&core, &key, windows.clone(), MeterSource::Endpoint);
                    early::read(&core, &key, &windows, None);
                    check_pause(&core, &key).await;
                    None
                }
                Ok(_) => None,
                Err(e) => Some((provider, e.to_string())),
            }
        }
    });
    futures::future::join_all(asked).await.into_iter().flatten().collect()
}

/// The timer's part: ask in the background who was not asked for [`EVERY_MS`].
pub(super) fn when_due(core: &Arc<Core>) {
    let now = now(core);
    let due: Vec<ProviderId> = {
        let providers = subscriptions(core, None);
        let mut g = inner(core);
        let due: Vec<ProviderId> = providers.into_iter().map(|(p, _)| p).filter(|p| g.asked.get(p).is_none_or(|t| now >= t.saturating_add(EVERY_MS))).collect();
        for p in &due {
            g.asked.insert(p.clone(), now);
        }
        due
    };
    for provider in due {
        let core = core.clone();
        tokio::spawn(async move {
            let mut shutdown = core.shutdown_tx.subscribe();
            tokio::select! {
                failed = ask(&core, Some(&provider)) => {
                    for (p, why) in failed {
                        tracing::debug!(provider = %p, "usage: could not be asked: {why}");
                    }
                }
                _ = shutdown.wait_for(|v| *v) => {}
            }
        });
    }
}

/// Somebody signed in to `provider`: its usage is asked with the next pass of the timer.
pub(super) fn signed_in(core: &Core, provider: &ProviderId) {
    if is_subscription(provider) {
        inner(core).asked.remove(provider);
        super::wake(core);
    }
}
