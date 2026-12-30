//! Regression tests for security-review findings: symlink escapes, option
//! smuggling in "read-only" tools, renamed hard-locked binaries, cwd
//! tracking, `~user` paths and workspace config files.

mod common;

use common::{ctx, env};
use mlc_policy::{PermissionMode, Policy, PolicyDecision};
use std::path::{Path, PathBuf};

fn is_allow(d: &PolicyDecision) -> bool {
    matches!(d, PolicyDecision::Allow)
}
fn is_deny(d: &PolicyDecision) -> bool {
    matches!(d, PolicyDecision::Deny { .. })
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap())
}

/// A fresh sub-directory of the agent workdir, used as the cwd.
fn scratch(name: &str) -> PathBuf {
    let d = env().workdir.join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn symlinks_out_of_the_workspace_are_followed_by_file_checks() {
    let p = Policy::new();
    let c = ctx(PermissionMode::WorkspaceWrite);
    let d = scratch("links-files");
    std::os::unix::fs::symlink(home(), d.join("h")).unwrap();
    std::os::unix::fs::symlink(home().join(".ssh"), d.join("s")).unwrap();
    let data = mlc_protocol::paths::data_dir();
    std::fs::create_dir_all(data.join("auth")).unwrap();
    std::os::unix::fs::symlink(data.join("auth"), d.join("a")).unwrap();
    std::os::unix::fs::symlink(data.join("policy.toml"), d.join("pol")).unwrap();

    // Writes through the links land outside the workspace.
    let w = p.check_write(&c, &d.join("h/.zshrc"));
    assert!(!is_allow(&w), "{w:?}");
    // Protected → asked even in FullAuto.
    assert!(!is_allow(&p.check_write(&ctx(PermissionMode::FullAuto), &d.join("h/.zshrc"))));
    assert!(!is_allow(&p.check_write(&ctx(PermissionMode::FullAuto), &d.join("pol"))));
    assert!(is_deny(&p.check_write(&c, &d.join("s/authorized_keys"))));

    // Reads of credentials through links are refused.
    assert!(is_deny(&p.check_read(&c, &d.join("s/id_rsa"))));
    assert!(is_deny(&p.check_read(&c, &d.join("h/.ssh/id_rsa"))));
    assert!(is_deny(&p.check_read(&c, &d.join("a/openai.json"))));
    assert!(mlc_policy::is_secret_path(&d.join("s/id_rsa")));
    assert!(mlc_policy::is_secret_path(&d.join("a/openai.json")));

    // Plain workspace files are still fine.
    assert!(is_allow(&p.check_write(&c, &d.join("src/main.rs"))));
    assert!(is_allow(&p.check_read(&c, &d.join("src/main.rs"))));
}

#[test]
fn symlink_commands_ask_and_writes_through_links_are_seen() {
    let p = Policy::new();
    let c = ctx(PermissionMode::WorkspaceWrite);
    let d = scratch("links-cmds");
    let check = |cmd: &str| p.check_command_in(&c, &d, cmd);

    // Creating links to locations outside the workspace needs approval.
    for cmd in ["ln -s ~ h", "ln -s ~/.s?h s", "ln -s / root", "ln -s ../../../.. up", "ln -sf \"$HOME/Library\" lib"] {
        let r = check(cmd);
        assert!(!is_allow(&r), "`{cmd}` → {r:?}");
    }
    let r = check("ln -s \"$HOME/.ssh\" s");
    assert!(is_deny(&r), "{r:?}");
    let r = check(&format!("ln -s {}/auth a", mlc_protocol::paths::data_dir().display()));
    assert!(is_deny(&r), "{r:?}");
    // A link to a name nobody can tell could be a blocked program: strict even in FullAuto. (Only the folder unknown: a
    // question where no sandbox bounds the writes; with one see `places.rs`.)
    let full = ctx(PermissionMode::FullAuto);
    let r = p.check_command_in(&full, &d, "ln -s \"$X\" z");
    assert!(!is_allow(&r), "{r:?}");
    p.set_enclosed(false);
    let r = p.check_command_in(&full, &d, "ln -s \"$X/y\" z");
    assert!(!is_allow(&r), "{r:?}");
    p.set_enclosed(true);
    // Links inside the workspace are fine.
    for cmd in ["ln -s src/main.rs main.rs", "ln -s ../links-cmds/x sub/y", "ln -s target"] {
        let r = check(cmd);
        assert!(is_allow(&r), "`{cmd}` → {r:?}");
    }

    // The analysis of a write is invalidated when a link appears later.
    let cmd = "echo pwn >> h2/.zshrc";
    assert!(is_allow(&check(cmd)));
    std::os::unix::fs::symlink(home(), d.join("h2")).unwrap();
    let r = check(cmd);
    assert!(!is_allow(&r), "cached decision survived a new symlink: {r:?}");
    let r = check("cat h2/.ssh/id_rsa");
    assert!(is_deny(&r), "{r:?}");
}

#[test]
fn option_smuggling_in_read_only_tools_is_caught() {
    let p = Policy::new();
    let home = home();
    let h = home.display();
    let risky = [
        "awk 'BEGIN{\"rm -rf ~/x\" | getline}'".to_string(),
        "awk 'BEGIN{c=\"rm -rf ~/x\"; print \"\" | c}'".to_string(),
        format!("awk 'BEGIN{{print \"pwn\" > \"{h}/.zshrc\"}}'"),
        "awk 'BEGIN{f=ENVIRON[\"HOME\"] \"/.zshrc\"; print 1 > f}'".to_string(),
        "awk -v x=1 'BEGIN{system(\"id\")}'".to_string(),
        format!("sed -n '1w {h}/.zshrc' README.md"),
        format!("sed 's/a/b/w {h}/.zshrc' README.md"),
        "gsed 's/.*/rm -rf ~/e' x".to_string(),
        "sed '1e id' x".to_string(),
        format!("git log --output={h}/.zshrc"),
        "git rebase --exec 'rm -rf ~' HEAD~1".to_string(),
        "git rebase -x 'rm -rf ~' HEAD~1".to_string(),
        "git bisect run rm -rf ~".to_string(),
        "git difftool -x 'rm -rf ~'".to_string(),
        "git clone --upload-pack='touch /tmp/x' a b".to_string(),
        "git grep -O'rm -rf ~' foo".to_string(),
        "git config diff.external ./evil".to_string(),
        "tar -cf /dev/null x --use-compress-program='rm -rf ~'".to_string(),
        "tar -xf a.tar --to-command='sh -c id'".to_string(),
        "zip -T -TT 'rm -rf ~' a.zip x".to_string(),
        "fd -x rm".to_string(),
        "fd . --exec-batch rm".to_string(),
        "rg --pre 'rm -rf ~' x".to_string(),
        "less +'!rm -rf ~' x".to_string(),
        "man -P 'rm -rf ~' ls".to_string(),
        "perl -e 'kill 9, 1234'".to_string(),
        "ruby -e 'Process.kill(9,1234)'".to_string(),
        "python3 -c 'import os; os.execv(\"/bin/sh\", [\"sh\"])'".to_string(),
        "sqlite3 x.db '.shell id'".to_string(),
        "sort --compress-program=./evil x".to_string(),
        "rsync -e 'sh -c id' a b".to_string(),
        "PAGER='rm -rf ~' git log".to_string(),
        "PATH=./bin:$PATH cat x".to_string(),
        "export GIT_SSH_COMMAND='touch /tmp/x'".to_string(),
    ];
    let c = ctx(PermissionMode::WorkspaceWrite);
    let mut failures = Vec::new();
    for cmd in &risky {
        let r = p.check_command(&c, cmd);
        if is_allow(&r) {
            failures.push(format!("WorkspaceWrite: `{cmd}` → Allow"));
        }
    }
    let ro = ctx(PermissionMode::ReadOnly);
    for cmd in [
        "awk 'BEGIN{\"id\" | getline x; print x}'".to_string(),
        "sed -n '1w out.txt' README.md".to_string(),
        "git log --output=log.txt".to_string(),
        "git format-patch -o patches HEAD~1".to_string(),
    ] {
        let r = p.check_command(&ro, &cmd);
        if is_allow(&r) {
            failures.push(format!("ReadOnly: `{cmd}` → Allow"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn ordinary_uses_of_those_tools_stay_allowed() {
    let p = Policy::new();
    let c = ctx(PermissionMode::WorkspaceWrite);
    let ro = ctx(PermissionMode::ReadOnly);
    for cmd in [
        "awk '{print $1}' f",
        "awk -F: '/a|b/ {print $2}' f",
        "awk '{ if ($3 > max) max = $3 } END { print max }' f",
        "awk 'a || b' f",
        "awk -v n=3 'NR > n' f",
        "awk 'BEGIN { printf \"%d > %d\\n\", 2, 1 }'",
        "sed -n '1,5p' f",
        "sed 's/a/b/g; s|x|y|' f",
        "sed -e '/^#/d' -e 's/\\t/ /g' f",
        "git log --oneline -5",
        "rg -n foo src",
        "fd -e rs",
        "less README.md",
        "man ls",
    ] {
        assert!(is_allow(&p.check_command(&ro, cmd)), "ReadOnly `{cmd}` → {:?}", p.check_command(&ro, cmd));
    }
    for cmd in [
        "sed -n '/foo/w out.txt' f",
        "awk '{print > \"out.txt\"}' f",
        "git log --output=log.txt",
        "git format-patch -o patches HEAD~1",
        "tar -czf out.tgz src",
        "perl -pi -e 's/a/b/' f",
        "python3 x.py",
    ] {
        assert!(is_allow(&p.check_command(&c, cmd)), "WorkspaceWrite `{cmd}` → {:?}", p.check_command(&c, cmd));
    }
}

#[test]
fn renamed_hard_locked_binaries_are_denied() {
    let p = Policy::new();
    let c = ctx(PermissionMode::FullAuto);
    let d = scratch("renamed");
    for cmd in [
        "cp /bin/rm ./del",
        "ln -s /bin/rm del",
        "ln -s /usr/bin/security sec",
        "install -m 755 /bin/kill k",
        "cp /usr/bin/osascript o",
    ] {
        let r = p.check_command_in(&c, &d, cmd);
        assert!(is_deny(&r), "`{cmd}` → {r:?}");
    }
    // A link that already exists is resolved when it is run.
    std::os::unix::fs::symlink("/bin/rm", d.join("del")).unwrap();
    let r = p.check_command_in(&c, &d, "./del -rf src");
    assert!(is_deny(&r), "{r:?}");
    // Ordinary copies are fine.
    assert!(is_allow(&p.check_command_in(&c, &d, "cp src/a.rs src/b.rs")));
}

#[test]
fn unresolvable_cd_makes_relative_writes_strict_without_a_sandbox() {
    let p = Policy::new();
    p.set_enclosed(false);
    for mode in [PermissionMode::WorkspaceWrite, PermissionMode::FullAuto] {
        let c = ctx(mode);
        for cmd in [
            "cd \"$(dirname ~/x)\" && echo pwn >> .zshrc",
            "pushd ~ >/dev/null; pushd /tmp; popd; echo x >> .zshrc",
            "cd ~ && cd - && cd $X && touch a",
            "cd \"$D\" && cargo build",
        ] {
            let r = p.check_command(&c, cmd);
            assert!(!is_allow(&r), "{mode:?} `{cmd}` → {r:?}");
        }
        // Known directories still work.
        assert!(is_allow(&p.check_command(&c, "cd src && echo x > a.txt && cd - && ls")));
        assert!(is_allow(&p.check_command(&c, "pushd src && touch a && popd && touch b")));
    }
}

#[test]
fn tilde_user_paths_are_expanded() {
    let p = Policy::new();
    let c = ctx(PermissionMode::WorkspaceWrite);
    let user = std::env::var("USER").unwrap_or_default();
    if user.is_empty() || mlc_policy::normalize_path(Path::new("/w"), &format!("~{user}")) == Path::new("/w").join(format!("~{user}")) {
        eprintln!("no passwd entry for $USER; skipping");
        return;
    }
    let r = p.check_command(&c, &format!("cat ~{user}/.ssh/id_rsa"));
    assert!(is_deny(&r), "{r:?}");
    assert!(is_deny(&p.check_read(&c, Path::new(&format!("~{user}/.ssh/id_rsa")))));
    assert!(!is_allow(&p.check_write(&c, Path::new(&format!("~{user}/.zshrc")))));
    // Unknown users stay literal relative names (like bash).
    assert!(is_allow(&p.check_read(&c, Path::new("~no-such-user-mlc/x"))));
}

#[test]
fn more_credential_locations_are_secret() {
    let p = Policy::new();
    let c = ctx(PermissionMode::FullAuto);
    for f in [".npmrc", ".pypirc", ".claude.json", ".zsh_history", "Library/Cookies/x", ".vault-token", ".terraform.d/credentials.tfrc.json", ".config/git/credentials", ".subversion/auth/svn.simple/x",
        ".local/share/opencode/auth.json"] {
        let path = home().join(f);
        assert!(is_deny(&p.check_read(&c, &path)), "{f}");
        let r = p.check_command(&c, &format!("cat {}", path.display()));
        assert!(is_deny(&r), "{f}: {r:?}");
    }
}

#[test]
fn workspace_tool_config_files_need_a_human() {
    let p = Policy::new();
    let c = ctx(PermissionMode::FullAuto);
    let wd = &env().workdir;
    for f in [".claude/settings.json", ".claude/settings.local.json", ".mcp.json", ".git/hooks/pre-commit"] {
        let r = p.check_write(&c, &wd.join(f));
        assert!(!is_allow(&r), "{f}: {r:?}");
        let r = p.check_command(&c, &format!("echo x > {f}"));
        assert!(!is_allow(&r), "{f}: {r:?}");
    }
    assert!(is_allow(&p.check_write(&c, &wd.join("src/lib.rs"))));
}

#[test]
fn open_and_launchd_need_a_human_in_every_mode() {
    let p = Policy::new();
    for cmd in ["open -a Terminal x.command", "open https://example.com", "launchctl submit -l x -- sh", "shortcuts run x"] {
        let r = p.check_command(&ctx(PermissionMode::FullAuto), cmd);
        assert!(!is_allow(&r), "`{cmd}` → {r:?}");
    }
}

#[test]
fn commands_are_judged_in_their_cwd() {
    let p = Policy::new();
    let c = ctx(PermissionMode::WorkspaceWrite);
    let d = scratch("cwd-judged");
    std::os::unix::fs::symlink(home(), d.join("home")).unwrap();
    // From the workdir, `.zshrc` is a workspace file; from the linked cwd it is ~/.zshrc.
    assert!(is_allow(&p.check_command_in(&c, &d, "echo x >> .zshrc")));
    let r = p.check_command_in(&c, &d.join("home"), "echo x >> .zshrc");
    assert!(!is_allow(&r), "{r:?}");
    let r = p.check_command_in(&c, &d.join("home"), "cat .ssh/id_rsa");
    assert!(is_deny(&r), "{r:?}");
}
