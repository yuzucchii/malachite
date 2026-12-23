//! The presets against the real tools that are installed here: what the tool builds is recognised, comes out of the store
//! so that the tool has no more to do than if it had never been in it, and comes back when it was deleted.
//!
//! By hand, because no other Mac has the same tools: `cargo test -p mlc-buildstore --test tools -- --ignored --nocapture`.
//! Nothing is downloaded. A preset that passes says `checked = "run"`.

use mlc_buildstore::{Job, Presets, Store, kinds};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Each file with its time and its length.
type Files = BTreeMap<PathBuf, (i64, i64, u64)>;

struct Try {
    t: tempfile::TempDir,
}

impl Try {
    fn new(files: &[(&str, &str)]) -> Try {
        let t = tempfile::Builder::new().prefix("mlctools").tempdir().unwrap();
        let me = Try { t };
        for (f, text) in files {
            let p = me.root().parent().unwrap().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        me
    }

    fn root(&self) -> PathBuf { self.t.path().canonicalize().unwrap().join("p") }

    /// The caches of the tools go into the temporary folder too.
    fn sh(&self, command: &str) -> String {
        let cache = self.t.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let mut c = Command::new("sh");
        c.args(["-ec", command]).current_dir(self.root());
        for (k, v) in Presets::shipped().shared_caches(&cache) {
            c.env(k, v);
        }
        let o = c.env("GOFLAGS", "-mod=mod").env("GOTOOLCHAIN", "local").output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(o.status.success(), "{command}\n{text}");
        text
    }

    /// `build` makes these folders (`name:preset`), again and again.
    fn build(&self, build: &str, folders: &[&str]) {
        let root = self.root();
        let all = Presets::shipped();
        let found = || kinds::find(&root, all, "p", &|_| false);
        assert!(found().is_empty(), "{:?}", found());
        self.sh(build);
        let names = || found().iter().map(|(p, k)| format!("{}:{}", p.strip_prefix(&root).unwrap().display(), k.language)).collect::<Vec<_>>();
        assert_eq!(names(), folders);
        let times = || {
            let mut out = Files::new();
            for (p, _) in found() {
                seen(&p, &mut out);
            }
            out
        };
        let changes = |from: &Files, to: &Files| {
            let mut c: Vec<PathBuf> = to.iter().filter(|(p, t)| from.get(*p) != Some(t)).map(|(p, _)| p.clone()).collect();
            c.extend(from.keys().filter(|p| !to.contains_key(*p)).cloned());
            c
        };
        // What the tool writes when there is nothing to do.
        let (a, _) = (times(), self.sh(build));
        let (b, _) = (times(), self.sh(build));
        let mut always = changes(&a, &b);
        always.extend(changes(&b, &times()));

        let store = Store::open(&self.t.path().join("store")).unwrap();
        let before = times();
        let packed: Vec<(PathBuf, String)> = found().into_iter().map(|(p, k)| (p, k.language.clone())).collect();
        for (folder, language) in &packed {
            let job = Job { folder, owner: "a", project: "p", language, level: 3, leave_out: &[], again: true, threads: 4, used_ms: 0 };
            let done = store.pack(&job, &|_| true).unwrap();
            store.swap(&done, &|_| true).unwrap();
            assert!(!folder.exists());
        }
        for (folder, _) in &packed {
            assert!(store.unpack(folder, 4).unwrap().is_some());
        }
        let not_same = changes(&before, &times());
        assert!(not_same.is_empty(), "out of the store as it was, but {not_same:?}");
        self.sh(build);
        // A log of every run has a name of its own.
        let log = |p: &PathBuf| !before.contains_key(p) && always.iter().any(|a| a.parent() == p.parent());
        let more: Vec<PathBuf> = changes(&before, &times()).into_iter().filter(|p| !always.contains(p) && !log(p)).collect();
        assert!(more.is_empty(), "the tool did more than without the store: {more:?}");

        // Deleted: the same command makes it again.
        for (folder, k) in found() {
            assert!(k.deletable(&folder), "{}", folder.display());
            store.delete(&folder, &k, false).unwrap();
        }
        assert!(found().is_empty());
        self.sh(build);
        assert_eq!(names(), folders);
    }
}

/// Files and links: a folder changes with what is in it.
fn seen(folder: &Path, out: &mut Files) {
    for e in std::fs::read_dir(folder).unwrap().flatten() {
        let md = e.path().symlink_metadata().unwrap();
        if md.is_dir() {
            seen(&e.path(), out);
        } else {
            out.insert(e.path(), (md.mtime(), md.mtime_nsec(), md.len()));
        }
    }
}

#[test]
#[ignore = "by hand: needs the tool"]
fn go() {
    Try::new(&[
        ("p/go.mod", "module example.org/app\n\ngo 1.27\n\nrequire example.org/x v0.0.0\n\nreplace example.org/x => ../x\n"),
        ("p/main.go", "package main\n\nimport \"example.org/x\"\n\nfunc main() { println(x.Word()) }\n"),
        ("x/go.mod", "module example.org/x\n\ngo 1.27\n"),
        ("x/x.go", "package x\n\nfunc Word() string { return \"hi\" }\n"),
    ])
    .build("go mod vendor && go build -mod=vendor -o app . && ./app", &["vendor:go"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn swift() {
    Try::new(&[
        ("p/Package.swift", "// swift-tools-version:6.0\nimport PackageDescription\nlet package = Package(name: \"App\", targets: [.executableTarget(name: \"App\")])\n"),
        ("p/Sources/App/main.swift", "print(\"hi\")\n"),
    ])
    .build("swift build", &[".build:swift"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn xcode() {
    Try::new(&[
        ("p/Package.swift", "// swift-tools-version:6.0\nimport PackageDescription\nlet package = Package(name: \"App\", targets: [.executableTarget(name: \"App\")])\n"),
        ("p/Sources/App/main.swift", "print(\"hi\")\n"),
    ])
    .build("xcodebuild -scheme App -destination 'platform=macOS' -derivedDataPath DD build", &["DD:xcode"]);
}

/// A package without a server.
const PACK: &str = "cd ../dep && [ -f dep-1.0.0.tgz ] || npm pack --silent; cd ../p; ";
const NODE: &[(&str, &str)] = &[
    ("p/package.json", "{\"name\": \"app\", \"version\": \"1.0.0\", \"dependencies\": {\"dep\": \"file:../dep/dep-1.0.0.tgz\"}}"),
    ("p/index.js", "console.log(require('dep'))\n"),
    ("dep/package.json", "{\"name\": \"dep\", \"version\": \"1.0.0\"}"),
    ("dep/index.js", "module.exports = 'hi'\n"),
];

#[test]
#[ignore = "by hand: needs the tool"]
fn npm() { Try::new(NODE).build(&format!("{PACK} npm install --offline --no-audit && node index.js"), &["node_modules:node"]); }

#[test]
#[ignore = "by hand: needs the tool"]
fn bun() { Try::new(NODE).build(&format!("{PACK} bun install && bun index.js"), &["node_modules:node"]); }

#[test]
#[ignore = "by hand: needs the tool"]
fn uv() {
    Try::new(&[("p/pyproject.toml", "[project]\nname = \"app\"\nversion = \"1.0.0\"\nrequires-python = \">=3.12\"\n"), ("p/app.py", "import tool\nprint(tool.word)\n"), ("p/tool.py", "word = 'hi'\n")])
        .build("uv sync --offline && uv run --offline app.py", &[".venv:python", "__pycache__:python"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn venv() {
    Try::new(&[("p/requirements.txt", ""), ("p/app.py", "print('hi')\n")]).build("[ -d env ] || python3 -m venv env; env/bin/python -m pip --version && env/bin/python app.py", &["env:python"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn bundler() {
    Try::new(&[
        ("p/Gemfile", "source 'https://rubygems.org'\ngem 'dep'\n"),
        ("dep/dep.gemspec", "Gem::Specification.new { |s| s.name = 'dep'; s.version = '1.0.0'; s.summary = 's'; s.authors = ['a']; s.files = ['lib/dep.rb'] }\n"),
        ("dep/lib/dep.rb", "WORD = 'hi'\n"),
    ])
    .build(
        "mkdir -p vendor/cache; [ -f vendor/cache/dep-1.0.0.gem ] || (cd ../dep && gem build dep.gemspec -o ../p/vendor/cache/dep-1.0.0.gem); BUNDLE_PATH=vendor/bundle bundle install --local && BUNDLE_PATH=vendor/bundle bundle exec ruby -e 'require \"dep\"; puts WORD'",
        &["vendor/bundle:ruby"],
    );
}

#[test]
#[ignore = "by hand: needs the tool"]
fn dart() {
    Try::new(&[("p/pubspec.yaml", "name: app\nenvironment:\n  sdk: ^3.0.0\n"), ("p/bin/app.dart", "void main() => print('hi');\n")])
        .build("dart pub get --offline && dart run bin/app.dart && dart build cli", &[".dart_tool:dart", "build:dart"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn rebar3() {
    Try::new(&[
        ("p/rebar.config", "{deps, []}.\n"),
        ("p/src/app.app.src", "{application, app, [{vsn, \"1\"}, {modules, []}, {applications, [kernel, stdlib]}]}.\n"),
        ("p/src/app.erl", "-module(app).\n-export([word/0]).\nword() -> hi.\n"),
    ])
    .build("rebar3 compile", &["_build:erlang"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn gleam() {
    Try::new(&[("p/gleam.toml", "name = \"app\"\nversion = \"1.0.0\"\n\n[dependencies]\n"), ("p/src/app.gleam", "pub fn main() {\n  1\n}\n")]).build("gleam build", &["build:gleam"]);
}

#[test]
#[ignore = "by hand: needs the tool"]
fn perl() {
    Try::new(&[("p/Makefile.PL", "use ExtUtils::MakeMaker;\nWriteMakefile(NAME => 'App', VERSION => '1');\n"), ("p/lib/App.pm", "package App;\nsub word { 'hi' }\n1;\n")])
        .build("[ -f Makefile ] || perl Makefile.PL; make", &["blib:perl"]);
}
