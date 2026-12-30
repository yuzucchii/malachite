# Agents on a Grok subscription

**Built and in use:** everything here. **Not checked against xAI's servers, and what is missing:** §7.

The code cites this file. The facts of §2 were seen with the Grok CLI 1.0.106, with a made-up sign-in and a stand-in for its server.

```sh
grok login                        # once, by the owner; --device-auth without a browser
mlc providers show grok-cli       # is the program there, is somebody signed in
mlc agent spawn … --provider grok-cli
mlc usage refresh grok-cli
```

## 1. What it is

`hosted:grok-cli`, "Grok": an agent run by the official Grok CLI on the owner's subscription (SuperGrok, X Premium), the way
`mlc-claude-code` runs one with the `claude` CLI. Same rooms, same tools, same policy, and its limits in Settings → Usage.

The provider `xai` stays what it was: xAI's API, paid per token with a key. Plain "grok" still means that one.

Malachite never signs in for the owner and never opens the file of the sign-in. It asks whether the file is there and longer than the
`{}` that signing out leaves. The program itself reads it and renews it.

## 2. How the program is spoken to

`grok agent --no-leader [--model M] stdio`: the Agent Client Protocol, JSON-RPC with one message per line (`mlc-grok/src/acp.rs`).

| Message | What it does here |
|---|---|
| `initialize` | Its models and efforts. `authMethods` has `cached_token` only when somebody is signed in |
| `session/new`, `session/load` | Opens or resumes the session with the bridge `mlc mcp` as its only MCP server. `load` repeats the history before it answers; it is left out |
| `session/set_model`, `session/set_config_option` | Model, and effort as the nearest level that the model has |
| `session/prompt` | A turn. Images go along; other files are named after the text |
| `session/cancel` | The Stop button |
| `session/request_permission` | It asks. Only a tool of Malachite is allowed, and only once |
| `_x.ai/billing` | What the account has used |

* **Tools.** `_meta.agentProfile` of the session leaves the model two of Grok's tools, `search_tool` and `use_tool`, and through them it
  reaches Malachite's. A call is shown under the tool's own name, the look into the list is not shown. If the program asks for a tool of its
  own, the answer is no, and Grok then ends the turn; the turn says why.
* **The bridge** connects after the session is open. The first turn waits for it, at most 20 s: before that the model has no tools.
* **Errors.** `-32000` or HTTP 401: nobody is signed in. `-32003` or HTTP 429: the limit.

## 3. The process

One per agent, long-lived, in its own process group, tagged for sub-zero (signature `grok`).

* **Environment:** `PATH`, `HOME`, `LANG`, `TMPDIR` and the build variables of the task. No key: `XAI_*`, `GROK_*`, `MLC_*` and everything
  that looks like a credential is left out.
* **State:** `<data>/grok/agents/<agent>/home` is its `GROK_HOME`. Of the owner's `~/.grok` it uses only the sign-in (`GROK_AUTH_PATH`): not the
  settings, servers, hooks, skills or memory, nor those of Claude Code, Cursor and Codex, which it would read as well. No statistics are
  sent and it does not update itself. The folder goes with the agent.
* **Stop:** `session/cancel`, SIGKILL after 5 s; the next message starts it again and loads the session. At the end stdin is closed, then
  SIGTERM, then SIGKILL. Three crashes in 10 minutes refuse further turns.

## 4. The sandbox

That of an ADK agent, with the file of the sign-in writable: what the program renews has to be kept, or the owner would be signed out.

* macOS: the profile opens `auth.json` and what the program makes next to it (`auth.json.*`).
* Linux: the folder appears as `/run/malachite/grok-login`. What begins with `auth.json` can be read and written, everything else that is in it
  is covered. The program can make new files there, as a renewal does. Without a working sandbox no
  Grok agent starts, and Malachite says so.

Agents cannot read the sign-in with their tools: `mlc-policy` counts it as a secret.

## 5. Usage

`Backend::usage` (`docs/specs/usage.md` §4) starts the program without a session, asks `_x.ai/billing` and ends it. An agent that works asks once a
minute at the start of a turn, and when it is refused for the limit. The answer has a percentage and a period
(`creditUsagePercent`, `currentPeriod`), or, on older plans, amounts per month (`used`, `monthlyLimit`). No answer: no window, and the estimate stays.

## 6. Where things are

| Variable | Meaning |
|---|---|
| `MLC_GROK_BINARY` | The program, if it is not on the `PATH`, in `~/.grok/bin` or in `~/.local/bin` |
| `MLC_GROK_ACCOUNT_DIR` | A folder with a sign-in, asked before `GROK_HOME` and `~/.grok`; the first that has one is used. The Windows app sets it to the `.grok` of the Windows user, so one `grok login` counts for both |

Crate `mlc-grok` (`acp.rs` the messages, `backend.rs` the process), `mlc-daemon/src/grok.rs` (provider row, sandbox), `jail.rs` (`grok`).

## 7. Not checked, and missing

* With a real sign-in: what `_x.ai/billing` answers for each plan, and the words of a real limit.
* The renewal of a sign-in that lies on a Windows drive (`/mnt/c`): its locks and its replacing of the file.
* Images were sent to the stand-in only.
* A turn that Grok ends because it was refused a tool of its own does not go on by itself.
