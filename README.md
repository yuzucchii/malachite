# Malachite

Malachite is a multi-agent coding harness for macOS. You run several coding agents side by side
on your projects. Each agent works in its own copy of the code on its own branch, and you watch
and steer them from a desktop app or a CLI.

It is organized like a small Discord server:

```
Project (category)   = a directory on disk + Malachite's own VCS repo + a code index
├── # channel        a chat room; usually one agent lives in it
├── ▤ forum          each post is its own room: handy for "one agent per task"
└── …                every agent can read every room of its own project, never other projects
```

Pieces:

| Binary      | Crate          | What it is                                                                  |
|-------------|----------------|-----------------------------------------------------------------------------|
| `mlcd`      | `mlc-daemon`   | The daemon. It owns all state (SQLite, VCS, index, agents) and serves a Unix socket. |
| `mlc`       | `mlc-cli`      | Command-line client; it also serves as the MCP bridge for Claude Code agents. |
| `malachite` | `mlc-ui-app`   | GPUI desktop client.                                                        |

Agents keep running when you close the window. The app and the CLI are just clients of `mlcd`.

Models:

* **OpenAI**: ChatGPT-subscription sign-in (the Codex "Sign in with ChatGPT" flow).
* **Anthropic**: by default through the official `claude` CLI (Claude Code) running headless, with
  your own `claude` login. Malachite never reads or reuses Claude subscription credentials. An Anthropic API key
  or OpenRouter can run Claude too.
* **OpenRouter** (one key, every model it lists) and **135 providers' own APIs** (86 have one Malachite knows):
  API keys. See [Providers and keys](#providers-and-keys).
* **xAI** and **custom OpenAI-compatible** providers: API key.
* **`custom:mock`**: a built-in echo backend that needs no account. Use it to try everything out.

Design notes are in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md). Decisions made while the owner
was away are in [`docs/DECISIONS.md`](docs/DECISIONS.md).

## Build

Requirements: macOS (Apple Silicon or Intel) and a recent stable Rust toolchain (edition 2024).
GPUI is a git submodule (`gpui/`, pinned zed-industries/gpui commit) consumed through path dependencies:
clone with `git clone --recursive`, or run `git submodule update --init` after cloning.
Metal shaders are compiled at runtime, so the Metal Toolchain is not needed.

```sh
cargo build --release -p mlc-daemon -p mlc-cli -p mlc-ui-app
# → target/release/{mlcd,mlc,malachite}
```

Keep the three binaries in the same directory: `mlc` and `malachite` start the `mlcd` next to
them (or one on `PATH`), and `mlcd` gives Claude Code the `mlc` next to it as its MCP server.

Optional: `script/sign-dev.sh [--release]` signs the binaries with a stable identity, so macOS
privacy approvals survive rebuilds.

Build identity: every binary knows its version, commit and channel. `mlc --version` prints one line and
`<binary> --build-info` (`mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero`) prints the full identity as JSON
without starting anything. The commit and channel come only from the environment variables `MLC_GIT_COMMIT` and
`MLC_CHANNEL` at compile time (`script/release.sh` sets them); a plain `cargo build` says `dev`. There is deliberately
no build script that asks git, because that would rebuild the workspace after every commit.

Development commands:

```sh
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run -p mlc-ui-app --bin malachite -- --mock   # UI on in-memory demo data, no daemon
```

## Data and configuration

Everything lives in one data dir: `~/Library/Application Support/malachite`, or `$MLC_HOME` if
set. It holds the SQLite database, the daemon socket and log, OAuth tokens and API keys (0600 files), the
optional `policy.toml`, and for each project its VCS store, code index and the agents' working
copies. `releases/`, `updates/` and `backups/` hold installed releases, the update state and database snapshots
taken before a migration (see Updating). `MLC_SOCKET` overrides the socket path.

Useful environment variables:

