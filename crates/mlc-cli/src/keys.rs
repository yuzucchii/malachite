//! `mlc keys …`: API keys per provider (docs/specs/providers.md §6, §12). **Owner: package C1 (`cli-keys`).**
//!
//! `ls` (every provider that has a key, with slots and hints; `--json`), `set` (the key is read from stdin with
//! `-`; it is never echoed and never printed), `rm`, `use`, `test`, `import` (keys found in the environment and
//! the shell files). Built on `Request::{ListProviders, SetKey, RemoveKey, UseKey, TestKey, ImportDetectedKeys}`.
//!
//! The Google sign-in rows (`google-cloud`, `google-adk`; docs/specs/gemini.md §2) take no key: `set` refuses before
//! the daemon is asked, `ls` prints their sign-in line, and `test` on them is "test sign-in".

use crate::cli::KeysCmd;
use crate::commands::{Ctx, read_stdin};
use crate::format::{ago, table, truncate};
use crate::providers::{clean, list, parse_arg, signin_lines, slug_of, uses_google_signin};
use crate::room::unexpected;
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::keys::{KeySource, ProviderKeys, valid_key_id};
use mlc_protocol::*;

pub async fn run(ctx: &Ctx, c: &Client, cmd: KeysCmd) -> Result<i32> {
    match cmd {
        KeysCmd::Ls { provider } => ls(ctx, c, provider.as_deref()).await,
        KeysCmd::Set { provider, key, label, slot, activate } => set(ctx, c, &provider, &key, label, slot, activate).await,
        KeysCmd::Rm { provider, slot } => {
            let (p, slot) = (parse_arg(&provider)?, slot_arg(&slot)?);
            c.call_ok(Request::RemoveKey { provider: p.clone(), slot: slot.clone() }).await?;
            done(ctx, &p, &slot, "removed", format!("removed key `{slot}` of {}", slug_of(&p)));
            Ok(0)
        }
        KeysCmd::Use { provider, slot } => {
            let (p, slot) = (parse_arg(&provider)?, slot_arg(&slot)?);
            c.call_ok(Request::UseKey { provider: p.clone(), slot: slot.clone() }).await?;
            done(ctx, &p, &slot, "active", format!("{} now uses key `{slot}`", slug_of(&p)));
            Ok(0)
        }
        KeysCmd::Test { provider, slot } => test(ctx, c, &provider, slot.as_deref()).await,
        KeysCmd::Import { vars } => import(ctx, c, vars).await,
    }
}

fn slot_arg(s: &str) -> Result<String> {
    let s = s.trim();
    if !valid_key_id(s) {
        bail!("`{}` is not a key slot name (lowercase letters, digits and `-`, at most 32); see `mlc keys ls`", truncate(&clean(s), 40));
    }
    Ok(s.to_string())
}

fn done(ctx: &Ctx, p: &ProviderId, slot: &str, what: &str, text: String) {
    if ctx.json {
        out_json(&serde_json::json!({ "provider": p, "slot": slot, "result": what }));
    } else {
        outln(&text);
    }
}

fn source_text(s: &KeySource) -> String {
    match s {
        KeySource::Stored => "stored".into(),
        KeySource::Env { var } => format!("env {}", clean(var)),
        KeySource::ShellRc { var, file } => format!("{} in {}", clean(var), clean(file)),
    }
}

/// One table row per slot: slot, label, source, hint, active marker, last check.
pub(crate) fn slot_rows(k: &ProviderKeys, prefix: &str) -> Vec<Vec<String>> {
    let active = k.active_slot().map(|s| s.id.clone());
    let now = now_ms();
    k.slots
        .iter()
        .map(|s| {
            let mut row = Vec::new();
            if !prefix.is_empty() {
                row.push(prefix.to_string());
            }
            let check = match &s.last_check {
                None => dim("never"),
                Some(ch) => {
                    let t = ago(ch.checked_ms, now);
                    if ch.ok { green(&format!("ok, {t}")) } else { red(&format!("failed, {t}")) }
                }
            };
            row.extend([
                clean(&s.id),
                truncate(&clean(&s.label), 32),
                source_text(&s.source),
                clean(&s.hint),
                if active.as_deref() == Some(s.id.as_str()) { green("*") } else { String::new() },
                check,
            ]);
            row
        })
        .collect()
}

