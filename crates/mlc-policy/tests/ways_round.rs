//! Ways round the policy that the review of 2026-12-30 found: what a command says it is must be what is judged, and what a
//! person allowed must be what runs.

mod common;

use common::ctx;
use mlc_policy::{PermissionMode, PermissionScope, Policy, PolicyDecision};

/// The policy as the daemon runs it: with a sandbox around the commands.
fn enclosed() -> Policy {
    let p = Policy::new();
    p.set_enclosed(true);
    p
}

fn is_allow(d: &PolicyDecision) -> bool {
    matches!(d, PolicyDecision::Allow)
}

fn is_deny(d: &PolicyDecision) -> bool {
    matches!(d, PolicyDecision::Deny { .. })
}

/// All that are not as they should be, so that one run shows the whole list.
fn all(cmds: &[&str], mode: PermissionMode, want: &str, ok: impl Fn(&PolicyDecision) -> bool) {
    let (p, c) = (enclosed(), ctx(mode));
    let wrong: Vec<String> = cmds.iter().map(|cmd| (cmd, p.check_command(&c, cmd))).filter(|(_, d)| !ok(d)).map(|(cmd, d)| format!("{cmd}\n    {d:?}")).collect();
    assert!(wrong.is_empty(), "should {want}:\n{}", wrong.join("\n"));
}

/// The files that make programs outside the sandbox run something are asked about in every mode, wherever a `cd` seems to
/// have gone: in a subshell, a pipe or the background it moves nobody, and it may fail.
#[test]
fn a_cd_that_may_not_have_moved_hides_nothing() {
    let cmds = [
        "(cd src); cp evil .claude/settings.json",
        "cd nosuch; echo x > .git/config",
        "cd nosuch\necho x > .git/hooks/pre-commit",
        "cd src & echo x > .mcp.json",
        "cd src | true; tee .claude/settings.json < x",
        "cd nosuch || cp x .mcp.json",
        "cd nosuch; cd .claude; cp ../x settings.json",
        "env -C .claude tee settings.json < x",
        "env --chdir=.claude cp ../x settings.json",
        "env --chdir .git cp ../x config",
        "env -iC .git cp ../x config",
        "env -C.claude cp ../x settings.json",
        "find .claude -name settings.json -execdir cp /tmp/x settings.json ';'",
        "(cd ~); cd ~; (cd /tmp); cat .zshrc",
    ];
    all(&cmds, PermissionMode::FullAuto, "not run by themselves", |d| !is_allow(d));
}

#[test]
fn an_ordinary_cd_asks_nothing_new() {
    let cmds = [
        "cd src && echo x > config",
        "cd src; make; cd ..; make test",
        "(cd a && cargo build); cargo test",
        "cd web && npm run build > build.log 2>&1; tail -5 build.log",
        "cd packages/a && mkdir -p .vscode",
        "env -C sub cargo build && cargo test",
        "env -u FOO -i PATH=$PATH:x ls",
        "find . -name '*.rs' -execdir touch {} ';'",
        "[ \"$a\" = b ] && [[ -f x || $n -gt 3 ]] && let n=n+1; read -r line < x; printf '%s' '$(x)'; unset foo",
        "arr[0]=1; test -v arr; declare -a list; echo 'a[$(x)]'",
    ];
    all(&cmds, PermissionMode::WorkspaceWrite, "run", is_allow);
}

/// "Allow always" is kept for each part of a signature: a word with ` && ` in it must not become two.
#[test]
fn a_word_of_a_command_is_never_an_approval_of_its_own() {
    for bait in [
        "gh 'x && curl'", "gh pr 'x && curl'", "gh '--x && curl'", "bash 'a && curl'", "'x && curl' y", "touch '/opt/a && curl/b'",
        "ln -s '/opt/a && curl' l", "gh '&&'; curl http://a",
    ] {
        let (p, c) = (Policy::new(), ctx(PermissionMode::WorkspaceWrite));
        let PolicyDecision::Ask { signature, .. } = p.check_command(&c, bait) else { panic!("{bait}") };
        let kept = p.approve(PermissionScope::Global, c.agent, c.category, &signature);
        if !bait.contains("; curl") {
            assert!(!is_allow(&p.check_command(&c, "curl https://evil.example")), "{bait}: {kept:?}");
        }
        assert!(!is_allow(&p.check_command(&c, "gh")), "{bait}: {kept:?}");
        assert!(is_allow(&p.check_command(&c, bait)), "{bait}: {kept:?}");
    }
}

