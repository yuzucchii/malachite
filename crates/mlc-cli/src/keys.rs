//! `mlc keys …`: API keys per provider (docs/specs/providers.md §6, §12). **Owner: package C1 (`cli-keys`).**
//!
//! `ls` (every provider that has a key, with slots and hints; `--json`), `set` (the key is read from stdin with
//! `-`; it is never echoed and never printed), `rm`, `use`, `test`, `import` (keys found in the environment and
//! the shell files). Built on `Request::{ListProviders, SetKey, RemoveKey, UseKey, TestKey, ImportDetectedKeys}`.

use crate::cli::KeysCmd;
use crate::commands::Ctx;
use anyhow::{Result, bail};
use mlc_client::Client;

pub async fn run(_ctx: &Ctx, _c: &Client, _cmd: KeysCmd) -> Result<i32> { bail!("`mlc keys` is not implemented yet") }