async fn ls(ctx: &Ctx, c: &Client, provider: Option<&str>) -> Result<i32> {
    let want = provider.map(parse_arg).transpose()?;
    let mut states = list(c, true).await?;
    match &want {
        Some(id) => states.retain(|s| &s.id == id),
        None => states.retain(|s| s.keys.has_key() || !s.keys.detected.is_empty() || uses_google_signin(s)),
    }
    if want.is_some() && states.is_empty() {
        bail!("the daemon does not list that provider: try `mlc providers ls --all`");
    }
    if ctx.json {
        out_json(&states);
        return Ok(0);
    }
    let mut rows = Vec::new();
    for s in states.iter().filter(|s| s.keys.has_key()) {
        rows.extend(slot_rows(&s.keys, &clean(&slug_of(&s.id))));
    }
    let signins = signin_lines(&states);
    if rows.is_empty() && !signins.is_empty() && want.is_some() {
        // One Google sign-in row asked for: its sign-in is the whole answer.
        out(signins.trim_start_matches('\n'));
        return Ok(0);
    }
    if rows.is_empty() {
        outln(&dim(&match &want {
            Some(id) => format!("no keys for {}: `mlc keys set {} -`", slug_of(id), slug_of(id)),
            None => "no keys yet: `mlc keys set <provider> -` or `mlc keys import`".to_string(),
        }));
    } else {
        out(&table(&["PROVIDER", "SLOT", "LABEL", "SOURCE", "KEY", "", "LAST CHECK"], &rows));
    }
    let mut detected = Vec::new();
    for s in &states {
        for d in s.keys.detected.iter().filter(|d| !d.saved) {
            detected.push(vec![clean(&slug_of(&d.provider)), clean(&d.var), source_text_file(&d.source), clean(&d.hint)]);
        }
    }
    if !detected.is_empty() {
        outln(&format!("\n{}", bold("Detected, not saved (usable now; `mlc keys import` saves them):")));
        out(&table(&["PROVIDER", "VARIABLE", "FOUND IN", "KEY"], &detected));
    }
    out(&signins);
    Ok(0)
}

/// Why a key is refused for this provider before the daemon is asked (`None`: send it).
pub(crate) fn key_refusal(p: &ProviderId) -> Option<String> {
    if mlc_protocol::providers::entry_of(p).is_some_and(|e| e.uses_google_adc()) {
        let name = p.display_name();
        let name = name.trim_end_matches(" (signed in)");
        return Some(format!("{name} uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`."));
    }
    if p.is_grok_cli() {
        return Some("Grok uses your own `grok login`, not a key: run `grok login` in a terminal. An xAI API key goes to `xai`.".into());
    }
    if !p.uses_api_keys() {
        return Some(format!("{} signs in instead of using an API key: use `mlc login {}`", slug_of(p), slug_of(p)));
    }
    None
}

fn source_text_file(s: &KeySource) -> String {
    match s {
        KeySource::Stored => "stored".into(),
        KeySource::Env { .. } => "the environment".into(),
        KeySource::ShellRc { file, .. } => clean(file),
    }
}

