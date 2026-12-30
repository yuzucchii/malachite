# Language servers: rust-analyzer and sourcekit-lsp

**Built:** everything here. **Not built:** other languages, rename and other edits, a page in the app.

```sh
rustup component add rust-analyzer                 # once, if it is missing
mlc setting lsp.swift_outside_sandbox true         # Swift only, read §3 first
```

## 1. What agents get

In a working copy with a `Cargo.toml`, `Package.swift`, `buildServer.json` or `compile_commands.json` at the top or one
folder down, agents of every provider get:

| Tool | Answers |
|---|---|
| `code_diagnostics {path}` | errors and warnings of the file |
| `code_definition {path, line, symbol}` | where the symbol is defined |
| `code_references {path, line, symbol}` | every use of it |
| `code_hover {path, line, symbol}` | type, signature and documentation |

They work on the agent's own working copy, so they see its edits. The first call in a project loads and checks it,
which can take minutes; after 4 minutes the answer comes with a note that the server is still working. The
`@chordinator` gets none.

## 2. The servers

One per agent and project folder, started by the first call, stopped after 10 minutes without one; at most 6 at once.
Each runs in its own process group and is reported to sub-zero. rust-analyzer is the one of the project's toolchain
(`rustup which`), so it shares the agent's build folder and its `cargo check` waits for the agent's own cargo, and the
other way round. rust-analyzer needs a lot of memory on a large workspace.

## 3. The sandbox

**rust-analyzer runs in the same sandbox as the agent's commands.** It must: it runs build scripts and macros. With the
network off for agents, dependencies that were never fetched cannot be.

**On Linux both run in it**, and the setting below has no effect.

**On macOS sourcekit-lsp cannot run in it.** SourceKit is an XPC service on macOS, and a process under `sandbox-exec` cannot use
it, whatever the profile allows. So Swift is off until you set `lsp.swift_outside_sandbox`. With it on, sourcekit-lsp
runs as you do. SwiftPM still evaluates `Package.swift` and runs plugins in its own sandbox, and macros run in the
compiler's; but those let code **read your files**, credentials included, and what it reads can come back to the agent
in a diagnostic. Switch it on if you accept that for the Swift code your agents write. `false` switches it off again.

## 4. Swift projects

Swift packages work as they are. References across files come from the index sourcekit-lsp builds in the background, so
the first answer can be incomplete. An Xcode project without a `Package.swift` needs a `buildServer.json` (made by
`xcode-build-server`).

## 5. Code

`mlc-lsp` (the client), `mlc-daemon/src/lsp.rs`, `AgentEnv::{language_servers, code_query}`. `MLC_RUST_ANALYZER` and
`MLC_SOURCEKIT_LSP` name another binary. Tests: `mlc-daemon/tests/lsp.rs`, against the real servers.
