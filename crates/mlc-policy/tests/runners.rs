//! Package runners (`npx`, `uvx`, `uv run`, …): what they start is held against the blocked commands, and nothing else of
//! them is judged anew.

mod common;

use common::ctx;
use mlc_policy::{PermissionMode, Policy, PolicyDecision, RuleSet};

fn decide(toml: &str, mode: PermissionMode, cmd: &str) -> PolicyDecision {
    let p = Policy::with_rules(RuleSet::from_toml_str(toml).unwrap());
    p.set_enclosed(true);
    p.check_command(&ctx(mode), cmd)
}

fn is_deny(d: &PolicyDecision) -> bool {
    matches!(d, PolicyDecision::Deny { .. })
}

#[test]
fn a_blocked_command_is_not_hidden_behind_a_package_runner() {
    let cmds = [
        "npx ngrok http 80", "npx -y ngrok@5", "npx --yes @ngrok/ngrok@5.0.1 http 80", "npx kill-port 3000", "npx -- kill-port 3000", "NPX_X=1 npx NGROK",
        "npx -p ngrok foo", "npx -p foo -p ngrok bar", "npx --package=ngrok -- foo", "npx --package @scope/kill-port@2 foo", "npx -c 'rm x'",
        "npx --registry https://r.example ngrok", "npx x@npm:ngrok@5", "npx github:owner/ngrok#main", "pnpx ngrok", "bunx --bun ngrok",
        "npm exec ngrok", "npm exec -- ngrok http 80", "npm --prefix web exec ngrok", "npm x -y ngrok", "npm --package=ngrok exec foo",
        "pnpm dlx ngrok", "pnpm --package=ngrok dlx foo", "pnpm dlx -c 'echo a | xargs kill'", "pnpm exec rm x", "yarn dlx ngrok", "yarn dlx -p ngrok foo",
        "yarn exec rm x", "bun x ngrok", "bun x -p ngrok foo",
        "uvx sqlmap -u x", "uvx sqlmap==1.8", "uvx sqlmap@latest", "uvx 'sqlmap[x]>=1.0'", "uvx --from sqlmap python -m sqlmap", "uvx --from=sqlmap foo",
        "uvx --from git+https://github.com/sqlmapproject/sqlmap.git@1.8 foo", "uvx --with ruff,sqlmap foo", "uvx -p 3.12 sqlmap", "uv tool run sqlmap",
        "uv run rm x", "uv run --with requests rm x", "uv --directory web run -- rm x", "uv run sh -c 'rm x'", "uv run env A=1 rm x", "uv run find . -delete",
        "uv run \"$DIR/bin/rm\" x", "pipx run sqlmap", "pipx run --spec sqlmap==1.8 foo", "poetry run rm x", "bundle exec rm x", "rustup run stable rm x",
        "gem exec -g ngrok foo", "deno run -A npm:ngrok@5", "deno run -A npm:@scope/ngrok@5/bin", "deno -A npm:ngrok", "deno x ngrok",
        "go run github.com/projectdiscovery/nuclei/v3/cmd/nuclei@latest", "go run github.com/a/ngrok/v3@latest",
        "npx pnpm dlx ngrok", "env A=1 npx ngrok", "timeout 5 npx ngrok", "ls | xargs -n1 npx kill-port", "sh -c 'npx ngrok'", "cd web && npx ngrok",
    ];
    let wrong: Vec<&str> = cmds.into_iter().filter(|c| !is_deny(&decide("", PermissionMode::FullAuto, c))).collect();
    assert!(wrong.is_empty(), "should be refused:\n{}", wrong.join("\n"));
}

#[test]
fn ordinary_uses_of_a_package_runner_ask_nothing_new() {
    let cmds = [
        "npx tsc --noEmit", "npx -y prettier@3 --check .", "npx -p typescript tsc", "npx --package=typescript -- tsc", "npx vitest run kill rm", "npx -w rm tsc",
        "npx @kill/eslint .", "bunx vite build", "bunx --bun vite build", "bun x tsc", "npm exec -- tsc", "npm exec tsc", "pnpm dlx create-vite app",
        "pnpm exec tsc", "yarn dlx prettier .", "npm run rm", "npm test", "bun run build", "uvx ruff check", "uvx ruff@latest check", "uvx --from 'black[d]==24.1' black .",
        "uv tool run ruff check", "uv run pytest", "uv run pytest -k kill", "uv run --package op pytest", "uv run python manage.py migrate", "uv run -m pytest rm",
        "poetry run python manage.py test", "bundle exec rspec", "go run ./cmd/rm", "go run . rm",
    ];
    let wrong: Vec<String> =
        cmds.iter().map(|c| (c, decide("", PermissionMode::WorkspaceWrite, c))).filter(|(_, d)| *d != PolicyDecision::Allow).map(|(c, d)| format!("{c}\n    {d:?}")).collect();
    assert!(wrong.is_empty(), "should run:\n{}", wrong.join("\n"));
}

#[test]
fn the_reason_names_the_command_and_its_runner() {
    let PolicyDecision::Deny { reason } = decide("", PermissionMode::WorkspaceWrite, "npx -y ngrok@5 http 80") else { panic!("not refused") };
    assert!(reason.starts_with("`ngrok` is blocked here. Instead: ") && reason.ends_with("(inside `npx`)"), "{reason}");
}

#[test]
fn the_owners_rules_count_behind_a_runner() {
    let refused = |toml: &str, cmd: &str| is_deny(&decide(toml, PermissionMode::FullAuto, cmd));
    let unblocked = "[defaults]\nunblocked = [\"ngrok\"]\n";
    assert!(!refused(unblocked, "npx ngrok http 80"));
    assert!(refused(unblocked, "npx kill-port 3000"));
    let own = "[[block]]\nmatch = \"wrangler\"\ninstead = \"Ask.\"\n[[block]]\nmatch = \"vercel deploy*\"\ninstead = \"Ask.\"\n";
    assert!(refused(own, "npx wrangler deploy") && refused(own, "bunx vercel@latest deploy --prod"));
    assert!(!refused(own, "bunx vercel@latest build"));
}
