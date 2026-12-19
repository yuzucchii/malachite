//! Firecrawl API client. **Owner: package S1 (`search-clients`).**
//!
//! `POST {base}/search` (`query`, `limit`, `tbs` for freshness, `country`) and `POST {base}/scrape` (`url`,
//! `formats: ["markdown"]`, `onlyMainContent: true`) with `Authorization: Bearer <key>`; answers carry
//! `success` and `data`. Credits are spent per call: never retry a 402, never loop. A self-hosted Firecrawl
//! is reached with a base URL override (no key needed there).

use crate::{Result, SearchError};
use mlc_protocol::{FetchRequest, FetchedPage, SearchQuery, SearchResults};

pub struct Firecrawl {
    #[allow(dead_code)]
    key: String,
    #[allow(dead_code)]
    base: String,
}

impl Firecrawl {
    pub fn new(key: impl Into<String>, base_url: Option<String>) -> Self {
        Self { key: key.into(), base: base_url.unwrap_or_else(|| "https://api.firecrawl.dev/v2".into()) }
    }

    pub async fn search(&self, _q: &SearchQuery) -> Result<SearchResults> { Err(SearchError::Other("Firecrawl search is not implemented yet".into())) }

    pub async fn scrape(&self, _req: &FetchRequest) -> Result<FetchedPage> { Err(SearchError::Other("Firecrawl scrape is not implemented yet".into())) }

    /// Cheap authenticated call for `Request::TestKey` (the credit-usage endpoint): a line for the user, e.g.
    /// "1,482 credits left".
    pub async fn check(&self) -> Result<String> { Err(SearchError::Other("not implemented yet".into())) }
}
