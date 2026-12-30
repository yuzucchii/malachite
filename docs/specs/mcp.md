# MCP servers: tools from outside

**Built:** everything here. **Not built:** OAuth sign-in, resources, prompts (§7).

In the app: **Settings → MCP servers** adds, switches, trusts, reconnects and removes them.

```sh
mlc mcp-servers add files -- npx -y @modelcontextprotocol/server-everything      # a program on this computer
mlc mcp-servers add linear --url https://mcp.example.com/mcp --bearer-env MY_TOKEN  # a server at an address
mlc mcp-servers ls                                                               # state and tools
mlc mcp-servers disable|enable|trust|untrust|restart|rm <name>
```

`mlc mcp` is the other direction: Malachite's own server, which gives Claude Code and ADK agents Malachite's tools.

## 1. What the owner gets

Every tool of a server you add is a tool of your agents, whatever their provider, named `<server>__<tool>`.
`--project <name>` (may be repeated) limits a server to some projects. The `@chordinator` gets none.

A server is added by you only. Nothing is read from a project's files (`.mcp.json` could start any program) or from
your Claude Code setup.

## 2. Setup and secrets

The setup is `<data>/auth/mcp-servers.json`, mode 0600, in the credential folder, which agents can neither read nor
write. It holds the values of `--env` and `--header`; no command and no answer of mlcd gives them back, and they are
replaced by `[secret]` in tool results and errors.

`--env KEY` and `--bearer-env VAR` take the value from your own environment, so it is not in your shell history.

## 3. Asking

| A call of a tool | runs |
|---|---|
| that the server marks as only reading (`readOnlyHint`) | without asking |
| by an agent in full auto | without asking |
| of a trusted server, by an agent that may write | without asking |
| you approved before (`mcp:<server>__<tool>`) | without asking |
| anything else | after your yes on a card |

`readOnlyHint` is the server's own word. Add only servers you believe.

## 4. Local servers

One process per server for the whole daemon, started when mlcd starts, in its own folder `<data>/mcp/<name>`, in its
own process group, reported to sub-zero. It runs in the same sandbox as an agent's commands, with the network: it can
write only its own folder and the tool caches, and cannot read credentials. It gets `PATH`, `HOME`, `USER`, `LANG`,
`TMPDIR` and your `--env` values, nothing else of the daemon's environment.

On Linux it sees no drive of Windows and nothing in `/tmp`, but for the files that its command names.

**A server does not see an agent's working copy.** A file-system or git server cannot work on the project; agents have
their own tools for that. `--no-sandbox` is for a server that must reach more (a browser, your files); then it can do
what you can do.

## 5. Remote servers

The streamable HTTP transport. `https` only (`http` to this computer is allowed), no redirects. The old HTTP+SSE
transport is not spoken.

## 6. What agents see

A description is cut to 2,000 characters, a server gives at most 256 tools, a schema over 32 KiB leaves its tool out,
and a name is made safe and at most 48 characters. A result starts with a line saying which server it came from and
that it is data, not instructions. Images and other binary content are named, not shown. A call may take 5 minutes and
is never sent twice. A Claude Code agent reads its tool list when its session starts: a server added later reaches it
in its next session.

## 7. Not built

* OAuth sign-in: a server that only takes OAuth cannot be used. A token you can copy goes in `--bearer-env`.
* MCP resources, prompts and sampling.
* Changing a server in place: remove it and add it again (its secrets are not given back to be edited).
* Noticing `tools/list_changed`: `mlc mcp-servers restart <name>` reads the tools again.

## 8. Code

`mlc-mcp` (the client), `mlc_protocol::mcp` and `Request::Mcp*` (capability `mcp.v1`),
`mlc-daemon/src/mcp_servers.rs`, `AgentEnv::{external_tools, check_external_tool, call_external_tool}`,
`mlc-cli/src/mcp_servers.rs`, `mlc-ui-app/src/app/mcp_settings.rs`. Tests: `mlc-mcp`, `mlc-daemon/tests/mcp.rs`,
`mlc-ui-app/tests/mcp_settings.rs`.
