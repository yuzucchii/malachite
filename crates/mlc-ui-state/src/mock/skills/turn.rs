//! Scripted agent turns for prompts that name a skill, a plan, a question or a kind of file (`--mock`: type
//! "install the skill example/pdf-notes and load it", "make a plan", "ask me a question", "send an image", "audio",
//! "video", "pdf", "csv", "zip" or "all the files"). Anything else runs the usual fake turn.

use super::*;
use crate::mock::{Halt, Turn};
use serde_json::json;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Media {
    Image,
    Audio,
    Video,
    Pdf,
    Csv,
    Json,
    Zip,
}

fn words(text: &str) -> Vec<String> {
    text.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(str::to_string).collect()
}

fn has(w: &[String], any: &[&str]) -> bool { w.iter().any(|x| any.contains(&x.as_str())) }

/// What the prompt asks for in files.
fn media_wanted(w: &[String]) -> Vec<Media> {
    if has(w, &["media", "attachments", "everything"]) || (has(w, &["files"]) && has(w, &["all", "every", "each"])) {
        return vec![Media::Image, Media::Audio, Media::Video, Media::Pdf, Media::Csv, Media::Json, Media::Zip];
    }
    let mut out = Vec::new();
    for (m, names) in [
        (Media::Image, &["image", "images", "picture", "poster", "photo", "png"][..]),
        (Media::Audio, &["audio", "sound", "voice", "chime", "mp3", "wav"]),
        (Media::Video, &["video", "clip", "mp4"]),
        (Media::Pdf, &["pdf", "report"]),
        (Media::Csv, &["csv", "spreadsheet", "table"]),
        (Media::Json, &["json"]),
        (Media::Zip, &["zip", "archive"]),
    ] {
        if has(w, names) {
            out.push(m);
        }
    }
    out
}

/// `owner/repo` or a URL in the prompt.
fn source_in(text: &str) -> String {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | '"' | '\'' | '`' | '(' | ')')))
        .find(|t| t.contains("github.com/") || (t.matches('/').count() == 1 && !t.starts_with('/') && !t.ends_with('/') && t.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))))
        .map(str::to_string)
        .unwrap_or_else(|| "example/pdf-notes".into())
}

/// `Some(result)` when the prompt is one of the scripted ones.
pub(in crate::mock) fn scripted_turn(t: &Turn<'_>, info: &AgentInfo, user_text: &str) -> Option<Result<(), Halt>> {
    let w = words(user_text);
    let media = media_wanted(&w);
    if w.iter().any(|x| x == "skill" || x == "skills") {
        Some(skill_turn(t, user_text, has(&w, &["load", "use", "loaded"])))
    } else if has(&w, &["plan", "propose"]) {
        Some(card_turn(t, info, "submit_plan", json!({"goal": "Split the status command into small modules"}), || DecisionKind::Plan { plan: seed::plan_example() }, "I wrote a plan. It needs your OK before I touch any file."))
    } else if has(&w, &["question", "questions", "ask_user", "form", "survey"]) {
        Some(card_turn(t, info, "ask_user", json!({"title": "Before I start the survey"}), || DecisionKind::Form { form: seed::form_example() }, "A few questions first. Answer them in the card and I carry on."))
    } else if !media.is_empty() {
        Some(media_turn(t, &media))
    } else {
        None
    }
}

fn thinking(t: &Turn<'_>, what: &str) -> Result<(), Halt> {
    t.set_state(AgentState::Thinking)?;
    t.stream(what, true)?;
    Ok(())
}

fn finish(t: &Turn<'_>, text: &str) -> Result<(), Halt> {
    t.set_state(AgentState::Thinking)?;
    t.stream(text, false)?;
    t.push(Part::Usage { input_tokens: 2210, output_tokens: 180, cached_tokens: 1400 })?;
    Ok(())
}

fn tool_call(t: &Turn<'_>, id: &str, name: &str, input: serde_json::Value) -> Result<(), Halt> {
    t.set_state(AgentState::RunningTool { name: name.into() })?;
    t.push(Part::ToolCall { call_id: id.into(), name: name.into(), input })?;
    t.sleep(t.delay * 4)
}

fn tool_result(t: &Turn<'_>, id: &str, out: &str, is_error: bool) -> Result<(), Halt> {
    t.push(Part::ToolResult { call_id: id.into(), output: out.into(), is_error })?;
    Ok(())
}

/// `submit_plan` / `ask_user`: the tool answers at once, the card waits above the composer.
fn card_turn(t: &Turn<'_>, info: &AgentInfo, tool: &str, input: serde_json::Value, kind: impl FnOnce() -> DecisionKind, closing: &str) -> Result<(), Halt> {
    thinking(t, "This needs the owner's answer first. The tool does not block: I post the card and end my turn.")?;
    tool_call(t, "call_card", tool, input)?;
    let inner = t.live()?;
    // The card's message is this turn's own: the part goes through the turn, not a second message.
    let dec = inner.add_decision(&mut inner.db.lock(), info, kind(), 0);
    tool_result(t, "call_card", "HELD: waiting for the owner, the card is posted. Do other work or end your turn.", false)?;
    t.push(Part::Decision { decision: dec.id, class: dec.kind.class(), title: dec.title() })?;
    finish(t, closing)
}

