//! `main` and a branch of the project's git repository stay the same, whoever goes on where.

use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::{GIT_BRANCH, GitSync, MergeChoice, MergeSide, PERSON_BRANCH, RefUpdate, Repo, RepoOptions, VcsError};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

/// The git that Malachite runs finds nothing of the person who runs the tests.
fn environment() {
    static SET: Once = Once::new();
    // SAFETY: every test does this first, and nothing here reads another value.
    SET.call_once(|| unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    });
}

fn run(dir: &Path, args: &[&str]) -> Output {
    let user = ["-c", "user.name=T", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"];
    Command::new("git").args(user).args(args).current_dir(dir).envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")]).output().expect("git runs")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_string()
}

/// `git init` for a person T. What is set here counts before the settings of whoever runs the tests: their key signs nothing.
fn init(dir: &Path, branch: &str) {
    git(dir, &["init", "-q", "-b", branch]);
    for (name, value) in [("user.name", "T"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
        git(dir, &["config", name, value]);
    }
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        fs::write(dir.join(path), text).unwrap();
    }
}

fn read(dir: &Path, path: &str) -> String { fs::read_to_string(dir.join(path)).unwrap() }

/// The person commits everything in the folder with git.
fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    proj: PathBuf,
    repo: Repo,
}

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n";

/// A folder with git on `branch` that became a project.
fn world(branch: &str) -> World {
    environment();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let proj = root.join("proj");
    write(&proj, &[("a", LINES), ("b", "b\n"), ("d/e/f", "f\n"), (".gitignore", ".env\nout/\n")]);
    init(&proj, branch);
    commit(&proj, "start");
    write(&proj, &[("untracked", "the person's\n")]);
    let repo = Repo::open_with(root.join("vcs"), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    repo.import_dir(&proj, "main", Author::System, "Import proj").unwrap();
    World { _tmp: tmp, root, proj, repo }
}

fn same(branch: &str) -> GitSync { GitSync::Same { branch: branch.into(), moved: None } }

impl World {
    /// As mlcd does it: what came from git is merged into `main`, until both are the same or something waits.
    fn sync(&self) -> GitSync {
        loop {
            let before = run(&self.proj, &["for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads"]).stdout;
            let at = self.repo.sync_git(&self.proj).unwrap();
            if let GitSync::Same { branch, moved } = at {
                let before = String::from_utf8(before).unwrap();
                assert!(moved.is_none_or(|was| before.lines().any(|l| l == format!("{branch} {was}"))));
                return same(&branch);
            }
            let GitSync::Merge { .. } = &at else { return at };
            if self.repo.merge_as(GIT_BRANCH, "main", Author::Human).unwrap().is_pending() {
                return at;
            }
        }
    }

    /// Work of an agent lands on `main`.
    fn land(&self, message: &str, files: &[(&str, Option<&str>)]) -> ChangesetId {
        let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), c.map(|c| c.as_bytes().to_vec()))).collect();
        self.repo.commit_files("main", &files, Author::System, message).unwrap().id
    }

    fn main(&self) -> ChangesetId { self.repo.head("main").unwrap() }

    /// Both have the same files, and nobody is told that something is left to commit.
    #[track_caller]
    fn is_same(&self, branch: &str) {
        assert_eq!(self.sync(), same(branch));
        let here = self.repo.list_files(&self.main()).unwrap();
        let there = git(&self.proj, &["ls-tree", "-r", "-z", "--name-only", branch]);
        let there: BTreeSet<String> = there.split_terminator('\0').map(str::to_string).collect();
        assert_eq!(here.iter().filter(|p| *p != "untracked").cloned().collect::<BTreeSet<_>>(), there);
        for path in &there {
            let theirs = run(&self.proj, &["cat-file", "blob", &format!("{branch}:{path}")]).stdout;
            assert_eq!(self.repo.read_file(&self.main(), path).unwrap(), theirs, "{path}");
        }
        // Asked again, nothing moves.
        let before = (self.repo.git_state(&self.proj).unwrap(), git(&self.proj, &["for-each-ref"]));
        assert_eq!(self.repo.sync_git(&self.proj).unwrap(), same(branch));
        assert_eq!((self.repo.git_state(&self.proj).unwrap(), git(&self.proj, &["for-each-ref"])), before);
        if git(&self.proj, &["branch", "--show-current"]) == branch {
            assert_eq!(git(&self.proj, &["status", "--porcelain"]), "?? untracked");
            assert_eq!(self.repo.folder_as_taken().unwrap(), self.main());
            let in_folder: Vec<_> = self.repo.scan_dir(&self.proj).unwrap().files.into_keys().filter(|p| p != "untracked").collect();
            assert_eq!(in_folder, here.into_iter().filter(|p| p != "untracked").collect::<Vec<_>>());
        }
    }
}

