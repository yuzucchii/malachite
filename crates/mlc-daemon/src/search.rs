//! Web search and page reading, server side (docs/specs/providers.md §10). **Owner: package N5 (`search-glue`).**
//!
//! Picks the backend from the stored keys (`brave-search`, `firecrawl`) and the `search.provider` setting, calls
//! `mlc-search`, falls back (Brave to Firecrawl for search; Firecrawl to the guarded plain fetch for pages), and
//! never retries a credit-spending call. Phase-0 state: stubs.

use crate::core::Core;
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) fn avail(_core: &Core) -> WebAvail { WebAvail::default() }

pub(crate) async fn web_search(_core: &Arc<Core>, _ctx: &AgentCtx, _q: SearchQuery) -> Result<SearchResults> { Err(anyhow!("web search is not implemented yet")) }

pub(crate) async fn web_fetch(_core: &Arc<Core>, _ctx: &AgentCtx, _r: FetchRequest) -> Result<FetchedPage> { Err(anyhow!("web fetch is not implemented yet")) }
