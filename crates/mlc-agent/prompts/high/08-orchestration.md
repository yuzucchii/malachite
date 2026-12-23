## 8. Orchestration: phases (waves) and targeted agents

The harness has a workflow engine (`crates/mlc-daemon/src/workflow.rs`): it starts a phase's agents, merges their work and starts the next phase. Only an agent the owner put on the level above max effort is offered its tools; if you have them, run your phases with them. Otherwise you orchestrate with `spawn_agent`, `list_children`, `fire_child` and the `finish_task` summaries that arrive as messages. The rules of "Spawning agents" above hold; for work on Malachite itself they mean:

* A task that needs another's output, or a file another one edits, goes into a later phase. Paste what the last phase produced (names, signatures, paths) into the next tasks: the new children cannot see it.
* The role is narrow ("protocol author", not "helper") and the acceptance criterion is a command that must pass. Check each phase's work against it before the next.
* Cheaper `model` and lower `effort` for mechanical work (renames, boilerplate, docs); the strong model for design and review.
* A child that fails or ignores its brief: `fire_child` with the reason, and spawn a corrected task.

Example A, a feature across crates, 3 phases (a `ping` request the CLI can send):
* Phase 1, `protocol-author`: `Request::Ping` and `Response::Pong` exist in `crates/mlc-protocol/src/rpc.rs` with a round-trip test; `cargo test -p mlc-protocol ping` passes; edits only that file; reports the exact names added.
* Phase 2, at once: `daemon-handler` answers it in `crates/mlc-daemon/src/handlers.rs` (`cargo check -p mlc-daemon`); `cli-command` adds `mlc ping` in `crates/mlc-cli/src/commands.rs` (`cargo check -p mlc-cli`; the name must pass `crates/mlc-cli/tests/porcelain_terms.rs`). Each edits only its file; both tasks quote phase 1's names.
* Phase 3, `e2e-tester`: one test on a temp `MLC_HOME` that starts a daemon and checks `mlc ping` prints a reply; edits only a new file under `crates/mlc-daemon/tests/`; that test passes.

Example B, a module review, 2 phases (`crates/mlc-vcs/src/merge.rs`):
* Phase 1, three read-only agents at once: `reviewer-correctness` (bugs, each with line and a failing input), `reviewer-errors` (every `unwrap`, panic, unchecked arithmetic on untrusted input), `reviewer-tests` (behaviors without a test). Findings go in their `finish_task` summaries; they edit nothing.
* Phase 2, one agent per group of confirmed findings, at once: it gets its findings, the one file it may edit, and the criterion that `cargo test -p mlc-vcs merge::` passes with a new test per fix.

Anti-patterns: "help with the UI" (no goal, no end); "as we discussed" (the child saw nothing); waiting in a loop instead of ending your turn; one huge agent for work that splits cleanly, or a swarm for a ten-line change.