| Variable              | Effect                                                         |
|-----------------------|----------------------------------------------------------------|
| `MLC_HOME`            | Data dir (use a temp dir for experiments and tests).           |
| `MLC_SOCKET`          | Daemon socket path.                                            |
| `MLC_NO_AUTOSTART=1`  | `mlc` does not start `mlcd` by itself.                         |
| `MLC_UI_MOCK=1`       | `malachite` uses in-memory mock data (same as `--mock`).        |
| `MLC_TOKEN_STORE=keychain` | Keep OAuth tokens in the macOS Keychain instead of files. |
| `XAI_API_KEY`         | Fallback API key for xAI (other providers: see below).         |
| `MLC_SHELL_HOME`      | Read provider keys from this directory's shell files (a run whose `MLC_HOME` is not the default data dir does not read your real ones). |
| `RUST_LOG`            | Log filter for `mlcd` and `malachite`.                         |

## Updating

Malachite can keep itself up to date from a feed of **signed releases**. It does not use Apple notarization and
nothing depends on it. A release is a set of files (`mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero`, optional
assets) plus a `release.json` manifest with the SHA-256 of every file and an Ed25519 signature over it. The public
keys are compiled into every binary (`release/trusted-keys.json`). Details: `docs/specs/updates.md`; the maintainer's
side: `docs/RELEASING.md`.

How it works:
* `mlcd` (or `mlc update`) checks the feed, downloads what changed, verifies the signature, expiry, platform, that the
  version is not older than anything seen before, and every file's size and hash, and installs it into
  `$MLC_HOME/releases/<version>+<commit>/`. Nothing downloaded runs before it verifies.
* By default a person applies it (`mlc update apply`, or the Apply button in Settings → Updates & About, which also
  shows what runs and whether it is signed). `sub-zero` then lets busy agents finish (up to `updates.drain_minutes`),
  restarts `mlcd`, checks that the new one is healthy, and goes back to the old release, with a database backup
  restored if needed, when it is not. `mlc update rollback` goes back by hand.
* The database is copied to `backups/` before any migration. A custom UI you staged is kept when it still fits the
  new release and otherwise replaced by the shipped one (the custom build is kept, marked stale).
* Files Malachite ships and you may edit (`routing.toml`, `agents/chordinator.md`) are merged with the new default; if
  they cannot be, your file stays and the new one is written next to it as `<file>.new`.

**Remote updates are off until two things exist: a feed and a trusted key.** There is no feed URL compiled in, and
`release/trusted-keys.json` ships empty until the maintainer publishes a key, so an unmodified checkout cannot verify
a remote release. They also apply only to an installed layout (`releases/current` exists); a `target/release` setup
keeps working as before. To try the flow with your own build: `mlc update install-local target/release` imports it as an
unsigned *local* release (never from the network), and `mlc update apply` switches to it. From then on sub-zero runs
the binaries under `releases/current`, so a rebuild changes nothing until you import it again.

Settings (`mlc setting <key> <value>`, read when used, no restart needed):

| Setting                 | Values                                  | Default |
|-------------------------|-----------------------------------------|---------|
| `updates.url`           | `https://…` feed base, or `file:///dir` | unset (updates off) |
| `updates.channel`       | `stable`, `beta`                        | `stable` |
| `updates.check`         | `daily`, `startup`, `never`             | `daily` (at start and about every 6 hours) |
| `updates.apply`         | `ask`, `when-idle`                      | `ask` |
| `updates.drain_minutes` | 0 to 30                                 | 10 |

`mlc update status|check|download` work without `mlcd` (the feed can also come from `MLC_UPDATE_URL` or, for a
directory laid out like the feed, `MLC_UPDATE_FEED_DIR`). `mlc version` shows this `mlc`, `mlcd` and sub-zero and
whether they fit each other; the app shows a banner when they do not (for example an `mlcd` that predates a feature
the app uses) with the button that fixes it.

Verifying a release yourself:
* `mlc update keys` prints the trusted key ids and fingerprints. Compare them with the fingerprints the maintainer
  publishes **out of band** (release notes, project page), not with anything in the download.
* `mlc update verify <release-dir>` does what the updater does: signature, expiry, every file's size, hash and
  embedded identity. `--gpg <fingerprint-file>` also runs `gpg --verify release.json.asc` and requires the signer to be
  one of the fingerprints in the file; that is a second check, the app never relies on GPG.
* `shasum -a 256` of a file against `release.json` or `SHA256SUMS` works too. A browser download is quarantined by
  macOS; files the updater fetches are not, and the quarantine flag is removed only after they verify.

