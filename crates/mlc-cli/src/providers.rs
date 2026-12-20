//! `mlc providers …`: the catalog (docs/specs/providers.md §3, §12). **Owner: package C1 (`cli-keys`).**
//!
//! `ls` (every provider with how it is reached and whether it has a key; `--all` includes providers that make
//! only images, audio or video; a search term filters), `show` (one provider: links, key variable names, models
//! known, routing), `refresh` (OpenRouter's lists), `set` (one provider setting: `base_url` for any provider,
//! `project` / `location` / `fallback_location` for the Google sign-in, docs/specs/gemini.md §5), `enable-api` (turn
//! the Vertex AI API on with the owner's sign-in, after a confirmation, gemini.md §17). Built on
//! `Request::{ListProviders, RefreshCatalog, SetProviderConfig, SetSetting, GetSetting}`.
//!
//! Rows that sign in with Google (`ProviderEntry::credentials == "google_adc"`: `google-cloud`, `google-adk`) have no
//! keys; `ls` and `show` print their sign-in line instead ("signed in as you@x · project p").

use crate::cli::ProvidersCmd;
use crate::commands::Ctx;
use crate::format::{ago, parse_provider, table, truncate};
use crate::room::unexpected;
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::keys::{CatalogSource, ProviderState, Reach};
use mlc_protocol::providers::{ApiStyle, AuthStyle, GOOGLE_CLOUD, ProviderKind, ReasoningDialect};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;

pub async fn run(ctx: &Ctx, c: &Client, cmd: ProvidersCmd) -> Result<i32> {
    match cmd {
        ProvidersCmd::Ls { all, search } => ls(ctx, c, all, search.as_deref()).await,
        ProvidersCmd::Show { provider } => show(ctx, c, &provider).await,
        ProvidersCmd::Refresh => refresh(ctx, c).await,
        ProvidersCmd::Set { provider, key, value, clear } => set(ctx, c, &provider, &key, value.as_deref(), clear).await,
        ProvidersCmd::EnableApi { provider, yes } => enable_api(ctx, c, &provider, yes).await,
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
            let keys = match signin(s) {
                Some(SignInLine { signed_in: true, .. }) => green("sign-in"),
                Some(_) => dim("sign-in"),
                None if keys == 0 => dim("-"),
                None => keys.to_string(),
            };
            vec![
                clean(&s.name),
                clean(&slug_of(&s.id)),
                kind_name(s.kind).to_string(),
                reach_name(s.reach).to_string(),
                keys,
                s.models.map_or_else(|| dim("-"), |m| m.to_string()),
            ]
        })
        .collect();
    out(&table(&["NAME", "SLUG", "KIND", "REACH", "KEYS", "MODELS"], &rows));
    out(&signin_lines(&states));
    Ok(0)
}

/// Where a Google sign-in row stands, as printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SignInLine {
    pub signed_in: bool,
    /// "signed in as you@x · project p", or the daemon's reason it is not ("Sign in with `agents-cli login -i` …",
    /// "No Google Cloud project. …").
    pub text: String,
}

/// What people run to sign in with Google (docs/specs/gemini.md §5, G21: Malachite runs no Google login itself).
pub(crate) const GOOGLE_SIGNIN_HELP: &str = "Sign in with `agents-cli login -i` or `gcloud auth application-default login`";

/// Does this row sign in with Google instead of a key? The row the daemon sent decides; an older daemon that sent
/// no row is looked up in this binary's catalog.
pub(crate) fn uses_google_signin(s: &ProviderState) -> bool {
    match &s.entry {
        Some(e) => e.uses_google_adc(),
        None => mlc_protocol::providers::entry_of(&s.id).is_some_and(|e| e.uses_google_adc()),
    }
}

