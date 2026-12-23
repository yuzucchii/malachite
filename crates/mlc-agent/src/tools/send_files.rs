//! `send_files`: the shape of the arguments. The daemon checks the paths, copies the files into the receiver's inbox and
//! tells it (docs/specs/agentic-ui.md, "Files between agents").

use super::{TResult, ToolRun};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::SendFilesInput;
use serde_json::Value;

pub(crate) const SEND_FILES: &str = "send_files";

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let shape = "Send {\"to\":\"@name\",\"paths\":[str, ...],\"text\":str}";
    let mut input = input.clone();
    // One path as a plain string means what it says.
    if let Some(p) = input.get_mut("paths")
        && p.is_string()
    {
        *p = Value::Array(vec![p.take()]);
    }
    let req: SendFilesInput = serde_json::from_value(input).map_err(|e| format!("invalid arguments: {e}. {shape}"))?;
    if req.to.trim().trim_start_matches('@').is_empty() {
        return Err(format!("`to` names the agent that gets the files. {shape}"));
    }
    let r = env.send_files(ctx, req).await.map_err(|e| format!("{e:#}"))?;
    Ok(ToolRun::from_reply(r))
}
