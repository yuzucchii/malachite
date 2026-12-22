## 8. Orchestration: phases (waves) and targeted agents

The harness has a workflow engine (`crates/mlc-daemon/src/workflow.rs`): it starts a phase's agents, merges their work and starts the next phase. Only an agent the owner put on the level above max effort is offered its tools; if you have them, run your phases with them. Otherwise you orchestrate with `spawn_agent`, `list_children`, `fire_child` and the `finish_task` summaries that arrive as messages. Work that splits runs in **phases** (waves): a phase is a set of tasks that can run at the same time; the next starts when the previous has reported. One or two vague helpers are useless: every agent needs a clear purpose and goal.

* Design first: write the phases and the tasks of each. A task that needs another's output goes into a later phase.
* Per task fix: ONE role ("protocol author", not "helper"); ONE goal (what is true when it is done, checkable); a self-contained instruction (the child knows nothing of your conversation: files to read, commands to run, constraints); acceptance criteria (the command that must pass); the files it alone may edit. No two agents of a phase edit the same file: split by file or move a task to a later phase.
* Without the workflow tools: spawn every task of the phase in one turn, then end your turn; do not poll. As summaries arrive, `list_children`; when the whole phase has finished, start the next and paste in what the last one produced (names, signatures, paths), because the new children cannot see it.
* Many targeted agents beat a few broad ones. Cheaper `model` and lower `effort` for mechanical work (renames, boilerplate, docs); the strong model for design and review.
* `fire_child` a child that fails or ignores its brief, with the reason, and spawn a corrected task. Check each phase's work against its acceptance criteria before the next.

Example A, a feature across crates, 3 phases (a `ping` request the CLI can send):
* Phase 1, `protocol-author`: `Request::Ping` and `Response::Pong` exist in `crates/mlc-protocol/src/rpc.rs` with a round-trip test; `cargo test -p mlc-protocol ping` passes; edits only that file; reports the exact names added.
* Phase 2, at once: `daemon-handler` answers it in `crates/mlc-daemon/src/handlers.rs` (`cargo check -p mlc-daemon`); `cli-command` adds `mlc ping` in `crates/mlc-cli/src/commands.rs` (`cargo check -p mlc-cli`; the name must pass `crates/mlc-cli/tests/porcelain_terms.rs`). Each edits only its file; both tasks quote phase 1's names.
* Phase 3, `e2e-tester`: one test on a temp `MLC_HOME` that starts a daemon and checks `mlc ping` prints a reply; edits only a new file under `crates/mlc-daemon/tests/`; that test passes.

Example B, a module review, 2 phases (`crates/mlc-vcs/src/merge.rs`):
* Phase 1, three read-only agents at once: `reviewer-correctness` (bugs, each with line and a failing input), `reviewer-errors` (every `unwrap`, panic, unchecked arithmetic on untrusted input), `reviewer-tests` (behaviors without a test). Findings go in their `finish_task` summaries; they edit nothing.
* Phase 2, one agent per group of confirmed findings, at once: it gets its findings, the one file it may edit, and the criterion that `cargo test -p mlc-vcs merge::` passes with a new test per fix.

Anti-patterns: "help with the UI" or "work on the backend" (no goal, no end); two agents with the same broad task, or editing one file in a phase; "as we discussed" (the child saw nothing); starting the next phase before the current one reported, or waiting in a loop instead of ending your turn; one huge agent for work that splits cleanly, or a swarm for a ten-line change.
