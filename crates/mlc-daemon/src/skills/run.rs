//! `skill_run`: one command of a LOADED skill (spec section 9.3).
//!
//! Refusals come first and are worded for the retry rules of section 7: held -> `HELD:`, blocked / denied /
//! changed on disk -> `DENIED:`, not loaded yet -> a plain error that tells the agent the next step. Then by kind:
//! a prompt or a reference answers text (always wrapped as untrusted skill content), a script runs through
//! `mlc_policy::check_skill_script` in the sandbox with the shelf read-only, network only when the owner granted it
//! AND the daemon allows it, and writes only to the working copy and the granted directories.

use super::{commands_line, mark_tampered, read_shelf, skill_dir};
use crate::core::{Core, RpcResult, blocking};
use mlc_agent::{AgentCtx, ToolReply, untrusted_skill_content};
use mlc_policy::skill_run::{SkillScriptSpec, check_skill_script};
use mlc_protocol::skills::*;
use mlc_protocol::*;
use std::io::Read;
use std::sync::Arc;

/// What a reference or a prompt command may answer at most.
const MAX_TEXT_BYTES: usize = 24 * 1024;

pub(crate) async fn run(core: &Arc<Core>, ctx: &AgentCtx, inv: SkillInvocation) -> RpcResult<ToolReply> {
    let name = inv.skill.as_str();
    let shelf = read_shelf(core, ctx.agent)?;
    let Some(rec) = shelf.into_iter().find(|r| r.entry.name == name) else {
        return Ok(ToolReply::error(format!("There is no skill `{name}` on your shelf. skill_list shows what you have.")));
    };
    match rec.entry.state {
        SkillState::Loaded => {}
        SkillState::Held => return Ok(ToolReply::held(hold::held_message(&format!("skill `{name}` (its load card)")))),
        SkillState::Blocked => {
            return Ok(ToolReply::denied(format!("{} skill `{name}` is blocked by the scan. Pick another approach or use ask_user.", hold::DENIED_PREFIX)));
        }
        SkillState::Denied => return Ok(ToolReply::denied(hold::denied_message(&format!("loading skill `{name}`"), rec.entry.reason.as_deref()))),
        SkillState::Proposed => {
            return Ok(ToolReply::error(format!("Skill `{name}` is not loaded: call submit_plan with skill=\"{name}\" (a short plan) first.")));
        }
        SkillState::Scanned | SkillState::Installed => {
            return Ok(ToolReply::error(format!("Skill `{name}` is not loaded: call skill_load name=\"{name}\" first, then submit_plan.")));
        }
    }
    let tampered_msg = format!("{} skill `{name}` changed after the owner approved it; it is switched off. Ask the owner (use ask_user).", hold::DENIED_PREFIX);
    if rec.entry.tampered {
        return Ok(ToolReply::denied(tampered_msg));
    }
    let (c, r2, agent) = (core.clone(), rec.clone(), ctx.agent);
    if blocking(move || Ok(super::check_pin(&c, agent, &r2))).await?.is_err() {
        mark_tampered(core, ctx.agent, name);
        return Ok(ToolReply::denied(tampered_msg));
    }
    let Some(cmd) = rec.entry.commands.iter().find(|c| c.name == inv.command) else {
        return Ok(ToolReply::error(format!("Skill `{name}` has no command `{}`. Commands: {}.", inv.command, commands_line(name, &rec.entry.commands))));
    };
    let dir = skill_dir(core, ctx.agent, name)?;
    match &cmd.kind {
        SkillCommandKind::Prompt { text } => Ok(ToolReply::done(untrusted_skill_content(name, Some(&inv.command), &cut_text(text.as_bytes())))),
        SkillCommandKind::Reference { path } => {
            let path = path.clone();
            let read = blocking(move || {
                let file = match mlc_skills::resolve_regular_file(&dir, &path) {
                    Ok(f) => f,
                    Err(e) => return Ok(Err(e)),
                };
                let mut buf = Vec::new();
                let f = mlc_skills::walk::open_regular(&file).map_err(|e| RpcError::internal(format!("read the reference: {e}")))?;
                f.take(MAX_TEXT_BYTES as u64 + 1).read_to_end(&mut buf).map_err(|e| RpcError::internal(format!("read the reference: {e}")))?;
                Ok(Ok(cut_text(&buf)))
            })
            .await?;
            Ok(match read {
                Ok(t) => ToolReply::done(untrusted_skill_content(name, Some(&inv.command), &t)),
                Err(e) => ToolReply::error(format!("the reference of command `{}` cannot be read: {e}", inv.command)),
            })
        }
        SkillCommandKind::Script { path } => script(core, ctx, &rec, &inv, path, &dir).await,
    }
}

fn cut_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= MAX_TEXT_BYTES {
        return text.into_owned();
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(cut)", &text[..end])
}

async fn script(core: &Arc<Core>, ctx: &AgentCtx, rec: &SkillRecord, inv: &SkillInvocation, path: &str, dir: &std::path::Path) -> RpcResult<ToolReply> {
    let args = match split_args(&inv.args) {
        Ok(a) => a,
        Err(e) => return Ok(ToolReply::error(format!("`args`: {e}"))),
    };
    let cfg = &core.cfg;
    let shelf_root = cfg.skills_dir();
    let mut spec = SkillScriptSpec::new(&rec.entry.name, dir, &shelf_root, path, &args, &rec.entry.granted, &ctx.workdir);
    spec.daemon_allows_network = cfg.allow_network;
    spec.sandboxed = cfg.sandbox;
    spec.state_dir = Some(cfg.sandbox_state_dir());
    spec.secret_paths = vec![cfg.auth_dir(), cfg.db_path()];
    spec.deny_unix_sockets = vec![cfg.socket.clone()];
    let plan = match check_skill_script(&spec) {
        Ok(p) => p,
        Err(e) => return Ok(ToolReply::error(format!("skill `{}` command `{}` was not run: {e}", rec.entry.name, inv.command))),
    };
    // It works in the agent's copy like a command does.
    let _uses = match crate::builds::enter(core, ctx, path, Some(&ctx.workdir)).await {
        Ok(u) => u,
        Err(e) => return Ok(ToolReply::error(format!("skill `{}` command `{}` was not run: {e:#}", rec.entry.name, inv.command))),
    };
    let used_network = plan.network;
    let result = plan.run().await;
    core.touch_agent_index(ctx.agent);
    let out = match result {
        Ok(o) => o,
        Err(e) => return Ok(ToolReply::error(format!("skill `{}` command `{}` could not start: {e}", rec.entry.name, inv.command))),
    };
    let mut text = format!("exit code {}{}{}\n", out.exit_code, if out.timed_out { " (timed out)" } else { "" }, if used_network { " (network on)" } else { "" });
    if !out.stdout.is_empty() {
        text.push_str(&format!("stdout:\n{}\n", out.stdout.trim_end()));
    }
    if !out.stderr.is_empty() {
        text.push_str(&format!("stderr:\n{}\n", out.stderr.trim_end()));
    }
    if out.truncated {
        text.push_str("(output was cut; the tail is kept)\n");
    }
    let wrapped = untrusted_skill_content(&rec.entry.name, Some(&inv.command), text.trim_end());
    Ok(if out.exit_code == 0 && !out.timed_out { ToolReply::done(wrapped) } else { ToolReply::error(wrapped) })
}
