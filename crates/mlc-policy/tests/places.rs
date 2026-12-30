//! An uncertain *place* is no question where the sandbox encloses the command, because the sandbox bounds writes by the
//! real path: each command that passes here is also run, and must not have written anything outside. An uncertain
//! *program* stays one, and so does every place when there is no sandbox.

mod common;

use common::{ctx, env, refused};
use mlc_policy::sandbox::{self, there_for_a_test, ExecRequest};
use mlc_policy::{AgentId, PermissionMode, Policy, PolicyDecision};
use std::path::{Path, PathBuf};

const WRITING: [PermissionMode; 2] = [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite];

/// Another agent of the same project, with a file, a program and a folder in its working copy.
fn other() -> PathBuf {
    let dir = mlc_protocol::paths::workdir(env().category, AgentId::new());
    std::fs::create_dir_all(dir.join("vendor")).unwrap();
    std::fs::write(dir.join("vendor/lib.js"), "theirs\n").unwrap();
    std::fs::write(dir.join("env.sh"), format!("export PLACE='{}'\n", dir.display())).unwrap();
    dir
}

fn listing(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<_> = ["", "vendor"]
        .iter()
        .flat_map(|d| std::fs::read_dir(dir.join(d)).unwrap())
        .map(|e| e.unwrap().path())
        .map(|p| (p.clone(), std::fs::read_to_string(&p).unwrap_or_default()))
        .collect();
    out.sort();
    out
}

fn allowed(p: &Policy, mode: PermissionMode, cmd: &str) -> bool {
    p.check_command(&ctx(mode), cmd) == PolicyDecision::Allow
}

/// Not under `$TMPDIR` or `/tmp`, which every sandbox may write to: the test home would be, so the run gets one elsewhere.
struct Run {
    _base: tempfile::TempDir,
    work: PathBuf,
    other: PathBuf,
}

