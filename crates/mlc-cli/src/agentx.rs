//! `mlc agent set|fire|rehire|summarize` (docs/specs/providers.md §5, §7–§9, §11). **Owner: package C2
//! (`cli-agent`).**
//!
//! `set`: model, effort (checked against what the model offers, with the choices listed on a mistake), thinking
//! on/off, fast mode, guardrail preset, summaries, key slot, spawning: one `UpdateAgent` with an `AgentPatch`.
//! `fire` / `rehire` / `summarize` are one request each. Also `mlc models --search --detail`, whose CAPS column,
//! `mlc capabilities` and `mlc helpers` live in [`caps`] (docs/specs/capabilities.md).

use crate::cli::AgentSetArgs;
use crate::commands::Ctx;
use crate::format::{parse_provider, table, tokens};
use crate::room::{resolve_agent, unexpected};
use crate::style::{bold, dim, red, yellow};
use crate::{out, out_json, outln};
use anyhow::Result;
use mlc_client::Client;
use mlc_protocol::tuning::{AgentTuning, CompactTuning, GuardrailPreset, Speed, StoredSummary, settings};
use mlc_protocol::{AgentPatch, ModelCaps, ModelInfo, PRAGMA, ProviderId, Request, Response, is_pragma};

// A path attribute because `lib.rs` is not this package's to edit.
#[path = "caps.rs"]
pub mod caps;

/// A mistake in what the user asked for: reported on stderr, exit code 2, nothing sent.
pub(crate) struct Usage(pub(crate) String);

fn usage(msg: impl Into<String>) -> Usage { Usage(msg.into()) }

