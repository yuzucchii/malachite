# Malachite

Malachite runs several coding agents on your Mac at the same time. Each agent works in its own copy of your project and
talks to you in its own room. You see what it does, and you decide what is merged. Your git branch gets it by itself.

It has a desktop app, `malachite`, and a terminal command, `mlc`. Agents can use a Claude plan (through Anthropic's own
`claude` program), a ChatGPT plan, API keys of many providers, or your own server.

It runs on macOS on Apple Silicon. On Windows the app brings a Linux of its own for the daemon (WSL 2) ([docs/BUILDING.md](docs/BUILDING.md)).
[docs/LINUX.md](docs/LINUX.md) has the plan for Linux.

## Start

You need a recent stable [Rust toolchain](https://rustup.rs) and the Xcode command line tools.

```sh
git submodule update --init
cargo build --release -p mlc-daemon -p mlc-cli -p mlc-subzero -p mlc-ui-app
export PATH="$PWD/target/release:$PATH"

mlc subzero install      # once: the supervisor that keeps Malachite running; it asks first
malachite                # the app
```

Then sign in or add a key (*Settings*, cmd-,), add your project folder (cmd-shift-n) and make an agent (cmd-n).

The same in the terminal:

```sh
mlc keys set openrouter -                     # or: mlc login openai, or sign in to `claude`
mlc cat new myproj ~/code/myproj
mlc agent spawn myproj -p openrouter -m deepseek/deepseek-v4.1-flash --name ann
mlc send --wait @ann "What does this project do?"
```

To look at the app without an account and without your data: `malachite --mock`.

## Read on

* [docs/GUIDE.md](docs/GUIDE.md): how to use Malachite, from the first agent to merging, undo, storage and backup.
* [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how it is built, crate by crate.
* [docs/DECISIONS.md](docs/DECISIONS.md): what was decided, and why.
* [docs/ROADMAP.md](docs/ROADMAP.md): what is done and what is open.
* [docs/README.md](docs/README.md): a list of all documents.
* [CLAUDE.md](CLAUDE.md): commands and rules for work on the code.
