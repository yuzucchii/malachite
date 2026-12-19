//! `mlc providers …`: the catalog (docs/specs/providers.md §3, §12). **Owner: package C1 (`cli-keys`).**
//!
//! `ls` (every provider with how it is reached and whether it has a key; `--all` includes providers that make
//! only images, audio or video; a search term filters), `show` (one provider: links, key variable names, models
//! known, routing), `refresh` (OpenRouter's lists). Built on `Request::{ListProviders, RefreshCatalog}`.

use crate::cli::ProvidersCmd;
use crate::commands::Ctx;
use anyhow::{Result, bail};
use mlc_client::Client;

pub async fn run(_ctx: &Ctx, _c: &Client, _cmd: ProvidersCmd) -> Result<i32> { bail!("`mlc providers` is not implemented yet") }