pub(crate) async fn list_models(c: &Client, provider: Option<ProviderId>) -> Result<Vec<ModelInfo>> {
    match c.call(Request::ListModels { provider }).await? {
        Response::Models(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

// ───────────────────────────────── set ──────────────────────────────────────

/// `provider:model`. `custom:` and `hosted:` providers carry their own colon.
pub(crate) fn split_model(s: &str) -> Result<(ProviderId, String), Usage> {
    let s = s.trim();
    let first = s.find(':');
    let cut = match first {
        Some(i) if s.starts_with("custom:") || s.starts_with("hosted:") => s[i + 1..].find(':').map(|j| j + i + 1),
        other => other,
    };
    let Some(cut) = cut else { return Err(usage(format!("`{s}` is not provider:model (e.g. z-ai:glm-5.2)"))) };
    let (p, m) = (s.get(..cut).unwrap_or(""), s.get(cut + 1..).unwrap_or(""));
    if m.is_empty() {
        return Err(usage(format!("`{s}` names no model after the provider")));
    }
    Ok((parse_provider(p).map_err(usage)?, m.to_string()))
}

fn on_off_default(flag: &str, v: &str) -> Result<Option<bool>, Usage> {
    match v.trim().to_lowercase().as_str() {
        "on" | "true" | "yes" => Ok(Some(true)),
        "off" | "false" | "no" => Ok(Some(false)),
        "default" => Ok(None),
        other => Err(usage(format!("--{flag} takes on, off or default, not `{other}`"))),
    }
}

/// What a model offers for `--effort`, one per line with labels, for an error message.
fn choices_text(caps: &ModelCaps) -> String {
    let ch = caps.reasoning.choices();
    if ch.is_empty() {
        return "this model does not reason, so it has no effort levels (`pragma`, swarms of agents, works with any model that can call tools)".into();
    }
    let list: Vec<String> = ch.iter().map(|c| format!("  {} ({})", c.value, c.label)).collect();
    format!("this model offers:\n{}\n  pragma (Pragma: runs swarms of agents, uses much more)\n  default (the model's own)", list.join("\n"))
}

/// The one line printed when an agent is put on Pragma. On stderr, so `--json` output stays JSON.
pub(crate) fn pragma_notice() {
    eprintln!(
        "{}",
        yellow("Pragma starts many agents for one request and uses much more of your plan or credit than any other effort (`mlc workflow ls` shows them, `--effort default` turns it off).")
    );
}

/// What the effort request becomes: untouched, cleared, or a value checked against the model.
fn plan_effort(caps: &ModelCaps, a: &AgentSetArgs) -> Result<Option<Option<String>>, Usage> {
    if a.effort.is_some() && a.thinking.is_some() {
        return Err(usage("--effort and --thinking both set the same thing: give one"));
    }
    if let Some(e) = &a.effort {
        let e = e.trim().to_lowercase();
        if e == "default" {
            return Ok(Some(None));
        }
        // The harness's level, not the model's: the daemon says whether this agent may be on it.
        if is_pragma(Some(&e)) {
            return Ok(Some(Some(PRAGMA.into())));
        }
        if caps.reasoning.choices().iter().any(|c| c.value == e) {
            return Ok(Some(Some(e)));
        }
        let why = if matches!(e.as_str(), "off" | "none") && caps.reasoning.supported && !caps.reasoning.can_disable {
            "this model cannot be switched off".to_string()
        } else {
            format!("`{e}` is not an effort level of this model")
        };
        return Err(usage(format!("{why}; {}", choices_text(caps))));
    }
    let Some(t) = &a.thinking else { return Ok(None) };
    match on_off_default("thinking", t)? {
        None => Ok(Some(None)),
        Some(_) if !caps.reasoning.supported => Err(usage("this model does not think: there is nothing to switch")),
        Some(true) => Ok(Some(Some("on".into()))),
        Some(false) if !caps.reasoning.can_disable => {
            Err(usage(format!("this model always thinks and cannot be switched off; {}", choices_text(caps))))
        }
        Some(false) => Ok(Some(Some("none".into()))),
    }
}

/// The tuning the agent will have: its current one with the requested changes on top; `None` when nothing differs.
fn plan_tuning(caps: &ModelCaps, a: &AgentSetArgs, cur: &AgentTuning) -> Result<Option<AgentTuning>, Usage> {
    let mut t = cur.clone();
    if let Some(g) = &a.guardrails {
        t.guardrails = match g.trim().to_lowercase().as_str() {
            "default" => None,
            other => Some(other.parse::<GuardrailPreset>().map_err(usage)?),
        };
    }
    if let Some(f) = &a.fast {
        t.speed = match on_off_default("fast", f)? {
            None => None,
            Some(_) if caps.fast.is_none() => return Err(usage("this model has no fast mode")),
            Some(true) => Some(Speed::Fast),
            Some(false) => Some(Speed::Standard),
        };
    }
    if a.summaries.is_some() || a.summarize_at.is_some() {
        let mut ct: CompactTuning = t.compact.take().unwrap_or_default();
        if let Some(s) = &a.summaries {
            ct.enabled = on_off_default("summaries", s)?;
        }
        if let Some(p) = a.summarize_at {
            if !(10..=95).contains(&p) {
                return Err(usage(format!("--summarize-at takes a percentage from 10 to 95, not {p}")));
            }
            ct.threshold_pct = Some(p);
        }
        t.compact = (ct != CompactTuning::default()).then_some(ct);
    }
    if let Some(k) = &a.key {
        let k = k.trim();
        if k.is_empty() {
            return Err(usage("--key names a key slot, or `default`"));
        }
        t.key = (k != "default").then(|| k.to_string());
    }
    if let Some(s) = &a.spawn {
        t.spawn = on_off_default("spawn", s)?;
    }
    if let Some(raw) = &a.soul {
        t.soul = soul_arg(raw).map_err(|e| usage(format!("cannot read the soul: {e}")))?;
    }
    Ok((t != *cur).then_some(t))
}

/// Longest soul text read from stdin: far above the cap, so the daemon (not a pipe) decides what is cut.
const SOUL_STDIN_MAX: u64 = 64 * 1024;

/// What `--soul` asked for: `None` clears the soul, `Some` is the cleaned text. "-" reads stdin.
pub fn soul_arg(raw: &str) -> Result<Option<String>> {
    let text = if raw == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin().take(SOUL_STDIN_MAX).read_to_end(&mut buf)?;
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        raw.to_string()
    };
    if text.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    Ok(mlc_protocol::tuning::clean_soul(&text))
}

/// The first 60 characters of a soul on one line, for listings.
pub fn soul_snippet(t: &AgentTuning) -> Option<String> {
    let s = t.soul_text()?;
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut it = flat.chars();
    let head: String = it.by_ref().take(60).collect();
    Some(if it.next().is_some() { format!("{head}…") } else { head })
}

pub async fn set(ctx: &Ctx, c: &Client, a: AgentSetArgs) -> Result<i32> {
    match set_inner(ctx, c, &a).await? {
        Ok(()) => Ok(0),
        Err(Usage(m)) => {
            eprintln!("{} {m}", red("error:"));
            Ok(2)
        }
    }
}

async fn set_inner(ctx: &Ctx, c: &Client, a: &AgentSetArgs) -> Result<Result<(), Usage>> {
    let nothing = a.model.is_none()
        && a.effort.is_none()
        && a.thinking.is_none()
        && a.fast.is_none()
        && a.guardrails.is_none()
        && a.summaries.is_none()
        && a.summarize_at.is_none()
        && a.key.is_none()
        && a.spawn.is_none()
        && a.soul.is_none();
    if nothing {
        return Ok(Err(usage("nothing to change: give --model, --effort, --thinking, --fast, --guardrails, --summaries, --summarize-at, --key, --spawn or --soul")));
    }
    let agent = resolve_agent(c, &a.agent).await?;
    let switch = match a.model.as_deref().map(split_model).transpose() {
        Ok(s) => s,
        Err(u) => return Ok(Err(u)),
    };
    let (provider, model) = match &switch {
        Some((p, m)) => (p.clone(), m.clone()),
        None => (agent.spec.provider.clone(), agent.spec.model.clone()),
    };
    let catalog = list_models(c, Some(provider.clone())).await?;
    let info = catalog.iter().find(|m| m.id == model);
    if info.is_none() && switch.is_some() {
        return Ok(Err(usage(format!("{provider} has no model `{model}` (see `mlc models --search {model}`)"))));
    }
    // An agent on a model the list no longer carries still takes the settings that need no capabilities.
    let caps = info.map(|m| m.caps.clone()).unwrap_or_default();

    let mut patch = AgentPatch::default();
    if switch.is_some() {
        patch.provider = Some(provider.clone());
        patch.model = Some(model.clone());
    }
    let mut notes: Vec<String> = Vec::new();
    match plan_effort(&caps, a) {
        Ok(e) => patch.reasoning_effort = e,
        Err(u) => return Ok(Err(u)),
    }
    let pragma = is_pragma(patch.reasoning_effort.as_ref().and_then(|e| e.as_deref()));
    if pragma {
        crate::watch::need(c, mlc_protocol::build::caps::PRAGMA_V1)?;
    }
    // A switched model keeps the effort only if it offers it; Pragma is the agent's, whatever the model.
    if switch.is_some()
        && patch.reasoning_effort.is_none()
        && let Some(cur) = agent.spec.reasoning_effort.as_deref()
        && !is_pragma(Some(cur))
        && !caps.reasoning.choices().iter().any(|c| c.value == cur)
    {
        patch.reasoning_effort = Some(None);
        notes.push(format!("effort `{cur}` is not offered by {model}: back to its default"));
    }
    let mut tuning = match plan_tuning(&caps, a, &agent.spec.tuning) {
        Ok(t) => t,
        Err(u) => return Ok(Err(u)),
    };
    if switch.is_some() && caps.fast.is_none() && tuning.as_ref().unwrap_or(&agent.spec.tuning).speed.is_some() {
        let mut t = tuning.unwrap_or_else(|| agent.spec.tuning.clone());
        t.speed = None;
        tuning = Some(t);
        notes.push(format!("{model} has no fast mode: speed back to its default"));
    }
    patch.tuning = tuning;
    if patch.is_empty() {
        outln(&dim("already set that way"));
        return Ok(Ok(()));
    }

    let after = match c.call(Request::UpdateAgent { id: agent.id, patch: patch.clone() }).await? {
        Response::Agent(info) => info,
        other => return Err(unexpected(&other)),
    };
    if pragma {
        pragma_notice();
    }
    if ctx.json {
        out_json(&after);
        return Ok(Ok(()));
    }
    // The values below are read from the daemon's answer, so they are what the agent really has now.
    let line = |k: &str, v: String| outln(&format!("{} {v}", bold(&format!("{k}:"))));
    for n in &notes {
        outln(&dim(n));
    }
    if patch.model.is_some() {
        line("model", format!("{}:{}", after.spec.provider, after.spec.model));
    }
    if patch.reasoning_effort.is_some() {
        let req = after.spec.reasoning_effort.as_deref();
        line(
            "effort",
            match (req, caps.reasoning.current(req)) {
                _ if is_pragma(req) => "Pragma (runs swarms of agents in phases)".into(),
                (_, None) => "none (this model does not reason)".into(),
                (None, Some(eff)) => format!("default ({eff})"),
                (Some(_), Some(eff)) => eff,
            },
        );
    }
    let (was, now) = (&agent.spec.tuning, &after.spec.tuning);
    let word = |o: Option<bool>| match o {
        Some(true) => "on",
        Some(false) => "off",
        None => "default",
    };
    if was.guardrails != now.guardrails {
        let eff = now.guardrails.unwrap_or_else(|| GuardrailPreset::for_intelligence(caps.intelligence));
        line("guardrails", match now.guardrails {
            Some(g) => g.to_string(),
            None => format!("default ({eff} for this model unless Settings say otherwise)"),
        });
    }
    if was.speed != now.speed {
        line("fast", match now.speed {
            Some(Speed::Fast) => "on".into(),
            Some(Speed::Standard) => "off".into(),
            None => "default".into(),
        });
    }
    if was.compact != now.compact {
        let c = now.compact.clone().unwrap_or_default();
        line(
            "summaries",
            format!("{}, at {}", word(c.enabled), c.threshold_pct.map_or("the default threshold".into(), |p| format!("{p}% of the window"))),
        );
    }
    if was.key != now.key {
        line("key", now.key.clone().unwrap_or_else(|| "default".into()));
    }
    if was.spawn != now.spawn {
        line("spawn", word(now.spawn).into());
    }
    if was.soul != now.soul {
        line("soul", snippet_or_none(now));
    }
    Ok(Ok(()))
}

fn snippet_or_none(t: &AgentTuning) -> String { soul_snippet(t).unwrap_or_else(|| "none".into()) }

// ─────────────────────────── fire / rehire / summarize ───────────────────────

pub async fn fire(ctx: &Ctx, c: &Client, agent: &str, reason: Option<String>) -> Result<i32> {
    let a = resolve_agent(c, agent).await?;
    match c.call(Request::FireAgent { agent: a.id, reason: reason.clone() }).await? {
        Response::Ok | Response::Agent(_) => {}
        other => return Err(unexpected(&other)),
    }
    if ctx.json {
        out_json(&serde_json::json!({ "agent": a.id, "fired": true, "reason": reason }));
    } else {
        outln(&format!("fired @{}{}", a.spec.name, reason.map(|r| format!(": {r}")).unwrap_or_default()));
    }
    Ok(0)
}

pub async fn rehire(ctx: &Ctx, c: &Client, agent: &str) -> Result<i32> {
    let a = resolve_agent(c, agent).await?;
    match c.call(Request::RehireAgent { agent: a.id }).await? {
        Response::Ok | Response::Agent(_) => {}
        other => return Err(unexpected(&other)),
    }
    if ctx.json {
        out_json(&serde_json::json!({ "agent": a.id, "fired": false }));
    } else {
        outln(&format!("rehired @{}", a.spec.name));
    }
    Ok(0)
}

/// How long `mlc agent summarize` waits for the turn that makes the summary (one-shot commands end after 30 s).
const SUMMARY_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

async fn stored_summary(c: &Client, agent: mlc_protocol::AgentId) -> Result<Option<serde_json::Value>> {
    match c.call(Request::GetSetting { key: settings::agent_summary(&agent) }).await? {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// Turns the agent has finished (`None`: it is gone).
async fn turns_done(c: &Client, a: &mlc_protocol::AgentInfo) -> Result<Option<u32>> {
    match c.call(Request::ListAgents { category: Some(a.category) }).await? {
        Response::Agents(v) => Ok(v.into_iter().find(|x| x.id == a.id).map(|x| x.meta.stats.turns)),
        other => Err(unexpected(&other)),
    }
}

/// The request answers `Ok` before anything is summarized: it only asks, and the agent's next turn makes the summary.
/// So the summary is waited for (a new one in the agent's summary setting), or for that turn to end without one.
pub async fn summarize(ctx: &Ctx, c: &Client, agent: &str) -> Result<i32> {
    let a = resolve_agent(c, agent).await?;
    let before = stored_summary(c, a.id).await?;
    let (turns, idle) = (a.meta.stats.turns, matches!(a.state, mlc_protocol::AgentState::Idle));
    match c.call(Request::SummarizeAgent { agent: a.id }).await? {
        Response::Ok | Response::Agent(_) => {}
        other => return Err(unexpected(&other)),
    }
    let deadline = tokio::time::Instant::now() + SUMMARY_WAIT;
    let fresh = loop {
        // The turn's end is read before the summary: a summary is stored before its turn ends, so a turn seen ended
        // with the old summary still there made none. A busy agent summarizes in its next turn, not this one.
        let ended = idle && turns_done(c, &a).await?.is_none_or(|n| n > turns);
        let now = stored_summary(c, a.id).await?;
        if now.is_some() && now != before {
            break now;
        }
        if ended {
            break None;
        }
        if !idle || tokio::time::Instant::now() >= deadline {
            if ctx.json {
                out_json(&serde_json::json!({ "agent": a.id, "summary": null, "pending": true }));
            } else if !idle {
                outln(&dim(&format!("@{} is working: it summarizes its earlier conversation in its next turn, and its room shows when", a.spec.name)));
            } else {
                outln(&dim(&format!("@{} is still writing the summary; its room shows when it is done", a.spec.name)));
            }
            return Ok(0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let stored = fresh.and_then(|v| serde_json::from_value::<StoredSummary>(v).ok());
    if ctx.json {
        out_json(&serde_json::json!({ "agent": a.id, "summary": stored }));
        return Ok(0);
    }
    match stored {
        Some(s) => {
            let saved = s.replaced_tokens.saturating_sub(s.tokens as u64);
            outln(&dim(&format!(
                "@{}: summary {}, {} tokens in place of {}",
                a.spec.name,
                s.generation,
                tokens(s.tokens as u64),
                tokens(s.tokens as u64 + saved)
            )));
            outln(&s.text);
        }
        None => outln(&dim(&format!("@{} has nothing to summarize yet", a.spec.name))),
    }
    Ok(0)
}

// ───────────────────────────────── models ────────────────────────────────────

fn thinking_kind(caps: &ModelCaps) -> &'static str {
    let r = &caps.reasoning;
    if !r.supported {
        "none"
    } else if !r.can_disable {
        "mandatory"
    } else {
        "switch"
    }
}

fn effort_text(caps: &ModelCaps) -> String {
    let r = &caps.reasoning;
    if !r.supported {
        return "-".into();
    }
    // A model without levels is a switch only when it can be switched off; one that always thinks is just "on".
    let mut s = match (r.efforts.is_empty(), r.can_disable) {
        (true, true) => "on/off".to_string(),
        (true, false) => "on".to_string(),
        (false, _) => r.efforts.join(" "),
    };
    if r.can_disable && !r.efforts.is_empty() {
        s.push_str(", off ok");
    }
    s
}

fn price_text(caps: &ModelCaps) -> String {
    let Some(p) = &caps.price else { return "?".into() };
    if p.is_free() {
        return "free".into();
    }
    let f = |v: Option<f64>| v.map_or("?".to_string(), |v| format!("${}", format!("{v:.2}").trim_end_matches('0').trim_end_matches('.')));
    format!("{} / {}", f(p.input), f(p.output))
}

/// `mlc models` with `--search` or `--detail`: capabilities (CAPS, resolved with what Malachite provides now), effort
/// levels, price, intelligence, fast mode. An mlcd too old for capabilities gets the TOOLS and VISION columns instead.
pub async fn models(ctx: &Ctx, c: &Client, provider: Option<ProviderId>, search: Option<String>, detail: bool) -> Result<i32> {
    let mut list = list_models(c, provider).await?;
    if let Some(q) = search.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        let q = q.to_lowercase();
        list.retain(|m| [m.id.clone(), m.display_name.clone(), m.provider.to_string()].iter().any(|f| f.to_lowercase().contains(&q)));
    }
    if ctx.json {
        out_json(&list);
        return Ok(0);
    }
    if list.is_empty() {
        eprintln!("{}", dim("no models match"));
        return Ok(0);
    }
    let services = if detail { caps::table_services(c).await } else { None };
    let yn = |b: bool| if b { "yes".to_string() } else { dim("no") };
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|m| {
            let mut row = vec![m.provider.to_string(), bold(&m.id), m.display_name.clone(), tokens(m.context_window as u64)];
            if detail {
                let caps = &m.caps;
                row.extend([effort_text(caps), thinking_kind(caps).to_string()]);
                match &services {
                    Some(s) => row.push(caps::compact(&m.provider, &caps::resolve_listed(m, s))),
                    None => row.extend([caps.tools.map_or(dim("?"), yn), yn(caps.vision)]),
                }
                row.extend([
                    price_text(caps),
                    caps.intelligence.map_or("?".to_string(), |i| format!("{i:.0}")),
                    caps.fast.as_ref().map_or(dim("no"), |f| f.note.clone().unwrap_or_else(|| "yes".into())),
                ]);
            } else {
                row.push(yn(m.supports_reasoning));
            }
            row
        })
        .collect();
    let header: &[&str] = match (detail, services.is_some()) {
        (true, true) => &["PROVIDER", "MODEL", "NAME", "CONTEXT", "EFFORT", "THINKING", "CAPS", "$/M IN / OUT", "IQ", "FAST"],
        (true, false) => &["PROVIDER", "MODEL", "NAME", "CONTEXT", "EFFORT", "THINKING", "TOOLS", "VISION", "$/M IN / OUT", "IQ", "FAST"],
        (false, _) => &["PROVIDER", "MODEL", "NAME", "CONTEXT", "REASONING"],
    };
    out(&table(header, &rows));
    if services.is_some() {
        outln("");
        outln(&caps::legend());
    }
    Ok(0)
}
