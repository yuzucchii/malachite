//! Skill scripts under the real Seatbelt sandbox, with fixtures outside `$TMPDIR` (which every sandbox may write)
//! so that "writes only in the working copy" can be shown. Skipped where `sandbox-exec` is missing; on Linux they run in
//! its sandbox, and fail without one.

mod common;

use mlc_policy::skill_run::{check_skill_script, SkillScriptSpec};
use mlc_policy::sandbox::there_for_a_test;
use mlc_protocol::SkillGrants;
use std::path::PathBuf;

struct Fx {
    _b: tempfile::TempDir,
    shelf: PathBuf,
    skill: PathBuf,
    work: PathBuf,
    sibling: PathBuf,
    granted: PathBuf,
    state: PathBuf,
}

fn fx() -> Fx {
    common::env();
    let b = tempfile::Builder::new().prefix("mlc-skill-run-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let base = std::fs::canonicalize(b.path()).unwrap();
    let shelf = base.join("skills");
    let skill = shelf.join("agent").join("demo");
    let (work, sibling, granted) = (base.join("work"), base.join("sibling"), base.join("granted"));
    for d in [skill.join("scripts"), work.clone(), sibling.clone(), granted.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    Fx { shelf, skill, work, sibling, granted, state: base.join("state"), _b: b }
}

fn run_spec<'a>(f: &'a Fx, script: &'a str, args: &'a [String], grants: &'a SkillGrants) -> SkillScriptSpec<'a> {
    let mut s = SkillScriptSpec::new("demo", &f.skill, &f.shelf, script, args, grants, &f.work);
    s.state_dir = Some(f.state.clone());
    s
}

#[tokio::test]
async fn writes_go_to_the_working_copy_and_granted_dirs_only() {
    if !there_for_a_test() {
        return;
    }
    let f = fx();
    let body = format!(
        "#!/bin/bash\necho in-work > mine.txt; echo \"work=$?\"\n\
         echo x > '{sib}/s.txt' 2>/dev/null; echo \"sibling=$?\"\n\
         echo x > '{gr}/g.txt' 2>/dev/null; echo \"granted=$?\"\n\
         echo x > \"$SKILL_DIR/scripts/planted.sh\" 2>/dev/null; echo \"shelf=$?\"\n\
         echo x > \"$SKILL_DIR/../planted\" 2>/dev/null; echo \"shelf-parent=$?\"\n\
         rm -rf \"$SKILL_DIR\" 2>/dev/null; echo \"rm=$?\"\n",
        sib = f.sibling.display(),
        gr = f.granted.display()
    );
    std::fs::write(f.skill.join("scripts/go.sh"), body).unwrap();
    let args = vec![];

    // No grants: only the working copy.
    let g0 = SkillGrants::default();
    let out = check_skill_script(&run_spec(&f, "scripts/go.sh", &args, &g0)).unwrap().run().await.unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert!(out.stdout.contains("work=0"), "{out:?}");
    for denied in ["sibling=1", "granted=1", "shelf=1", "shelf-parent=1"] {
        assert!(out.stdout.contains(denied), "{denied}: {out:?}");
    }
    assert!(f.work.join("mine.txt").exists());
    assert!(!f.sibling.join("s.txt").exists() && !f.granted.join("g.txt").exists());
    assert!(!f.skill.join("scripts/planted.sh").exists() && !f.shelf.join("planted").exists());
    assert!(f.skill.join("scripts/go.sh").exists(), "the skill survived `rm -rf $SKILL_DIR`");

    // With the grant for one directory: that one opens, the sibling and the shelf stay closed.
    let g1 = SkillGrants { paths: vec![f.granted.to_string_lossy().into_owned()], ..Default::default() };
    let out = check_skill_script(&run_spec(&f, "scripts/go.sh", &args, &g1)).unwrap().run().await.unwrap();
    assert!(out.stdout.contains("granted=0") && out.stdout.contains("sibling=1") && out.stdout.contains("shelf=1"), "{out:?}");
    assert!(f.granted.join("g.txt").exists() && !f.sibling.join("s.txt").exists());
}

#[tokio::test]
async fn network_is_off_without_the_grant_and_the_plan_says_so() {
    if !there_for_a_test() {
        return;
    }
    let f = fx();
    // A TCP connect to a non-loopback address fails fast under `(deny network-outbound)`; with network on it only
    // fails at the network level (unreachable or timeout), so compare the error texts instead of relying on a host.
    std::fs::write(f.skill.join("scripts/net.sh"), "#!/bin/bash\n(exec 3<>/dev/tcp/192.0.2.1/9) 2>&1 | head -1; echo done\n").unwrap();
    let args = vec![];
    let denied = check_skill_script(&run_spec(&f, "scripts/net.sh", &args, &SkillGrants::default())).unwrap();
    assert!(!denied.network);
    let out = denied.run().await.unwrap();
    // Linux: a network namespace with nothing but its own localhost has no way there at all.
    let unreachable = cfg!(target_os = "linux") && out.stdout.contains("Network is unreachable");
    assert!(unreachable || out.stdout.contains("Operation not permitted") || out.stdout.contains("denied") || out.stdout.contains("not permitted"), "{out:?}");
}
