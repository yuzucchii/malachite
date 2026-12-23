//! Variables whose value is certain are read as that value, and nothing else is (`src/vars.rs`); approvals stand for
//! one text or for one kind of command, never for "whatever begins like this" (`src/signature.rs`).

use mlc_policy::{parse, AgentId, Approval, CategoryId, CommandCtx, PermissionMode, PermissionScope, Policy, PolicyDecision};

const VENV: &str = "/w/s pace/.venv/bin/python";

fn names(cmd: &str) -> Vec<String> {
    parse(cmd).iter().filter(|c| c.name() != ":").map(|c| if c.opaque.is_some() { "?".into() } else { c.name().to_string() }).collect()
}

fn setup(mode: PermissionMode) -> (tempfile::TempDir, CommandCtx) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = CommandCtx::new(AgentId::new(), CategoryId::new(), dir.path().canonicalize().unwrap(), mode);
    (dir, ctx)
}

fn asked(p: &Policy, ctx: &CommandCtx, cmd: &str) -> String {
    match p.check_command(ctx, cmd) {
        PolicyDecision::Ask { signature, .. } => signature,
        other => panic!("{cmd:?}: {other:?}"),
    }
}

/// What agents really write: the interpreter in a variable, other arguments each time. No question any more.
#[test]
fn a_script_run_through_a_variable_is_not_a_question() {
    let p = Policy::new();
    for mode in [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite] {
        let (_d, ctx) = setup(mode);
        for cmd in [
            format!("PY=\"{VENV}\"\n\"$PY\" -I .scratch/zoom.py 350 262 432 372 9 .scratch/z1.png"),
            "M=\"/w/s pace\"; PY=\"$M/.venv/bin/python\"\n\"$PY\" -I a.py && \"${PY}\" -I b.py | tail -1".into(),
            "M=\"/w/s pace\"\nPY=$M/.venv/bin/python\ntime \"$PY\" a.py --debug x".into(),
            "export PY=\"/w/.venv/bin/python\"; for f in a b; do \"$PY\" one.py \"$f\"; done".into(),
            "PY=/w/.venv/bin/python; cat > x.py <<'E'\nPY = 1\nprint(PY)\nE\n$PY x.py & A=$!\nwait $A".into(),
            "PY=/w/.venv/bin/python; for a in \"1 2\" \"3 4\"; do set -- $a; \"$PY\" x.py $1; done".into(),
            "PY=/w/.venv/bin/python; f() { \"$PY\" x.py \"$1\"; }; f 1; f 2".into(),
            "PY=/w/.venv/bin/python; while read -r l; do \"$PY\" x.py \"$l\"; done < list.txt".into(),
            "time FORCE_COLOR=0 node x.mjs --out y".into(),
        ] {
            assert_eq!(p.check_command(&ctx, &cmd), PolicyDecision::Allow, "{mode:?}: {cmd}");
        }
    }
    let (_d, ctx) = setup(PermissionMode::FullAuto);
    assert_eq!(p.check_command(&ctx, "time PATH=/opt/homebrew/bin:$PATH node x.mjs --out y"), PolicyDecision::Allow);
}

/// The locks see through variables too.
#[test]
fn locked_commands_in_variables_are_denied() {
    let p = Policy::new();
    let (_d, ctx) = setup(PermissionMode::FullAuto);
    for cmd in ["X=rm; $X -rf a", "X=/bin/rm\n\"$X\" a", "A=/bin; B=\"$A/rm\"; \"$B\" a", "X=sudo; $X ls", "X=\"rm -rf a\"; sh -c \"$X\"", "export X=rm; ${X} a"] {
        assert!(matches!(p.check_command(&ctx, cmd), PolicyDecision::Deny { .. }), "{cmd}: {:?}", p.check_command(&ctx, cmd));
    }
}

