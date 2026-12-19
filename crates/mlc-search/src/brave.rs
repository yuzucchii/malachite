//! Brave Search API client. **Owner: package S1 (`search-clients`).**
//!
//! `GET {base}/web/search?q=…&count=…&freshness=…&country=…` with `X-Subscription-Token: <key>` and
//! `Accept: application/json`. Results are in `web.results[]` (`title`, `url`, `description`, `age`).
//! Freshness maps `day|week|month|year` to Brave's `pd|pw|pm|py`. Docs: the row in `data/providers/extra.json`.

use crate::{Result, SearchError};
use mlc_protocol::{SearchQuery, SearchResults};

pub struct Brave {
    #[allow(dead_code)]
    key: String,
    #[allow(dead_code)]
    base: String,
}

impl Brave {
    pub fn new(key: impl Into<String>, base_url: Option<String>) -> Self {
        Self { key: key.into(), base: base_url.unwrap_or_else(|| "https://api.search.brave.com/res/v1".into()) }
    }

    pub async fn search(&self, _q: &SearchQuery) -> Result<SearchResults> { Err(SearchError::Other("Brave search is not implemented yet".into())) }

    /// Cheap authenticated call for `Request::TestKey`: a one-result search. Returns a line for the user.
    pub async fn check(&self) -> Result<String> { Err(SearchError::Other("not implemented yet".into())) }
}
