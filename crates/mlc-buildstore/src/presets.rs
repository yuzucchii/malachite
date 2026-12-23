//! What is known about programming languages and their tools: data, not code. One file per language or tool
//! (`presets/*.toml`, shipped with the program), and the owner's own in `<data>/languages`, where a file of the same name
//! goes before the shipped one. What was learned ([`crate::Learner`]) is written there too, as the same kind of file.
//!
//! The format, for who writes one: docs/specs/build-store.md §1. [`parse`] says what is wrong with a file.

use crate::kinds::{Is, Kind};
use crate::tree::is_exactly;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

/// How a preset was checked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Checked {
    /// With the real tool ([`Preset::checked_with`]).
    Run,
    /// Against the tool's own documentation ([`Preset::sources`]).
    Documentation,
    /// Malachite saw a command make the folder.
    Learned,
    /// Nobody said.
    #[default]
    No,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    /// The name of the file, and what the settings per language go by.
    pub name: String,
    pub title: String,
    /// What else people call it, and the tools it covers.
    #[serde(default)]
    pub covers: Vec<String>,
    #[serde(default)]
    pub checked: Checked,
    #[serde(default)]
    pub checked_with: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// Files of which one says that a folder is such a project (`*.csproj`).
    #[serde(default)]
    pub project: Vec<String>,
    #[serde(default, rename = "folder")]
    pub folders: Vec<Kind>,
    #[serde(default, rename = "setting")]
    pub settings: Vec<Setting>,
    #[serde(default, rename = "cache")]
    pub caches: Vec<Cache>,
}

/// An environment variable that makes the tool frugal.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub name: String,
    pub value: String,
    pub why: String,
    /// Only when this program is installed.
    #[serde(default)]
    pub program: Option<String>,
    /// Only for the agents of a workflow.
    #[serde(default)]
    pub workflow_only: bool,
}

/// A cache outside of projects. The one of the user's Mac is shown and never touched.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub name: String,
    /// Where the user's own is (`~/…`); the ones that exist count.
    #[serde(default)]
    pub places: Vec<String>,
    /// The variable that says where it is; several when versions of the tool read different ones.
    #[serde(default, deserialize_with = "one_or_more")]
    pub env: Vec<String>,
    /// The folder all agents share instead of the user's, below the agents' caches.
    #[serde(default)]
    pub agents: Option<String>,
    /// What the variable is set to: `{}` is that folder.
    #[serde(default)]
    pub value: Option<String>,
    /// The tool's own command that clears it.
    #[serde(default)]
    pub clean: Option<String>,
}

fn one_or_more<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Names {
        One(String),
        More(Vec<String>),
    }
    Ok(match Names::deserialize(d)? {
        Names::One(n) => vec![n],
        Names::More(all) => all,
    })
}

/// Where a preset comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Shipped,
    /// A file in the data folder, in the place of a shipped one or of its own.
    Own,
    Learned,
}

#[derive(Clone, Debug)]
pub struct Loaded {
    pub preset: Preset,
    pub origin: Origin,
    /// As it is written.
    pub text: String,
    pub file: Option<PathBuf>,
}

macro_rules! shipped {
    ($($name:literal)*) => { &[$(($name, include_str!(concat!("../presets/", $name, ".toml")))),*] };
}

/// Every file of `presets/` (a test compares). The general one is last: another that knows a folder knows more about it.
const SHIPPED: &[(&str, &str)] = shipped!(
    "ada" "agda" "bazel" "c" "clojure" "cobol" "common-lisp" "crystal" "d" "dart" "deno" "docker" "dotnet" "elixir" "elm"
    "erlang" "fortran" "gleam" "go" "godot" "haskell" "hdl" "idris" "java" "julia" "latex" "lean" "lua" "nim" "nix"
    "node" "ocaml" "odin" "pascal" "perl" "php" "prolog" "python" "r" "racket" "rocq" "ruby" "rust" "scala" "scheme"
    "solidity" "swift" "terraform" "unity" "unreal" "v" "webassembly" "xcode" "zig" "general"
);

