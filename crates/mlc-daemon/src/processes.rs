//! `stop_process` (DECISIONS 406): an agent lists and stops what it started itself. sub-zero knows whose each process
//! is (by its tag and its ancestry) and does the stopping, so nothing here sends a signal and no pid of another agent
//! or of the owner can be reached.

use crate::core::Core;
use anyhow::{anyhow, bail, Result};
use mlc_protocol::subzero::*;
use mlc_protocol::AgentId;
use std::sync::Arc;

/// The loop the agent itself runs in (`claude`, an ADK runner), reported by its backend with the agent's lease, and
/// the bridge between it and the daemon: stopping one of those would end the turn that asks for it.
fn is_the_agent(p: &ProcInfo) -> bool {
    let program = |a: &String| a.rsplit('/').next().unwrap_or_default().to_string();
    let bridge = p.argv.first().map(program).as_deref() == Some("mlc") && p.argv.get(1).is_some_and(|a| a == "mcp");
    bridge || p.lifetime == LifetimeKind::Lease && p.tracked_via == TrackedVia::Registered
}

async fn started_by(core: &Arc<Core>, agent: AgentId) -> Result<Vec<ProcInfo>> {
    match crate::subzero::request(core, SzRequest::ListProcs { owner: Some(ProcOwner::Agent(agent)) }).await? {
        SzResponse::Procs(all) => {
            Ok(all.into_iter().filter(|p| !is_the_agent(p) && !matches!(p.state, ProcState::Terminating | ProcState::Exited { .. })).collect())
        }
        other => bail!("sub-zero answered {other:?}"),
    }
}

fn command(p: &ProcInfo) -> String {
    let line = p.argv.join(" ");
    let shown: String = line.chars().take(200).collect();
    format!("`{}{}`", shown.replace(['\n', '`'], " "), if line.chars().count() > 200 { "…" } else { "" })
}

pub(crate) async fn stop(core: &Arc<Core>, agent: AgentId, pid: Option<u32>) -> Result<String> {
    let mine = started_by(core, agent).await?;
    let list = || {
        // A program with its children is one line: stopping it stops them.
        let tops = mine.iter().filter(|p| !mine.iter().any(|q| q.key.pid == p.ppid));
        let lines: Vec<String> = tops.map(|p| format!("pid {}: {}, started {}", p.key.pid, command(p), crate::chordinator::ago(p.started_ms))).collect();
        if lines.is_empty() { "None of your programs is running.".to_string() } else { format!("Your programs that are running:\n{}", lines.join("\n")) }
    };
    let Some(pid) = pid else { return Ok(list()) };
    let p = mine.iter().find(|p| p.key.pid == pid).ok_or_else(|| anyhow!("{pid} is not a program you started and that still runs. {}", list()))?;
    crate::subzero::request(core, SzRequest::Kill { key: p.key }).await?;
    Ok(format!("Stopping {} (pid {pid}) and what it started.", command(p)))
}
