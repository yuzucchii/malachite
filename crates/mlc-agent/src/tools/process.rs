//! `stop_process`: the agent's own programs that outlived the command that started them (a preview server). `kill` is
//! locked because it reaches every process of the owner; this one reaches only what the agent started itself, and the
//! supervisor, which knows whose a process is, does it ([`AgentEnv::stop_process`]).

use super::*;

pub(super) fn def_stop_process() -> ToolDef {
    def("stop_process",
        "Stop a program you started that still runs after its command ended (a dev server in the background). Without `pid` it lists yours. It reaches only your own; `kill` stays blocked.",
        obj(json!({ "pid": {"type": "integer", "minimum": 1, "description": "From the list. Omit to see the list."} }), &[]))
}

pub(super) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let pid = match input.get("pid").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or("`pid` is a number from the list (call this without `pid` to see it)")?),
    };
    env.stop_process(ctx, pid).await.map(ok).map_err(|e| format!("{e:#}"))
}
