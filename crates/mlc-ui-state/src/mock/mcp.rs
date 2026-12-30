//! The demo's MCP servers (Settings → MCP servers): adding one "connects" at once and finds two tools.

use mlc_protocol::{McpServerStatus, McpState, McpToolInfo, Request, Response};

use super::Db;

fn tools(server: &str) -> Vec<McpToolInfo> {
    vec![
        McpToolInfo { name: format!("{server}__search"), description: "Search.".into(), read_only: true },
        McpToolInfo { name: format!("{server}__create"), description: "Create an entry.".into(), read_only: false },
    ]
}

pub(super) fn handle(db: &mut Db, request: Request) -> Result<Response, String> {
    let list = &mut db.mcp;
    let at = |list: &Vec<McpServerStatus>, name: &str| list.iter().position(|s| s.name == name).ok_or_else(|| format!("there is no MCP server named `{name}`"));
    match request {
        Request::McpAdd { server: s } => {
            list.retain(|x| x.name != s.name);
            list.push(McpServerStatus {
                tools: tools(&s.name),
                env_names: s.env.keys().cloned().collect(),
                header_names: s.headers.keys().cloned().collect(),
                name: s.name,
                transport: s.transport,
                projects: s.projects,
                enabled: true,
                trust: s.trust,
                sandbox: s.sandbox,
                state: McpState::Ready,
            });
            list.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Request::McpRemove { name } => drop(list.remove(at(list, &name)?)),
        Request::McpSet { name, enabled, trust } => {
            let i = at(list, &name)?;
            let s = &mut list[i];
            s.trust = trust.unwrap_or(s.trust);
            if let Some(on) = enabled {
                s.enabled = on;
                s.state = if on { McpState::Ready } else { McpState::Off };
                s.tools = if on { tools(&s.name) } else { Vec::new() };
            }
        }
        Request::McpRestart { name } => drop(at(list, &name)?),
        _ => {}
    }
    Ok(Response::McpServers(list.clone()))
}
