//! The body of a here-doc is text, unless a shell reads it (`src/heredoc.rs`).

mod common;

use common::ctx;
use mlc_policy::{parse_full, PermissionMode, Policy, PolicyDecision, RedirectKind};

fn names(cmd: &str) -> Vec<String> {
    let p = parse_full(cmd);
    assert!(!p.syntax_error, "a syntax error in {cmd:?}: {:?}", p.commands);
    p.commands.iter().filter(|c| c.name() != ":").map(|c| c.name().to_string()).collect()
}

const PYTHON: &str = "import re\ndd=1\nrm = 'x'\nkill=2\nrm -rf /\nsudo = [\"it's\", ')']\nif dd: print(f\"$(rm x) {dd}\")\n";

/// Issue 22: a line `dd = …` of a Python script was the disk tool. The grammar ended the body at `EPS`, because that
/// line begins with the delimiter `E`.
#[test]
fn only_a_line_that_is_the_delimiter_ends_a_body() {
    let policy = Policy::new();
    for name in ["dd", "rm", "kill", "sudo"] {
        for cmd in [
            format!("cat > x.py <<'E'\nEPS = 1\n{name} = 2\nprint({name})\nE"),
            format!("cat > x.py <<'E'\nEPS = 1\n{name} = 2\nE x\n E\nprint({name})\nE\npython3 x.py"),
            format!("cat > x.py <<E\nEPS = 1\n{name} = 2\nE\nls"),
        ] {
            assert_eq!(policy.check_command(&ctx(PermissionMode::WorkspaceWrite), &cmd), PolicyDecision::Allow, "{cmd}");
        }
        // The line that is the delimiter does end it.
        let cmd = format!("cat > x.py <<'E'\nEPS = 1\nE\n{name} x");
        assert!(matches!(policy.check_command(&ctx(PermissionMode::FullAuto), &cmd), PolicyDecision::Deny { .. }), "{cmd}");
    }
}

#[test]
fn a_script_that_is_written_to_a_file_is_data() {
    let policy = Policy::new();
    for mode in [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite] {
        for cmd in [
            format!("cat > x.py <<'E'\n{PYTHON}E\npython3 x.py"),
            format!("cat > x.py <<'E' && python3 x.py\n{PYTHON}E\nls"),
            format!("cat <<'E' > x.py &\n{PYTHON}E\nwait"),
            format!("python3 - <<'E' &\n{PYTHON}E\n( ls ) & cat a & wait"),
            format!("cd . && python3 - <<'E' 2>&1 | tail -25\n{PYTHON}E\necho done"),
            "python3 - a b <<\"E O F\" >out.txt 2>/dev/null || python3 - <<-E2\nx=1\nE O F\n\tdd=2\n\tE2\n".to_string(),
            format!("if ls; then cat > x.py <<\\E; fi\n{PYTHON}E\n"),
            format!("X=\"$(cat <<'E'\n{}E\n)\"; echo \"$X\"", PYTHON),
        ] {
            // Python that runs at once is looked through for `kill` and the like in workspace-write.
            if mode == PermissionMode::WorkspaceWrite && cmd.contains("python3 -") {
                continue;
            }
            assert_eq!(policy.check_command(&ctx(mode), &cmd), PolicyDecision::Allow, "{mode:?}: {cmd}");
        }
    }
}

#[test]
fn a_body_that_a_shell_reads_is_commands() {
    let policy = Policy::new();
    for cmd in [
        "bash <<'E'\nrm x\nE",
        "bash <<'E' &\nrm x\nE\nwait",
        "sh -s a <<'E' 2>&1 | tail\nrm x\nE",
        "cat <<'E' | bash\nls\nE",
        "zsh <<E\nls; rm x\nE",
        "bash <<'A'\nsh <<'B'\nrm x\nB\nA",
        // expanding the body runs these, whoever reads it
        "cat <<E\n$(rm x)\nE",
        "cat <<E > f &\na \"${B:-$(rm x)}\" 'b'\nE\nls",
        "cat <<E\n`rm x`\nE",
        // and what comes after it is commands again
        "cat <<'E'\nx\nE\nrm x",
        "cat <<'E' ; rm x\nx\nE",
        "cat <<'E' 2>/dev/null - ; ls | xargs rm\nx\nE",
    ] {
        let d = policy.check_command(&ctx(PermissionMode::FullAuto), cmd);
        assert!(matches!(d, PolicyDecision::Deny { .. }), "{cmd:?}: {d:?}");
    }
}

#[test]
fn the_command_keeps_its_body_and_its_other_redirects() {
    let p = parse_full("tee a <<'E' >b 2>&1 | wc\n$x\nE\nls");
    let c = &p.commands[0];
    assert_eq!(c.argv, ["tee", "a"]);
    let r: Vec<_> = c.redirects.iter().map(|r| (r.kind, r.target.as_str(), r.dynamic)).collect();
    assert_eq!(r, [(RedirectKind::Heredoc, "$x\n", false), (RedirectKind::Write, "b", false), (RedirectKind::Dup, "1", false)]);
    assert_eq!(names("tee a <<'E' >b 2>&1 | wc\n$x\nE\nls"), ["tee", "wc", "ls"]);
    assert!(parse_full("cat 3<<E\n$x\nE").commands[0].redirects[0].dynamic);
    // The text of a command is what was written, not what the parser was given.
    assert_eq!(parse_full("cat <<'E'\nx\nE").commands[0].source, "cat");
}

/// The variables around a here-doc are still read, also in what its body runs.
#[test]
fn variables_and_here_docs() {
    assert_eq!(names("PY=/w/python; cat > a <<'E' &\nPY=2\nE\n$PY a"), ["cat", "python"]);
    assert_eq!(names("PY=/w/python; cat <<E\n$($PY a)\nE"), ["python", "cat"]);
    assert_eq!(names("cat <<E\nx\nE\nPY=/w/python; $PY a"), ["cat", "python"]);
}
