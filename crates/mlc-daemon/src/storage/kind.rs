//! What a file or folder is, from names alone. Pure functions; the only place that knows folder names of tools.

use mlc_protocol::StorageKind as K;
use serde::{Deserialize, Serialize};

/// What a folder in the data folder is for: decides what the things in it are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Spot {
    Root,
    /// `cache`.
    CacheRoom,
    /// `cache/fp`: files every working copy is cloned from.
    Shelf,
    /// `ui`.
    Ui,
    Projects,
    Project,
    /// `categories/<id>/work`.
    Copies,
    /// `categories/<id>/work/<agent>`.
    Copy,
    /// `categories/<id>/target`.
    BuildRoom,
    /// Somebody's files: each is what its name says, and folders of tools are recognized.
    Files,
    /// Everything in it is this.
    All(K),
}

/// How a folder that can be made again comes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Again {
    Build,
    Install,
    Tool,
}

impl Again {
    pub fn sentence(self) -> &'static str {
        match self {
            Again::Build => "The next build makes it again.",
            Again::Install => "Installing the project's packages brings it back.",
            Again::Tool => "Its tool makes it again.",
        }
    }
}

/// A folder of a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Found {
    pub kind: K,
    /// It can surely be made again, as far as names say it. `None`: it is what a build leaves, but might also be the only
    /// copy of a result. Files in it that a commit would record are looked for besides ([`super::sum::Tool::ours`]).
    pub again: Option<Again>,
}

const BUILD: Found = Found { kind: K::Builds, again: Some(Again::Build) };
const INSTALL: Found = Found { kind: K::Builds, again: Some(Again::Install) };
const TOOL: Found = Found { kind: K::Caches, again: Some(Again::Tool) };
const MAYBE: Found = Found { kind: K::Builds, again: None };

/// What a Python environment is made from.
pub(crate) const PYTHON_LISTS: [&str; 7] = ["pyproject.toml", "requirements.txt", "uv.lock", "Pipfile", "setup.py", "poetry.lock", "environment.yml"];

/// The folder `name` in a folder of somebody's files. `beside` answers whether something is next to it (`*.ext`: any
/// file of that kind); `ignored` whether the project ignores it. Both are only asked when the name says something.
pub(crate) fn folder(name: &str, beside: &dyn Fn(&str) -> bool, ignored: &dyn Fn() -> bool) -> Option<Found> {
    let any = |names: &[&str]| names.iter().any(|n| beside(n));
    const GRADLE: [&str; 4] = ["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"];
    let sure = match name {
        "target" if any(&["Cargo.toml", "pom.xml", "build.sbt"]) => Some(BUILD),
        "node_modules" => Some(if beside("package.json") { INSTALL } else { MAYBE }),
        ".next" | ".nuxt" | ".svelte-kit" | ".turbo" | ".parcel-cache" | ".angular" | ".vite" if beside("package.json") => Some(BUILD),
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".tox" | ".nox" => Some(BUILD),
        ".gradle" | "build" if any(&GRADLE) => Some(BUILD),
        ".build" if beside("Package.swift") => Some(BUILD),
        "Pods" if beside("Podfile") => Some(INSTALL),
        "DerivedData" if any(&["*.xcodeproj", "*.xcworkspace", "Package.swift"]) => Some(BUILD),
        "_build" if any(&["mix.exs", "dune-project", "rebar.config"]) => Some(BUILD),
        "deps" if beside("mix.exs") && ignored() => Some(INSTALL),
        ".dart_tool" | "build" if beside("pubspec.yaml") => Some(BUILD),
        ".zig-cache" | "zig-cache" | "zig-out" if beside("build.zig") => Some(BUILD),
        "vendor" if any(&["composer.json", "Gemfile"]) && ignored() => Some(INSTALL),
        "elm-stuff" if beside("elm.json") => Some(BUILD),
        ".stack-work" | "dist-newstyle" if any(&["stack.yaml", "cabal.project", "*.cabal"]) => Some(BUILD),
        "bin" | "obj" if any(&["*.csproj", "*.fsproj", "*.vbproj"]) && ignored() => Some(BUILD),
        ".pnpm-store" | ".npm-cache" | ".uv-cache" if ignored() => Some(TOOL),
        _ => None,
    };
    sure.or_else(|| match name {
        "target" | "dist" | "build" | "out" | "release" | "coverage" | "storybook-static" | ".output" | "cmake-build-debug" | "cmake-build-release" if ignored() => {
            Some(MAYBE)
        }
        ".cache" if ignored() => Some(Found { kind: K::Caches, again: None }),
        _ => None,
    })
}