Not built yet: updating `subzero` itself (a release carries one; `mlc subzero install` re-points the LaunchAgent,
which is a step you take), merging a new default UI into a customised Rust UI, and GPG verification inside the app.

## Providers and keys

**Two ways to reach a model.** *OpenRouter* is a gateway: one key reaches every model it lists (about 480 models,
135 providers). *Direct providers* are reached with their own key and their own API: 86 of those 135 have a documented
first-party API that Malachite knows (Together, Groq, DeepSeek, Z.AI, Mistral, Cerebras, Anthropic, ...); the others are
reached through OpenRouter only. A model chosen under one provider stays on it: Malachite never quietly retries on the
other path, because model ids and accounts differ. Providers are written `openrouter`, `hosted:<slug>` or just the slug
(`groq`, `z-ai`).

```sh
mlc keys set openrouter -                 # reads the key from stdin, so it stays out of your shell history
mlc keys set deepseek - --label work      # a second key for the same provider: `--label`, then `mlc keys use deepseek work`
mlc keys ls                               # which providers have keys (only the last four characters are shown)
mlc keys test openrouter                  # one cheap authenticated call; also reports OpenRouter credit
mlc providers ls                          # every provider: reached directly, through OpenRouter, or not at all yet
mlc models --search deepseek --detail     # effort levels, thinking switch, tools, price, intelligence, fast mode
```

The same is in the app: Settings, **API keys & search** (cmd-5 in Settings). A key you type is held in a masked field
only until it is saved.

* **Keys from your shell files.** `mlcd` is started by a LaunchAgent and does not see what `~/.zshrc` exports, so
  Malachite reads `~/.zshenv`, `~/.zprofile`, `~/.zshrc`, `~/.bash_profile`, `~/.bashrc` and `~/.profile` as text and
  picks up literal lines such as `export OPENROUTER_API_KEY="..."` (also `OPEN_ROUTER_API_KEY`, `DEEPSEEK_API_KEY`,
  `FIRECRAWL_API_KEY`, ... the names `mlc providers show <provider>` lists). It never runs your shell: a line with a
  `$`, a command substitution or anything else that is not a plain literal is ignored whole. Detected keys work at
  once; `mlc keys import` (or "Save to Malachite" in the app) copies them into Malachite so the file stops mattering.
* **Where keys are stored.** In the data dir, `auth/` (files mode 0600): the first key of a provider is
  `auth/<provider>.json`, further named keys are under `auth/keys/<provider>/`. A provider can have several keys, one
  active; an agent can use a specific one (`mlc agent set @name --key work`). Agents cannot read these files.
  A key is never printed, logged or sent back to a client.
* **Web search.** `web_search` and `web_fetch` are offered to agents once there is a key for **Brave Search**
  (`BRAVE_SEARCH_API_KEY` or `BRAVE_API_KEY`) or **Firecrawl** (`FIRECRAWL_API_KEY`). Search uses Brave, else Firecrawl
  (setting `search.provider`); reading a page uses Firecrawl, else a guarded plain HTTPS fetch that refuses private and
  local addresses. Page text reaches the model marked as untrusted.
* **Claude.** The `claude` CLI is still the default for Claude models. An Anthropic API key (`anthropic` ->
  `hosted:anthropic`) and OpenRouter can run Claude as well; Malachite never reads your Claude subscription login.

**Effort, thinking and fast mode.** What a model offers comes from its data: some have `low` to `max`, some only
on/off, some cannot be switched off. Pick them in the model picker (cmd-shift-M) or
`mlc agent set @name --effort high --thinking on --fast on`; an agent moved to another model is mapped to the nearest
level it has. Fast mode switches on only where the model has a faster tier and never makes a request fail.

**Guardrail presets.** *Basic* is free: a lean prompt and every tool, for capable models. *Moderate* is guarded for
small and medium models: terse rules, a curated tool set, repaired tool arguments, read-before-edit, loop and size
limits, and a very small context. *High* is Moderate plus the guide to building Malachite's own widgets and GUI. The
default comes from the model's Artificial Analysis Intelligence Index (27 and up: Basic, otherwise Moderate; unknown:
Moderate), and agents in the Malachite system category get High. Override per agent with `--guardrails`, or for all
with `mlc setting agents.guardrails.default moderate`. Long conversations are summarized for the model when they pass
a share of its window (Settings, Agents & context); the conversation itself is never deleted. `mlc agent summarize
@name` or `/compact` does it now.

