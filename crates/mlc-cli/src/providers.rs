//! `mlc providers …`: the catalog (docs/specs/providers.md §3, §12). **Owner: package C1 (`cli-keys`).**
//!
//! `ls` (every provider with how it is reached and whether it has a key; `--all` includes providers that make
//! only images, audio or video; a search term filters), `show` (one provider: links, key variable names, models
//! known, routing), `refresh` (OpenRouter's lists). Built on `Request::{ListProviders, RefreshCatalog}`.

use crate::cli::ProvidersCmd;
use crate::commands::Ctx;
use crate::format::{ago, parse_provider, table, truncate};
use crate::room::unexpected;
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::keys::{CatalogSource, ProviderState, Reach};
use mlc_protocol::providers::{ApiStyle, AuthStyle, ProviderKind, ReasoningDialect};
use mlc_protocol::*;

pub async fn run(ctx: &Ctx, c: &Client, cmd: ProvidersCmd) -> Result<i32> {
    match cmd {
        ProvidersCmd::Ls { all, search } => ls(ctx, c, all, search.as_deref()).await,
        ProvidersCmd::Show { provider } => show(ctx, c, &provider).await,
        ProvidersCmd::Refresh => refresh(ctx, c).await,
    }
}

/// The daemon's provider list, in the order it sends it.
pub(crate) async fn list(c: &Client, include_non_chat: bool) -> Result<Vec<ProviderState>> {
    match c.call(Request::ListProviders { include_non_chat }).await? {
        Response::Providers(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// Parse a provider argument; the error lists the accepted forms.
pub(crate) fn parse_arg(s: &str) -> Result<ProviderId> { parse_provider(s).map_err(|e| anyhow!(e)) }

/// What people type for a provider: the catalog slug for hosted ones, the id's own spelling otherwise.
pub(crate) fn slug_of(id: &ProviderId) -> String {
    match id {
        ProviderId::Hosted(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Daemon text goes to a terminal: control characters (escape sequences) are dropped, whitespace collapsed.
pub(crate) fn clean(s: &str) -> String {
    let plain: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn reach_name(r: Reach) -> &'static str {
    match r {
        Reach::Direct => "own key",
        Reach::Gateway => "via OpenRouter",
        Reach::Subscription => "sign-in",
        Reach::Cli => "CLI",
        Reach::Custom => "custom endpoint",
        Reach::Unavailable => "unavailable",
    }
}

fn kind_name(k: ProviderKind) -> &'static str {
    match k {
        ProviderKind::Chat => "chat",
        ProviderKind::Gateway => "gateway",
        ProviderKind::Search => "search",
        ProviderKind::Media => "media",
        ProviderKind::Embedding => "embedding",
        ProviderKind::Other => "other",
    }
}

fn dialect_name(d: ReasoningDialect) -> &'static str {
    match d {
        ReasoningDialect::None => "none (the model's default applies)",
        ReasoningDialect::OpenAiEffort => "reasoning_effort",
        ReasoningDialect::ThinkingObject => "thinking {type}",
        ReasoningDialect::EnableThinking => "enable_thinking / thinking_budget",
        ReasoningDialect::OpenRouter => "OpenRouter reasoning object",
        ReasoningDialect::AnthropicThinking => "Anthropic thinking",
        ReasoningDialect::GeminiThinking => "Gemini thinkingConfig",
    }
}

fn matches_search(s: &ProviderState, needle: &str) -> bool {
    let n = needle.trim().to_lowercase();
    n.is_empty() || s.name.to_lowercase().contains(&n) || slug_of(&s.id).to_lowercase().contains(&n)
}

async fn ls(ctx: &Ctx, c: &Client, all: bool, search: Option<&str>) -> Result<i32> {
    let mut states = list(c, all).await?;
    if let Some(q) = search {
        states.retain(|s| matches_search(s, q));
    }
    if ctx.json {
        out_json(&states);
        return Ok(0);
    }
    if states.is_empty() {
        outln(&dim(&match search {
            Some(q) => format!("no provider matches `{}`", clean(q)),
            None => "no providers".to_string(),
        }));
        return Ok(0);
    }
    let rows: Vec<Vec<String>> = states
        .iter()
        .map(|s| {
            let keys = s.keys.slots.len();
            vec![
                clean(&s.name),
                clean(&slug_of(&s.id)),
                kind_name(s.kind).to_string(),
                reach_name(s.reach).to_string(),
                if keys == 0 { dim("-") } else { keys.to_string() },
                s.models.map_or_else(|| dim("-"), |m| m.to_string()),
            ]
        })
        .collect();
    out(&table(&["NAME", "SLUG", "KIND", "REACH", "KEYS", "MODELS"], &rows));
    Ok(0)
}

async fn show(ctx: &Ctx, c: &Client, provider: &str) -> Result<i32> {
    let id = parse_arg(provider)?;
    // Media-only providers are valid arguments too, so ask for everything.
    let states = list(c, true).await?;
    let Some(s) = states.into_iter().find(|s| s.id == id) else {
        bail!("the daemon does not list a provider `{id}`: try `mlc providers ls --all`");
    };
    if ctx.json {
        out_json(&s);
        return Ok(0);
    }
    outln(&format!("{}  {}", bold(&clean(&s.name)), dim(&clean(&slug_of(&s.id)))));
    let line = |k: &str, v: String| outln(&format!("{}{v}", dim(&format!("{k:<10}"))));
    line("kind", kind_name(s.kind).into());
    line("reach", reach_name(s.reach).into());
    if let Some(n) = &s.note {
        line("note", clean(n));
    }
    if let Some(m) = s.models {
        line("models", m.to_string());
    }
    if let Some(e) = &s.entry {
        if let Some(h) = &e.headquarters {
            line("based in", clean(h));
        }
        for (label, url) in [
            ("get a key", &e.key_url),
            ("privacy", &e.privacy_policy_url),
            ("terms", &e.terms_of_service_url),
            ("status", &e.status_page_url),
        ] {
            if let Some(u) = url {
                line(label, clean(u));
            }
        }
        if !e.key_env.is_empty() {
            line("key vars", e.key_env.iter().map(|v| clean(v)).collect::<Vec<_>>().join(", "));
        }
        if !e.aliases.is_empty() {
            line("aliases", e.aliases.iter().map(|v| clean(v)).collect::<Vec<_>>().join(", "));
        }
        match &e.direct {
            Some(d) => {
                line("api", clean(&d.base_url));
                line(
                    "dialect",
                    format!(
                        "{}, {}, auth {}, reasoning {}",
                        match d.api {
                            ApiStyle::OpenAiChat => "OpenAI chat",
                            ApiStyle::AnthropicMessages => "Anthropic messages",
                            ApiStyle::GeminiGenerateContent => "Gemini generateContent",
                        },
                        if d.models_path.is_some() { "model list" } else { "no model list" },
                        match &d.auth {
                            AuthStyle::Bearer => "bearer".to_string(),
                            AuthStyle::Header { name } => format!("header {}", clean(name)),
                        },
                        dialect_name(d.dialect)
                    ),
                );
                if let Some(u) = &d.docs_url {
                    line("docs", clean(u));
                }
                if let Some(n) = &d.notes {
                    line("api notes", clean(n));
                }
            }
            None => line("api", dim("none known: reached through OpenRouter")),
        }
        if let Some(n) = &e.notes {
            line("notes", clean(n));
        }
    }
    if let Some(b) = &s.keys.base_url {
        line("base url", clean(b));
    }
    if s.keys.slots.is_empty() {
        line("keys", dim("none"));
    } else {
        outln(&dim("keys"));
        let rows = crate::keys::slot_rows(&s.keys, "");
        out(&indent(&table(&["SLOT", "LABEL", "SOURCE", "KEY", "", "LAST CHECK"], &rows)));
    }
    Ok(0)
}

fn indent(t: &str) -> String { t.lines().map(|l| format!("  {l}\n")).collect() }

async fn refresh(ctx: &Ctx, c: &Client) -> Result<i32> {
    let st = match c.call(Request::RefreshCatalog).await? {
        Response::Catalog(st) => st,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&st);
    } else {
        let source = match st.source {
            CatalogSource::Snapshot => "built-in snapshot",
            CatalogSource::Cache => "cached copy",
            CatalogSource::Live => "fetched just now",
        };
        let when = st.fetched_ms.map(|m| format!(", {}", ago(m, now_ms()))).unwrap_or_default();
        outln(&format!("{} providers, {} models ({source}{when})", st.providers, st.models));
        if let Some(e) = &st.error {
            eprintln!("{} {}", yellow("refresh failed:"), truncate(&clean(e), 300));
        }
    }
    // A refresh that failed left the old lists in place; scripts should know.
    Ok(i32::from(st.error.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_drops_escape_sequences_and_collapses_space() {
        assert_eq!(clean("a\u{1b}[31mb\n\n c"), "a [31mb c");
    }

    #[test]
    fn slugs_are_what_people_type() {
        assert_eq!(slug_of(&ProviderId::Hosted("groq".into())), "groq");
        assert_eq!(slug_of(&ProviderId::OpenRouter), "openrouter");
        assert_eq!(slug_of(&ProviderId::ClaudeCode), "claude-code");
    }
}