/// What `venv`, `virtualenv`, `uv` and `pip` put into an environment. Anything else was put there by somebody: a folder of
/// one's own in which `python -m venv .` ran (which also makes the project ignore all of it), sources of `pip -e`.
const PYTHON_ENV: [&str; 15] =
    ["bin", "include", "lib", "lib64", "share", "etc", "man", "Include", "Lib", "Scripts", "pyvenv.cfg", ".gitignore", "CACHEDIR.TAG", ".lock", ".DS_Store"];

/// A folder that says itself what it is, by what is in it. `only`: there is nothing in it but these. `listed`: a list of
/// Python packages is next to it.
pub(crate) fn by_contents(name: &str, has: &dyn Fn(&str) -> bool, only: &dyn Fn(&[&str]) -> bool, listed: &dyn Fn() -> bool) -> Option<Found> {
    if has("pyvenv.cfg") {
        return Some(if only(&PYTHON_ENV) && listed() { INSTALL } else { MAYBE });
    }
    if has("CACHEDIR.TAG") {
        return Some(if name.contains("target") || has(".rustc_info.json") { BUILD } else { TOOL });
    }
    has("CMakeCache.txt").then_some(MAYBE)
}

/// The parts of the folder `name` in the agents' tool caches (`sandbox/cache`; the variables that lead there are in
/// `mlc_policy::sandbox::tool_env`) that a tool fills again by itself when it needs them; `""` is all of it. Some of those
/// folders are a tool's home: programs that agents installed, settings and data in there come back by nobody's doing.
/// `None`: nobody knows it, so it stays.
pub(crate) fn refills(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "npm" | "node-gyp" | "pnpm-store" | "yarn" | "bun" | "go-build" | "pip" | "uv" | "pipenv" | "xdg" | "sccache" | "ccache" | "homebrew" | "nuget"
        | "gem-specs" | "turbo" | "pre-commit" | "m2" => &[""],
        "cargo" => &["registry", "git"],
        "go" => &["pkg/mod", "pkg/sumdb"],
        "deno" => &["deps", "dl", "gen", "npm", "registries", "remote"],
        "yarn-global" => &["cache"],
        "poetry" => &["artifacts", "cache"],
        "gradle" => &["caches", "daemon", "wrapper/dists"],
        "pub" => &["_temp", "git", "hosted", "hosted-hashes"],
        "bundle" => &["cache"],
        // Browsers: `playwright install` and `puppeteer browsers install` put them there.
        "ms-playwright" | "puppeteer" => &[],
        _ => return None,
    })
}

impl Spot {
    /// The folder `name` in this one, where the data folder's own layout says it. `None` in [`Spot::Files`] and
    /// [`Spot::Copy`]: [`folder`] looks.
    pub fn below(self, name: &str) -> Option<Spot> {
        Some(match self {
            Spot::Root => match name {
                "categories" => Spot::Projects,
                "cache" => Spot::CacheRoom,
                "ui" => Spot::Ui,
                "skills" => Spot::Files,
                "attachments" | "backups" | "memory" => Spot::All(K::Chats),
                "sandbox" | "perceive" | "catalog" | "adk" | "releases" | "updates" => Spot::All(K::Caches),
                _ => Spot::All(K::Other),
            },
            Spot::CacheRoom => {
                if name == "fp" {
                    Spot::Shelf
                } else {
                    Spot::All(K::Caches)
                }
            }
            Spot::Ui => Spot::All(if name == "builds" { K::Caches } else { K::Other }),
            Spot::Projects => Spot::Project,
            Spot::Project => match name {
                "work" => Spot::Copies,
                "target" => Spot::BuildRoom,
                "vcs" => Spot::All(K::History),
                "index" => Spot::All(K::Caches),
                "memory" | "inbox" => Spot::All(K::Chats),
                "kept" => Spot::Files,
                _ => Spot::All(K::Other),
            },
            Spot::Copies => Spot::Copy,
            Spot::BuildRoom => Spot::All(K::Builds),
            Spot::Shelf | Spot::All(_) => self,
            Spot::Copy | Spot::Files => return None,
        })
    }