#[test]
fn commits_come_in_and_landed_work_goes_out() {
    let w = world("main");
    w.is_same("main");
    assert_eq!(w.repo.log("main", 0).unwrap().len(), 1, "there was nothing to bring");

    write(&w.proj, &[("a", "one\n"), ("run", "#!/bin/sh\n"), ("b/was/a/file", "x\n")][..2]);
    fs::set_permissions(w.proj.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a", w.proj.join("link")).unwrap();
    fs::remove_file(w.proj.join("b")).unwrap();
    write(&w.proj, &[("b/was/a/file", "x\n")]);
    git(&w.proj, &["add", "-A", ":!untracked"]);
    git(&w.proj, &["commit", "-q", "-m", "The person's words\n\nand more of them"]);
    w.is_same("main");
    let came = w.repo.changeset(&w.main()).unwrap();
    assert_eq!((came.author, &*came.message, came.files_changed), (Author::Human, "The person's words\n\nand more of them", 5));
    let tree = w.repo.flat_tree(&w.main()).unwrap();
    assert!(tree["run"].exec && !tree["a"].exec && tree["link"].kind == mlc_vcs::EntryKind::Symlink);

    // Several commits are one change that names them.
    for n in 0..60 {
        git(&w.proj, &["commit", "-q", "--allow-empty", "-m", &format!("step {n}\n\nmore")]);
    }
    fs::remove_dir_all(w.proj.join("d")).unwrap();
    git(&w.proj, &["commit", "-qam", "the last"]);
    w.is_same("main");
    let said = w.repo.changeset(&w.main()).unwrap().message;
    assert!(said.starts_with("the last (and 60 more)\n\n* the last\n* step 59\n") && said.ends_with("* step 11\n* and 11 more"), "{said}");

    // And the other way: one commit on top of the person's, with the agents' words.
    let mine = git(&w.proj, &["rev-parse", "main"]);
    w.land("Agents' words\n\nand why", &[("a", Some("agents\n")), ("new/file", Some("new\n")), ("run", None)]);
    w.is_same("main");
    let words = git(&w.proj, &["log", "-1", "--format=%P%n%an%n%B", "main"]);
    assert!(words.starts_with(&format!("{mine}\nT\nAgents' words\n\nand why\n\nMalachite-Branch: main\n")), "{words}");
    assert_eq!((read(&w.proj, "a"), read(&w.proj, "new/file"), w.proj.join("run").exists()), ("agents\n".into(), "new\n".into(), false));
    w.land("first", &[("a", Some("1\n"))]);
    w.land("second", &[("a", Some("2\n"))]);
    w.is_same("main");
    assert!(git(&w.proj, &["log", "-1", "--format=%B", "main"]).starts_with("second (and 1 more)\n\n* second\n* first\n\n"));
    git(&w.proj, &["fsck", "--no-progress"]);
}

/// Who signs their commits gets signed ones, and never one without a signature.
#[test]
fn commits_are_signed_like_the_persons() {
    let w = world("main");
    w.is_same("main");
    let key = w.root.join("key");
    assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).status().unwrap().success());
    let signers = w.root.join("signers");
    fs::write(&signers, format!("t@t {}", fs::read_to_string(w.root.join("key.pub")).unwrap())).unwrap();
    let not_there = w.root.join("not-there");
    let set = |name: &str, value: &str| drop(git(&w.proj, &["config", name, value]));
    set("gpg.format", "ssh");
    set("gpg.ssh.allowedSignersFile", signers.to_str().unwrap());
    set("commit.gpgsign", "true");
    set("user.signingkey", not_there.to_str().unwrap());

    let before = git(&w.proj, &["rev-parse", "main"]);
    w.land("agents", &[("b", Some("agents\n"))]);
    let e = w.repo.sync_git(&w.proj).unwrap_err();
    assert!(matches!(&e, VcsError::Git(why) if why.starts_with("the commit could not be signed as yours: ")), "{e}");
    assert_eq!((git(&w.proj, &["rev-parse", "main"]), read(&w.proj, "b")), (before, "b\n".into()), "nothing goes over without it");

    set("user.signingkey", key.to_str().unwrap());
    w.is_same("main");
    assert_eq!(git(&w.proj, &["log", "-1", "--format=%G? %an <%ae> %cn <%ce> %s", "main"]), "G T <t@t> T <t@t> agents");
    assert_eq!(read(&w.proj, "b"), "agents\n");
}

