//! The hardened clone plan and skill discovery (docs/specs/skills.md sections 3.2 and 6).
//!
//! This module only builds argument lists and reads directories; the daemon runs the plan through the sandbox
//! (`mlc_policy::exec`, network allowed for that one process, the staging dir as the only writable root, 90 s, a byte
//! watchdog) and never through a shell. No argument contains anything the caller typed except the URL, a validated
//! revision and the staging path.

use mlc_protocol::skills::{clean_rel_path, validate_git_url, MAX_SKILLS_PER_SOURCE, SKILL_FILE};
use std::path::{Path, PathBuf};

/// Wall-clock limit for the whole clone.
pub const CLONE_TIMEOUT_SECS: u64 = 90;
/// The staging directory may not grow past this while cloning (the daemon's watchdog kills the process group).
pub const CLONE_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Deepest directory (below the source root) where a `SKILL.md` is looked for.
pub const DISCOVERY_DEPTH: usize = 3;

/// `-c key=value` pairs every git invocation of the plan carries.
const GIT_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "protocol.allow=never",
    "protocol.https.allow=always",
    "http.followRedirects=initial",
    "core.fsmonitor=false",
    "core.symlinks=false",
    "credential.helper=",
    "filter.lfs.required=false",
    "filter.lfs.smudge=",
    "filter.lfs.process=",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitStep {
    /// `argv[0]` is `git`. No element is ever split or expanded.
    pub argv: Vec<String>,
    pub purpose: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClonePlan {
    pub steps: Vec<GitStep>,
    /// Environment of every step, on top of a scrubbed one.
    pub env: Vec<(String, String)>,
    pub timeout_secs: u64,
    pub max_bytes: u64,
    /// `<staging>/repo`: where the checkout ends up.
    pub repo_dir: PathBuf,
    /// The URL, for the error text.
    pub url: String,
}

/// A branch, tag or commit name: `[A-Za-z0-9._/-]`, at most 100, no leading `-`, no `..`, no leading `/`, no `//`.
pub fn validate_rev(rev: &str) -> Result<&str, String> {
    let ok = !rev.is_empty()
        && rev.len() <= 100
        && !rev.starts_with('-')
        && !rev.starts_with('/')
        && !rev.ends_with('/')
        && !rev.contains("..")
        && !rev.contains("//")
        && !rev.ends_with(".lock")
        && rev.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if ok { Ok(rev) } else { Err(format!("`{}` is not a branch, tag or commit name", crate::text::clean_line(rev, 40))) }
}

/// A full commit hash (40 hex for SHA-1, 64 for SHA-256): needs `fetch` instead of `clone --branch`.
pub fn is_commit_hash(rev: &str) -> bool { (rev.len() == 40 || rev.len() == 64) && rev.bytes().all(|b| b.is_ascii_hexdigit()) }

fn git(extra: &[&str]) -> Vec<String> {
    let mut v = vec!["git".to_string()];
    for c in GIT_CONFIG {
        v.push("-c".into());
        v.push((*c).into());
    }
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

/// The environment a git step runs with (on top of a minimal, scrubbed one): no prompts, no system or global config,
/// `HOME` inside the staging directory.
pub fn git_env(staging: &Path) -> Vec<(String, String)> {
    [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", "/usr/bin/true"),
        ("SSH_ASKPASS", "/usr/bin/true"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_ALLOW_PROTOCOL", "https"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("LC_ALL", "C"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .chain(std::iter::once(("HOME".to_string(), staging.to_string_lossy().into_owned())))
    .collect()
}

/// Plan the clone of `url` (re-validated here) at `rev` into `<staging>/repo`. `staging` must be absolute.
pub fn plan_clone(url: &str, rev: Option<&str>, staging: &Path) -> Result<ClonePlan, String> {
    let url = validate_git_url(url)?;
    if !staging.is_absolute() {
        return Err("the staging directory must be an absolute path".into());
    }
    let s = staging.to_string_lossy();
    if s.chars().any(|c| c.is_control()) || s.contains('\0') {
        return Err("bad staging path".into());
    }
    let repo = staging.join("repo");
    let repo_s = repo.to_string_lossy().into_owned();
    let mut steps = Vec::new();
    match rev {
        None => steps.push(GitStep {
            argv: git(&["clone", "--depth", "1", "--no-tags", "--single-branch", "--no-recurse-submodules", "--", &url, &repo_s]),
            purpose: "clone",
        }),
        Some(r) if !is_commit_hash(r) => {
            let r = validate_rev(r)?;
            steps.push(GitStep {
                argv: git(&["clone", "--depth", "1", "--no-tags", "--single-branch", "--no-recurse-submodules", "--branch", r, "--", &url, &repo_s]),
                purpose: "clone",
            });
        }
        Some(commit) => {
            // a commit cannot be cloned by name: init, add the remote, fetch that one commit, check it out
            steps.push(GitStep { argv: git(&["init", "--quiet", "--", &repo_s]), purpose: "init" });
            steps.push(GitStep { argv: git(&["-C", &repo_s, "remote", "add", "origin", "--", &url]), purpose: "remote" });
            steps.push(GitStep { argv: git(&["-C", &repo_s, "fetch", "--depth", "1", "--no-tags", "--no-recurse-submodules", "origin", commit]), purpose: "fetch" });
            steps.push(GitStep { argv: git(&["-C", &repo_s, "checkout", "--quiet", "--detach", "FETCH_HEAD"]), purpose: "checkout" });
        }
    }
    Ok(ClonePlan { steps, env: git_env(staging), timeout_secs: CLONE_TIMEOUT_SECS, max_bytes: CLONE_MAX_BYTES, repo_dir: repo, url })
}

/// The step that reads the commit that was checked out (stdout is the 40 hex).
pub fn rev_parse_step(plan: &ClonePlan) -> GitStep {
    GitStep { argv: git(&["-C", &plan.repo_dir.to_string_lossy(), "rev-parse", "HEAD"]), purpose: "rev-parse" }
}

/// Is `s` a commit id as `rev-parse` prints it?
pub fn parse_commit(stdout: &str) -> Option<String> {
    let t = stdout.trim();
    ((t.len() == 40 || t.len() == 64) && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_ascii_lowercase())
}

/// "could not clone <url>: <first line of git's error>", scrubbed of the home path and control characters.
pub fn clone_error(url: &str, stderr: &str, home: Option<&Path>) -> String {
    // git starts with progress ("Cloning into '<staging path>'...") and says what went wrong in a `fatal:`/`error:` line.
    let lines = || stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines()
        .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .or_else(|| lines().find(|l| !l.starts_with("Cloning into") && !l.starts_with("Initialized empty")))
        .unwrap_or("git failed without a message");
    let mut line = first.trim_start_matches("fatal: ").trim_start_matches("error: ").to_string();
    if let Some(h) = home {
        let h = h.to_string_lossy();
        if h.len() > 1 {
            line = line.replace(h.as_ref(), "~");
        }
    }
    format!("could not clone {url}: {}", crate::text::clean_line(&line, 200))
}

// ───────────────────────────── discovery ─────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundSkill {
    /// Directory of the skill relative to the source root (`/`-separated, empty = the root).
    pub rel_dir: String,
    pub dir: PathBuf,
}

/// Find the skills in a source tree. With `subdir`, only that directory (it must hold `SKILL.md`). Otherwise
/// breadth first, at most `DISCOVERY_DEPTH` levels below the root, never inside another skill, never through a
/// symlink, skipping `.git`. More than `MAX_SKILLS_PER_SOURCE` is an error naming the count. `label` names the source
/// in error texts.
pub fn find_skills(root: &Path, subdir: Option<&str>, label: &str) -> Result<Vec<FoundSkill>, String> {
    let is_skill_dir = |d: &Path| std::fs::symlink_metadata(d.join(SKILL_FILE)).map(|m| m.file_type().is_file()).unwrap_or(false);
    if let Some(sub) = subdir.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = clean_rel_path(sub)?;
        let mut cur = root.to_path_buf();
        for seg in clean.split('/').filter(|s| !s.is_empty()) {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_dir() => {}
                _ => return Err(format!("`{clean}` is not a directory in {label}")),
            }
        }
        if !is_skill_dir(&cur) {
            return Err(format!("no {SKILL_FILE} in `{clean}` of {label}"));
        }
        return Ok(vec![FoundSkill { rel_dir: clean, dir: cur }]);
    }
    let mut found = Vec::new();
    let mut level = vec![(String::new(), root.to_path_buf())];
    let mut visited = 0usize;
    for depth in 0..=DISCOVERY_DEPTH {
        let mut next = Vec::new();
        for (rel, dir) in level {
            visited += 1;
            if visited > 5000 {
                return Err(format!("{label} has too many directories to search"));
            }
            if is_skill_dir(&dir) {
                found.push(FoundSkill { rel_dir: rel, dir });
                continue; // never inside another skill
            }
            if depth == DISCOVERY_DEPTH {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut subs: Vec<_> = rd.flatten().filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false)).collect();
            subs.sort_by_key(|e| e.file_name());
            for e in subs {
                let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
                if name == ".git" || name == "node_modules" {
                    continue;
                }
                let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                next.push((r, e.path()));
            }
        }
        level = next;
    }
    if found.is_empty() {
        return Err(format!("no {SKILL_FILE} found in {label} (looked {DISCOVERY_DEPTH} levels deep)"));
    }
    if found.len() > MAX_SKILLS_PER_SOURCE {
        return Err(format!("{label} holds {} skills, at most {MAX_SKILLS_PER_SOURCE} per install: name one with a subdirectory", found.len()));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_clone_argv_is_exactly_the_specified_one() {
        let p = plan_clone("https://github.com/o/r", None, Path::new("/data/skills/a/.staging/X")).unwrap();
        assert_eq!(p.steps.len(), 1);
        let argv = &p.steps[0].argv;
        assert_eq!(argv[0], "git");
        let joined = argv.join(" ");
        for must in [
            "-c core.hooksPath=/dev/null",
            "-c protocol.allow=never",
            "-c protocol.https.allow=always",
            "-c http.followRedirects=initial",
            "-c core.fsmonitor=false",
            "-c core.symlinks=false",
            "-c credential.helper=",
            "-c filter.lfs.required=false",
            "clone --depth 1 --no-tags --single-branch --no-recurse-submodules -- https://github.com/o/r /data/skills/a/.staging/X/repo",
        ] {
            assert!(joined.contains(must), "missing `{must}` in {joined}");
        }
        assert!(!joined.contains("--branch"));
        let env: std::collections::HashMap<_, _> = p.env.iter().cloned().collect();
        assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(env["GIT_ASKPASS"], "/usr/bin/true");
        assert_eq!(env["GIT_CONFIG_NOSYSTEM"], "1");
        assert_eq!(env["GIT_CONFIG_GLOBAL"], "/dev/null");
        assert_eq!(env["HOME"], "/data/skills/a/.staging/X");
        assert_eq!((p.timeout_secs, p.max_bytes), (90, 50 * 1024 * 1024));
        assert_eq!(p.repo_dir, Path::new("/data/skills/a/.staging/X/repo"));
    }

    #[test]
    fn branch_and_commit_variants() {
        let st = Path::new("/s");
        let b = plan_clone("https://github.com/o/r", Some("v1.2/x"), st).unwrap();
        let a = &b.steps[0].argv;
        let i = a.iter().position(|x| x == "--branch").unwrap();
        assert_eq!(a[i + 1], "v1.2/x");
        assert!(a.iter().position(|x| x == "--").unwrap() > i, "the rev comes before `--`");
        let c = plan_clone("https://github.com/o/r", Some("0123456789abcdef0123456789abcdef01234567"), st).unwrap();
        assert_eq!(c.steps.iter().map(|s| s.purpose).collect::<Vec<_>>(), vec!["init", "remote", "fetch", "checkout"]);
        assert!(c.steps[2].argv.contains(&"0123456789abcdef0123456789abcdef01234567".to_string()));
        assert!(c.steps[3].argv.contains(&"FETCH_HEAD".to_string()));
        for s in &c.steps {
            assert!(s.argv.windows(2).any(|w| w == ["-c", "core.hooksPath=/dev/null"]), "{}: every step is hardened", s.purpose);
        }
    }

    #[test]
    fn hostile_inputs_never_reach_argv() {
        let st = Path::new("/s");
        for url in ["http://github.com/o/r", "ssh://git@github.com/o/r", "https://u:p@github.com/o/r", "https://github.com/o/r --upload-pack=x", "file:///etc", "--upload-pack=x", "https://127.0.0.1/o/r", "ext::sh -c x"] {
            assert!(plan_clone(url, None, st).is_err(), "{url}");
        }
        for rev in ["--upload-pack=x", "-x", "a b", "a;b", "a..b", "$(id)", "a\nb", "", "/abs", "x.lock", "a//b", "`x`"] {
            assert!(plan_clone("https://github.com/o/r", Some(rev), st).is_err(), "{rev:?}");
        }
        assert!(plan_clone("https://github.com/o/r", None, Path::new("relative")).is_err());
        assert!(plan_clone("https://github.com/o/r", None, Path::new("/a\nb")).is_err());
    }

    #[test]
    fn commit_and_error_helpers() {
        let st = Path::new("/s");
        let p = plan_clone("https://github.com/o/r", None, st).unwrap();
        assert_eq!(rev_parse_step(&p).argv.last().unwrap(), "HEAD");
        assert_eq!(parse_commit("0123456789abcdef0123456789abcdef01234567\n").unwrap().len(), 40);
        assert!(parse_commit("garbage").is_none());
        let e = clone_error("https://github.com/o/r", "\nfatal: repository '/Users/me/x' not found\u{7}\nmore", Some(Path::new("/Users/me")));
        assert_eq!(e, "could not clone https://github.com/o/r: repository '~/x' not found");
        assert!(clone_error("u", "", None).contains("without a message"));
        // git's progress line names the staging directory; the reason is the `fatal:` line after it
        let e = clone_error("https://h.example/o/r", "Cloning into '/data/skills/ag/.staging/s1/repo'...\nfatal: unable to access 'https://h.example/o/r/': Could not resolve host: h.example\n", None);
        assert_eq!(e, "could not clone https://h.example/o/r: unable to access 'https://h.example/o/r/': Could not resolve host: h.example");
        let e = clone_error("u", "Cloning into '/x'...\nwarning: You appear to have cloned an empty repository.\n", None);
        assert!(e.contains("empty repository") && !e.contains("/x"), "{e}");
    }

    fn mk(root: &Path, rel: &str) {
        std::fs::create_dir_all(root.join(rel)).unwrap();
        std::fs::write(root.join(rel).join("SKILL.md"), "x").unwrap();
    }

    #[test]
    fn discovery_rules() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        mk(r, "a");
        mk(r, "group/b");
        mk(r, "g1/g2/c");
        mk(r, "g1/g2/g3/too-deep");
        mk(r, "a/inner-skill"); // inside another skill: never
        mk(r, ".git/hooked");
        mk(r, "node_modules/x");
        let f = find_skills(r, None, "the repo").unwrap();
        let dirs: Vec<_> = f.iter().map(|s| s.rel_dir.as_str()).collect();
        assert_eq!(dirs, vec!["a", "group/b", "g1/g2/c"]);
        let one = find_skills(r, Some("group/b"), "the repo").unwrap();
        assert_eq!(one[0].rel_dir, "group/b");
        assert!(find_skills(r, Some("group"), "the repo").unwrap_err().contains("no SKILL.md"));
        assert!(find_skills(r, Some("../x"), "the repo").is_err());
        assert!(find_skills(r, Some("/etc"), "the repo").is_err());
        assert!(find_skills(r, Some("nope"), "the repo").is_err());
    }

    #[test]
    fn root_skill_and_empty_and_many() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("SKILL.md"), "x").unwrap();
        mk(t.path(), "sub");
        let f = find_skills(t.path(), None, "x").unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].rel_dir, "");
        let e = tempfile::tempdir().unwrap();
        assert_eq!(find_skills(e.path(), None, "the repo").unwrap_err(), "no SKILL.md found in the repo (looked 3 levels deep)");
        let m = tempfile::tempdir().unwrap();
        for i in 0..=MAX_SKILLS_PER_SOURCE {
            mk(m.path(), &format!("s{i:02}"));
        }
        let err = find_skills(m.path(), None, "the repo").unwrap_err();
        assert!(err.contains("21 skills"), "{err}");
    }

    #[test]
    fn discovery_does_not_follow_symlinked_dirs() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        mk(&outside, "evil");
        mk(&outside, "");
        let r = t.path().join("repo");
        std::fs::create_dir(&r).unwrap();
        std::os::unix::fs::symlink(&outside, r.join("link")).unwrap();
        assert!(find_skills(&r, None, "r").is_err());
        assert!(find_skills(&r, Some("link"), "r").is_err());
    }
}
