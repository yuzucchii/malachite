//! The body of a here-doc is text, unless a shell reads it (`src/heredoc.rs`).

mod common;

use common::ctx;
use mlc_policy::{parse_full, PermissionMode, Policy, PolicyDecision, RedirectKind, RuleSet};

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

/// The policy must see what the shells run, and Claude Code runs its commands in the owner's, which is zsh. Each text is run
/// in both with a harmless program `vic` that the policy here blocks: at least one of them runs it, and it does not pass
/// in any mode.
#[test]
fn what_bash_or_zsh_runs_is_seen() {
    let policy = Policy::with_rules(RuleSet::from_toml_str("[[block]]\nmatch = \"vic\"\n").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let (log, bin) = (dir.path().join("log"), dir.path().join("bin"));
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("vic"), format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(bin.join("vic"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let runs_it = |shell: &str, cmd: &str| {
        let _ = std::fs::remove_file(&log);
        std::process::Command::new(shell)
            .args(if shell.ends_with("zsh") { &["-f", "-c"][..] } else { &["-c"][..] })
            .arg(cmd)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok()
            && log.exists()
    };
    for cmd in [
        // a here-doc ends with the substitution it was opened in
        "cat <(cat <<'E')\nvic x\nE", "cat >(cat <<'E')\nvic x\nE", "cat < <(cat <<'E')\nvic x\nE", "cat =(cat <<'E')\nvic x\nE",
        "while read -r l; do echo; done < <(cat <<'E')\nvic x\nE", "a=<(cat <<'E')\nvic x\nE", "a=(cat <<'E')\nvic x\nE",
        "diff <(cat <<'A') <(cat <<'B')\nvic x\nA\nvic y\nB", "cat <((cat <<'E'))\nvic x\nE", "cat <<'E' <(cat\nvic x\nE\n)",
        // zsh gives a shell all it is given as stdin
        "sh <<'A' <<'B'\nvic x\nA\necho\nB", "sh <<<'vic x' <<<'echo'", "echo 'vic x' | sh </dev/null", "echo 'vic x' | sh <<'E'\necho\nE",
        "echo 'vic x' | env sh </dev/null | cat", "(echo 'vic x' | sh) </dev/null", "sh < <(echo 'vic x')",
        // the shell stands inside of what the here-doc belongs to
        "{ sh; } <<'E'\nvic x\nE", "bash -c 'echo; sh' <<'E'\nvic x\nE", "if true; then sh -s a; fi <<'E'\nvic x\nE",
        // a substitution has the stdin of the command it is a word of
        "echo 'vic x' | echo \"$(sh)\"", "echo 'vic x' | { a=`sh`; }", "X=$(sh) cat <<<'vic x'", "<<'E' time cat 3<<'F' <(sh)\nvic x\nE\nF", "<<<'vic x' cat <<E\n$(sh)\nE", "while read -r l; do echo \"$(sh)\"; done <<'E'\n\nvic x\nE",
        // descriptor 0
        "sh 0<<'E'\nvic x\nE", "sh 0<<<'vic x'", "0</dev/null vic x", "0>/dev/null vic x", "00</dev/null vic x", "echo; echo \"$(0</dev/null vic x)\"",
        "echo `0</dev/null vic x`", "0\\\n</dev/null vic x",
        // the next line is a command of its own
        "echo\n\\vic x", "echo a # b\n\\vic x", "echo a # b \\\n\\vic x", "echo a | cat | cat -u # b \\\nvic x 2>/dev/null", "echo a | cat | cat\nvic x 2>/dev/null", "echo a | cat | cat -u # it's\n\"vic\" x <<'E'\nE",
    ] {
        // The shells of macOS prove each one; a newer Bash reads some of them as text, or waits for ever.
        assert!(!cfg!(target_os = "macos") || runs_it("/bin/bash", cmd) || runs_it("/bin/zsh", cmd), "no shell runs it: {cmd:?}");
        for mode in [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite, PermissionMode::ReadOnly] {
            assert_ne!(policy.check_command(&ctx(mode), cmd), PolicyDecision::Allow, "{mode:?} {cmd:?}: {:?}", parse_full(cmd).commands);
        }
    }
    // None of this runs it, and none of it is a question.
    for cmd in [
        "cat <(cat <<'E'\nvic x\nE\n)", "( cat <<'E' )\nvic x\nE", "a=(1 2); cat 0<<'E'\nvic x\nE", "cat 0</dev/null 2>&1",
        "ls | while read -r f; do bash <<'E'\necho\nE\ndone", "echo a | cat | cat \\\n -u 2>/dev/null\necho", "echo a |\n cat |\n cat >/dev/null",
        "ls | while read -r f; do echo \"$(cat -- \"$f\" | wc -l)\"; done", "echo ls | sh -c 'cat'",
    ] {
        assert!(!runs_it("/bin/bash", cmd) && !runs_it("/bin/zsh", cmd), "{cmd:?}");
        assert_eq!(policy.check_command(&ctx(PermissionMode::FullAuto), cmd), PolicyDecision::Allow, "{cmd:?}");
    }
}