    /// Are folders of tools looked for in it?
    pub fn is_files(self) -> bool { matches!(self, Spot::Copy | Spot::Files) }

    /// The file `name` in this folder.
    pub fn file(self, name: &str) -> K {
        match self {
            Spot::Root if name.starts_with("malachite.db") => K::Chats,
            Spot::CacheRoom | Spot::Shelf => K::Caches,
            Spot::All(k) => k,
            Spot::Copy | Spot::Files => file(name),
            _ => K::Other,
        }
    }
}

/// A file by its name.
pub(crate) fn file(name: &str) -> K {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return match name {
            "Makefile" | "Dockerfile" | "Gemfile" | "Podfile" | "Rakefile" | "Procfile" | "Justfile" | "justfile" => K::Code,
            "LICENSE" | "README" | "NOTICE" | "CHANGELOG" => K::Documents,
            _ => K::Other,
        };
    };
    if stem.is_empty() {
        // `.gitignore`, `.env`: settings of the project.
        return K::Code;
    }
    let ext = ext.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "heif" | "tif" | "tiff" | "bmp" | "ico" | "icns" | "svg" | "psd" | "psb" | "ai" | "eps" | "xcf"
        | "kra" | "clip" | "procreate" | "sketch" | "fig" | "raw" | "dng" | "cr2" | "cr3" | "nef" | "arw" | "exr" | "hdr" | "tga" | "dds" | "ktx" | "ktx2"
        | "jxl" | "ppm" | "pgm" | "cmo3" | "moc3" => K::Images,
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" | "mpg" | "mpeg" | "wmv" | "flv" | "ogv" | "m2ts" | "3gp" | "prproj" | "aep" => K::Video,
        "mp3" | "wav" | "aac" | "m4a" | "flac" | "ogg" | "oga" | "opus" | "aif" | "aiff" | "mid" | "midi" | "caf" | "wma" => K::Audio,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pages" | "numbers" | "key" | "odt" | "ods" | "odp" | "rtf" | "txt" | "md" | "mdx" | "markdown"
        | "rst" | "tex" | "epub" | "csv" | "tsv" | "adoc" | "org" => K::Documents,
        "rs" | "py" | "pyi" | "ipynb" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "vue" | "svelte" | "astro" | "go" | "c" | "h" | "cc" | "cpp"
        | "cxx" | "hpp" | "hh" | "m" | "mm" | "swift" | "kt" | "kts" | "java" | "scala" | "groovy" | "gradle" | "cs" | "fs" | "vb" | "rb" | "erb" | "php" | "pl" | "pm"
        | "lua" | "r" | "jl" | "dart" | "ex" | "exs" | "erl" | "hrl" | "hs" | "ml" | "mli" | "clj" | "cljs" | "elm" | "zig" | "nim" | "v" | "sol" | "asm" | "s"
        | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "html" | "htm" | "css" | "scss" | "sass" | "less" | "json" | "json5" | "jsonc" | "yaml" | "yml" | "toml"
        | "xml" | "ini" | "cfg" | "conf" | "sql" | "graphql" | "proto" | "wgsl" | "glsl" | "hlsl" | "metal" | "vert" | "frag" | "cmake" | "mk" | "nix" | "tf"
        | "lock" | "patch" | "diff" | "plist" | "xib" | "storyboard" | "strings" | "map" => K::Code,
        _ => K::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(name: &str, beside: &[&str], ignored: bool) -> Option<Found> {
        folder(
            name,
            &|n| match n.strip_prefix('*') {
                Some(end) => beside.iter().any(|b| b.ends_with(end)),
                None => beside.contains(&n),
            },
            &|| ignored,
        )
    }

    #[test]
    fn a_folder_is_what_it_is_not_what_it_is_called() {
        for (name, beside, found) in [
            ("target", "Cargo.toml", Some(BUILD)),
            ("target", "notes.md", None),
            ("node_modules", "package.json", Some(INSTALL)),
            ("node_modules", "a.js", Some(MAYBE)),
            ("build", "build.gradle.kts", Some(BUILD)),
            ("build", "pubspec.yaml", Some(BUILD)),
            ("build", "index.html", None),
            (".build", "Package.swift", Some(BUILD)),
            ("Pods", "Podfile", Some(INSTALL)),
            ("_build", "mix.exs", Some(BUILD)),
            ("zig-out", "build.zig", Some(BUILD)),
            ("DerivedData", "App.xcodeproj", Some(BUILD)),
            ("bin", "App.csproj", None),
            ("dist", "package.json", None),
            ("vendor", "go.mod", None),
            ("src", "Cargo.toml", None),
        ] {
            assert_eq!(look(name, &[beside], false), found, "{name} beside {beside}");
        }
        assert_eq!(look("__pycache__", &[], false), Some(BUILD));
        assert_eq!(look("bin", &["App.csproj"], true), Some(BUILD));
        assert_eq!(look("vendor", &["composer.json"], true), Some(INSTALL));
    }

    /// `dist` may hold the only copy of a rendered film: it counts as a build, and is never cleaned.
    #[test]
    fn what_a_project_ignores_may_still_be_a_result() {
        for name in ["dist", "out", "build", "release", "target"] {
            assert_eq!(look(name, &["render.py"], true), Some(MAYBE), "{name}");
            assert_eq!(look(name, &["render.py"], false), None, "{name}");
        }
        assert_eq!(look(".cache", &[], true), Some(Found { kind: K::Caches, again: None }));
        assert_eq!(look("frames", &[], true), None);
    }

    #[test]
    fn a_folder_says_itself_what_it_is() {
        let says = |name: &str, inside: &str, listed: bool| by_contents(name, &|n| n == inside, &|only| only.contains(&inside), &|| listed);
        assert_eq!(says("env", "pyvenv.cfg", true), Some(INSTALL));
        assert_eq!(says("env", "pyvenv.cfg", false), Some(MAYBE), "nobody wrote down what was installed");
        assert_eq!(says("target-lane", "CACHEDIR.TAG", false), Some(BUILD));
        assert_eq!(says("models", "CACHEDIR.TAG", false), Some(TOOL));
        assert_eq!(says("cbuild", "CMakeCache.txt", false), Some(MAYBE), "the options it was made with are only there");
        assert_eq!(says("src", "main.rs", true), None);
        let mixed = by_contents("tool", &|n| ["pyvenv.cfg", "main.py"].contains(&n), &|only| only.contains(&"main.py"), &|| true);
        assert_eq!(mixed, Some(MAYBE), "somebody's own files are in it");
    }

    /// A tool that gets a folder there has to be thought about here.
    #[test]
    fn every_tool_cache_is_known() {
        let req = mlc_policy::ExecRequest { state_dir: Some("/s".into()), workdir: "/w".into(), ..Default::default() };
        let mut names: Vec<String> = Vec::new();
        for (_, v) in mlc_policy::sandbox::tool_env(&req) {
            names.extend(v.split_once("/s/cache/").map(|(_, rest)| rest.split('/').next().unwrap().to_string()));
        }
        assert!(names.len() > 25 && names.contains(&"puppeteer".to_string()), "{names:?}");
        let unknown: Vec<_> = names.iter().filter(|n| refills(n).is_none()).collect();
        assert!(unknown.is_empty(), "{unknown:?}");
        assert!(!refills("cargo").unwrap().contains(&"") && !refills("go").unwrap().contains(&"") && refills("my-tool").is_none());
    }

    #[test]
    fn files_by_name() {
        for (name, kind) in [
            ("a.PNG", K::Images),
            ("x.tar.gz", K::Other),
            ("film.mov", K::Video),
            ("song.flac", K::Audio),
            ("paper.pdf", K::Documents),
            ("main.rs", K::Code),
            (".gitignore", K::Code),
            ("README", K::Documents),
            ("a.out", K::Other),
        ] {
            assert_eq!(file(name), kind, "{name}");
        }
    }

    #[test]
    fn the_data_folder_has_its_own_layout() {
        let at = |path: &str| path.split('/').try_fold(Spot::Root, |s, n| s.below(n));
        assert_eq!(at("categories/x/work/a"), Some(Spot::Copy));
        assert_eq!(at("categories/x/work/a/src"), None);
        assert_eq!(at("categories/x/target/a/debug"), Some(Spot::All(K::Builds)));
        assert_eq!(at("categories/x/vcs/objects"), Some(Spot::All(K::History)));
        assert_eq!(at("cache/fp/ab"), Some(Spot::Shelf));
        assert_eq!(at("ui/builds/1"), Some(Spot::All(K::Caches)));
        assert_eq!(Spot::Root.file("malachite.db-wal"), K::Chats);
        assert_eq!(Spot::Root.file("mlcd.log"), K::Other);
    }
}