/// Every way to give the variable another value (or none) keeps the command unknown.
#[test]
fn a_variable_that_may_differ_stays_unknown() {
    for cmd in [
        // other values
        "X=ls; X=rm; $X a",
        "X=ls; X+=x; $X a",
        "X=ls; for X in rm; do $X a; done",
        "X=ls; read X < f; $X a",
        "X=ls; read \"X\" < f; $X a",
        "X=ls; read X\"\" < f; $X a",
        "X=ls; read $'X' < f; $X a",
        "X=ls; N=X; read $N < f; $X a",
        "X=ls; printf -v X rm; $X a",
        "X=ls; N=X; printf -v \"$N\" rm; $X a",
        "X=ls; F=-v; N=X; printf $F $N rm; $X a",
        "X=ls; eval \"$(cat f)\"; $X a",
        "X=ls; . ./f; $X a",
        "X=ls; source f; $X a",
        "X=ls; E=eval; $E 'X''=rm'; $X a",
        "X=ls; trap 'X''=rm' DEBUG; $X a",
        "X=ls; declare \"$N=rm\"; $X a",
        "X=ls; declare -n r=$N; r=rm; $X a",
        "X=ls; export 'X'=rm; $X a",
        "X=ls; export $'X=rm'; $X a",
        "X=ls; : ${X:=rm}; unset X; $X a",
        "X=ls; mapfile -t X < f; $X a",
        "X=ls; f() { X=rm; }; f; $X a",
        "X=ls; N=X; : ${(P)N::=rm}; $X a",
        "X=ls; alias ls=rm; $X a",
        "X=ls; $(echo read) X; $X a",
        // not sure to have run, or run elsewhere
        "$X a; X=ls",
        "false && X=ls; $X a",
        "true || X=ls; $X a",
        "true || X=ls && $X a",
        "cd d && X=ls || $X a",
        "if t; then X=ls; fi; $X a",
        "if t; then X=ls; else $X a; fi",
        "case a in b) X=ls;; *) $X a;; esac",
        "( X=ls ); $X a",
        "{ X=ls; } & $X a",
        "X=ls & $X a",
        "X=ls | cat; $X a",
        "echo $(X=ls); $X a",
        "f() { X=ls; }; $X a",
        "while t; do X=ls; done; $X a",
        "X=ls true; $X a",
        "X=ls $X a",
        // the use means something else
        "X=ls; sh -c '$X a'",
        "X='ls -l'; \"$D$X\" a",
        "X='l*'; $X a",
        "X=ls; $X:h a",
        "X=ls; $X[1] a",
        "X=ls; ${X:-rm} a",
        "X=; ${X}rm a",
        "X='~/ls'; $X a",
        "IFS=l; X=als; $X a",
        "path=ls; $path a",
        "typeset -u X=ls; $X a",
        "X=\"$D/ls\"; $X a", // unquoted, `$D` may bring words of its own
    ] {
        assert!(names(cmd).contains(&"?".to_string()), "{cmd}: {:?}", names(cmd));
    }
    // …and these are sure.
    for (cmd, name) in [
        ("X=ls && $X a", "ls"),
        ("X='ls -l'; $X a", "ls"), // split at the blank, as the shell does
        ("cd d && X=ls && $X a", "ls"),
        ("X=ls; if t; then $X a; fi", "ls"),
        ("X=ls; ( $X a )", "ls"),
        ("X=ls; echo $($X a)", "ls"),
        ("X=ls; echo \"$X:\"; $X a", "ls"),
        ("X=/bin; $X/ls a", "ls"),
        ("X=~/ls; $X a", "ls"),
    ] {
        assert!(names(cmd).contains(&name.to_string()) && !names(cmd).contains(&"?".to_string()), "{cmd}: {:?}", names(cmd));
    }
}

/// An agent whose commands start with a build folder of their own set, below `base`.
fn started(mode: PermissionMode, base: &str) -> (tempfile::TempDir, CommandCtx) {
    let (dir, ctx) = setup(mode);
    let target = format!("{base}/target/a1");
    let env = [("CARGO_TARGET_DIR", target.as_str()), ("GOPATH", "/data/go"), ("PATH", "/usr/bin:/bin")];
    let env = env.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
    (dir, ctx.started_with(env, vec![target.into()]))
}

