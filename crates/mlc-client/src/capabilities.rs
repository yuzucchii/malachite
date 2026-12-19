//! Typed helpers for capabilities per model (docs/specs/capabilities.md §7; capability `capabilities.v1`).
//! Additive: each wraps one request and checks the shape of the answer.

use crate::{Client, ClientError, Result};
use mlc_protocol::*;

fn unexpected<T>(r: Response) -> Result<T> { Err(ClientError::Unexpected(Box::new(r))) }

impl Client {
    /// `HarnessServices`: what Malachite can provide right now (search, helpers, PDF text, image maker, browser,
    /// spawning). The UI resolves model chips locally with it (`capability::resolve`).
    pub async fn harness_services(&self) -> Result<HarnessServices> {
        match self.call(Request::HarnessServices).await? {
            Response::HarnessServices(s) => Ok(s),
            other => unexpected(other),
        }
    }

    /// `ResolveCapabilities`: the capabilities of `model` of `provider`; with `agent`, as that agent gets them (its
    /// route adjustments applied).
    pub async fn resolve_capabilities(&self, provider: ProviderId, model: impl Into<String>, agent: Option<AgentId>) -> Result<ResolvedCapabilities> {
        match self.call(Request::ResolveCapabilities { provider, model: model.into(), agent }).await? {
            Response::Capabilities(c) => Ok(c),
            other => unexpected(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::wire;
    use tokio::net::UnixStream;

    /// Answers `Hello`, then the two capability requests the way a daemon would; anything else is refused like an
    /// mlcd that predates them.
    async fn fake_daemon(stream: UnixStream) {
        let (mut rd, mut wr) = stream.into_split();
        while let Ok(Some(frame)) = wire::read_frame::<_, ClientFrame>(&mut rd).await {
            let result = match frame.request {
                Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "test".into(), build: None }),
                Request::HarnessServices => Ok(Response::HarnessServices(HarnessServices { web_fetch: true, file_text: true, ..Default::default() })),
                Request::ResolveCapabilities { provider, model, agent: None } if model == "mock" => {
                    Ok(Response::Capabilities(capability::resolve(&provider, &ModelCaps::default(), &HarnessServices::default())))
                }
                Request::ResolveCapabilities { .. } => Ok(Response::Ok),
                _ => Err(RpcError::bad_request("not available yet in this mlcd")),
            };
            wire::write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn the_helpers_return_the_typed_answers() {
        let (a, b) = UnixStream::pair().unwrap();
        tokio::spawn(fake_daemon(b));
        let client = Client::from_stream(a, "test").await.unwrap();
        let s = client.harness_services().await.unwrap();
        assert!(s.web_fetch && s.file_text && s.web_search.is_none());
        let r = client.resolve_capabilities(ProviderId::Custom("mock".into()), "mock", None).await.unwrap();
        assert_eq!(r.items.len(), Capability::ALL.len());
        assert!(r.get(Capability::Tools).is_some_and(|t| t.assumed));
        // A wrong answer is reported, not misread.
        let e = client.resolve_capabilities(ProviderId::OpenRouter, "other", Some(AgentId::new())).await.unwrap_err();
        assert!(matches!(e, ClientError::Unexpected(_)), "{e}");
    }
}