**Spawning and firing.** Every agent can spawn others (`spawn_agent`): up to 2 levels deep, 6 live children each, 24
per project (settings `agents.spawn.*`). A child gets its own room and branch, and its summary comes back to the parent
as a message. A weak agent can be let go (`mlc agent fire @name --reason "..."`, or Fire in the app): it stops, its
room, history and branch stay, and `mlc agent rehire` takes it back.

## First run

### 1. Start the daemon

```sh
mlc daemon            # starts mlcd in the background (mlc daemon --stop / --restart)
mlc status            # daemon, projects, agents, pending permissions, sign-in state
```

Most `mlc` commands, and the desktop app, start the daemon themselves if it is not running.
`mlc daemon --foreground` runs it attached to the terminal. Its log is `mlcd.log` in the data dir.

### 2. Sign in to providers

```sh
mlc login openai                  # opens the browser for ChatGPT sign-in (local callback on port 1455)
mlc login xai --api-key -         # reads an xAI API key from stdin ("" removes it)
mlc auth                          # sign-in state of every provider
```

Provider API keys (OpenRouter, Anthropic, DeepSeek, Brave, ...) are covered in
[Providers and keys](#providers-and-keys).

**Claude Code prerequisites.** Install Anthropic's `claude` CLI (Malachite looks on `PATH`,
then in `~/.local/bin/claude`) and sign in once by running `claude` in a terminal. Malachite
then starts one long-lived `claude -p` process per agent, in the agent's working copy. Permission
prompts go to Malachite through `--permission-prompt-tool`, and the agent gets an MCP server
(`mlc mcp`) for channels, the code index and the VCS. Malachite never passes
`--dangerously-skip-permissions`.

### 3. Create a project

```sh
mlc cat new myproj ~/code/myproj    # imports the directory into Malachite's VCS (branch main) and indexes it
mlc ls                              # projects, channels, forum posts and agents
mlc ch new myproj review            # another text channel (#general is created for you)
mlc ch new myproj tasks --forum     # a forum: one post (room) per task
mlc ch icon myproj/#review rocket-launch --color teal   # a channel's icon and its color (`--list` for the names)
```

The import respects `.gitignore`. Your project directory is never edited directly: agents work in
their own copies under the data dir. Changes come back only when you merge and export them (see below).

### 4. Spawn agents and talk to them

```sh
# try it without any account: the mock backend echoes your messages
mlc agent spawn myproj -p mock --name echo --room 'myproj/#general'
mlc send 'myproj/#general' 'hello'     # exit code 3: kept in the room, but the agent it was for is off
mlc tail 'myproj/#general'

# real agents
mlc agent spawn myproj -p openai --forum tasks --title "Fix the parser" --prompt "Fix the failing parser test"
mlc agent spawn myproj -p claude-code -m sonnet --name claude --chat   # new #claude channel, then an interactive chat
mlc agent spawn myproj -p openrouter -m deepseek/deepseek-v4.1-flash --name cheap   # any provider with a key (see Providers and keys)
mlc chat @claude                       # streamed replies with inline permission prompts
mlc agent ls
mlc agent mode @claude full-auto       # read-only | workspace-write | full-auto
mlc agent stop @claude
```

Rooms are addressed as `project/#channel`, `project/forum/<post title or id>`, `@agent`, or by raw
ids (`ch_…`, `th_…`, `ag_…`). Add `--json` to any command for machine-readable output.

Each agent gets a branch `agent/<name>-xxxx` created from `main` and its own working copy. After a
turn that changed files, the agent commits automatically. Every agent sees a token-budgeted repo
map of the project and can search symbols, grep, read other rooms of its project and post into
them.

### 5. Permissions

Commands are checked by a bash-aware policy before they run, and then run under `sandbox-exec`.
The sandbox allows writes only to the working copy, temp and cache dirs.

* Read-only and common dev commands (`cargo`, `npm`, `git status`, `rg`, …) run without asking
  in `workspace-write` mode.
