//! `mlc agent set|fire|rehire|summarize` (docs/specs/providers.md §5, §7–§9, §11). **Owner: package C2
//! (`cli-agent`).**
//!
//! `set`: model, effort (checked against what the model offers, with the choices listed on a mistake), thinking
//! on/off, fast mode, guardrail preset, summaries, key slot, spawning: one `UpdateAgent` with an `AgentPatch`.
//! `fire` / `rehire` / `summarize` are one request each. Also `mlc models --search --detail`.

use crate::cli::AgentSetArgs;
use crate::commands::Ctx;
use anyhow::{Result, bail};
use mlc_client::Client;
use mlc_protocol::ProviderId;

pub async fn set(_ctx: &Ctx, _c: &Client, _a: AgentSetArgs) -> Result<i32> { bail!("`mlc agent set` is not implemented yet") }

pub async fn fire(_ctx: &Ctx, _c: &Client, _agent: &str, _reason: Option<String>) -> Result<i32> { bail!("`mlc agent fire` is not implemented yet") }

pub async fn rehire(_ctx: &Ctx, _c: &Client, _agent: &str) -> Result<i32> { bail!("`mlc agent rehire` is not implemented yet") }

pub async fn summarize(_ctx: &Ctx, _c: &Client, _agent: &str) -> Result<i32> { bail!("`mlc agent summarize` is not implemented yet") }

/// `mlc models` with `--search` or `--detail`: capabilities, effort levels, price, intelligence, fast mode.
pub async fn models(_ctx: &Ctx, _c: &Client, _provider: Option<ProviderId>, _search: Option<String>, _detail: bool) -> Result<i32> {
    bail!("`mlc models --search/--detail` is not implemented yet")
}