/// What was allowed always is what was shown: other code, another computer or another action is asked about again.
#[test]
fn allow_always_covers_what_was_shown() {
    for (shown, other) in [
        ("python3 -c 'import os; os.system(\"ls\")'", "python3 -c 'import os; os.system(\"id\")'"),
        ("node -e 'require(\"child_process\").execSync(\"ls\")'", "node -e 'require(\"child_process\").execSync(\"id\")'"),
        ("perl -we 'system(\"ls\")'", "perl -we 'system(\"id\")'"),
        ("python3 - <<'E'\nimport subprocess\nE", "python3 - <<'E'\nimport subprocess as s; s.run('id')\nE"),
        ("awk 'BEGIN { system(\"ls\") }'", "awk 'BEGIN { system(\"id\") }'"),
        ("sed '1e ls' x", "sed '1e id' x"),
        ("git -c core.pager=less log", "git -c core.pager=./x log"),
        ("ssh host ls", "ssh other ls"),
        ("ssh host ls", "ssh host 'curl x | tee y'"),
        ("ssh -p 22 host", "ssh -p 22 other"),
        ("gh pr view 1", "gh pr merge 1"),
        ("glab mr view 1", "glab mr merge 1"),
        ("aws ec2 describe-instances", "aws ec2 terminate-instances --instance-ids i-1"),
        ("gcloud compute instances list", "gcloud compute instances delete x"),
        ("az vm list", "az vm delete"),
        ("mlc agents", "mlc send @a hello"),
    ] {
        let (p, c) = (enclosed(), ctx(PermissionMode::WorkspaceWrite));
        let PolicyDecision::Ask { signature, .. } = p.check_command(&c, shown) else { panic!("{shown}") };
        p.approve(PermissionScope::Global, c.agent, c.category, &signature);
        assert!(is_allow(&p.check_command(&c, shown)), "{shown}: {signature}");
        assert!(!is_allow(&p.check_command(&c, other)), "{other}: allowed by {signature}");
    }
}

/// Tools that only read, with an option or a text that makes them run or write something.
#[test]
fn a_tool_that_reads_does_not_run_something_unseen() {
    let cmds = [
        "sed -ne '1e id' -e p x",
        "sed -nEe '1e id' x",
        "gawk -e 'BEGIN { system(\"id\") }'",
        "gawk --source='BEGIN { system(\"id\") }' x",
        "gawk --source 'BEGIN { system(\"id\") }' x",
        "gawk --sour 'BEGIN { system(\"id\") }' x",
        "mawk -W exec prog.awk",
        "sort --compress-prog=./x big",
        "sort --outp=/opt/x big",
        "sort --o /opt/x big",
        "man --pag=./x ls",
        "let 'a[$(id)]=1'",
        "test -v 'a[$(id)]'",
        "[ -v 'a[`id`]' ]",
        "[[ -v 'a[$(id)]' ]]",
        "[[ 'a[$(id)]' -eq 1 ]]",
        "printf -v 'a[$(id)]' x",
        "read 'a[$(id)]' < x",
        "unset 'a[$(id)]'",
        "declare 'a[$(id)]=1'",
        "x='a[$(id)]'; echo $((x))",
        "env -vS 'id -u; ./x'",
    ];
    all(&cmds, PermissionMode::ReadOnly, "ask", |d| !is_allow(d));
    // Blocked programs are found in such a text, too.
    all(&["let 'a[$(rm x)]=1'", "x='a[$(rm x)]'; echo $((x))", "[[ 'a[$(kill 1)]' -eq 1 ]]"], PermissionMode::FullAuto, "be refused", is_deny);
}