/// Both went on: it is merged in Malachite, and git's branch goes on from the person's commit.
#[test]
fn both_sides_at_once() {
    let w = world("main");
    w.is_same("main");
    w.land("agents", &[("a", Some(&LINES.replace('7', "seven"))), ("d/e/f", None)]);
    write(&w.proj, &[("a", &LINES.replace('2', "two")), ("mine", "mine\n")]);
    git(&w.proj, &["add", "a", "mine"]);
    git(&w.proj, &["commit", "-qm", "mine"]);
    let mine = git(&w.proj, &["rev-parse", "main"]);
    w.is_same("main");
    assert_eq!(read(&w.proj, "a"), LINES.replace('2', "two").replace('7', "seven"));
    assert_eq!(git(&w.proj, &["log", "-1", "--format=%P %s", "main"]), format!("{mine} agents"), "what came from git is not told again");
    assert!(!w.proj.join("d").exists());
}

/// The same lines: decided in Malachite. Until then git's branch and the folder stay as they are.
#[test]
fn a_clash_waits_in_malachite() {
    let w = world("main");
    w.is_same("main");
    w.land("agents", &[("b", Some("agents\n")), ("other", Some("other\n"))]);
    write(&w.proj, &[("b", "mine\n")]);
    git(&w.proj, &["commit", "-qam", "mine"]);
    let (mine, main) = (git(&w.proj, &["rev-parse", "main"]), w.main());
    for _ in 0..2 {
        assert_eq!(w.sync(), GitSync::Merge { branch: "main".into() });
        assert_eq!((git(&w.proj, &["rev-parse", "main"]), w.main()), (mine.clone(), main));
    }
    // The person goes on meanwhile. It is one question still.
    git(&w.proj, &["commit", "-q", "--allow-empty", "-m", "an empty one"]);
    write(&w.proj, &[("a", "a\n")]);
    git(&w.proj, &["commit", "-qam", "more of mine"]);
    assert_eq!(w.sync(), GitSync::Merge { branch: "main".into() });
    let waiting = w.repo.pending_merges().unwrap();
    assert_eq!((waiting.len(), waiting[0].from.as_deref(), waiting[0].files.len()), (1, Some(GIT_BRANCH), 1));
    w.repo.resolve_merge_file(&waiting[0].id, "b", MergeChoice::Side(MergeSide::Ours), Author::Human, "agents").unwrap();
    w.repo.finish_merge(&waiting[0].id).unwrap();
    w.is_same("main");
    assert_eq!((read(&w.proj, "b"), read(&w.proj, "a"), read(&w.proj, "other")), ("agents\n".into(), "a\n".into(), "other\n".into()));
    git(&w.proj, &["merge-base", "--is-ancestor", &mine, "main"]);
}

/// They need not do it in Malachite: git may just as well get what `main` has.
#[test]
fn a_clash_can_be_settled_in_git() {
    let clash = || {
        let w = world("main");
        w.land("before", &[("c", Some("the start\n"))]);
        w.is_same("main");
        w.land("theirs", &[("c", Some("main's\n"))]);
        write(&w.proj, &[("c", "the person's\n")]);
        git(&w.proj, &["commit", "-qam", "mine"]);
        assert_eq!(w.sync(), GitSync::Merge { branch: "main".into() });
        w
    };
    let settled = |w: World| {
        w.land("more", &[("d/more", Some("more\n"))]);
        w.is_same("main");
        assert_eq!((read(&w.proj, "c"), read(&w.proj, "d/more")), ("main's\n".into(), "more\n".into()));
        assert_eq!(w.repo.pending_merges().unwrap().len(), 0, "nothing waits any more");
        // It is as if they had never clashed: the next one comes in, and what landed last can be undone.
        write(&w.proj, &[("c", "again\n")]);
        git(&w.proj, &["commit", "-qam", "again"]);
        w.is_same("main");
        w.land("last", &[("c", Some("last\n"))]);
        w.repo.undo("main").unwrap();
        w.is_same("main");
        assert_eq!(read(&w.proj, "c"), "again\n");
    };
    for text in ["main's\n", "the start\n"] {
        let w = clash();
        write(&w.proj, &[("c", text)]);
        git(&w.proj, &["commit", "-qam", "settled"]);
        settled(w);
    }
    let w = clash();
    w.repo.export_git("main", &w.proj).unwrap();
    git(&w.proj, &["merge", "-q", "-X", "theirs", "--no-edit", "malachite/main"]);
    settled(w);

    let w = clash();
    write(&w.proj, &[("c", "something else\n")]);
    git(&w.proj, &["commit", "-qam", "no better"]);
    assert_eq!(w.sync(), GitSync::Merge { branch: "main".into() });
}

