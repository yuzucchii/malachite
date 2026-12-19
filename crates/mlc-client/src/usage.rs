//! Typed helpers for usage (docs/specs/usage.md §3; capability `usage.v1`). Additive: each wraps one request and
//! checks the shape of the answer.
//!
//! A daemon without `usage.v1` is refused here, before anything is sent, with an `Unavailable` error that says what
//! to do: it would answer "unknown request" otherwise, which helps nobody.

use crate::{Client, ClientError, Result};
use mlc_protocol::build::caps;
use mlc_protocol::*;

/// What a daemon without `usage.v1` gets (an [`ErrorCode::Unavailable`] error).
pub const USAGE_TOO_OLD: &str = "this mlcd is too old for usage limits, spend and caps (it lacks usage.v1): update Malachite, or restart mlcd";

fn unexpected<T>(r: Response) -> Result<T> { Err(ClientError::Unexpected(Box::new(r))) }

impl Client {
    /// The daemon offers usage (`usage.v1` in its `Hello`). A daemon from before the handshake does not.
    pub fn provides_usage(&self) -> bool { self.daemon_build().is_some_and(|b| b.provides(caps::USAGE_V1)) }

    fn need_usage(&self) -> Result<()> {
        if self.provides_usage() { Ok(()) } else { Err(ClientError::Rpc(RpcError::new(ErrorCode::Unavailable, USAGE_TOO_OLD))) }
    }

    /// Send a usage request that answers `Ok` (an answer with the new status is accepted too).
    async fn usage_ok(&self, request: Request) -> Result<()> {
        self.need_usage()?;
        match self.call(request).await? {
            Response::Ok | Response::Usage(_) => Ok(()),
            other => unexpected(other),
        }
    }

    /// `UsageStatus`: limits per provider account, spend, holds and caps; with `agent`, only that agent in `agents`.
    pub async fn usage_status(&self, agent: Option<AgentId>) -> Result<UsageStatus> {
        self.need_usage()?;
        match self.call(Request::UsageStatus { agent }).await? {
            Response::Usage(s) => Ok(s),
            other => unexpected(other),
        }
    }

    /// `RefreshUsage`: ask the providers for fresh numbers (all, or one) and answer the new status.
    pub async fn refresh_usage(&self, provider: Option<ProviderId>) -> Result<UsageStatus> {
        self.need_usage()?;
        match self.call(Request::RefreshUsage { provider }).await? {
            Response::Usage(s) => Ok(s),
            other => unexpected(other),
        }
    }

    /// `ResumeHold`: end `agent`'s hold, or every hold of `provider`'s account, and continue now.
    pub async fn resume_hold(&self, agent: Option<AgentId>, provider: Option<ProviderId>) -> Result<()> {
        self.usage_ok(Request::ResumeHold { agent, provider }).await
    }

    /// `CancelHold`: end the hold without continuing; queued messages stay posted but are not delivered.
    pub async fn cancel_hold(&self, agent: Option<AgentId>, provider: Option<ProviderId>) -> Result<()> {
        self.usage_ok(Request::CancelHold { agent, provider }).await
    }

    /// `SetSpendCap`: set a dollar cap in micro-dollars (`usage::parse_usd`), or clear it with `None`.
    pub async fn set_spend_cap(&self, scope: CapScope, micro_usd: Option<u64>) -> Result<()> {
        self.usage_ok(Request::SetSpendCap { scope, micro_usd }).await
    }