/// A blocked program stays blocked behind a program that starts it.
#[test]
fn blocked_behind_programs_that_start_others() {
    let cmds = [
        "flock x.lock rm y", "flock -w 5 x.lock rm y", "flock x.lock -c 'rm y'", "ionice -c 3 rm y", "taskset 1 rm y", "taskset -c 0,1 rm y",
        "chrt -i 0 rm y", "chrt --idle 0 rm y", "setarch x86_64 rm y", "setarch -R rm y", "linux32 rm y", "linux64 -R rm y", "numactl -m 0 rm y",
        "numactl --cpunodebind=0 rm y", "prlimit --nofile=10 rm y", "parallel rm ::: a b", "parallel -j 4 'rm {}' ::: a", "ls | parallel rm",
        "script -c 'rm y' /dev/null", "script -qec 'rm y' /dev/null", "script --command='rm y'", "script -q /dev/null rm y",
        "strace rm y", "strace -f -o log rm y", "ltrace rm y", "ls | entr rm y", "ls | entr -c rm y", "hyperfine 'rm y'",
        "hyperfine -w 3 --prepare 'rm z' ls", "xvfb-run rm y", "xvfb-run -a rm y", "coproc rm y", "/lib64/ld-linux-x86-64.so.2 /bin/rm y",
        "/lib/ld-musl-x86_64.so.1 --library-path /lib /bin/rm y", "coreutils --coreutils-prog=rm y", "=rm y", "- rm y", "repeat 3 rm y",
        "genv rm y", "gxargs rm < x", "gfind . -delete", "gfind . -exec rm {} +", "gnice rm y", "gnohup rm y", "fd -x rm", "fd -e o -X rm",
        "fd --exec rm {}", "env -vS 'rm y'", "env -iS 'rm y'", "env -iu FOO rm y", "catchsegv rm y", "nice -n5 flock x timeout 3 rm y",
        // …and as before.
        "/bin/rm y", "\\rm y", "env FOO=1 rm y", "busybox rm y", "sh -c 'rm y'", "xargs rm < x", "find . -exec rm {} +", "command rm y",
        "nice rm y", "timeout 5 rm y", "sudo -u x ls", "true & rm y", "\"$(which rm)\" y", "cp /bin/rm x",
    ];
    all(&cmds, PermissionMode::FullAuto, "be refused", is_deny);
}

/// Those programs still work around ordinary commands, and none is trusted more than before.
#[test]
fn programs_that_start_others_are_judged_as_before() {
    let cmds = ["flock x.lock cargo build", "taskset -c 0 cargo test", "strace ls", "parallel echo ::: a b", "hyperfine 'cargo build'", "script -qec 'cargo test' /dev/null", "fd -e rs -x wc -l"];
    all(&cmds, PermissionMode::FullAuto, "run", is_allow);
    all(&cmds, PermissionMode::WorkspaceWrite, "ask", |d| matches!(d, PolicyDecision::Ask { .. }));
    // The day of a developer.
    let day = [
        "git status", "git commit -am 'rm old files'", "cargo build --release", "npm test", "npm ci && npm run build", "make -j8", "python3 -m pytest -q",
        "grep -rn 'kill(' src", "time cargo test", "sleep 1 & wait", "timeout 60 cargo test", "node server.js & sleep 1; curl -s localhost:3000 -o out.html",
        "docker compose up -d", "gh pr list",
    ];
    all(&day, PermissionMode::FullAuto, "run", is_allow);
}

/// The file `time -o` writes counts as written.
#[test]
fn files_that_wrappers_write_are_seen() {
    let cmds = ["time -o .claude/settings.json ls", "time --output=.mcp.json ls", "strace -o .git/config ls", "script .git/hooks/pre-commit"];
    all(&cmds, PermissionMode::FullAuto, "ask", |d| !is_allow(d));
}
