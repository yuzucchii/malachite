//! # mlc-search — what agents use the web for (docs/specs/providers.md §10)
//!
//! * [`Brave`]: web search through the Brave Search API (`X-Subscription-Token`).
//! * [`Firecrawl`]: search, page scraping to markdown, through the Firecrawl API (or a self-hosted one).
//! * [`fetch`]: a plain HTTPS GET with HTML-to-text for when there is no Firecrawl key, behind an address guard
//!   (no loopback, private, link-local or metadata addresses, also after redirects and DNS resolution; size and
//!   time caps).
//!
//! Requests carry the user's key and nothing else that identifies them: `User-Agent: malachite/<version>`.
//! The shapes shared with the daemon and the agent tools are in `mlc_protocol::web`.

pub mod brave;
pub mod fetch;
pub mod firecrawl;
pub mod html;

pub use brave::Brave;
pub use firecrawl::Firecrawl;

use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    /// No key (or the provider said 401/403): the user has to add or fix one.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("rate limited{}", .retry_after.map(|s| format!(" (retry in {s}s)")).unwrap_or_default())]
    RateLimited { retry_after: Option<u64> },
    /// Out of credits / quota.
    #[error("quota exhausted: {0}")]
    Quota(String),
    /// The address is not allowed (private network, bad scheme, too many redirects).
    #[error("refused: {0}")]
    Refused(String),
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("transport: {0}")]
    Transport(String),
    #[error("bad response: {0}")]
    Protocol(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, SearchError>;

/// The shared client: user agent, timeouts, no cookies.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// Like [`http_client`] but never follows a redirect. For requests that carry a key in a custom header: reqwest keeps
/// such headers across origins, so a redirect would hand the key to another host.
pub fn http_client_no_redirect() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}