fn skill_turn(t: &Turn<'_>, user_text: &str, load: bool) -> Result<(), Halt> {
    let source = source_in(user_text);
    thinking(t, "Install the skill first: copy it, scan it, run nothing. Then read the scan before I ask to load it.")?;
    tool_call(t, "call_install", "skill_install", json!({ "source": source }))?;
    let inner = t.live()?;
    let installed = {
        let mut db = inner.db.lock();
        inner.handle_skills(&inner, &mut db, Request::SkillInstall { agent: t.agent, source: source.clone(), subdir: None, load: false })
    };
    let entry = match installed {
        Ok(Response::Skills(list)) => list.into_iter().next(),
        Ok(_) => None,
        Err(e) => {
            tool_result(t, "call_install", &e, true)?;
            return finish(t, &format!("I could not install `{source}`: {}", e.split(": ").last().unwrap_or(&e)));
        }
    };
    let Some(entry) = entry else { return finish(t, "Nothing was installed.") };
    tool_result(
        t,
        "call_install",
        &format!("Installed {}: {}, {} findings, {} commands. Nothing was executed.", entry.name, entry.risk.label(), entry.findings, entry.commands.len()),
        false,
    )?;
    if entry.state == SkillState::Blocked {
        return finish(t, &format!("`{}` is **blocked**: the scan found harmful things in it. I will not load it. You can look at the findings in the Skills panel; overriding is your call.", entry.name));
    }
    if !load {
        return finish(t, &format!("`{}` is on my shelf ({}). Say *load* when you want me to use it. Loading cannot be undone for me.", entry.name, entry.risk.label()));
    }
    tool_call(t, "call_load", "skill_load", json!({ "name": entry.name }))?;
    let name = entry.name.clone();
    {
        let mut db = inner.db.lock();
        if let Err(e) = inner.request_load(&inner, &mut db, t.agent, &name, false) {
            drop(db);
            tool_result(t, "call_load", &e, true)?;
            return finish(t, "I could not start the load.");
        }
    }
    // The plan comes a moment later; wait for it here so the answer below is true.
    let started = Instant::now();
    let state = loop {
        let state = inner.db.lock().skills.skill(t.agent, &name).map(|d| d.entry.state);
        match state {
            Some(SkillState::Proposed) if started.elapsed() < Duration::from_secs(3) => t.sleep(Duration::from_millis(25))?,
            Some(s) => break s,
            None => break SkillState::Scanned,
        }
    };
    let decision = inner.db.lock().skills.skill(t.agent, &name).and_then(|d| d.entry.decision);
    match state {
        SkillState::Held => {
            tool_result(t, "call_load", "HELD: the plan is submitted and the card waits for the owner. Its commands stay inert until then.", false)?;
            if let Some(id) = decision {
                let title = format!("Load skill {name}");
                t.push(Part::Decision { decision: id, class: DecisionClass::SkillGrant, title })?;
            }
            finish(t, &format!("`{name}` asks for more than nothing, so one card is waiting for you. Until you answer I keep working without it."))
        }
        SkillState::Loaded => {
            tool_result(t, "call_load", &format!("Loaded {name} (harmless, no grants)."), false)?;
            finish(t, &format!("`{name}` is loaded and stays loaded for me. Its commands are in the composer as `/{name}:run`."))
        }
        _ => {
            tool_result(t, "call_load", "The load did not go through.", true)?;
            finish(t, "The load did not go through.")
        }
    }
}

fn media_turn(t: &Turn<'_>, wanted: &[Media]) -> Result<(), Halt> {
    thinking(t, "Make the files in my working copy, then send_media puts each one in the chat.")?;
    for (i, m) in wanted.iter().enumerate() {
        let n = i as u32;
        let (name, data) = match m {
            Media::Image => (format!("poster-{i}.png"), fixtures::landscape(n)),
            Media::Audio => ("chime.wav".to_string(), fixtures::chime()),
            Media::Video => ("clip.mp4".to_string(), fixtures::clip_stub()),
            Media::Pdf => ("report.pdf".to_string(), fixtures::pdf()),
            Media::Csv => ("table.csv".to_string(), fixtures::csv()),
            Media::Json => ("data.json".to_string(), fixtures::json()),
            Media::Zip => ("pack.zip".to_string(), fixtures::zip()),
        };
        let id = format!("call_media_{i}");
        tool_call(t, &id, "send_media", json!({ "path": format!("out/{name}") }))?;
        let inner = t.live()?;
        let attachment = {
            let mut db = inner.db.lock();
            add_fixture(&mut db, &name, data)
        };
        tool_result(t, &id, &format!("Sent {name} ({}, {})", attachment.mime, mlc_protocol::attachment::human_size(attachment.size)), false)?;
        t.push(Part::Attachment { attachment })?;
    }
    finish(t, if wanted.len() == 1 { "Here it is." } else { "Here they are, one file per row." })
}