async fn set(ctx: &Ctx, c: &Client, provider: &str, key: &str, label: Option<String>, slot: Option<String>, activate: bool) -> Result<i32> {
    let p = parse_arg(provider)?;
    if let Some(why) = key_refusal(&p) {
        bail!(why);
    }
    let slot = slot.as_deref().map(slot_arg).transpose()?;
    let key = if key == "-" { read_stdin(ctx).await? } else { key.to_string() };
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("no key given (nothing on stdin)");
    }
    let before: Vec<String> = list(c, true).await.ok().and_then(|v| v.into_iter().find(|s| s.id == p)).map(|s| s.keys.slots.into_iter().map(|k| k.id).collect()).unwrap_or_default();
    let req = Request::SetKey { provider: p.clone(), slot: slot.clone(), label, key: key.clone(), activate };
    if let Err(e) = c.call_ok(req).await {
        // The daemon never echoes a key; this is the second wall, in case a provider's error did.
        let text = e.to_string().replace(&key, "<key>");
        return Err(anyhow!(text));
    }
    let after = list(c, true).await.ok().and_then(|v| v.into_iter().find(|s| s.id == p));
    let stored = after.as_ref().and_then(|s| {
        let new = s.keys.slots.iter().find(|k| !before.contains(&k.id));
        let named = slot.as_deref().and_then(|id| s.keys.slots.iter().find(|k| k.id == id));
        named.or(new).or_else(|| s.keys.active_slot())
    });
    if ctx.json {
        out_json(&serde_json::json!({
            "provider": p,
            "slot": stored.map(|k| k.id.clone()).or(slot),
            "hint": stored.map(|k| k.hint.clone()),
            "active": after.as_ref().and_then(|s| s.keys.active_slot()).map(|k| k.id.clone()),
        }));
        return Ok(0);
    }
    let name = slug_of(&p);
    match (stored, &after) {
        (Some(k), Some(s)) => {
            let active = s.keys.active_slot().is_some_and(|a| a.id == k.id);
            outln(&format!("stored key `{}` ({}) for {name}{}", clean(&k.id), clean(&k.hint), if active { ", active" } else { "" }));
        }
        _ => outln(&format!("stored a key for {name}")),
    }
    Ok(0)
}

async fn test(ctx: &Ctx, c: &Client, provider: &str, slot: Option<&str>) -> Result<i32> {
    let p = parse_arg(provider)?;
    let slot = slot.map(slot_arg).transpose()?;
    let check = match c.call(Request::TestKey { provider: p.clone(), slot }).await? {
        Response::KeyChecked(k) => k,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&check);
    } else {
        let head = if check.ok { green("ok") } else { red("fail") };
        outln(&format!("{head}  {}", clean(&check.message)));
        if let Some(d) = &check.detail {
            outln(&format!("    {}", clean(d)));
        }
    }
    Ok(i32::from(!check.ok))
}

async fn import(ctx: &Ctx, c: &Client, vars: Vec<String>) -> Result<i32> {
    let r = match c.call(Request::ImportDetectedKeys { vars }).await? {
        Response::Imported(r) => r,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&r);
        return Ok(0);
    }
    if r.imported.is_empty() && r.skipped.is_empty() {
        outln(&dim("nothing to import: no keys found in the environment or your shell files"));
    }
    for (p, slot) in &r.imported {
        outln(&format!("imported {} as `{}`", slug_of(p), clean(slot)));
    }
    for (var, why) in &r.skipped {
        outln(&format!("{} {}: {}", yellow("skipped"), clean(var), clean(why)));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_names_are_checked_before_the_daemon_is_asked() {
        assert!(slot_arg("work-2").is_ok());
        assert!(slot_arg("Work").is_err());
        assert!(slot_arg("a\u{1b}[2J").is_err());
    }

    #[test]
    fn google_signin_rows_refuse_a_key_before_the_daemon_is_asked() {
        let cloud = ProviderId::Hosted("google-cloud".into());
        assert_eq!(
            key_refusal(&cloud).as_deref(),
            Some("Google Cloud uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`.")
        );
        let adk = key_refusal(&ProviderId::Hosted("google-adk".into())).unwrap();
        assert!(adk.starts_with("Google ADK agent uses your Google sign-in"), "{adk}");
        assert!(!key_refusal(&cloud).unwrap().to_lowercase().contains("api key"), "no key words on the sign-in row");
        assert_eq!(key_refusal(&ProviderId::Hosted("google-vertex".into())), None, "the key rows stay");
        assert_eq!(key_refusal(&ProviderId::Hosted("groq".into())), None);
        assert!(key_refusal(&ProviderId::ClaudeCode).unwrap().contains("mlc login"));
    }
}