/// Where agents try things out: what they write there is theirs.
pub const SCRATCH: &str = ".scratch";
/// Folders that hold what people write: no preset may call one a build.
const NEVER: [&str; 6] = ["src", "source", "Sources", "tests", "docs", SCRATCH];
/// Variables that decide what runs, where commands work, or that Malachite sets itself.
const NOT_TO_SET: [&str; 12] =
    ["PATH", "HOME", "USER", "SHELL", "TMPDIR", "PWD", "IFS", "ENV", "BASH_ENV", "CARGO_TARGET_DIR", "RUSTC_WRAPPER", "NODE_OPTIONS"];

/// Read a preset, or say what is wrong with it.
pub fn parse(text: &str) -> Result<Preset, String> {
    let mut p: Preset = toml::from_str(text).map_err(|e| e.to_string().trim_end().to_string())?;
    let plain = |s: &str| !s.is_empty() && s.len() <= 60 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !plain(&p.name) {
        return Err(format!("the name `{}` has to be small letters, digits and hyphens", p.name));
    }
    if p.title.trim().is_empty() {
        return Err("it needs a title".into());
    }
    if p.checked == Checked::Run && p.checked_with.is_none() {
        return Err("checked = \"run\" needs checked_with: the tool, its version and the day".into());
    }
    if p.checked == Checked::Documentation && p.sources.is_empty() {
        return Err("checked = \"documentation\" needs sources: the pages".into());
    }
    names(&p.project, "project")?;
    for k in &mut p.folders {
        k.language.clone_from(&p.name);
        let beside = k.beside.get_or_insert_with(|| if k.only_in.is_some() { Vec::new() } else { p.project.clone() });
        let of = |what: &str| format!("the folder `{}`: {what}", k.path);
        let parts: Vec<&str> = k.path.split('/').collect();
        if parts.iter().any(|c| matches!(*c, "" | "." | ".." | ".git") || c.contains("**")) {
            return Err(of("a path below the project, like `target` or `vendor/bundle`"));
        }
        if NEVER.contains(&k.path.as_str()) {
            return Err(of("this is where people write"));
        }
        names(beside, "beside").and(names(&k.inside, "inside")).and(names(&k.unless, "unless")).and(names(&k.again_needs, "again_needs")).and(names(&k.only, "only")).map_err(|e| of(&e))?;
        // By its name alone, only a name no person would choose.
        let telling = k.path.starts_with('.') || k.path.starts_with("__");
        if beside.is_empty() && k.inside.is_empty() && k.only_in.is_none() && !telling {
            return Err(of("say what is beside it or inside it: other folders have this name too"));
        }
        if k.path.chars().all(|c| "*/".contains(c)) && k.inside.is_empty() {
            return Err(of("a folder of any name is known only by what is inside it"));
        }
        if k.is == Is::Result && (k.again.is_some() || !k.speed.is_empty()) {
            return Err(of("a result is left alone, so nothing is said about how it comes back"));
        }
        if k.again.is_none() && !(k.again_needs.is_empty() && k.only.is_empty()) {
            return Err(of("again_needs and only say when it comes back, so `again` has to say how"));
        }
        // What only speeds up is not kept when a build is compressed tightly: it is deleted like the rest.
        if k.again.is_none() && !k.speed.is_empty() {
            return Err(of("speed names parts that go, so `again` has to say how they come back"));
        }
        if let Some(n) = k.inside.iter().find(|n| k.speed.iter().any(|s| crate::tree::matches(s, n))) {
            return Err(of(&format!("`{n}` tells what it is, so it cannot be a part that is left out (speed)")));
        }
        if k.compression.is_some_and(|c| !(mlc_protocol::buildstore::COMPRESSION.0..=mlc_protocol::buildstore::COMPRESSION.1).contains(&c)) {
            return Err(of("the compression is a number from 1 to 19"));
        }
    }
    let variable = |n: &str| {
        let right = n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        let ours = NOT_TO_SET.contains(&n) || ["MLC_", "DYLD_", "LD_", "GIT_", "SSH_"].iter().any(|p| n.starts_with(p));
        if right && !ours { Ok(()) } else { Err(format!("the variable `{n}` is not one a preset can set")) }
    };
    for s in &p.settings {
        variable(&s.name)?;
    }
    for c in &p.caches {
        let of = |what: &str| format!("the cache `{}`: {what}", c.name);
        if c.agents.is_none() != c.env.is_empty() || (c.value.is_some() && c.env.is_empty()) {
            return Err(of("env and agents belong together"));
        }
        c.env.iter().try_for_each(|n| variable(n))?;
        if c.agents.as_deref().is_some_and(|a| Path::new(a).components().any(|p| !matches!(p, std::path::Component::Normal(_)))) {
            return Err(of("agents is a folder below the agents' caches, like `npm`"));
        }
        if c.value.as_deref().is_some_and(|v| !v.contains("{}")) {
            return Err(of("value has to contain {} for the folder"));
        }
        if c.places.iter().any(|p| !(p.starts_with("~/") || p.starts_with('/')) || p.split('/').any(|c| c == "..")) {
            return Err(of("a place begins with ~/ or /"));
        }
    }
    Ok(p)
}

