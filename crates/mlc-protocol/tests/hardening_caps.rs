//! The capabilities of this round are offered by the daemon and a missing one is named in plain words.

use mlc_protocol::build::{API_LEVEL, BuildInfo, caps, compat, current};

fn daemon_with(provides: &[&str]) -> BuildInfo {
    BuildInfo { caps: provides.iter().map(|c| c.to_string()).collect(), ..current("mlcd") }
}

#[test]
fn this_rounds_capabilities_are_offered_and_a_missing_one_is_named_in_words() {
    for cap in ["providers.v1", "agents.tuning.v1", "souls.v1", "workflows.v1", "vcs.human.v1"] {
        assert!(caps::DAEMON.contains(&cap), "{cap} is provided");
        assert!(caps::describe(cap).is_some(), "{cap} has words");
    }
    assert_eq!(API_LEVEL, 1, "additive: the epoch does not move");
    // Everything the GUI or CLI wants, the daemon provides (else a matching pair would show a banner).
    assert!(caps::UI_WANTS.iter().chain(caps::CLI_WANTS).all(|c| caps::DAEMON.contains(c)));
    assert!(caps::DAEMON.iter().all(|c| caps::describe(c).is_some()), "every capability can be named for a person");
    assert!(compat(&current("malachite-ui"), &current("mlcd")).is_ok());

    // A daemon from before this round: the GUI says what is missing, in words and with the id.
    let old = daemon_with(&[caps::BUILD_INFO, caps::MANAGE_V1, caps::CHANNEL_ICONS, caps::UPDATES_V1, caps::QUIESCE]);
    let text = compat(&current("malachite-ui"), &old).summary("mlcd").unwrap();
    assert!(text.contains("agent souls [souls.v1]") && text.contains("providers, sign-in and API keys [providers.v1]"), "{text}");
    assert!(!text.contains("[updates.v1]"), "what is present is not listed: {text}");
    // Only the CLI wants hand commits.
    assert!(!text.contains("vcs.human.v1"));
    let cli = compat(&current("mlc"), &old).summary("mlcd").unwrap();
    assert!(cli.contains("committing by hand [vcs.human.v1]"), "{cli}");
}
