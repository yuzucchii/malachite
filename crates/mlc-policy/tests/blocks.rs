//! Blocked commands and what to do instead (docs/specs/autonomy.md §4): the default table, the owner's `[[block]]`s,
//! `[defaults] unblocked`, the deny lines, and the checks that must not be bypassed.

mod common;

use common::ctx;
use mlc_policy::{PermissionMode, PermissionScope, Policy, PolicyDecision, RuleSet};
use mlc_protocol::locks::{self, Block, DEFAULT_LOCKS};

fn deny_reason(d: PolicyDecision) -> String {
    match d {
        PolicyDecision::Deny { reason } => reason,
        other => panic!("expected Deny, got {other:?}"),
    }
}

fn policy(toml: &str) -> Policy {
    Policy::with_rules(RuleSet::from_toml_str(toml).unwrap())
}

#[test]
fn every_default_has_an_instead_line() {
    let rows = RuleSet::default().lock_rows();
    assert_eq!(rows.len(), DEFAULT_LOCKS.len());
    for r in &rows {
        assert!(!r.instead.trim().is_empty(), "{:?}", r.names);
        assert_eq!(r.instead, r.default_instead);
        assert!(!r.custom && !r.unblocked);
    }
    let p = Policy::new();
    for l in DEFAULT_LOCKS {
        for n in l.names {
            let n = n.trim_end_matches('*');
            let b = p.is_blocked(n).unwrap_or_else(|| panic!("{n}"));
            assert!(b.deny_line().contains("Instead: "), "{n}");
            assert_eq!(b.critical, l.critical, "{n}");
        }
    }
}

#[test]
fn rm_kill_sudo_deny_lines() {
    let p = Policy::new();
    let ws = ctx(PermissionMode::WorkspaceWrite);
    assert_eq!(
        deny_reason(p.check_command(&ws, "rm -rf build")),
        "`rm` is blocked here. Instead: Use delete_file: it removes the file and can be undone."
    );
    let kill = deny_reason(p.check_command(&ws, "kill -9 1234"));
    assert!(kill.starts_with("`kill` is blocked here. Instead: You can't signal processes."), "{kill}");
    assert!(kill.contains("fire_child"));
    let sudo = deny_reason(p.check_command(&ws, "sudo make install"));
    assert!(sudo.starts_with("`sudo` is blocked here. Instead: Nothing runs as admin here."), "{sudo}");
    // Inside a wrapper the note says where.
    let nested = deny_reason(p.check_command(&ws, "bash -c 'rm x'"));
    assert!(nested.starts_with("`rm` is blocked here."), "{nested}");
    // `find -delete` gets the `rm` row's text.
    assert_eq!(
        deny_reason(p.check_command(&ws, "find . -name '*.o' -delete")),
        "`find -delete` is blocked here. Instead: Use delete_file: it removes the file and can be undone."
    );
    // A program given by path.
    assert!(deny_reason(p.check_command(&ws, "/bin/rm x")).starts_with("`rm` is blocked here."));
}

#[test]
fn the_owner_text_replaces_the_default_for_the_whole_row() {
    let p = policy(
        r#"
        [[block]]
        match = "rm"
        instead = "Use delete_file. Never empty folders by hand."
        "#,
    );
    let ws = ctx(PermissionMode::WorkspaceWrite);
    assert_eq!(deny_reason(p.check_command(&ws, "rm a")), "`rm` is blocked here. Instead: Use delete_file. Never empty folders by hand.");
    assert!(deny_reason(p.check_command(&ws, "unlink a")).ends_with("Never empty folders by hand."));
    assert!(deny_reason(p.check_command(&ws, "find . -delete")).ends_with("Never empty folders by hand."));
    let rows = p.rules().lock_rows();
    assert_eq!(rows[0].instead, "Use delete_file. Never empty folders by hand.");
    assert_ne!(rows[0].instead, rows[0].default_instead);
    assert_eq!(rows.len(), DEFAULT_LOCKS.len(), "an override is not a row of its own");
}

