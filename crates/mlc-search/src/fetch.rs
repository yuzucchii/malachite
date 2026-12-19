//! Plain page fetch behind an address guard. **Owner: package S2 (`safe-fetch`).**
//!
//! Rules (docs/specs/providers.md §10.3): https only (http is refused), no credentials in the URL, port 443 or
//! 8443 unless the caller allows others; the host is resolved here and every address must be public (not loopback,
//! private, link-local, unique-local, multicast, unspecified, CGNAT, or a cloud metadata address such as
//! 169.254.169.254); the connection goes to the checked address; redirects are followed by hand (at most 4) and
//! each hop is checked again; at most 2 MiB are read and 20 s spent; only text-like content types are converted.

use crate::{html, Result, SearchError};
use mlc_protocol::{FetchRequest, FetchedPage};

/// Limits of one fetch.
#[derive(Clone, Debug)]
pub struct FetchOptions {
    pub max_bytes: usize,
    pub max_redirects: u8,
    pub timeout_secs: u64,
    /// Tests only: allow loopback addresses and plain http (never set in the daemon).
    pub allow_loopback_for_tests: bool,
}

impl Default for FetchOptions {
    fn default() -> Self { Self { max_bytes: 2 * 1024 * 1024, max_redirects: 4, timeout_secs: 20, allow_loopback_for_tests: false } }
}

/// May a connection be made to this address?
pub fn address_allowed(_ip: std::net::IpAddr) -> bool { false }

/// Fetch `req.url` and return its text.
pub async fn fetch(_req: &FetchRequest, _opts: &FetchOptions) -> Result<FetchedPage> {
    let _ = html::to_text;
    Err(SearchError::Other("plain fetch is not implemented yet".into()))
}