/// The sign-in line of a Google sign-in row (`None` for every other provider). Signed in comes from
/// `keys.signed_in`; otherwise the daemon's note says why (signed out, no project, an expired grant).
pub(crate) fn signin(s: &ProviderState) -> Option<SignInLine> {
    if !uses_google_signin(s) {
        return None;
    }
    if let Some(si) = &s.keys.signed_in {
        let text = match si.account.as_deref().map(clean).filter(|a| !a.is_empty()) {
            Some(a) => format!("signed in as {a}"),
            None => "signed in".to_string(),
        };
        return Some(SignInLine { signed_in: true, text });
    }
    let note = s.note.as_deref().map(clean).filter(|n| !n.is_empty());
    // A daemon that says it only in the note: "Signed in as you@x · project p. Requests go to Vertex AI …".
    if let Some(rest) = note.as_deref().and_then(|n| n.strip_prefix("Signed in")) {
        let first = rest.split(". ").next().unwrap_or(rest).trim_end_matches('.');
        return Some(SignInLine { signed_in: true, text: format!("signed in{first}") });
    }
    let text = note.unwrap_or_else(|| format!("signed out. {GOOGLE_SIGNIN_HELP}."));
    Some(SignInLine { signed_in: false, text })
}

/// One line per Google sign-in row of `states`, after the table ("google-cloud  signed in as you@x · project p").
pub(crate) fn signin_lines(states: &[ProviderState]) -> String {
    let lines: Vec<(String, SignInLine)> = states.iter().filter_map(|s| signin(s).map(|l| (clean(&slug_of(&s.id)), l))).collect();
    if lines.is_empty() {
        return String::new();
    }
    let w = lines.iter().map(|(slug, _)| slug.chars().count()).max().unwrap_or(0);
    let mut out = format!("\n{}\n", bold("Google sign-in:"));
    for (slug, l) in lines {
        let text = if l.signed_in { green(&l.text) } else { yellow(&l.text) };
        out.push_str(&format!("  {slug:<w$}  {text}\n"));
    }
    out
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
    if let Some(l) = signin(&s) {
        line("sign-in", if l.signed_in { green(&l.text) } else { yellow(&l.text) });
        if s.id == ProviderId::Hosted(GOOGLE_CLOUD.into()) {
            for (key, value) in google_settings(c).await {
                let shown = match value {
                    Some(v) => clean(&v),
                    None => dim(google_default(key)),
                };
                line(&key.replace('_', " "), shown);
            }
        }
        return Ok(0);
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

/// The google-cloud settings `mlc providers set` writes (not `base_url`, which `show` prints from the keys), as
/// stored. A daemon that does not answer leaves them unknown (shown as their defaults).
async fn google_settings(c: &Client) -> Vec<(&'static str, Option<String>)> {
    let mut out = Vec::new();
    for key in settings::GOOGLE_CLOUD_KEYS.into_iter().filter(|k| *k != "base_url") {
        let v = match c.call(Request::GetSetting { key: settings::provider_config(GOOGLE_CLOUD, key) }).await {
            Ok(Response::Setting(Some(serde_json::Value::String(v)))) if !v.trim().is_empty() => Some(v),
            _ => None,
        };
        out.push((key, v));
    }
    out
}

/// What applies when a google-cloud setting is not set (docs/specs/gemini.md §3, §4).
fn google_default(key: &str) -> &'static str {
    match key {
        "project" => "not set: GOOGLE_CLOUD_PROJECT, else the quota project of your sign-in",
        "location" => "not set: GOOGLE_CLOUD_LOCATION, else global",
        "fallback_location" => "not set: us-central1",
        _ => "not set",
    }
}

/// The request `mlc providers set <provider> <key> [<value>|--clear]` sends. `value` `None` clears the setting.
pub(crate) fn config_request(id: &ProviderId, key: &str, value: Option<&str>) -> Result<Request> {
    let key = key.trim().to_lowercase().replace('-', "_");
    let value = value.map(str::trim);
    if value == Some("") {
        bail!("no value given: pass one, or --clear to go back to the default");
    }
    if key == "base_url" {
        if let Some(v) = value
            && !(v.starts_with("https://") || v.starts_with("http://"))
        {
            bail!("`{}` is not an address: it starts with https:// (or http:// for this machine)", truncate(&clean(v), 60));
        }
        return Ok(Request::SetProviderConfig { provider: id.clone(), base_url: Some(value.map(str::to_string)) });
    }
    let google = *id == ProviderId::Hosted(GOOGLE_CLOUD.into());
    if !google || !settings::GOOGLE_CLOUD_KEYS.contains(&key.as_str()) {
        let accepted = if google { settings::GOOGLE_CLOUD_KEYS.join(", ") } else { "base_url".to_string() };
        bail!("{} has no setting `{}`: it takes {accepted}", slug_of(id), truncate(&clean(&key), 40));
    }
    if let Some(v) = value {
        let ok = match key.as_str() {
            // Google project ids: lowercase letters, digits and hyphens (older ones may hold a domain and a colon).
            "project" => v.len() <= 100 && v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b':')),
            // `global` or a region such as `us-central1`.
            _ => v.len() <= 40 && v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        };
        if !ok {
            let what = if key == "project" { "a Google Cloud project id (like my-project-123)" } else { "a location (global, or a region like us-central1)" };
            bail!("`{}` is not {what}", truncate(&clean(v), 60));
        }
    }
    let json = value.map_or(serde_json::Value::Null, |v| serde_json::Value::String(v.to_string()));
    Ok(Request::SetSetting { key: settings::provider_config(GOOGLE_CLOUD, &key), value: json })
}

