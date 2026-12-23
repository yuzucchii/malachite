//! The prompts tell agents how to run scripts without waiting for the owner (`mlc-agent/prompts/method.md`): save the
//! script to a file and run it with the program written out. These tests hold the policy to that promise.

use mlc_policy::{CommandCtx, Policy, PolicyDecision};
use mlc_protocol::{AgentId, CategoryId, PermissionMode};

const MODES: [PermissionMode; 2] = [PermissionMode::WorkspaceWrite, PermissionMode::FullAuto];

fn decide(mode: PermissionMode, command: &str) -> PolicyDecision {
    let dir = tempfile::tempdir().unwrap();
    let ctx = CommandCtx::new(AgentId::new(), CategoryId::new(), dir.path(), mode);
    Policy::new().check_command(&ctx, command)
}

#[test]
fn a_script_in_a_file_runs_without_a_question() {
    let commands = [
        "python3 .scratch/check.py",
        "python3 -I .scratch/check.py --out x.png 2>&1 | tail -n 20",
        ".venv/bin/python .scratch/check.py",
        "\"/Users/x/Library/Application Support/malachite/categories/C/work/A/.venv/bin/python\" -I .scratch/check.py",
        "PY=/opt/homebrew/bin/python3; \"$PY\" .scratch/check.py", // the variable is set in the same command
        "PY=\"$ROOT/.venv/bin/python\"; \"$PY\" .scratch/check.py", // the name is there, the folder does not matter
        "\"$(which python3)\" .scratch/check.py",
        "node .scratch/check.mjs",
        "ruby .scratch/check.rb",
        "uv run .scratch/check.py",
        "cd \"$DIR\" && python3 .scratch/check.py", // the sandbox knows where that is
        // the commands `run_code` builds
        "perl .scratch/code/0a1b2c3d4e.pl", "php .scratch/code/0a1b2c3d4e.php", "lua .scratch/code/0a1b2c3d4e.lua",
        "swift .scratch/code/0a1b2c3d4e.swift", "go run .scratch/code/0a1b2c3d4e.go", "python3 .scratch/code/0a1b2c3d4e.py '$(id)' 'a;b'",
    ];
    for mode in MODES {
        for c in commands {
            assert!(matches!(decide(mode, c), PolicyDecision::Allow), "{mode:?}: `{c}` gave {:?}", decide(mode, c));
        }
    }
}

#[test]
fn what_the_prompts_warn_about_really_does_not_pass() {
    let commands = [
        "\"$PY\" .scratch/check.py",
        "$(which python3) .scratch/check.py", // unquoted: a folder with a space would make another program of it
        "eval \"$CMD\"",
        "python3 -c \"print($X)\"",
        "echo 'print(1)' | python3",
    ];
    for mode in MODES {
        for c in commands {
            assert!(!matches!(decide(mode, c), PolicyDecision::Allow), "{mode:?}: `{c}` passes, so the prompts need not warn about it");
        }
    }
    for c in ["python3 -c \"import os; os.system('ls')\"", "python3 - <<'E'\nimport subprocess\nE"] {
        assert!(!matches!(decide(PermissionMode::WorkspaceWrite, c), PolicyDecision::Allow), "`{c}` passes");
    }
}