/// `main` takes somebody else's version instead of its own, as `mlc vcs pull --force` does. Git takes back what is
/// dropped with a commit on top, and nothing of it returns.
#[test]
fn main_is_replaced() {
    let w = world("main");
    let theirs = w.land("theirs", &[("theirs", Some("1\n"))]);
    w.is_same("main");
    let replace = || {
        let at = w.repo.replace_in_git(&w.proj, theirs).unwrap();
        if matches!(at, GitSync::Same { .. }) {
            w.repo.push(&[RefUpdate { branch: "main".into(), old: w.main(), new: theirs, force: true }]).unwrap();
        }
        at
    };
    write(&w.proj, &[("mine", "1\n")]);
    git(&w.proj, &["add", "mine"]);
    git(&w.proj, &["commit", "-qm", "mine"]);
    w.land("agents", &[("agents", Some("1\n")), ("theirs", Some("2\n"))]);
    w.is_same("main");

    // The person is editing: neither moves.
    write(&w.proj, &[("theirs", "typing\n")]);
    let state = || (w.repo.git_state(&w.proj).unwrap(), w.repo.head(GIT_BRANCH).unwrap());
    let before = state();
    assert!(matches!(replace(), GitSync::Refused { files, .. } if files == ["theirs"]));
    assert_eq!((state(), read(&w.proj, "theirs")), (before, "typing\n".into()));

    // What they commit now is dropped with the rest.
    git(&w.proj, &["commit", "-qam", "typed"]);
    let typed = git(&w.proj, &["rev-parse", "main"]);
    assert!(matches!(replace(), GitSync::Same { moved: Some(was), .. } if was == typed));
    w.is_same("main");
    assert_eq!((w.main(), read(&w.proj, "theirs")), (theirs, "1\n".into()));
    assert!(!w.proj.join("mine").exists() && !w.proj.join("agents").exists());
    git(&w.proj, &["merge-base", "--is-ancestor", &typed, "main"]);

    // So is a clash that waits, and both go on as before.
    let settled = w.land("agents", &[("b", Some("agents\n"))]);
    write(&w.proj, &[("b", "mine\n")]);
    git(&w.proj, &["commit", "-qam", "mine"]);
    assert!(matches!(w.sync(), GitSync::Merge { .. }));
    assert!(matches!(replace(), GitSync::Same { .. }));
    w.is_same("main");
    assert_eq!((w.main(), read(&w.proj, "b"), w.repo.pending_merges().unwrap().len()), (theirs, "b\n".into(), 0));
    write(&w.proj, &[("b", "again\n")]);
    git(&w.proj, &["commit", "-qam", "again"]);
    w.is_same("main");
    assert_eq!(w.repo.read_file(&w.main(), "b").unwrap(), b"again\n");

    // Stopped before `main` moved: it is as if nothing had happened.
    w.repo.replace_in_git(&w.proj, settled).unwrap();
    assert_eq!(read(&w.proj, "b"), "agents\n");
    w.is_same("main");
    assert_eq!(read(&w.proj, "b"), "again\n");
}

/// Whatever is in the folder and not in a commit is the person's.
#[test]
fn what_is_not_committed_is_never_touched() {
    let refused = |files: &[&str]| files.iter().map(|f| f.to_string()).collect::<Vec<_>>();
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [(&'a str, Option<&'a str>)], &'a [&'a str]);
    let cases: [Case; 6] = [
        ("an edit", &[("b", "mine\n")], &[("b", Some("agents\n")), ("a", Some("x\n"))], &["b"]),
        ("a new file", &[("new", "mine\n")], &[("new", Some("agents\n"))], &["new"]),
        ("a file that agents remove", &[("b", "mine\n")], &[("b", None)], &["b"]),
        ("a file that is ignored", &[(".env", "SECRET\n")], &[(".env", Some("agents\n")), (".gitignore", None)], &[".env"]),
        ("a file that was never in git", &[], &[("untracked", Some("agents\n"))], &["untracked"]),
        ("a file where agents have a folder", &[("n", "mine\n")], &[("n/m", Some("agents\n"))], &["n"]),
    ];
    for (what, mine, agents, in_the_way) in cases {
        let w = world("main");
        w.is_same("main");
        write(&w.proj, mine);
        // Something else that is not committed does not matter.
        write(&w.proj, &[("d/e/f", "also mine\n"), ("out/built", "x")]);
        git(&w.proj, &["add", "d/e/f"]);
        let state = || (git(&w.proj, &["status", "--porcelain", "--ignored"]), git(&w.proj, &["rev-parse", "main"]), git(&w.proj, &["diff", "HEAD"]));
        let before = state();
        w.land("agents", agents);
        for _ in 0..2 {
            let GitSync::Refused { files, why, .. } = w.sync() else { panic!("{what}: not refused") };
            assert_eq!(files, refused(in_the_way), "{what}: {why}");
            assert_eq!(state(), before, "{what}: something was touched");
        }
        for (path, text) in mine {
            assert_eq!(read(&w.proj, path), *text, "{what}");
        }
        assert_eq!(git(&w.proj, &["log", "-1", "--format=%s", "malachite/main"]), "agents", "it is there to be looked at");
        // Out of the way: it goes on.
        for path in in_the_way {
            match run(&w.proj, &["ls-files", "--error-unmatch", path]).status.success() {
                true => drop(git(&w.proj, &["checkout", "-q", "HEAD", "--", path])),
                false => fs::rename(w.proj.join(path), w.root.join("aside")).unwrap(),
            }
        }
        assert_eq!(w.sync(), same("main"), "{what}");
        assert_eq!(read(&w.proj, "d/e/f"), "also mine\n");
    }
}