#[test]
fn a_custom_block_denies_in_full_auto_and_cannot_be_approved() {
    let p = policy(
        r#"
        [[block]]
        match = "git push --force*"
        instead = "Push normally; if history must be rewritten, ask the owner with ask_user."

        [[block]]
        match = "docker"
        instead = "Containers are off on this Mac."

        [[rule]]
        match = "docker *"
        decision = "allow"
        unlock = true
        "#,
    );
    let fa = ctx(PermissionMode::FullAuto);
    assert_eq!(
        deny_reason(p.check_command(&fa, "git push --force origin main")),
        "`git push --force` is blocked here. Instead: Push normally; if history must be rewritten, ask the owner with ask_user."
    );
    assert!(matches!(p.check_command(&fa, "git push origin main"), PolicyDecision::Allow));
    assert!(deny_reason(p.check_command(&fa, "env A=1 git push --force")).starts_with("`git push --force` is blocked"));
    assert_eq!(deny_reason(p.check_command(&fa, "docker ps")), "`docker` is blocked here. Instead: Containers are off on this Mac.");
    assert!(deny_reason(p.check_command(&fa, "/usr/local/bin/docker ps")).starts_with("`docker` is blocked here."));
    // An approval changes nothing.
    p.approve(PermissionScope::Global, fa.agent, fa.category, "docker ps");
    p.approve(PermissionScope::Global, fa.agent, fa.category, "git push --force origin main");
    assert!(matches!(p.check_command(&fa, "docker ps"), PolicyDecision::Deny { .. }));
    assert!(matches!(p.check_command(&fa, "git push --force origin main"), PolicyDecision::Deny { .. }));
    let rows = p.rules().lock_rows();
    let custom: Vec<_> = rows.iter().filter(|r| r.custom).map(|r| r.names[0].as_str()).collect();
    assert_eq!(custom, ["git push --force*", "docker"]);
}

#[test]
fn copying_a_custom_blocked_binary_is_denied() {
    let p = policy("[[block]]\nmatch = \"docker\"\ninstead = \"No containers.\"\n");
    let fa = ctx(PermissionMode::FullAuto);
    for cmd in ["cp /usr/local/bin/docker ./d", "ln -s /usr/local/bin/docker dk", "cp /bin/rm ./del"] {
        let r = deny_reason(p.check_command(&fa, cmd));
        assert!(r.contains("copies or links a blocked program"), "{cmd}: {r}");
        assert!(r.contains("is blocked here."), "{cmd}: {r}");
    }
    assert!(!matches!(p.check_command(&fa, "cp ./a ./b"), PolicyDecision::Deny { .. }));
}

#[test]
fn only_non_critical_defaults_can_be_unblocked() {
    assert_eq!(
        RuleSet::validate_blocks(&[], &["rm".into()]).unwrap_err(),
        "`rm` can't be unblocked (deleting must stay undoable); you can change what agents are told instead."
    );
    assert!(RuleSet::validate_blocks(&[], &["kill".into()]).is_err());
    assert!(RuleSet::validate_blocks(&[], &["defaults".into()]).is_ok());
    assert!(RuleSet::validate_blocks(&[], &["cargo".into()]).unwrap_err().contains("isn't blocked by default"));
    let b = |m: &str| Block { pattern: m.into(), instead: String::new() };
    assert!(RuleSet::validate_blocks(&[b("")], &[]).is_err());
    assert!(RuleSet::validate_blocks(&[b("*")], &[]).is_err());
    assert!(RuleSet::validate_blocks(&[b("docker"), b("docker")], &[]).unwrap_err().contains("twice"));
    assert!(RuleSet::validate_blocks(&[b("docker"), b("rm")], &[]).is_ok());

    // `defaults` unblocked works; `rm` written by hand into the file is ignored (and warned about).
    let p = policy("[defaults]\nunblocked = [\"defaults\", \"rm\", \"mount\"]\n");
    let ws = ctx(PermissionMode::WorkspaceWrite);
    assert!(!matches!(p.check_command(&ws, "defaults read com.apple.dock"), PolicyDecision::Deny { .. }));
    assert!(p.is_blocked("defaults").is_none());
    assert!(p.is_blocked("rm").is_some());
    assert!(p.is_blocked("umount").is_none(), "the row's first name unblocks the row");
    assert!(matches!(p.check_command(&ws, "rm x"), PolicyDecision::Deny { .. }));
    let warnings = p.rules().warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("`rm`"));
    let rows = p.rules().lock_rows();
    assert!(rows.iter().find(|r| r.names[0] == "defaults").unwrap().unblocked);
    assert!(!rows[0].unblocked);
}