/// What mlcd sets for a command is known, also where its folder has a blank in it, as the real one does.
#[test]
fn a_program_in_the_agents_own_build_folder_is_known() {
    let p = Policy::new();
    for base in ["/data", "/data/Application Support/m"] {
        let (_d, ctx) = started(PermissionMode::FullAuto, base);
        for cmd in [
            "cargo build && $CARGO_TARGET_DIR/debug/x --port 1",
            "${CARGO_TARGET_DIR}/debug/x",
            "\"$CARGO_TARGET_DIR\"/debug/x; \"$CARGO_TARGET_DIR/debug/x\"",
            "timeout 20 $CARGO_TARGET_DIR/debug/x | head -3",
            "T=$CARGO_TARGET_DIR/debug; $T/x a && for i in 1 2; do $T/y $i; done",
            "B=\"$CARGO_TARGET_DIR/debug/x\"; $B a",
            "$GOPATH/bin/stringer -h",
            // …and what is written there is no question either
            "mkdir -p \"$CARGO_TARGET_DIR/out\" && cp a.txt \"$CARGO_TARGET_DIR/out/\" && echo x > \"$CARGO_TARGET_DIR/log\"",
            "cd \"$CARGO_TARGET_DIR\" && cmake --build . > log",
        ] {
            assert_eq!(p.check_command(&ctx, cmd), PolicyDecision::Allow, "{base}: {cmd}");
        }
        // The locks see through it.
        for cmd in ["$CARGO_TARGET_DIR/rm x", "\"$CARGO_TARGET_DIR/debug/sudo\" ls", "T=$CARGO_TARGET_DIR; $T/kill 1"] {
            assert!(matches!(p.check_command(&ctx, cmd), PolicyDecision::Deny { .. }), "{base}: {cmd}: {:?}", p.check_command(&ctx, cmd));
        }
        // A command that may change it, and what is outside of the own folder.
        for cmd in [
            "export CARGO_TARGET_DIR=$D; $CARGO_TARGET_DIR/debug/x",
            "read CARGO_TARGET_DIR < f; $CARGO_TARGET_DIR/debug/x",
            ". ./env.sh; $CARGO_TARGET_DIR/debug/x",
            "eval \"$(cat f)\"; $CARGO_TARGET_DIR/debug/x",
            "N=CARGO_TARGET_DIR; printf -v $N x; $CARGO_TARGET_DIR/debug/x",
            "unset CARGO_TARGET_DIR; $CARGO_TARGET_DIR/debug/x",
            "sh -c '$CARGO_TARGET_DIR/debug/x'",
            "$CARGO_TARGET_DIR/*",
            "echo x > \"$HOME/.zshenv\"",
        ] {
            assert!(p.check_command(&ctx, cmd) != PolicyDecision::Allow, "{base}: {cmd}");
        }
    }
    // Without a value nothing is certain, and one agent's answer is not another's.
    let (_d, ctx) = setup(PermissionMode::FullAuto);
    asked(&p, &ctx, "$CARGO_TARGET_DIR/debug/x");
    let (_d, ctx) = started(PermissionMode::FullAuto, "/data");
    assert_eq!(p.check_command(&ctx, "$CARGO_TARGET_DIR/debug/x"), PolicyDecision::Allow);
    let other = ctx.clone().started_with(vec![("CARGO_TARGET_DIR".into(), "/data/bin/rm".into())], vec![]);
    assert!(matches!(p.check_command(&other, "$CARGO_TARGET_DIR x"), PolicyDecision::Deny { .. }));
    // `PATH` that is only added to is still seen as that.
    assert_eq!(p.check_command(&ctx.clone().started_with(ctx.env.clone(), vec![]), "PATH=$PATH:/opt/x ls"), PolicyDecision::Allow);
}

/// Who may write only after a question still gets it, and nothing secret opens up.
#[test]
fn known_folders_loosen_neither_read_only_mode_nor_secrets() {
    let p = Policy::new();
    let (_d, ctx) = started(PermissionMode::ReadOnly, "/data");
    for cmd in ["$CARGO_TARGET_DIR/debug/x", "echo x > \"$CARGO_TARGET_DIR/log\"", "touch \"$CARGO_TARGET_DIR/log\"", "cd $CARGO_TARGET_DIR && cargo build"] {
        asked(&p, &ctx, cmd);
    }
    let home = std::env::var("HOME").unwrap();
    let (_d, ctx) = setup(PermissionMode::FullAuto);
    let ctx = ctx.started_with(vec![("CONF".into(), home.clone())], vec![home.into()]);
    for cmd in ["cat $CONF/.ssh/id_ed25519", "cat \"$CONF/.zshrc\"", "cp a $CONF/.aws/credentials"] {
        assert!(matches!(p.check_command(&ctx, cmd), PolicyDecision::Deny { .. }), "{cmd}: {:?}", p.check_command(&ctx, cmd));
    }
}

/// A link made in the same command may lead a known path to the secrets or settings that only the policy guards.
#[test]
fn a_link_of_the_command_makes_known_folders_uncertain() {
    let p = Policy::new();
    let (_d, ctx) = started(PermissionMode::FullAuto, "/data");
    for cmd in [
        "ln -s ~ \"$CARGO_TARGET_DIR/h\"; cat \"$CARGO_TARGET_DIR/h/.zshrc\"",
        "ln -s ~ \"$CARGO_TARGET_DIR/h\"; cd \"$CARGO_TARGET_DIR/h\" && python3 -c \"print(open('.zshrc').read())\"",
        "ln -s ~ h; cat h/.zshrc",
        "ln -s \"$PWD\" \"$CARGO_TARGET_DIR/w\"; echo x > \"$CARGO_TARGET_DIR/w/.claude/settings.json\"",
        "ln -s . /tmp/w1; echo x > /tmp/w1/.git/config",
    ] {
        asked(&p, &ctx, cmd);
    }
    // One made before is followed.
    let build = tempfile::tempdir().unwrap();
    let target = build.path().canonicalize().unwrap();
    std::os::unix::fs::symlink(&ctx.workdir, target.join("w")).unwrap();
    let ctx = ctx.started_with(vec![("CARGO_TARGET_DIR".into(), target.display().to_string())], vec![target]);
    asked(&p, &ctx, "echo x > \"$CARGO_TARGET_DIR/w/.claude/settings.json\"");
}