* Destructive or unknown commands ask once. Answer in the chat card, the Agents panel, or
  `mlc perm ls` / `mlc perm allow <id> [--always]` / `mlc perm deny <id>`. "Allow always" is keyed
  on a normalized command signature (e.g. `cargo test`), so you are not asked again.
* `rm`, `sudo`, `kill`, `dd`, `curl … | sh` and similar commands are **hard-locked** and cannot be
  approved. Files are deleted with the agent's `delete_file` tool instead, which goes through the VCS and can be undone.
* `mlc policy check myproj 'git push --force'` shows what the policy would decide.
* Overrides go in `policy.toml` in the data dir (`[[rule]] match = "docker *" decision = "ask"`).
  It is read when the daemon starts.

### 6. Code index and VCS

```sh
mlc search myproj parse_expr          # fuzzy symbol search
mlc grep myproj 'TODO\(.*\)'
mlc map myproj                        # the repo map agents get
mlc vcs branches myproj
mlc vcs log myproj --branch agent/claude-1a2b
mlc vcs diff myproj agent/claude-1a2b
mlc merge                                       # work that is not on main yet, and merges that wait
mlc merge agent/claude-1a2b                     # into main; resolve conflicts here, or leave them to the agent
mlc vcs export myproj                           # main → git branch malachite/main in your repo
```

`vcs export` writes a commit on `malachite/<branch>` in your project's git repo. It does not
touch your checked-out branch or working tree. Merge or cherry-pick from there yourself.

### 7. The desktop app

```sh
malachite             # connects to mlcd (starting it if needed)
malachite --mock      # demo data, no daemon
malachite --socket /path/to/mlcd.sock --no-autostart
```

The window is a dock. Drag the dividers and tabs, and split with `cmd-\`. The default layout is
**Sidebar | Chat | Agents · Diff · Symbols**. Your layout is saved in the daemon (setting
`ui.layout`); use *View → Reset Layout* to go back to the default.

* **Sidebar**: projects, `#` channels, `▤` forums with their posts, agent presence and state, and an
  attention highlight for pending permissions. The account row is at the bottom. The `+` on a project
  header adds channels, forums and agents.
* **Chat**: markdown messages, collapsible reasoning, compact tool calls, "context injected" and
  commit markers, permission cards (Allow once / Allow always / Deny), and a Trajectory tab with the
  tool and commit timeline. Enter sends; Shift-Enter adds a newline.
* **Forum**: opens when you click a forum. It shows post cards and has a "New post" button.
* **Agents**: state, model, mode and tokens of each agent, with pending requests and a Stop button.
* **Diff**: branches, the VCS log, and a colored diff of the selected changeset.
* **Symbols**: fuzzy symbol search over the project index.

Keys: `cmd-k` jump to any room or agent, `cmd-n` new agent, `cmd-shift-n` new project,
`cmd-w` close tab, `cmd-q` quit. The status bar shows the daemon connection and the last error.

## Current limitations

* Tested on macOS only. The sandbox (`sandbox-exec`) and the default paths are macOS-specific.
* Nothing has been run against the live ChatGPT, xAI or Claude Code services. The OpenAI
  request format follows the open-source Codex CLI; the Claude Code stream-json and permission-tool
  protocol follow the documented SDK and are tested only with canned output. The same holds for OpenRouter,
  the direct providers, the Anthropic API, Brave Search and Firecrawl: their request formats follow each provider's
  documentation and are tested against local fake servers only.
* While Claude Code waits for a permission answer, its agent still shows "Thinking". The request
  appears in the chat (as a card above the composer), in the Agents panel and in `mlc perm ls`.
* Each project has one code index, built from your project directory. Agents' uncommitted or
  unmerged edits are not in it until they reach the directory (merge + export, or your own checkout).
* Creating a project imports the directory synchronously, so very large trees make that first
  request slow. Indexing runs in the background.
* `vcs export` writes one commit per export; git history is not imported.
* What you change in `policy.toml` by hand is read when the daemon starts; blocked commands changed in Settings act at
  once. Sandboxed commands may use the network by
  default (`mlcd --no-network` turns that off).
* UI: the sidebar has no arrow-key navigation (use `cmd-k`), and there is no editor: files can be looked at, and
  symbol results copy `path:line`.
* `mlc chat` reads plain lines: no line editing or history.