#[test]
fn unlock_on_a_critical_name_is_ignored() {
    let p = policy(
        r#"
        [[rule]]
        match = "sudo *"
        decision = "allow"
        unlock = true

        [[rule]]
        match = "chown *"
        decision = "allow"
        unlock = true
        "#,
    );
    let fa = ctx(PermissionMode::FullAuto);
    assert!(deny_reason(p.check_command(&fa, "sudo ls")).starts_with("`sudo` is blocked here."));
    assert!(matches!(p.check_command(&fa, "chown me file"), PolicyDecision::Allow));
    let w = p.rules().warnings();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("sudo"));
}

#[test]
fn set_rules_takes_effect_at_once() {
    let p = Policy::new();
    let ws = ctx(PermissionMode::FullAuto);
    assert!(matches!(p.check_command(&ws, "terraform apply"), PolicyDecision::Allow));
    let mut rules = p.rules();
    rules.blocks.push(Block { pattern: "terraform".into(), instead: "Ask the owner.".into() });
    p.set_rules(rules);
    assert_eq!(deny_reason(p.check_command(&ws, "terraform apply")), "`terraform` is blocked here. Instead: Ask the owner.");
    // The Claude Code route's form of the same line.
    assert_eq!(
        locks::for_claude_code(&deny_reason(p.check_command(&ws, "rm x"))),
        "`rm` is blocked here. Instead: Use mcp__malachite__delete_file: it removes the file and can be undone."
    );
}

#[test]
fn round_trips_through_toml() {
    let src = "[[rule]]\nmatch = \"docker *\"\ndecision = \"ask\"\n\n[[block]]\nmatch = \"docker\"\ninstead = \"No.\"\n\n[defaults]\nunblocked = [\"osascript\"]\n";
    let rs = RuleSet::from_toml_str(src).unwrap();
    assert_eq!(rs.blocks.len(), 1);
    assert_eq!(rs.defaults.unblocked, ["osascript"]);
    assert_eq!(RuleSet::from_toml_str(&rs.to_toml_string()).unwrap(), rs);
    // A file with rules only still writes no empty tables.
    let plain = RuleSet::from_toml_str("[[rule]]\nmatch = \"x\"\ndecision = \"deny\"\n").unwrap();
    assert!(!plain.to_toml_string().contains("block") && !plain.to_toml_string().contains("defaults"));
}

#[test]
fn the_owners_mlc_commands_are_refused_with_an_instead_line() {
    let p = Policy::new();
    for mode in [PermissionMode::WorkspaceWrite, PermissionMode::FullAuto] {
        let c = ctx(mode);
        for cmd in ["mlc adk install", "mlc --socket /tmp/x.sock adk install --force", "env FOO=1 mlc adk install", "mlc providers enable-api google-cloud --yes"] {
            let why = deny_reason(p.check_command(&c, cmd));
            assert!(why.contains("is the owner's command. Instead: "), "{cmd}: {why}");
        }
    }
    // Reading the ADK status is not refused outright.
    let ws = ctx(PermissionMode::FullAuto);
    assert!(!matches!(p.check_command(&ws, "mlc adk status"), PolicyDecision::Deny { .. }));
    // What goes from the disk is the owner's decision; looking is anybody's.
    for cmd in ["mlc storage clean --yes", "mlc storage --refresh clean --builds", "mlc storage auto on"] {
        assert!(deny_reason(p.check_command(&ws, cmd)).contains("the owner's commands. Instead: "), "{cmd}");
    }
    for cmd in ["mlc storage builds set smallest", "mlc storage builds delete @ada --yes", "mlc --json storage builds compress"] {
        assert!(deny_reason(p.check_command(&ws, cmd)).contains("the owner's choice. Instead: "), "{cmd}");
    }
    assert!(deny_reason(p.check_command(&ws, "mlc storage languages remove rust")).contains("Instead: "));
    let looks = [
        "mlc storage", "mlc storage of builds", "mlc storage clean --dry-run", "mlc storage auto",
        "mlc storage builds", "mlc storage builds estimate", "mlc storage languages", "mlc storage languages show rust", "mlc storage languages add kc.toml",
    ];
    for cmd in looks {
        assert!(!matches!(p.check_command(&ws, cmd), PolicyDecision::Deny { .. }), "{cmd}");
    }
}