/// `mlc vcs commit`: Malachite has it first, and the folder has it already.
#[test]
fn what_the_person_commits_to_malachite_goes_to_git() {
    let w = world("main");
    w.is_same("main");
    write(&w.proj, &[("a", "mine\n"), ("new", "mine\n")]);
    fs::remove_file(w.proj.join("b")).unwrap();
    w.repo.create_branch(PERSON_BRANCH, "main", None).unwrap();
    w.repo.import_dir(&w.proj, PERSON_BRANCH, Author::Human, "to Malachite").unwrap();
    w.repo.merge(PERSON_BRANCH, "main").unwrap();
    w.is_same("main");
    assert_eq!(git(&w.proj, &["log", "-1", "--format=%s", "--name-only", "main"]), "to Malachite\n\na\nb\nnew");
}

/// A project from before: both sides went on for long, and the folder was not clean when it was taken.
#[test]
fn a_project_from_before_meets_git() {
    let w = world("main");
    write(&w.proj, &[("b", "not committed when it was taken\n")]);
    let repo = Repo::open_with(w.root.join("vcs2"), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    repo.import_dir(&w.proj, "main", Author::System, "Import proj").unwrap();
    let w = World { repo, ..w };
    git(&w.proj, &["checkout", "-q", "b"]); // and given up later
    w.land("agents", &[("a", Some(&LINES.replace('7', "seven"))), ("agents", Some("x\n"))]);
    fs::remove_dir_all(w.proj.join("d")).unwrap();
    write(&w.proj, &[("a", &LINES.replace('2', "two")), ("out/tracked", "although it is ignored\n")]);
    git(&w.proj, &["add", "-f", "out/tracked"]);
    git(&w.proj, &["commit", "-qam", "went on"]);
    // An export from before had a history of its own: that is not joined.
    let old = git(&w.proj, &["commit-tree", "HEAD^{tree}", "-m", "old export"]);
    git(&w.proj, &["update-ref", "refs/heads/malachite/main", &old]);
    assert_eq!(w.sync(), same("main"));
    assert_eq!(read(&w.proj, "a"), LINES.replace('2', "two").replace('7', "seven"));
    assert_eq!((read(&w.proj, "b"), read(&w.proj, "agents"), w.proj.join("d").exists()), ("b\n".into(), "x\n".into(), false));
    let files = w.repo.list_files(&w.main()).unwrap();
    assert_eq!(files, [".gitignore", "a", "agents", "b", "out/tracked", "untracked"], "gone in git, gone here; what git never had stays");
    assert_eq!(git(&w.proj, &["log", "--format=%s", "main"]), "agents\nwent on\nstart");
    assert_eq!(git(&w.proj, &["status", "--porcelain"]), "?? untracked");
}

/// Git's history may be rewritten: what counts is what the files are now.
#[test]
fn a_rewritten_history_is_followed() {
    let w = world("main");
    w.is_same("main");
    w.land("agents", &[("b", Some("agents\n")), ("new", Some("new\n"))]);
    w.is_same("main");
    git(&w.proj, &["commit", "-q", "--amend", "-m", "their words are better"]);
    w.is_same("main");
    write(&w.proj, &[("a", "mine\n")]);
    git(&w.proj, &["commit", "-qa", "--amend", "-m", "and with an edit"]);
    w.is_same("main");
    git(&w.proj, &["reset", "-q", "--hard", "HEAD~1"]);
    w.is_same("main");
    assert_eq!(w.repo.read_file(&w.main(), "b").unwrap(), b"b\n", "the person does not want it");
    assert_eq!(git(&w.proj, &["log", "--format=%s", "main"]), "start");
}

#[test]
fn undoing_goes_over_as_well() {
    let w = world("main");
    w.is_same("main");
    write(&w.proj, &[("a", "mine\n")]);
    git(&w.proj, &["commit", "-qam", "mine"]);
    w.is_same("main");
    w.land("agents", &[("b", Some("agents\n"))]);
    w.is_same("main");
    w.repo.undo("main").unwrap();
    w.is_same("main");
    assert_eq!((read(&w.proj, "a"), read(&w.proj, "b")), ("mine\n".into(), "b\n".into()));
    assert_eq!(git(&w.proj, &["rev-list", "--count", "main"]), "4", "nothing is taken out of git's history");
    // What came from git is not taken back here: it would only come again.
    assert!(matches!(w.repo.undo("main"), Err(VcsError::CameFromGit)));
    w.is_same("main");
    // By its name it is: as a new change.
    let mine = w.main();
    w.repo.undo_change("main", &mine, Author::Human).unwrap();
    w.is_same("main");
    assert_eq!(read(&w.proj, "a"), LINES);
}

/// The branch goes on, whatever is checked out where.
#[test]
fn another_branch_is_checked_out() {
    let w = world("main");
    w.is_same("main");
    git(&w.proj, &["checkout", "-q", "-b", "feature"]);
    write(&w.proj, &[("a", "feature\n")]);
    git(&w.proj, &["commit", "-qam", "feature"]);
    let taken = w.repo.folder_as_taken().unwrap();
    w.land("agents", &[("b", Some("agents\n"))]);
    w.is_same("main");
    assert_eq!((read(&w.proj, "a"), read(&w.proj, "b")), ("feature\n".into(), "b\n".into()), "the folder has the other branch");
    assert_eq!(w.repo.folder_as_taken().unwrap(), taken);
    // Checked out in another folder: that one gets the files.
    git(&w.proj, &["worktree", "add", "-q", "../tree", "main"]);
    let tree = w.root.join("tree");
    w.land("agents", &[("b", Some("agents 2\n"))]);
    w.is_same("main");
    assert_eq!((read(&tree, "b"), git(&tree, &["status", "--porcelain"])), ("agents 2\n".into(), String::new()));
    git(&w.proj, &["worktree", "remove", "../tree"]);
    git(&w.proj, &["checkout", "-q", "main"]);
    w.is_same("main");
    assert_eq!(w.repo.folder_as_taken().unwrap(), w.main());
}

/// It is the branch that the project began with.
#[test]
fn which_branch_goes_with_main() {
    let w = world("develop");
    std::thread::sleep(std::time::Duration::from_millis(1100)); // git's log knows seconds only
    git(&w.proj, &["checkout", "-q", "-b", "main"]);
    w.land("agents", &[("b", Some("agents\n"))]);
    w.is_same("develop");
    assert_eq!(git(&w.proj, &["log", "-1", "--format=%s", "main"]), "start");
    // The person can take another one, or none.
    assert!(matches!(w.repo.follow_git(&w.proj, Some("nope")), Err(VcsError::NoSuchBranch(_))));
    w.repo.follow_git(&w.proj, Some("main")).unwrap();
    w.is_same("main");
    assert_eq!(w.repo.read_file(&w.main(), "b").unwrap(), b"b\n", "as that one has it");
    w.repo.follow_git(&w.proj, None).unwrap();
    let main = w.land("agents", &[("b", Some("agents\n"))]);
    assert_eq!((w.sync(), w.repo.git_state(&w.proj).unwrap()), (GitSync::Off, None));
    w.repo.undo("main").unwrap();
    w.repo.reset_branch("main", main).unwrap();
    w.repo.follow_git(&w.proj, Some("")).unwrap();
    w.is_same("develop");
}

/// `git branch -m master main` is no reason to stop.
#[test]
fn a_renamed_branch_is_still_the_one() {
    let w = world("master");
    w.is_same("master");
    git(&w.proj, &["branch", "-q", "-m", "master", "main"]);
    w.land("agents", &[("b", Some("agents\n"))]);
    w.is_same("main");
    // One that has nothing to do with it is not taken instead.
    git(&w.proj, &["checkout", "-q", "--orphan", "other"]);
    git(&w.proj, &["commit", "-qm", "other"]);
    git(&w.proj, &["branch", "-q", "-D", "main"]);
    assert_eq!(w.sync(), GitSync::Off);
}

#[test]
fn a_name_changes_its_case() {
    let w = world("main");
    w.is_same("main");
    w.land("agents", &[("b", None), ("B", Some("b\n"))]);
    w.is_same("main");
    git(&w.proj, &["mv", "B", "b"]);
    git(&w.proj, &["commit", "-qm", "back"]);
    w.is_same("main");
    w.land("agents", &[("b", None), ("B", Some("and changed\n"))]);
    w.is_same("main");
    assert_eq!(read(&w.proj, "B"), "and changed\n");
}

/// Agents have the files of a submodule like every other. It is moved by the person.
#[test]
fn a_submodule_is_followed_and_never_changed() {
    let w = world("main");
    let lib = w.root.join("lib");
    write(&lib, &[("x", "x\n"), ("old", "old\n")]);
    init(&lib, "main");
    commit(&lib, "lib");
    w.is_same("main");
    git(&w.proj, &["submodule", "--quiet", "add", lib.to_str().unwrap(), "deep/lib"]);
    git(&w.proj, &["commit", "-qm", "with a library"]);
    let there = |path: &str| w.repo.read_file(&w.main(), path).map(|t| String::from_utf8(t).unwrap()).ok();
    assert_eq!(w.sync(), same("main"));
    assert_eq!((there("deep/lib/x"), there("deep/lib/old")), (Some("x\n".into()), Some("old\n".into())));
    fs::remove_file(lib.join("old")).unwrap();
    write(&lib, &[("x", "x 2\n")]);
    commit(&lib, "lib 2");
    git(&w.proj, &["submodule", "--quiet", "update", "--remote"]);
    let pinned = git(&w.proj.join("deep/lib"), &["rev-parse", "HEAD"]);
    git(&w.proj, &["commit", "-qam", "a new one"]);
    assert_eq!(w.sync(), same("main"));
    assert_eq!((there("deep/lib/x"), there("deep/lib/old")), (Some("x 2\n".into()), None));
    w.land("agents", &[("deep/lib/x", Some("agents\n")), ("b", Some("agents\n"))]);
    assert_eq!(w.sync(), same("main"));
    assert!(git(&w.proj, &["ls-tree", "main", "deep/"]).starts_with(&format!("160000 commit {pinned}")));
    assert_eq!((read(&w.proj, "b"), read(&w.proj, "deep/lib/x")), ("agents\n".into(), "x 2\n".into()));
    git(&w.proj, &["rm", "-qf", "deep/lib"]);
    git(&w.proj, &["commit", "-qm", "without it"]);
    assert_eq!(w.sync(), same("main"));
    assert!(there("deep/lib/x").is_none() || there("deep/lib/x") == Some("agents\n".into()));
}

/// Agents get a file as the folder has it (line endings, Git LFS), and no program of the project runs.
#[test]
fn filters_run_and_hooks_do_not() {
    let w = world("main");
    git(&w.proj, &["config", "filter.loud.smudge", "tr a-z A-Z"]);
    git(&w.proj, &["config", "filter.loud.clean", "tr A-Z a-z"]);
    git(&w.proj, &["config", "core.hooksPath", "hooks"]);
    let hook = format!("#!/bin/sh\ntouch '{}'\n", w.root.join("it-ran").display());
    write(&w.proj, &[(".gitattributes", "*.loud filter=loud\n*.bat text eol=crlf\n"), ("x.loud", "HELLO\n"), ("x.bat", "one\r\ntwo\r\n")]);
    commit(&w.proj, "filters");
    assert_eq!(git(&w.proj, &["show", "HEAD:x.loud"]), "hello");
    assert_eq!(w.sync(), same("main"));
    assert_eq!((w.repo.read_file(&w.main(), "x.loud").unwrap(), w.repo.read_file(&w.main(), "x.bat").unwrap()), (b"HELLO\n".to_vec(), b"one\r\ntwo\r\n".to_vec()));
    // What agents change is recorded as if the person had done it.
    w.land("agents", &[("x.loud", Some("AGENTS\n")), ("y.bat", Some("three\r\n"))]);
    assert_eq!(w.sync(), same("main"));
    assert_eq!((git(&w.proj, &["show", "HEAD:x.loud"]), git(&w.proj, &["show", "HEAD:y.bat"])), ("agents".into(), "three".into()));
    assert_eq!((read(&w.proj, "x.loud"), read(&w.proj, "y.bat"), git(&w.proj, &["status", "--porcelain"])), ("AGENTS\n".into(), "three\r\n".into(), String::new()));
    let hooks = ["post-merge", "post-checkout", "post-index-change", "reference-transaction", "pre-merge-commit"];
    let files: Vec<_> = hooks.iter().map(|h| (format!("hooks/{h}"), Some(hook.clone().into_bytes()))).collect();
    w.repo.commit_files("main", &files, Author::System, "hooks").unwrap();
    assert_eq!(w.sync(), same("main"));
    for h in hooks {
        fs::set_permissions(w.proj.join("hooks").join(h), fs::Permissions::from_mode(0o755)).unwrap();
    }
    commit(&w.proj, "they can run");
    let _ = fs::remove_file(w.root.join("it-ran"));
    w.land("agents", &[("b", Some("agents\n"))]);
    assert_eq!(w.sync(), same("main"));
    assert_eq!(read(&w.proj, "b"), "agents\n");
    assert!(!w.root.join("it-ran").exists(), "a hook ran");
}

/// Stopped at any point (the power goes, mlcd is killed): the next time finds the same files on both sides.
#[test]
fn stopping_halfway_does_no_harm() {
    let w = world("main");
    let state = w.root.join("vcs/git.json");
    w.is_same("main");
    let mut old = vec![fs::read(&state).unwrap()];
    write(&w.proj, &[("a", "mine\n")]);
    git(&w.proj, &["commit", "-qam", "mine"]);
    w.is_same("main");
    old.push(fs::read(&state).unwrap());
    w.land("agents", &[("b", Some("agents\n")), ("new", Some("new\n"))]);
    w.is_same("main");
    for before in old {
        // git has it, and it was not written down.
        fs::write(&state, before).unwrap();
        let had = w.repo.log("main", 0).unwrap().len();
        w.is_same("main");
        assert_eq!(w.repo.log("main", 0).unwrap().len(), had, "nothing is made twice");
    }
    // Not even where they met.
    fs::remove_file(&state).unwrap();
    w.is_same("main");
    write(&w.proj, &[("a", "mine again\n")]);
    git(&w.proj, &["commit", "-qam", "mine again"]);
    w.is_same("main");
    assert_eq!((read(&w.proj, "a"), read(&w.proj, "b")), ("mine again\n".into(), "agents\n".into()));
}

/// The person may merge `malachite/main` themselves. What they decide there is not asked again.
#[test]
fn merged_by_hand_is_fine() {
    for met in [true, false] {
        let w = world("main");
        if met {
            w.is_same("main");
        }
        write(&w.proj, &[("b", "mine\n")]);
        w.land("agents", &[("b", Some("agents\n")), ("new", Some("new\n"))]);
        match met {
            true => assert!(matches!(w.sync(), GitSync::Refused { .. })),
            // As it was before they were kept the same.
            false => drop(w.repo.export_git("main", &w.proj).unwrap()),
        }
        git(&w.proj, &["commit", "-qam", "mine"]);
        git(&w.proj, &["merge", "-q", "-X", "ours", "--no-edit", "malachite/main"]);
        w.land("meanwhile", &[("a", Some("agents\n"))]);
        w.is_same("main");
        assert_eq!((read(&w.proj, "a"), read(&w.proj, "b"), read(&w.proj, "new")), ("agents\n".into(), "mine\n".into(), "new\n".into()));
    }
}

/// The folder of a project that came from somewhere else.
#[test]
fn a_new_folder_begins_with_git() {
    for (is_empty, name) in [(false, "new"), (true, "empty")] {
        let mut w = world("main");
        w.proj = w.root.join(name);
        w.repo = Repo::open_with(w.root.join(format!("vcs-{name}")), RepoOptions { fsync: false, ..Default::default() }).unwrap();
        w.repo.create_empty_branch("main", None).unwrap();
        if !is_empty {
            w.land("one", &[("a", Some(LINES)), ("d/e/f", Some("f\n"))]);
            w.land("two", &[("line\nbreak", Some("odd\n")), (".gitignore", Some(".env\n"))]);
        }
        fs::create_dir(&w.proj).unwrap();
        w.repo.start_git(&w.proj).unwrap();
        assert!(w.repo.knows_git().unwrap());
        assert_eq!(w.sync(), same("main"));
        write(&w.proj, &[("untracked", "the person's\n")]);
        w.is_same("main");
        assert_eq!(git(&w.proj, &["rev-list", "--count", "HEAD"]), if is_empty { "1" } else { "2" });
        assert_eq!(git(&w.proj, &["log", "-1", "--format=%an <%ae>"]), "Malachite <malachite@localhost>", "the person has no name in git");
        assert_eq!(w.repo.scan_dir(&w.proj).unwrap().files.len(), if is_empty { 1 } else { 5 });
        // From then on it is like every other.
        write(&w.proj, &[("mine", "1\n")]);
        git(&w.proj, &["add", "mine"]);
        git(&w.proj, &["commit", "-qm", "mine"]);
        w.land("agents", &[("theirs", Some("2\n"))]);
        w.is_same("main");
        assert_eq!((read(&w.proj, "theirs"), w.repo.read_file(&w.main(), "mine").unwrap()), ("2\n".into(), b"1\n".to_vec()));
    }
}

#[test]
fn a_folder_without_git_is_left_alone() {
    let w = world("main");
    fs::rename(w.proj.join(".git"), w.root.join("git")).unwrap();
    assert_eq!((w.sync(), w.repo.git_state(&w.proj).unwrap()), (GitSync::Off, None));
    // Git comes later: the branch that is there then.
    init(&w.proj, "trunk");
    assert_eq!(w.sync(), GitSync::Off);
    w.land("agents", &[("b", Some("agents\n"))]);
    git(&w.proj, &["add", "a", "b", "d", ".gitignore"]);
    git(&w.proj, &["commit", "-qm", "git from now on"]);
    w.is_same("trunk");
    assert_eq!(read(&w.proj, "b"), "agents\n");
}
