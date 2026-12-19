//! Web search and page reading for agents (docs/specs/providers.md §10): the shapes the `web_search` and
//! `web_fetch` tools exchange with the daemon, which serves them from Brave Search, Firecrawl or a guarded plain
//! fetch (`mlc-search`).
//!
//! Page text is untrusted input to a model. Whatever produces a [`FetchedPage`] marks it so, and the tools wrap it
//! in an `<untrusted_web_content>` envelope before the model sees it.

use serde::{Deserialize, Serialize};

/// Which backend answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSource {
    Brave,
    Firecrawl,
    /// A plain HTTPS GET with HTML-to-text, behind the address guard.
    Plain,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    /// Results wanted, 1..=20.
    #[serde(default)]
    pub count: Option<u8>,
    /// `day`, `week`, `month`, `year`.
    #[serde(default)]
    pub freshness: Option<String>,
    /// Two-letter country code.
    #[serde(default)]
    pub country: Option<String>,
    /// Force a backend; `None`: the one Settings prefers, then the other.
    #[serde(default)]
    pub source: Option<WebSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// "3 days ago" and the like, when the provider says.
    #[serde(default)]
    pub age: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResults {
    pub source: WebSource,
    pub query: String,
    pub hits: Vec<SearchHit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest {
    pub url: String,
    /// Characters of page text wanted at most (the daemon also caps this).
    #[serde(default)]
    pub max_chars: Option<u32>,
    #[serde(default)]
    pub source: Option<WebSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedPage {
    pub source: WebSource,
    /// The URL asked for and the one the content came from (after redirects).
    pub url: String,
    pub final_url: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Markdown (Firecrawl) or plain text.
    pub content: String,
    pub truncated: bool,
    /// Bytes downloaded.
    pub bytes: u64,
}