/// Names of files, or paths to them, with a `*` only in the last part.
fn names(all: &[String], field: &str) -> Result<(), String> {
    let wrong = all.iter().find(|n| {
        let (dir, last) = n.rsplit_once('/').unwrap_or(("", n));
        last.is_empty() || last.chars().all(|c| c == '*') || dir.contains('*') || n.starts_with('/') || n.split('/').any(|c| c == "..")
    });
    wrong.map_or(Ok(()), |n| Err(format!("{field}: `{n}` is no name of a file")))
}

/// All presets that hold: the shipped ones, and those of a folder.
#[derive(Default)]
pub struct Presets {
    list: Vec<Loaded>,
    /// Files that cannot be used, and why.
    problems: Vec<(PathBuf, String)>,
    /// The files as they were when they were read.
    seen: Vec<(PathBuf, u64, Option<SystemTime>)>,
}

impl Presets {
    /// The ones that come with the program.
    pub fn shipped() -> &'static Presets {
        static ALL: OnceLock<Presets> = OnceLock::new();
        ALL.get_or_init(|| {
            let load = |(name, text): &(&str, &str)| Loaded {
                preset: parse(text).unwrap_or_else(|e| panic!("presets/{name}.toml is tested: {e}")),
                origin: Origin::Shipped,
                text: text.to_string(),
                file: None,
            };
            Presets { list: SHIPPED.iter().map(load).collect(), ..Default::default() }
        })
    }

    /// The shipped ones and the files in `dir`. One that cannot be read is a problem to show, and what it would have
    /// replaced holds.
    pub fn load(dir: &Path) -> Presets {
        let mut all = Presets { seen: files(dir), ..Default::default() };
        for (file, ..) in &all.seen {
            let name = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let read = std::fs::read_to_string(file).map_err(|e| e.to_string()).and_then(|text| {
                let preset = parse(&text)?;
                if preset.name != name {
                    return Err(format!("its name is `{}`: the file has to be called {}.toml", preset.name, preset.name));
                }
                Ok(Loaded { origin: if preset.checked == Checked::Learned { Origin::Learned } else { Origin::Own }, preset, text, file: Some(file.clone()) })
            });
            match read {
                Ok(l) => all.list.push(l),
                Err(e) => all.problems.push((file.clone(), e)),
            }
        }
        // What the owner wrote goes first, what was learned last.
        all.list.sort_by_key(|l| l.origin == Origin::Learned);
        let own = all.list.iter().position(|l| l.origin == Origin::Learned).unwrap_or(all.list.len());
        let rest: Vec<Loaded> = Self::shipped().list.iter().filter(|s| !all.list.iter().any(|l| l.preset.name == s.preset.name)).cloned().collect();
        all.list.splice(own..own, rest);
        all
    }

    /// One alone, to try it.
    pub fn only(preset: Preset) -> Presets { Presets { list: vec![Loaded { preset, origin: Origin::Own, text: String::new(), file: None }], ..Default::default() } }

    /// Did a file of `dir` change since these were read?
    pub fn stale(&self, dir: &Path) -> bool { files(dir) != self.seen }

    pub fn all(&self) -> &[Loaded] { &self.list }

    pub fn problems(&self) -> &[(PathBuf, String)] { &self.problems }

    /// By its name, its title or something it covers.
    pub fn get(&self, name: &str) -> Option<&Loaded> {
        let is = |s: &str| s.eq_ignore_ascii_case(name);
        self.list.iter().find(|l| is(&l.preset.name)).or_else(|| self.list.iter().find(|l| is(&l.preset.title) || l.preset.covers.iter().any(|c| is(c))))
    }

    /// What is known already of what `preset` says: one with its name, or with one of its folders in the same place, and that
    /// folder. Who may add but not change is refused with it. What was learned gives way.
    pub fn knows(&self, preset: &Preset) -> Option<(&Loaded, Option<&Kind>)> {
        let same = |l: &Loaded| l.preset.name == preset.name;
        self.list.iter().find(|l| same(l)).map(|l| (l, None)).or_else(|| {
            let known = self.list.iter().filter(|l| l.origin != Origin::Learned);
            known.flat_map(|l| l.preset.folders.iter().map(move |k| (l, k))).find(|(_, k)| preset.folders.iter().any(|mine| mine.may_be(k))).map(|(l, k)| (l, Some(k)))
        })
    }

    fn kinds(&self) -> impl Iterator<Item = &Kind> { self.list.iter().flat_map(|l| &l.preset.folders) }

    /// What the folder `path` (below the root of a working copy, with `/`) is, from names alone; nothing is said about
    /// whether the version history has something of it, which makes it no build whatever this says. `has(folder, name)`
    /// answers whether `folder` (as `path`; empty: the root) has something called `name`, which may have a `*` in its last
    /// part ([`name_is`]) and may lead into a folder.
    ///
    /// Of several answers a finished result goes first, then a name with what is inside, then a name, then any name, then
    /// the order of the presets. Two tools may share a folder (Maven's and cargo's `target`): what is finished for one of
    /// them is finished, and what one of them puts there nobody else did.
    pub fn what_is(&self, project: &str, path: &str, has: &dyn Fn(&str, &str) -> bool) -> Option<Kind> {
        let rank = |k: &Kind| match k.is {
            Is::Result => 0,
            _ if k.path.contains('*') => 3,
            _ => 1 + u8::from(k.inside.is_empty()),
        };
        let mut all: Vec<&Kind> = self.kinds().filter(|k| k.fits(project, path, has)).collect();
        all.sort_by_key(|k| rank(k));
        let (first, others) = all.split_first()?;
        let mut kind = (*first).clone();
        for k in others {
            for (all, more) in [(&mut kind.results, &k.results), (&mut kind.programs, &k.programs), (&mut kind.only, &k.only)] {
                let new: Vec<String> = more.iter().filter(|m| !all.contains(m)).cloned().collect();
                all.extend(new);
            }
        }
        Some(kind)
    }

    /// What builds as a cargo target dir.
    pub fn cargo(&self) -> Option<&Kind> { self.get("rust")?.preset.folders.iter().find(|k| k.path == "target") }

    /// Variables for commands of agents. `workflow`: of an agent of a workflow.
    pub fn settings(&self, workflow: bool, installed: &dyn Fn(&str) -> bool) -> Vec<(String, String)> {
        let all = self.list.iter().flat_map(|l| &l.preset.settings);
        all.filter(|s| (workflow || !s.workflow_only) && s.program.as_deref().is_none_or(installed)).map(|s| (s.name.clone(), s.value.clone())).collect()
    }

    /// Variables that lead tools to the caches agents share in `shared`.
    pub fn shared_caches(&self, shared: &Path) -> Vec<(String, String)> {
        let all = self.list.iter().flat_map(|l| &l.preset.caches);
        all.filter_map(|c| {
            let folder = shared.join(c.agents.as_ref()?).to_string_lossy().into_owned();
            let value = c.value.as_ref().map_or_else(|| folder.clone(), |v| v.replace("{}", &folder));
            Some(c.env.iter().map(move |n| (n.clone(), value.clone())))
        })
        .flatten()
        .collect()
    }
}