    /// `SetPauseOnWarning`: pause subscription agents at a window's warning, or at `at_pct` percent when set.
    pub async fn set_pause_on_warning(&self, on: bool, at_pct: Option<u8>) -> Result<()> {
        self.usage_ok(Request::SetPauseOnWarning { on, at_pct }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::wire;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::net::UnixStream;

    /// Answers `Hello` with `build`, then the usage requests the way a daemon would; anything else is refused like an
    /// mlcd that predates them. Counts the requests after `Hello`.
    async fn fake_daemon(stream: UnixStream, build: Option<BuildInfo>, seen: Arc<AtomicU32>) {
        let (mut rd, mut wr) = stream.into_split();
        while let Ok(Some(frame)) = wire::read_frame::<_, ClientFrame>(&mut rd).await {
            if !matches!(frame.request, Request::Hello { .. }) {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            let result = match frame.request {
                Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "test".into(), build: build.clone() }),
                Request::UsageStatus { agent } => Ok(Response::Usage(UsageStatus {
                    agents: agent.into_iter().map(|agent| AgentUsage { agent, spend: AgentSpend::default(), hold: None, cap_micro_usd: None }).collect(),
                    ..Default::default()
                })),
                Request::RefreshUsage { provider: Some(_) } => Ok(Response::Usage(UsageStatus { pause_on_warning: true, ..Default::default() })),
                // A wrong answer, to see it reported.
                Request::RefreshUsage { provider: None } => Ok(Response::Ok),
                Request::ResumeHold { .. } | Request::CancelHold { .. } => Ok(Response::Ok),
                Request::SetSpendCap { micro_usd: Some(_), .. } => Ok(Response::Usage(UsageStatus::default())),
                Request::SetSpendCap { .. } => Ok(Response::Ok),
                Request::SetPauseOnWarning { at_pct: Some(n), .. } if n > 100 => Err(RpcError::bad_request("a percentage is 1 to 100")),
                Request::SetPauseOnWarning { .. } => Ok(Response::Ok),
                _ => Err(RpcError::bad_request("not available yet in this mlcd")),
            };
            wire::write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.unwrap();
        }
    }

    async fn client(build: Option<BuildInfo>) -> (Client, Arc<AtomicU32>) {
        let (a, b) = UnixStream::pair().unwrap();
        let seen = Arc::new(AtomicU32::new(0));
        tokio::spawn(fake_daemon(b, build, seen.clone()));
        (Client::from_stream(a, "test").await.unwrap(), seen)
    }

    #[tokio::test]
    async fn the_helpers_return_the_typed_answers() {
        let (c, _) = client(Some(build::current("mlcd"))).await;
        assert!(c.provides_usage());
        let a = AgentId::new();
        let s = c.usage_status(Some(a)).await.unwrap();
        assert_eq!(s.agents.iter().map(|u| u.agent).collect::<Vec<_>>(), vec![a]);
        assert!(c.refresh_usage(Some(ProviderId::OpenRouter)).await.unwrap().pause_on_warning);
        c.resume_hold(Some(a), None).await.unwrap();
        c.cancel_hold(None, Some(ProviderId::ClaudeCode)).await.unwrap();
        c.set_spend_cap(CapScope::Default, Some(5_000_000)).await.unwrap();
        c.set_spend_cap(CapScope::Agent(a), None).await.unwrap();
        c.set_pause_on_warning(true, Some(90)).await.unwrap();
        // The daemon's refusal and a wrong answer are reported, not misread.
        let e = c.set_pause_on_warning(true, Some(150)).await.unwrap_err();
        assert!(matches!(&e, ClientError::Rpc(r) if r.code == ErrorCode::BadRequest), "{e}");
        let e = c.refresh_usage(None).await.unwrap_err();
        assert!(matches!(e, ClientError::Unexpected(_)), "{e}");
    }

    #[tokio::test]
    async fn an_older_daemon_is_refused_with_what_to_do_and_nothing_is_sent() {
        let mut old = build::current("mlcd");
        old.caps.retain(|c| c != caps::USAGE_V1);
        for build in [Some(old), None] {
            let (c, seen) = client(build).await;
            assert!(!c.provides_usage());
            let e = c.usage_status(None).await.unwrap_err();
            assert!(matches!(&e, ClientError::Rpc(r) if r.code == ErrorCode::Unavailable && r.message == USAGE_TOO_OLD), "{e}");
            assert!(e.to_string().contains("too old") && e.to_string().contains("usage.v1"), "{e}");
            assert!(c.resume_hold(None, Some(ProviderId::ClaudeCode)).await.is_err());
            assert!(c.set_spend_cap(CapScope::Default, None).await.is_err());
            assert_eq!(seen.load(Ordering::SeqCst), 0, "nothing reaches a daemon that would not understand it");
        }
    }
}
