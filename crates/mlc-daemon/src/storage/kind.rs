//! What a file is, and what the folders of the data folder are for, from names alone. Pure functions. Which folders in
//! somebody's files are builds the presets say (`crate::builds::Known`), for this as for the build store.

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
    /// Somebody's files: each is what its name says, and builds are recognized.
    Files,
    /// Everything in it is this.
    All(K),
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
    /// [`Spot::Copy`]: the presets are asked.
    pub fn below(self, name: &str) -> Option<Spot> {
        Some(match self {
            Spot::Root => match name {
                "categories" => Spot::Projects,
                "cache" => Spot::CacheRoom,
                "ui" => Spot::Ui,
                "skills" => Spot::Files,
                "attachments" | "backups" | "memory" => Spot::All(K::Chats),
                // The build store: builds at rest, compressed.
                "builds" => Spot::All(K::Builds),
                "sandbox" | "perceive" | "catalog" | "adk" | "grok" | "releases" | "updates" => Spot::All(K::Caches),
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

    /// Are builds looked for in it?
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
        assert_eq!(at("builds/pieces"), Some(Spot::All(K::Builds)));
        assert_eq!(at("cache/fp/ab"), Some(Spot::Shelf));
        assert_eq!(at("ui/builds/1"), Some(Spot::All(K::Caches)));
        assert_eq!(Spot::Root.file("malachite.db-wal"), K::Chats);
        assert_eq!(Spot::Root.file("mlcd.log"), K::Other);
    }
}