impl Cache {
    /// The user's own that are there. `home`: the user's folder.
    pub fn there(&self, home: &Path) -> Vec<PathBuf> {
        self.places.iter().map(|p| p.strip_prefix("~/").map_or_else(|| PathBuf::from(p), |r| home.join(r))).filter(|p| p.is_dir()).collect()
    }
}

/// Is `name` what a preset calls `pattern`? A `*` is any part of a name.
pub fn name_is(pattern: &str, name: &str) -> bool { is_exactly(pattern, name) }

fn files(dir: &Path) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "toml") && !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()).map(|m| (e.path(), m.len(), m.modified().ok())))
        .collect();
    all.sort();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_file_of_the_folder_is_shipped_and_says_how_it_was_checked() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("presets");
        let mut there: Vec<String> = files(&dir).iter().map(|(p, ..)| p.file_stem().unwrap().to_string_lossy().into_owned()).collect();
        there.sort();
        let mut shipped: Vec<String> = SHIPPED.iter().map(|(n, _)| n.to_string()).collect();
        assert_eq!(shipped.last().map(String::as_str), Some("general"));
        shipped.sort();
        assert_eq!(there, shipped);
        for ((name, _), l) in SHIPPED.iter().zip(Presets::shipped().all()) {
            let p = &l.preset;
            assert_eq!(p.name, *name);
            assert!(matches!(p.checked, Checked::Run | Checked::Documentation) && !p.sources.is_empty(), "{name}");
            assert!(p.sources.iter().all(|s| s.starts_with("https://")), "{name}");
            // Who finds no folder and no cache is told why.
            assert!(!p.folders.is_empty() || p.note.is_some(), "{name}");
        }
    }

    #[test]
    fn a_language_is_found_by_any_of_its_names_and_each_name_means_one() {
        let all = Presets::shipped();
        for (name, is) in [("rust", "rust"), ("Kotlin", "java"), ("typescript", "node"), ("C++", "c"), ("objective-c", "xcode"), ("Coq", "rocq"), ("VHDL", "hdl")] {
            assert_eq!(all.get(name).unwrap().preset.name, is, "{name}");
        }
        // The ones of ruling 18.
        for name in "Rust,Go,C,C++,Make,CMake,Ninja,Meson,Bazel,Swift,Xcode,Objective-C,Java,Kotlin,Scala,Groovy,Clojure,C#,F#,VB,JavaScript,TypeScript,npm,pnpm,yarn,bun,deno,Python,\
                     Ruby,PHP,Dart,Flutter,Elixir,Erlang,Gleam,Haskell,OCaml,Zig,Nim,D,V,Odin,Crystal,Julia,R,Lua,Perl,Fortran,Ada,Pascal,COBOL,Common Lisp,Scheme,Racket,Prolog,Lean,Coq,Agda,Idris,\
                     Solidity,WebAssembly,Unity,Unreal Engine,Godot,LaTeX,Terraform,Nix,Docker,Verilog,VHDL"
            .split(',')
        {
            assert!(all.get(name.trim()).is_some(), "{name}");
        }
        let mut names: Vec<String> = all.all().iter().flat_map(|l| l.preset.covers.iter().chain([&l.preset.name]).map(|n| n.to_lowercase()).collect::<std::collections::BTreeSet<_>>()).collect();
        names.sort();
        let twice: Vec<_> = names.windows(2).filter(|w| w[0] == w[1]).map(|w| &w[0]).collect();
        assert!(twice.is_empty(), "{twice:?}");
    }

    #[test]
    fn a_variable_is_set_by_one_preset() {
        let mut names: Vec<String> = Presets::shipped().settings(true, &|_| true).into_iter().chain(Presets::shipped().shared_caches(Path::new("/c"))).map(|(n, _)| n).collect();
        names.sort();
        let all = names.len();
        names.dedup();
        assert_eq!(names.len(), all);
    }

    #[test]
    fn a_setting_is_for_whom_it_is_meant_and_needs_its_program() {
        let names = |workflow, ccache: bool| Presets::shipped().settings(workflow, &|p| ccache && p == "ccache").into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert!(names(false, false).is_empty(), "{:?}", names(false, false));
        assert_eq!(names(true, false), ["CARGO_INCREMENTAL", "CARGO_PROFILE_DEV_DEBUG"]);
        assert_eq!(names(false, true), ["CMAKE_C_COMPILER_LAUNCHER", "CMAKE_CXX_COMPILER_LAUNCHER"]);
        // Julia keeps what comes with it behind the shared folder.
        let caches = Presets::shipped().shared_caches(Path::new("/c"));
        assert!(caches.contains(&("JULIA_DEPOT_PATH".into(), "/c/julia:".into())) && caches.contains(&("CRYSTAL_CACHE_DIR".into(), "/c/crystal".into())));
        // pnpm 11 reads the first name only, older ones the second.
        for name in ["pnpm_config_store_dir", "npm_config_store_dir"] {
            assert!(caches.contains(&(name.into(), "/c/pnpm-store".into())), "{name}");
        }
    }

    #[test]
    fn what_is_wrong_with_a_file_is_said() {
        let with = |rest: &str| format!("name = \"x\"\ntitle = \"X\"\n{rest}");
        assert_eq!(parse(&with("project = [\"x.toml\"]\n[[folder]]\npath = \"xout\"\nis = \"build\"\n")).unwrap().folders[0].beside, Some(vec!["x.toml".to_string()]));
        for (text, says) in [
            ("name = \"X y\"\ntitle = \"X\"".to_string(), "small letters"),
            (with("folders = 3"), "folders"),
            (with("checked = \"run\""), "checked_with"),
            (with("checked = \"documentation\""), "sources"),
            (with("[[folder]]\npath = \"build\"\nis = \"build\""), "say what is beside it"),
            (with("[[folder]]\npath = \"*\"\nis = \"build\"\nbeside = [\"a\"]"), "only by what is inside"),
            (with("project = [\"a\"]\n[[folder]]\npath = \"../x\"\nis = \"build\""), "a path below the project"),
            (with("project = [\"a\"]\n[[folder]]\npath = \"src\"\nis = \"build\""), "where people write"),
            (with("project = [\"*\"]"), "no name of a file"),
            (with("project = [\"a\"]\n[[folder]]\npath = \"out\"\nis = \"result\"\nagain = \"make\""), "left alone"),
            (with("project = [\"a\"]\n[[folder]]\npath = \"out\"\nis = \"build\"\nspeed = [\"**\"]"), "how they come back"),
            (with("[[folder]]\npath = \"*\"\nis = \"build\"\ninside = [\"x/Mark\"]\nspeed = [\"x\"]\nagain = \"make\""), "tells what it is"),
            (with("[[setting]]\nname = \"PATH\"\nvalue = \"/x\"\nwhy = \"\""), "not one a preset can set"),
            (with("[[setting]]\nname = \"DYLD_INSERT_LIBRARIES\"\nvalue = \"/x\"\nwhy = \"\""), "not one a preset can set"),
            (with("[[cache]]\nname = \"c\"\nenv = \"X_CACHE\"\nagents = \"../auth\""), "below the agents' caches"),
            (with("[[cache]]\nname = \"c\"\nplaces = [\"cache\"]"), "begins with"),
        ] {
            let e = parse(&text).unwrap_err();
            assert!(e.contains(says), "{text}\n→ {e}");
        }
    }

    #[test]
    fn a_file_of_the_owner_goes_before_the_shipped_one_and_a_broken_one_does_not() {
        let t = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(t.path().join(name), text).unwrap();
        write("zig.toml", "name = \"zig\"\ntitle = \"My Zig\"\nproject = [\"build.zig\"]\n[[folder]]\npath = \"zout\"\nis = \"build\"\n");
        write("go.toml", "name = \"go\"\n");
        write("klingon.toml", "name = \"klingonese\"\ntitle = \"K\"\n");
        write("learned-kc.toml", "name = \"learned-kc\"\ntitle = \"kc\"\nchecked = \"learned\"\n[[folder]]\npath = \"kout\"\nis = \"build\"\nonly_in = \"p1\"\n");
        let all = Presets::load(t.path());
        assert_eq!((all.get("zig").unwrap().preset.title.as_str(), all.get("zig").unwrap().origin), ("My Zig", Origin::Own));
        assert_eq!(all.get("go").unwrap().origin, Origin::Shipped);
        assert_eq!(all.get("learned-kc").unwrap().origin, Origin::Learned);
        let wrong: Vec<String> = all.problems().iter().map(|(p, e)| format!("{}: {e}", p.file_name().unwrap().to_string_lossy())).collect();
        assert!(wrong.len() == 2 && wrong[0].starts_with("go.toml: ") && wrong[0].contains("title") && wrong[1].contains("klingonese.toml"), "{wrong:?}");
        let beside = |f: &str, n: &str| f.is_empty() && n == "build.zig";
        assert_eq!(all.what_is("p", "zout", &beside).unwrap().language, "zig");
        assert!(all.what_is("p", "zig-out", &beside).is_none(), "it replaces the shipped one as a whole");
        // What was learned in one project says nothing about another.
        assert!(all.what_is("p1", "kout", &|_, _| false).is_some() && all.what_is("p2", "kout", &|_, _| false).is_none());
        assert!(all.what_is("p1", "sub/kout", &|_, _| false).is_none());

        assert!(!all.stale(t.path()));
        write("go.toml", "name = \"go\"\ntitle = \"Go\"\n");
        assert!(all.stale(t.path()));
    }
}