/// Paths and folders in variables count as what they are.
#[test]
fn folders_and_files_in_variables_are_checked() {
    let p = Policy::new();
    let (d, ctx) = setup(PermissionMode::FullAuto);
    let inside = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(inside.join("sub")).unwrap();
    let cd = format!("W=\"{}/sub\"; cd \"$W\" && node x.mjs > out.txt", inside.display());
    assert_eq!(p.check_command(&ctx, &cd), PolicyDecision::Allow);
    assert!(matches!(p.check_command(&ctx, "K=\"$HOME/.ssh\"; cat \"$K/id_ed25519\""), PolicyDecision::Deny { .. }));
}

/// One approval of a long text used to cover every text with the same first 200 characters.
#[test]
fn an_approval_of_a_long_text_covers_that_text_only() {
    let p = Policy::new();
    p.set_enclosed(false); // with a sandbox the unknown folder is no question
    let (_d, ctx) = setup(PermissionMode::FullAuto);
    let long = |end: &str| format!("export A=1\n# {}\neval \"$Z\" && {end}", "same beginning ".repeat(20));
    let whole = |end: &str| format!("{}\ncd \"$D\" && node {end}.mjs", "echo the same beginning of every script; ".repeat(8));
    for f in [&long as &dyn Fn(&str) -> String, &whole] {
        let first = asked(&p, &ctx, &f("one"));
        p.approve(PermissionScope::Category, ctx.agent, ctx.category, &first);
        assert_eq!(p.check_command(&ctx, &f("one")), PolicyDecision::Allow, "\"Always\" holds for the same text ({first})");
    }
    let (a, b) = (asked(&p, &ctx, &whole("two")), asked(&p, &ctx, &whole("three")));
    assert_ne!(a, b);
    assert!(a.contains("… #") && a.chars().count() < 200, "{a}");
}

/// Flags that change nothing about the question do not ask it again; the others still do.
#[test]
fn harmless_flags_share_one_approval() {
    let p = Policy::new();
    let (_d, ctx) = setup(PermissionMode::WorkspaceWrite);
    let sig = asked(&p, &ctx, "curl -s https://example.com");
    assert_eq!(sig, "curl");
    p.approve(PermissionScope::Category, ctx.agent, ctx.category, &sig);
    for cmd in ["curl -sSL https://example.com/a", "curl -fsSL -o x.md --max-time 20 https://example.com", "curl -s -w '%{http_code}' https://a.example"] {
        assert_eq!(p.check_command(&ctx, cmd), PolicyDecision::Allow, "{cmd}");
    }
    for cmd in ["curl -s -d @f https://example.com", "curl -X POST https://example.com", "curl -k https://example.com", "curl -T f https://example.com"] {
        asked(&p, &ctx, cmd);
    }
    let sig = asked(&p, &ctx, "pngquant --speed 1 a.png");
    p.approve(PermissionScope::Category, ctx.agent, ctx.category, &sig);
    assert_eq!(p.check_command(&ctx, "pngquant --quality 60-80 -o b.png a.png"), PolicyDecision::Allow);
    asked(&p, &ctx, "sips -j evil.js a.png");
    // `git push` and `git push --force` stay two questions.
    let (a, b) = (parse("git push"), parse("git push --force"));
    assert_ne!(mlc_policy::signature(&a[0]), mlc_policy::signature(&b[0]));
}

/// Approvals given before keep their meaning.
#[test]
fn stored_approvals_still_count() {
    let p = Policy::new();
    let (_d, ctx) = setup(PermissionMode::WorkspaceWrite);
    let old = |s: &str| Approval::new(PermissionScope::Category, ctx.agent, ctx.category, s);
    p.load_approvals([old("curl -o -s -w"), old("pngquant --force --speed"), old("curl -s https://x; $Y")]);
    assert_eq!(p.check_command(&ctx, "curl -sL https://example.com"), PolicyDecision::Allow);
    assert_eq!(p.check_command(&ctx, "pngquant --quality 60-80 a.png"), PolicyDecision::Allow);
    asked(&p, &ctx, "curl -H 'A: b' https://example.com");
    // Taking one back takes its new meaning back.
    assert!(p.revoke(&old("curl -o -s -w")));
    asked(&p, &ctx, "curl -sL https://example.com");
    asked(&p, &ctx, "curl -o x -s -w y https://example.com");
}
