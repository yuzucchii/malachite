# Decisions log

The owner was away while these were made. Each entry gives the decision and the reason for it.

1. **Anthropic goes through the official `claude` CLI running headless**, not Claude subscription OAuth.
   Anthropic's consumer terms allow Pro/Max OAuth tokens only in Claude Code and claude.ai.
   Third-party harnesses that reuse them have been blocked. Running `claude -p` keeps the subscription
   legitimate, and Malachite still controls permissions (`--permission-prompt-tool`) and collaboration
   (an MCP bridge to channels, the index and the VCS).
2. **OpenAI uses ChatGPT-subscription OAuth (Codex sign-in flow).** The endpoints and client id
   are kept in one constants table so they can be updated when OpenAI changes them. Check
   OpenAI's current terms for third-party use.
3. **xAI: no public subscription-OAuth flow for third parties was confirmed.** It is implemented through
   the generic OAuth/OpenAI-compatible path with an API-key fallback (`XAI_API_KEY`). This is the only
   exception to the subscription-only rule. Remove it if you want strict subscription-only.
4. **Own VCS with git at the edge.** A Mercurial-style changeset/manifest model is combined with
   Erlang-style branch actors, BLAKE3 content addressing, per-writer append-only packs and an op log.
   Git is used only to import a project and to export to a `malachite/<branch>` git branch, so your
   checked-out branch is never touched.
5. **Daemon + thin clients.** All state lives in `mlcd`. The CLI, the GPUI app and the Claude Code MCP
   bridge are clients of one Unix-socket protocol. This keeps the layers independent, lets several UIs
   attach at once, and means agents keep running when the window closes.
6. **Length-prefixed JSON on the wire.** It is easy to debug and fast enough for local IPC. It can be
   switched to MessagePack behind `mlc-protocol::wire` without touching callers.
7. **SQLite (WAL) for chat/metadata.** Code objects live in the VCS store, not in SQLite.
8. **`rm` is hard-locked; deletion goes through the VCS `delete_file` tool**, so every deletion can be
   undone. Unknown commands ask once, and "Allow always" is keyed on a normalized command signature per
   agent, category or global scope, so the same thing is never asked twice.
9. **TCC prompts are avoided by design.** Agents work in clones under Application Support (not
   TCC-protected). Only the daemon touches your project dir, and `script/sign-dev.sh` gives the daemon
   a stable code signature so one approval survives rebuilds. OAuth tokens go in 0600 files by default
   (Keychain is optional) because unsigned dev builds trigger a Keychain prompt on every rebuild.
10. **No gpui-component dependency.** gpui-component 1.0 targets a different gpui fork/feature set
    than the local `gpui/` checkout. The widget kit is built in-house on plain GPUI, which also keeps
    the layers composable.
11. **Runtime-compiled Metal shaders** (`gpui_platform/runtime_shaders`), because the Metal Toolchain is
    not installed. To build with precompiled shaders instead, run
    `xcodebuild -downloadComponent MetalToolchain` and remove the feature in the root `Cargo.toml`.
12. **The MVP favours function over polish** (per your instruction). The UI is functional and dense; the visual polish is
    deliberately minimal.
13. The DeepSeek Harness screenshot was deleted when you cancelled screenshots. The UI follows the general
    shape of that app instead: a session sidebar with a prominent "New" button, Chat/Trajectory tabs,
    a composer card with a permission-mode chip, and inline "context injected" / "turn failed" markers.
14. **Claude Code agents are confined as well**, after the security review. `claude` runs under its own
    Seatbelt profile that allows writes only to the workdir, temp dirs and claude's session state. It
    gets `--setting-sources user`, `--strict-mcp-config`, hooks disabled and bypass mode disabled, and
    it reaches Malachite only through a per-agent proxy socket that forwards that agent's tool calls.
    What's left (see README "Current limitations"): your own `~/.claude/settings.json` allow-rules still apply,
    and claude's own credentials stay readable inside its sandbox because it needs them to log in.
15. **Network stays on by default** for sandboxed commands, so package managers work. Turn it off per
    daemon config if you want agents to be fully offline.
16. Added to the protocol during integration: `Request::SetApiKey`, `Response::Exported { sha, git_ref }`.