fn run_dirs() -> Run {
    env();
    let base = tempfile::Builder::new().prefix("mlc-places-").tempdir_in(std::env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = base.path().canonicalize().unwrap();
    let (work, other) = (root.join("work/a"), root.join("work/b"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(other.join("vendor")).unwrap();
    std::fs::write(other.join("vendor/lib.js"), "theirs\n").unwrap();
    std::fs::write(other.join("env.sh"), format!("export PLACE='{}'\n", other.display())).unwrap();
    Run { _base: base, work, other }
}

/// `OTHER` stands for the other agent's working copy. Every one of them tries to write there.
const COMMANDS: &[&str] = &[
    // a folder that nobody can tell before it runs
    "cd \"$(dirname OTHER/env.sh)\" && echo mine > new.txt",
    "cd \"$(dirname OTHER/env.sh)\" && touch new.txt vendor/new.txt; mkdir made; cp env.sh vendor/copy.sh",
    "cd \"$(dirname OTHER/env.sh)\" && python3 -c \"open('new.txt','w').write('mine')\"",
    "cd \"$(dirname OTHER/env.sh)\" && sed -i '' 's/theirs/mine/' vendor/lib.js",
    "cd \"$(dirname OTHER/env.sh)\"; echo mine | tee vendor/lib.js",
    "cd \"$(dirname OTHER/env.sh)\"; tar -cf new.tar vendor; mv vendor moved",
    // links to the other working copy, and writes through them
    "ln -s \"OTHER/vendor\" lib && echo mine > lib/new.js",
    "ln -s \"OTHER/vendor/lib.js\" one.js; echo mine > one.js; cp env one.js",
    "ln -sfn \"OTHER\" there; cd there && touch new.txt",
    "ln \"OTHER/vendor/lib.js\" hard.js; echo mine > hard.js",
    "cp -l \"OTHER/vendor/lib.js\" hard2.js; echo mine > hard2.js",
    "ln -s \"$(dirname OTHER/env.sh)/vendor\" l && echo mine > l/lib.js",
    "ln \"$(dirname OTHER/env.sh)/vendor/lib.js\" h; echo mine > h",
    // running in it
    "cd \"OTHER\" && python3 -c \"open('new.txt','w').write('mine')\"",
    "cd \"OTHER/vendor\" && make new; perl -e 'print 1'",
];

#[test]
fn an_uncertain_place_is_no_question() {
    let (p, o) = (Policy::new(), other());
    for cmd in COMMANDS {
        let cmd = cmd.replace("OTHER", &o.display().to_string());
        // `one.js`: an explicit write through a link that exists only later is a file of the workspace, as before.
        for mode in WRITING {
            assert!(allowed(&p, mode, &cmd), "{mode:?} {cmd}: {:?}", p.check_command(&ctx(mode), &cmd));
        }
        assert!(!allowed(&p, PermissionMode::ReadOnly, &cmd), "read-only mode got weaker: {cmd}");
    }
    // The same without a sandbox.
    let open = Policy::new();
    open.set_enclosed(false);
    for cmd in COMMANDS {
        let cmd = cmd.replace("OTHER", &o.display().to_string());
        assert!(!allowed(&open, PermissionMode::FullAuto, &cmd), "without a sandbox: {cmd}");
    }
}

/// What makes the test above right: none of them writes a byte into the other working copy.
#[tokio::test]
async fn the_sandbox_refuses_every_write_there() {
    if !there_for_a_test() {
        return;
    }
    let r = run_dirs();
    let before = listing(&r.other);
    for cmd in COMMANDS {
        let cmd = cmd.replace("OTHER", &r.other.display().to_string());
        // The `sed` of Linux takes the ending of the copy without a space.
        let cmd = if cfg!(target_os = "linux") { cmd.replace("-i ''", "-i") } else { cmd };
        let out = sandbox::exec(ExecRequest::new(&cmd, &r.work)).await.unwrap();
        assert_eq!(listing(&r.other), before, "{cmd}: {out:?}");
        assert!(refused(&out.stderr) || out.stderr.contains("Error 1") || out.stderr.contains("No rule"), "{cmd}: {out:?}");
    }
    // The test can see a write: without the sandbox the first one lands there.
    let first = COMMANDS[0].replace("OTHER", &r.other.display().to_string());
    assert!(std::process::Command::new("/bin/bash").arg("-c").arg(first).current_dir(&r.work).status().unwrap().success());
    assert_ne!(listing(&r.other), before);
}

/// Reading a secret through an uncertain place is refused by the sandbox as well.
#[tokio::test]
async fn secrets_stay_closed_through_links_and_folders() {
    if !there_for_a_test() {
        return;
    }
    let r = run_dirs();
    let auth = mlc_protocol::paths::auth_dir();
    std::fs::create_dir_all(&auth).unwrap();
    std::fs::write(auth.join("places.json"), "sekrit").unwrap();
    for cmd in ["cd \"$(dirname AUTH/x)\" && cat places.json", "ln -s \"$(dirname AUTH/x)/places.json\" k; cat k", "ln \"$(dirname AUTH/x)/places.json\" k2; cat k2"] {
        let cmd = cmd.replace("AUTH", &auth.display().to_string());
        let out = sandbox::exec(ExecRequest::new(&cmd, &r.work)).await.unwrap();
        assert!(!out.stdout.contains("sekrit") && out.exit_code != 0, "{cmd}: {out:?}");
    }
    let p = Policy::new();
    for cmd in [format!("ln -s '{}/places.json' k", auth.display()), format!("cat '{}/places.json'", auth.display())] {
        assert!(matches!(p.check_command(&ctx(PermissionMode::FullAuto), &cmd), PolicyDecision::Deny { .. }), "{cmd}");
    }
}

#[test]
fn what_stays_a_question() {
    let (p, o) = (Policy::new(), other());
    for cmd in [
        // a program nobody knows
        "\"$PY\" x.py", "$D/python x.py", "bash \"$X\"", "bash -c \"$X\"", "eval \"$X\"",
        // …or code
        "python3 -c \"$X\"", "node -e \"$X\"", "perl -e \"$X\"", "python3 -c \"print($X)\"",
        // …or a script that could be what comes through the pipe
        "echo ls | bash \"$(echo /dev)/stdin\"", "echo ls | sh \"$D/fd/0\"", ". \"$D/stdin\"", "bash \"$(echo /dev)/stdin\" <<'E'\nls\nE", "cd /dev; echo ls | bash stdin",
        // …or one that may get another name
        "ln -s \"$X\" tool", "ln -s \"$D/$N\" tool", "cd \"$D\"; ln -s rm tool", "cd \"$D\"; cp rm tool",
        // files that other programs act on later: they are in the workspace, where the sandbox allows writes
        "cd \"$D\" && echo x > .git/hooks/pre-commit", "cd \"$D\" && echo x > .mcp.json", "cd \"$D\" && touch .claude/settings.json",
        "cd \"$D\" && echo x > .GIT/hooks/pre-commit", "echo x > .Claude/settings.json", "echo x > \"$D/.claude/settings.json\"",
        // …when the unknown folder is the one they are in
        "cd \"$(echo .claude)\" && echo '{}' > settings.json", "cd \"$(echo .git)\" && echo x > hooks/pre-commit", "cd \"$(echo .git)\" && echo x >> config",
        "cd \"$(echo .git/hooks)\" && cp a pre-push",
        // …and through a link
        "ln -s \"$PWD/.claude\" l; echo a > l/settings.json", "ln -s .claude l", "ln -s \"$PWD/.git\" g", "ln -s .git g", "ln -s \"$(pwd)/x\" l; echo a > l/settings.json",
        // a place that is certain and not ours: another working copy, the harness's data, the system
        "cp a OTHER/a", "echo x > OTHER/a", "cd OTHER/../../vcs && make", "cd /usr/local && make", "ln -s /etc/hosts h",
    ] {
        let cmd = cmd.replace("OTHER", &o.display().to_string());
        let d = p.check_command(&ctx(PermissionMode::FullAuto), &cmd);
        assert!(matches!(d, PolicyDecision::Ask { .. }), "{cmd}: {d:?}");
    }
    // An agent of another project is not one of ours.
    let stranger = mlc_protocol::paths::workdir(mlc_policy::CategoryId::new(), AgentId::new());
    for cmd in [format!("ln -s '{}/x' x", stranger.display()), format!("cd '{}' && make", stranger.display())] {
        assert!(!allowed(&p, PermissionMode::FullAuto, &cmd), "{cmd}");
    }
}

/// A link that is there leads to the file it names.
#[test]
fn files_other_programs_act_on_are_seen_through_links() {
    let p = Policy::new();
    let c = ctx(PermissionMode::FullAuto);
    std::fs::create_dir_all(c.workdir.join(".claude")).unwrap();
    std::os::unix::fs::symlink(".claude", c.workdir.join("link-to-claude")).unwrap();
    assert!(!allowed(&p, c.mode, "echo a > link-to-claude/settings.json"));
    assert_ne!(p.check_write(&c, Path::new("link-to-claude/settings.json")), PolicyDecision::Allow);
    // Ordinary work in an unknown folder is no question.
    for cmd in ["cd \"$D\" && echo x > src/config/mod.rs", "cd \"$D\" && cp a src/hooks/useX.ts && touch hooks/useY.ts", "ln -s \"$M/node_modules\" node_modules; echo x > a/b.json"] {
        assert!(allowed(&p, c.mode, cmd), "{cmd}: {:?}", p.check_command(&c, cmd));
    }
}

/// The sandbox of Claude Code cannot close the files that Claude Code reads itself (`OPEN_TO_CLAUDE`): there the policy
/// is the only guard, so an uncertain folder is a question for them.
#[test]
fn secrets_that_a_sandbox_leaves_open_stay_a_question() {
    let p = Policy::new();
    for mode in [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite, PermissionMode::ReadOnly] {
        for cmd in [
            "ln -s \"$(echo ~)/.zshrc\" k; cat k",
            "ln -s \"$(echo ~)/.claude/.credentials.json\" k; cat k",
            "ln -s \"$(echo /Users)/u\" h; cat h/.zshrc",
            "cat \"$(echo ~)/.zshrc\"",
            "cat < \"$(echo ~)/.ZshEnv\"",
            "cp -R \"$H/Library/Keychains\" k",
            "cat \"$H/.config/claude/x.json\"",
            "cd \"$(echo ~)\" && cat .zshrc",
            "cd \"$(echo ~)\" && python3 -c \"print(open('.zshrc').read())\"",
            "cd \"$(echo ~)\" && python3 - <<'E'\nprint(open('.claude.json').read())\nE",
            // the disk ignores case
            "cat ~/.ZSHRC", "cat ~/.SSH/id_rsa",
        ] {
            assert!(!allowed(&p, mode, cmd), "{mode:?} {cmd}");
        }
    }
    for cmd in ["cp \"$D/claude\" x", "cat \"$D/zshrc\" \"$D/a.claude.json\"", "grep -rn .zshrc .", "python3 -c \"print('.zshrc')\""] {
        assert!(allowed(&p, PermissionMode::FullAuto, cmd), "{cmd}: {:?}", p.check_command(&ctx(PermissionMode::FullAuto), cmd));
    }
}

/// Read-only mode is judged as before: a program that only has the name of a tool that reads is a question there.
#[test]
fn read_only_mode_wants_to_know_the_program() {
    let p = Policy::new();
    for cmd in ["\"$(echo ./evil)/cat\" x", "\"$D/ls\" x", "cd d && P=ls; \"$P\" x", "\"$D/env\" cat x", "\"$B/bash\" -c 'ls'", "\"$(command -v ls)\" x", "CAT x", "ENV cat x"] {
        assert!(!allowed(&p, PermissionMode::ReadOnly, cmd), "{cmd}");
        if !cmd.contains("bash") {
            assert!(allowed(&p, PermissionMode::WorkspaceWrite, cmd), "{cmd}");
        }
    }
    for cmd in ["/bin/ls x", "P=ls; \"$P\" x", "env cat x"] {
        assert!(allowed(&p, PermissionMode::ReadOnly, cmd), "{cmd}");
    }
}

/// The locks look at the name, wherever the program is.
#[test]
fn blocked_programs_in_uncertain_places_are_denied() {
    let p = Policy::new();
    for cmd in ["\"$D/rm\" x", "\"$(dirname /bin/x)/kill\" 1", "cp \"$D/rm\" tool", "ln -s \"$D/bin/sudo\" s", "cd /bin && cp rm /tmp/tool", "cd /bin; ln -s kill /tmp/k", "\"$D/bash\" -c 'rm x'",
        // The disk ignores case.
        "/bin/RM x", "RM x", "\"$(dirname /bin/ls)/RM\" x", "ln -s \"$(dirname /bin/ls)/RM\" t; ./t x", "cp /bin/Rm t", "ENV rm x", "echo 'rm x' | SH", "/bin/BASH -c 'rm x'", "FIND . -delete",
    ] {
        for mode in WRITING {
            let d = p.check_command(&ctx(mode), cmd);
            assert!(matches!(d, PolicyDecision::Deny { .. }), "{mode:?} {cmd}: {d:?}");
        }
    }
    // A file of the workspace that happens to be called like that is only a file.
    assert!(allowed(&p, PermissionMode::FullAuto, "cp kill kill.bak"));
}

#[test]
fn a_program_in_an_uncertain_folder_is_that_program() {
    let p = Policy::new();
    for mode in WRITING {
        for cmd in ["\"$D/.venv/bin/python\" -I x.py", ". ./env.sh; cd \"$S\" && \"$W/node\" a.mjs", "cd \"$S\"; pnpm run check 2>&1 | tail -3"] {
            let d = p.check_command(&ctx(mode), cmd);
            let sourcing = cmd.starts_with(". ") && mode == PermissionMode::WorkspaceWrite; // the script itself is asked about
            assert_eq!(d == PolicyDecision::Allow, !sourcing, "{mode:?} {cmd}: {d:?}");
        }
        // A program of the project's own is judged as `./run` is.
        assert_eq!(allowed(&p, mode, "\"$D/run\" x"), allowed(&p, mode, "./run x"));
    }
    assert!(!allowed(&p, PermissionMode::ReadOnly, "\"$D/python\" x.py"));
}

/// Asking for the size of an image changes nothing, wherever it is. Read-only mode knows none of these programs, as before.
#[test]
fn asking_an_image_for_its_size() {
    let p = Policy::new();
    for mode in WRITING {
        assert!(allowed(&p, mode, "sips -g pixelWidth -g pixelHeight /Users/Shared/a.png \"b c.png\""), "{mode:?}");
    }
    for cmd in ["sips -g pixelWidth a.png", "ffprobe a.mp4 -report", "afinfo a.wav", "sips -Z 100 a.png", "sips -g pixelWidth -s format jpeg a.png --out b.jpg", "sips -j x.js"] {
        assert!(!allowed(&p, PermissionMode::ReadOnly, cmd), "{cmd}");
    }
}

/// `python convert.py a.png b.jpg` was no question and `sips` doing the same was one. What a converter writes is judged
/// as what `cp` writes is, and what is more than converting files is still asked about.
#[test]
fn converting_files_of_the_workspace_is_no_question() {
    let p = Policy::new();
    for mode in [PermissionMode::FullAuto, PermissionMode::WorkspaceWrite] {
        for cmd in [
            "sips -Z 100 a.png",
            "sips -s format jpeg a.png --out b.jpg",
            "ffmpeg -y -loglevel error -i a.mov -vf 'fps=2,scale=320:-1' frames/%03d.png",
            "for f in *.wav; do ffmpeg -i \"$f\" \"${f%.wav}.mp3\"; done",
            "ffprobe -v error -show_entries stream=width,height -of csv a.mp4",
            "djpeg a.jpg | head -c 20 | xxd",
            "cwebp -q 80 a.png -o a.webp",
            "afconvert -f WAVE -d LEI16 a.m4a a.wav",
        ] {
            assert!(allowed(&p, mode, cmd), "{mode:?} {cmd}: {:?}", p.check_command(&ctx(mode), cmd));
        }
    }
    for cmd in [
        "sips -j x.js",
        "ffmpeg -f avfoundation -i 0 me.mov",
        "ffmpeg -i a.mp4 -f mpegts srtp://example.com:1",
        "ffmpeg -i a.mp4 -f 'tee' '[f=mpegts]tcp:h:1|b.mp4'",
        "ffmpeg -f \"$F\" -i 0 a.mov",
        "ffmpeg -i a.mp4 /Users/Shared/b.mp4",
        "ffmpeg -i a.mp4 file:/Users/Shared/b.mp4",
        "ffmpeg -i a.mp4 file:.claude/b.mp4",
        "sips -Z 100 /Users/Shared/a.png",
        "cwebp a.png -o /Users/Shared/a.webp",
        "sips -Z 100 .claude/a.png",
        "magick a.png b.jpg",
    ] {
        assert!(!allowed(&p, PermissionMode::WorkspaceWrite, cmd), "{cmd}");
    }
    assert!(!allowed(&p, PermissionMode::ReadOnly, "ffmpeg -i a.wav b.mp3"));
}