async fn set(ctx: &Ctx, c: &Client, provider: &str, key: &str, value: Option<&str>, clear: bool) -> Result<i32> {
    let id = parse_arg(provider)?;
    let value = match (value, clear) {
        (Some(v), false) => Some(v),
        (None, true) => None,
        _ => bail!("give a value, or --clear to go back to the default"),
    };
    let req = config_request(&id, key, value)?;
    c.call_ok(req).await?;
    let key = key.trim().to_lowercase().replace('-', "_");
    if ctx.json {
        out_json(&serde_json::json!({ "provider": id, "key": key, "value": value.map(str::trim) }));
    } else {
        match value {
            Some(v) => outln(&format!("{} {key} is now {}", slug_of(&id), clean(v.trim()))),
            None => outln(&format!("{} {key} is back to its default", slug_of(&id))),
        }
    }
    Ok(0)
}

/// `mlc providers enable-api google-cloud`: asks first (unless `--yes`), then the daemon turns the Vertex AI API on
/// with the owner's Google sign-in. Exit 0 when it is on, 1 otherwise.
async fn enable_api(ctx: &Ctx, c: &Client, provider: &str, yes: bool) -> Result<i32> {
    let id = parse_arg(provider)?;
    if !matches!(&id, ProviderId::Hosted(s) if s == GOOGLE_CLOUD || s == mlc_protocol::providers::GOOGLE_ADK) {
        bail!("only google-cloud (the Google sign-in) has an API to turn on; got {}", slug_of(&id));
    }
    let question = "turn the Vertex AI API on in your Google Cloud project, with your Google sign-in (Google may bill the project for what agents use)";
    if !crate::commands::confirm(ctx, question, yes).await? {
        eprintln!("Nothing changed.");
        return Ok(1);
    }
    if !ctx.json {
        eprintln!("Asking Google (this can take up to 2 minutes)…");
    }
    let a = match c.call(Request::EnableProviderApi { provider: id }).await? {
        Response::ApiEnabled(a) => a,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&a);
    } else {
        let mark = if a.is_on() { green("done:") } else { yellow("not done:") };
        outln(&format!("{mark} {}", clean(&a.message)));
        if let Some(link) = &a.link {
            outln(&format!("  {}", clean(link)));
        }
    }
    Ok(if a.is_on() { 0 } else { 1 })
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

    fn row(slug: &str) -> ProviderState {
        let e = mlc_protocol::providers::find(slug).expect("catalog row").clone();
        ProviderState {
            id: ProviderId::from_slug(slug),
            name: e.name.clone(),
            kind: e.kind,
            entry: Some(e),
            keys: Default::default(),
            reach: Reach::Unavailable,
            models: None,
            note: None,
        }
    }

    fn google(state: &str) -> ProviderState {
        let mut s = row(GOOGLE_CLOUD);
        s.keys.signin_available = true;
        match state {
            "in" => {
                s.reach = Reach::Subscription;
                s.keys.signed_in = Some(mlc_protocol::keys::SignIn { account: Some("you@example.com · project demo-1".into()), expires_ms: None });
            }
            "out" => s.note = Some("Sign in with `agents-cli login -i` or `gcloud auth application-default login`".into()),
            _ => s.note = Some("No Google Cloud project. Set one with `mlc providers set google-cloud project <id>`.".into()),
        }
        s
    }

    #[test]
    fn signin_lines_for_signed_in_signed_out_and_error() {
        let groq = row("groq");
        assert_eq!(signin(&groq), None, "a key row has no sign-in line");
        assert_eq!(signin_lines(&[groq]), "");

        assert_eq!(
            signin_lines(&[row("groq"), google("in")]),
            "\nGoogle sign-in:\n  google-cloud  signed in as you@example.com · project demo-1\n"
        );
        assert_eq!(
            signin_lines(&[google("out")]),
            "\nGoogle sign-in:\n  google-cloud  Sign in with `agents-cli login -i` or `gcloud auth application-default login`\n"
        );
        assert_eq!(
            signin_lines(&[google("error")]),
            "\nGoogle sign-in:\n  google-cloud  No Google Cloud project. Set one with `mlc providers set google-cloud project <id>`.\n"
        );
        // No note from the daemon: the command to run is still said.
        let mut bare = row(GOOGLE_CLOUD);
        bare.entry = None; // an old daemon: this binary's catalog decides
        assert_eq!(signin(&bare).unwrap().text, format!("signed out. {GOOGLE_SIGNIN_HELP}."));
        // The ADK row signs in the same way; slugs line up.
        let mut adk = row(mlc_protocol::providers::GOOGLE_ADK);
        adk.note = Some("Install the ADK runtime: `mlc adk install`".into());
        assert_eq!(
            signin_lines(&[google("in"), adk]),
            "\nGoogle sign-in:\n  google-cloud  signed in as you@example.com · project demo-1\n  google-adk    Install the ADK runtime: `mlc adk install`\n"
        );
        // A daemon that says "signed in" only in its note.
        let mut noted = google("out");
        noted.note = Some("Signed in as you@example.com · project demo-1. Requests go to Vertex AI with your Google sign-in, no key.".into());
        assert_eq!(signin(&noted), Some(SignInLine { signed_in: true, text: "signed in as you@example.com · project demo-1".into() }));
        noted.note = Some("Signed out: your Google sign-in expired.".into());
        assert!(!signin(&noted).unwrap().signed_in);
        // Daemon text is cleaned before it reaches the terminal.
        let mut evil = google("in");
        evil.keys.signed_in.as_mut().unwrap().account = Some("a\u{1b}[2Jb".into());
        assert_eq!(signin(&evil).unwrap().text, "signed in as a [2Jb");
    }

    #[test]
    fn providers_set_builds_the_right_request() {
        let cloud = ProviderId::Hosted(GOOGLE_CLOUD.into());
        let set = |key: &str, v: Option<&str>| config_request(&cloud, key, v);
        match set("project", Some(" yuzu-demo-123 ")).unwrap() {
            Request::SetSetting { key, value } => {
                assert_eq!(key, settings::GOOGLE_CLOUD_PROJECT);
                assert_eq!(value, serde_json::json!("yuzu-demo-123"));
            }
            other => panic!("{other:?}"),
        }
        match set("location", Some("us-central1")).unwrap() {
            Request::SetSetting { key, value } => assert_eq!((key.as_str(), value), (settings::GOOGLE_CLOUD_LOCATION, serde_json::json!("us-central1"))),
            other => panic!("{other:?}"),
        }
        match set("fallback-location", None).unwrap() {
            Request::SetSetting { key, value } => assert_eq!((key.as_str(), value), (settings::GOOGLE_CLOUD_FALLBACK_LOCATION, serde_json::Value::Null)),
            other => panic!("{other:?}"),
        }
        match set("base_url", Some("http://127.0.0.1:9000/v1")).unwrap() {
            Request::SetProviderConfig { provider, base_url } => assert_eq!((provider, base_url), (cloud.clone(), Some(Some("http://127.0.0.1:9000/v1".into())))),
            other => panic!("{other:?}"),
        }
        match config_request(&ProviderId::Hosted("firecrawl".into()), "base-url", None).unwrap() {
            Request::SetProviderConfig { base_url, .. } => assert_eq!(base_url, Some(None)),
            other => panic!("{other:?}"),
        }
        // Refusals say what is accepted.
        let e = set("region", Some("x")).unwrap_err().to_string();
        assert!(e.contains("project, location, fallback_location, base_url"), "{e}");
        let e = config_request(&ProviderId::Hosted("groq".into()), "project", Some("p")).unwrap_err().to_string();
        assert!(e.contains("takes base_url"), "{e}");
        assert!(set("project", Some("My Project")).is_err());
        assert!(set("location", Some("us central")).is_err());
        assert!(set("project", Some("  ")).is_err());
        assert!(set("base_url", Some("ftp://x")).is_err());
    }
}
