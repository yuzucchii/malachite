//! Every shipped preset against a small made-up project: what it recognises, and that nothing of the source is ever
//! named, even without the version history that protects it as well.

use mlc_buildstore::kinds::{self, Is};
use mlc_buildstore::{Job, Kind, Presets, Store};
use std::collections::BTreeSet;
use std::path::Path;

struct Project {
    preset: &'static str,
    /// Written by people; many have the name of a build where none is.
    source: &'static str,
    /// Written by tools.
    made: &'static str,
    /// Folder: what it is, `!` before one that is never deleted.
    builds: &'static str,
}

const PROJECTS: &[Project] = &[
    Project {
        preset: "rust",
        source: "Cargo.toml src/main.rs src/target/mod.rs crates/a/Cargo.toml crates/a/src/lib.rs docs/target/aim.md",
        made: "target/CACHEDIR.TAG target/.rustc_info.json target/debug/app crates/a/target/debug/a loose/target/.rustc_info.json",
        builds: "target:build crates/a/target:build loose/target:build",
    },
    Project { preset: "go", source: "go.mod main.go cmd/build/main.go internal/vendor/list.go", made: "vendor/modules.txt vendor/example.org/x/x.go", builds: "vendor:dependencies" },
    Project {
        preset: "c",
        source: "CMakeLists.txt CMakePresets.json src/a.c build/readme.txt cmake/x.cmake third/meson.build third/a.c third/.ninja_log old/CMakeLists.txt old/CMakeCache.txt old/a.c vcpkg.json",
        made: "out/build/CMakeCache.txt out/build/a.o b2/meson-private/coredata.dat gen/.ninja_log gen/a.o other/x/CMakeCache.txt vcpkg_installed/arm64-osx/lib/z.a",
        builds: "out/build:!build b2:!build gen:!build other/x:!build vcpkg_installed:dependencies",
    },
    Project { preset: "bazel", source: "MODULE.bazel BUILD.bazel build/defs.bzl out/x.txt", made: "", builds: "" },
    Project { preset: "swift", source: "Package.swift Sources/App/main.swift Sources/Build/a.swift", made: ".build/debug/App .build/build.db", builds: ".build:build" },
    Project {
        preset: "xcode",
        source: "App.xcodeproj/project.pbxproj App/Main.m App/build/notes.m Podfile Cartfile Carthage/readme.md",
        made: "DerivedData/ModuleCache.noindex/x.pcm DerivedData/Build/Products/Debug/App.app/App Pods/Manifest.lock Carthage/Build/x.framework/x Carthage/Checkouts/y/y.m",
        builds: "DerivedData:build Pods:dependencies Carthage/Build:dependencies Carthage/Checkouts:dependencies",
    },
    Project {
        preset: "java",
        source: "settings.gradle.kts app/build.gradle.kts app/src/main/kotlin/build/Main.kt m/pom.xml m/src/main/java/target/T.java tools/build/make.sh",
        made: "app/build/classes/a.class app/build/libs/app.jar m/target/classes/a.class m/target/m.jar .gradle/8.10/fileHashes.bin build/reports/x.html",
        builds: "app/build:build m/target:build .gradle:cache build:build",
    },
    Project {
        preset: "scala",
        source: "build.sbt project/build.properties project/plugins.sbt core/src/main/scala/target/T.scala s/a.scala mill/build.mill mill/out-of-date.md",
        made: "target/scala-3.7/classes/a.class project/target/x core/target/scala-3.7/a.class core/target/streams/y .bloop/core.json .metals/metals.log s/.scala-build/x mill/out/core/compile.json",
        builds: "target:build project/target:build core/target:build .bloop:cache .metals:cache s/.scala-build:build mill/out:build",
    },
    Project { preset: "clojure", source: "deps.edn build.clj project.clj shadow-cljs.edn src/target/core.clj", made: "target/classes/a.class .cpcache/1.cp .shadow-cljs/builds/x", builds: "target:build .cpcache:cache .shadow-cljs:cache" },
    Project {
        preset: "dotnet",
        source: "App/App.csproj App/Program.cs Lib/Lib.fsproj App/Views/bin/Bin.cs Directory.Build.props scripts/bin/run.sh",
        made: "App/bin/Debug/net9.0/App.dll App/obj/project.assets.json Lib/obj/x artifacts/obj/App/x artifacts/bin/App/App.dll",
        builds: "App/bin:build App/obj:build Lib/obj:build artifacts:build",
    },
    Project {
        preset: "node",
        source: "package.json yarn.lock src/build/index.ts src/dist/a.ts src/out/b.ts lib/coverage/c.ts .yarn/patches/x.patch .yarn/releases/yarn.cjs .nx/readme",
        made: "node_modules/a/index.js node_modules/a/dist/b.js .yarn/cache/a.zip .yarn/unplugged/a/x .next/cache/x .nuxt/x .svelte-kit/x .angular/cache/x .parcel-cache/x .turbo/cache/x .nx/cache/x .react-router/types/x dist/a.js build/a.js out/index.html .output/server/index.mjs storybook-static/index.html coverage/lcov.info",
        builds: "node_modules:dependencies .yarn/cache:dependencies .yarn/unplugged:dependencies .next:build .nuxt:build .svelte-kit:build .angular:cache .parcel-cache:cache .turbo:cache .nx/cache:cache .react-router:build dist:!result build:!result out:!result .output:!result storybook-static:!result coverage:!result",
    },
    Project { preset: "deno", source: "deno.json main.ts src/node_modules_test.ts dist/a.ts", made: "node_modules/.deno/x", builds: "node_modules:dependencies" },
    Project { preset: "elm", source: "elm.json src/Main.elm", made: "elm-stuff/0.19.1/d.dat", builds: "elm-stuff:build" },
    Project {
        preset: "python",
        source: "pyproject.toml tox.ini noxfile.py pixi.toml pixi.lock environment.yml pkg/env/a.py pkg/build/b.py pkg/venv/c.py app/build/lib.py old/setup.py old/build/tool.py loose/a.py",
        made: ".venv/pyvenv.cfg .venv/CACHEDIR.TAG .venv/lib/x.py py3/pyvenv.cfg loose/env/pyvenv.cfg conda/conda-meta/history .pixi/envs/default/x __pypackages__/3.13/x .tox/py/x .nox/t/x build/lib/pkg/a.py dist/pkg.whl pkg/env/__pycache__/a.pyc .pytest_cache/README.md .mypy_cache/x .ruff_cache/x",
        builds: ".venv:dependencies py3:dependencies loose/env:!dependencies conda:dependencies .pixi/envs:dependencies __pypackages__:dependencies .tox:build .nox:build build:!build dist:!result pkg/env/__pycache__:cache .pytest_cache:cache .mypy_cache:cache .ruff_cache:cache",
    },
    Project { preset: "ruby", source: "Gemfile config.ru vendor/assets/a.js app/cache/x.rb tmp/.keep", made: "vendor/bundle/ruby/4.0.0/gems/x.rb tmp/cache/bootsnap/x", builds: "vendor/bundle:dependencies tmp/cache:cache" },
    Project { preset: "php", source: "composer.json symfony.lock src/vendor/V.php lib/vendor/x.php var/readme", made: "vendor/autoload.php vendor/a/b.php var/cache/dev/x", builds: "vendor:dependencies var/cache:cache" },
    Project { preset: "dart", source: "pubspec.yaml lib/build/b.dart lib/a.dart android/app/x.kt", made: ".dart_tool/package_config.json build/app/outputs/a.apk", builds: ".dart_tool:build build:build" },
    Project { preset: "elixir", source: "mix.exs mix.lock lib/deps/d.ex", made: "_build/dev/lib/a.beam deps/plug/mix.exs deps/plug/_build/x", builds: "_build:build deps:dependencies" },
    Project { preset: "erlang", source: "rebar.config src/a.erl other/deps/x.erl mk/erlang.mk", made: "_build/default/lib/a.beam mk/deps/cowboy/x.erl", builds: "_build:build mk/deps:dependencies" },
    Project { preset: "gleam", source: "gleam.toml src/build/b.gleam", made: "build/dev/erlang/x.beam", builds: "build:build" },
    Project { preset: "haskell", source: "a.cabal src/A.hs dist/readme", made: "dist-newstyle/cache/plan.json .stack-work/x", builds: "dist-newstyle:build .stack-work:build" },
    Project { preset: "ocaml", source: "dune-project bin/main.ml lib/_build.ml", made: "_build/default/bin/main.exe _opam/bin/ocaml", builds: "_build:build _opam:!dependencies" },
    Project { preset: "zig", source: "build.zig src/main.zig", made: ".zig-cache/h/x zig-cache/o/x zig-out/bin/app", builds: ".zig-cache:cache zig-cache:cache zig-out:!result" },
    Project { preset: "nim", source: "a.nimble src/a.nim tools/b.nim", made: "nimcache/a.c tools/nimcache/b.c nimbledeps/pkgs2/x.nim", builds: "nimcache:build tools/nimcache:build nimbledeps:dependencies" },
    Project { preset: "d", source: "dub.sdl source/app.d", made: ".dub/build/x", builds: ".dub:!build" },
    Project { preset: "v", source: "v.mod main.v build/x.v", made: "", builds: "" },
    Project { preset: "odin", source: "main.odin build/x.odin", made: "", builds: "" },
    Project { preset: "crystal", source: "shard.yml src/a.cr src/lib/b.cr other/shard.yml other/lib/x.cr", made: "lib/.shards.info lib/a/x.cr", builds: "lib:dependencies" },
    Project { preset: "julia", source: "Project.toml src/A.jl build/deps.jl", made: "", builds: "" },
    Project { preset: "r", source: "renv.lock _targets.R paper.Rmd renv/activate.R data_cache/x.csv", made: "renv/library/x paper_cache/html/x.rdb _targets/objects/x", builds: "renv/library:dependencies paper_cache:cache _targets:!result" },
    Project { preset: "lua", source: "a-1.rockspec src/a.lua", made: "lua_modules/share/x.lua", builds: "lua_modules:dependencies" },
    Project { preset: "perl", source: "Makefile.PL cpanfile cpanfile.snapshot dist.ini lib/A.pm app/local/x.pl", made: "blib/lib/A.pm local/lib/perl5/X.pm .build/abc/x", builds: "blib:build local:dependencies .build:build" },
    Project { preset: "fortran", source: "fpm.toml src/a.f90 src/build/b.f90", made: "build/gfortran_X/a.o", builds: "build:build" },
    Project { preset: "ada", source: "a.gpr alire.toml src/a.adb lib/obj/o.adb", made: "obj/a.ali obj/a.o alire/cache/dependencies/x/x.ads", builds: "obj:build alire/cache:dependencies" },
    Project { preset: "pascal", source: "a.lpi a.lpr other/lib/x.pas backup/a.pas", made: "lib/aarch64-darwin/a.o", builds: "lib:build" },
    Project { preset: "cobol", source: "a.cob build/x.cob", made: "", builds: "" },
    Project { preset: "common-lisp", source: "a.asd qlfile qlfile.lock src/a.lisp", made: ".qlot/dists/x", builds: ".qlot:dependencies" },
    Project { preset: "scheme", source: "a.scm build/x.scm", made: "", builds: "" },
    Project { preset: "racket", source: "main.rkt compiled/readme.md", made: "sub/compiled/main_rkt.zo sub/compiled/main_rkt.dep", builds: "sub/compiled:build" },
    Project { preset: "prolog", source: "a.pl build/x.pl", made: "a.qlf", builds: "" },
    Project { preset: "lean", source: "lakefile.toml lake-manifest.json Main.lean .lake/readme", made: ".lake/build/lib/x.olean .lake/packages/mathlib/x", builds: ".lake/build:build .lake/packages:dependencies" },
    Project { preset: "rocq", source: "_CoqProject theories/A.v build/x.v", made: "theories/A.vo", builds: "" },
    Project { preset: "agda", source: "a.agda-lib A.agda", made: "_build/2.7.0/agda/A.agdai", builds: "_build:build" },
    Project { preset: "idris", source: "a.ipkg src/A.idr src/build/B.idr", made: "build/ttc/A.ttc", builds: "build:build" },
    Project {
        preset: "solidity",
        source: "foundry.toml src/A.sol hh/hardhat.config.ts hh/contracts/cache/C.sol broadcast/run-1.json",
        made: "out/A.sol/A.json cache/solidity-files-cache.json hh/artifacts/x.json hh/cache/x.json",
        builds: "out:build cache:cache hh/artifacts:build hh/cache:cache",
    },
    Project { preset: "webassembly", source: "Cargo.toml src/lib.rs docs/pkg/a.md x/pkg/x.go", made: "pkg/a_bg.wasm pkg/a.js", builds: "pkg:!result" },
    Project {
        preset: "unity",
        source: "ProjectSettings/ProjectVersion.txt Assets/Library/A.cs Assets/Build/B.cs",
        made: "Library/ArtifactDB Temp/x obj/x.dll Builds/Mac/a Build/x",
        builds: "Library:cache Temp:cache obj:build Builds:!result Build:!result",
    },
    Project {
        preset: "unreal",
        source: "Game.uproject Source/Game/Binaries/x.cpp Content/a.uasset",
        made: "Intermediate/Build/x DerivedDataCache/x Binaries/Mac/x Saved/Autosaves/x Plugins/P/P.uplugin Plugins/P/Intermediate/x",
        builds: "Intermediate:build DerivedDataCache:cache Binaries:!result Plugins/P/Intermediate:build",
    },
    Project { preset: "godot", source: "project.godot a.gd addons/x/plugin.cfg", made: ".godot/imported/x .godot/export_credentials.cfg", builds: ".godot:cache" },
    Project { preset: "latex", source: "a.tex chapters/b.tex same/c.tex same/c.fdb_latexmk t/Tectonic.toml t/src/index.tex", made: "aux/a.fdb_latexmk aux/a.log aux/a.pdf _minted/x.pygtex t/build/a.pdf", builds: "aux:build _minted:cache t/build:!result" },
    Project {
        preset: "terraform",
        source: "main.tf .terraform.lock.hcl modules/x/main.tf live/root.hcl",
        made: ".terraform/providers/x .terraform/modules/modules.json .terraform/environment .terraform/terraform.tfstate live/.terragrunt-cache/x",
        builds: ".terraform/providers:dependencies .terraform/modules:dependencies live/.terragrunt-cache:!cache",
    },
    Project { preset: "nix", source: "flake.nix pkgs/result/default.nix", made: "", builds: "" },
    Project { preset: "docker", source: "Dockerfile build/entry.sh", made: "", builds: "" },
    Project { preset: "hdl", source: "Makefile test_a.py rtl/a.v rtl/obj_dir/readme", made: "obj_dir/Vtop.mk obj_dir/Vtop.cpp sim_build/x vunit_out/x", builds: "obj_dir:build sim_build:build vunit_out:build" },
    Project { preset: "general", source: "a.klingon out/x.klingon", made: "kache/CACHEDIR.TAG kache/x", builds: "kache:!cache" },
];

fn word(is: Is) -> &'static str {
    match is {
        Is::Build => "build",
        Is::Dependencies => "dependencies",
        Is::Cache => "cache",
        Is::Result => "result",
    }
}

fn lay(root: &Path, files: &str) {
    for f in files.split_whitespace() {
        std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
        std::fs::write(root.join(f), "x").unwrap();
    }
}

fn found(root: &Path, presets: &Presets) -> Vec<(String, Kind)> {
    kinds::find(root, presets, "p", &|_| false).into_iter().map(|(p, k)| (p.strip_prefix(root).unwrap().to_str().unwrap().to_string(), k)).collect()
}

#[test]
fn every_preset_names_the_builds_of_its_project_and_nothing_of_the_source() {
    let all = Presets::shipped();
    let names: BTreeSet<&str> = all.all().iter().map(|l| l.preset.name.as_str()).collect();
    assert_eq!(names, PROJECTS.iter().map(|p| p.preset).collect(), "every preset has a project here");
    for p in PROJECTS {
        let t = tempfile::tempdir().unwrap();
        lay(t.path(), p.source);
        let before = found(t.path(), all);
        // Before anything was built there is nothing; what is there then is source.
        assert!(before.is_empty(), "{}: {before:?}", p.preset);
        lay(t.path(), p.made);
        let found = found(t.path(), all);
        let say = |(f, k): &(String, Kind)| format!("{f}:{}{}", if k.deletable(&t.path().join(f)) { "" } else { "!" }, word(k.is));
        assert_eq!(found.iter().map(say).collect::<BTreeSet<_>>(), p.builds.split_whitespace().map(str::to_string).collect(), "{}", p.preset);
        for (f, k) in &found {
            assert!(!p.source.split_whitespace().any(|s| s.starts_with(&format!("{f}/"))), "{}: {f} holds source", p.preset);
            // Its own preset knows it, not one that happens to come before.
            assert_eq!(k.language, p.preset, "{f}");
        }
    }
}

#[test]
fn what_the_history_has_is_no_build_and_what_is_below_it_is_still_found() {
    let t = tempfile::tempdir().unwrap();
    lay(t.path(), "Cargo.toml target/debug/app package.json node_modules/keep.js node_modules/a/package.json node_modules/a/node_modules/b/x.js");
    let kept = |f: &str| f == "node_modules";
    let found: Vec<_> = kinds::find(t.path(), Presets::shipped(), "p", &kept).into_iter().map(|(p, _)| p.strip_prefix(t.path()).unwrap().to_path_buf()).collect();
    assert_eq!(found, [Path::new("node_modules/a/node_modules"), Path::new("target")]);
}

#[test]
fn a_link_is_no_build() {
    let t = tempfile::tempdir().unwrap();
    lay(t.path(), "Cargo.toml elsewhere/debug/app");
    std::os::unix::fs::symlink(t.path().join("elsewhere"), t.path().join("target")).unwrap();
    assert!(found(t.path(), Presets::shipped()).is_empty());
}

#[test]
fn a_folder_can_be_asked_about_by_names_alone() {
    let all = Presets::shipped();
    let has = |folder: &str, name: &str| matches!((folder, name), ("web", "package.json") | ("web/dist", "x"));
    let is = |path: &str| all.what_is("p", path, &has).map(|k| (k.is, k.language));
    assert_eq!(is("web/node_modules"), Some((Is::Dependencies, "node".to_string())));
    assert_eq!(is("web/dist"), Some((Is::Result, "node".to_string())));
    assert_eq!(is("node_modules"), None);
    assert_eq!(is("web/src"), None);
}

/// Python, whose list of packages is beside its environment, and whose is not.
#[test]
fn a_folder_is_deleted_only_with_what_it_is_made_from_beside_it() {
    let t = tempfile::tempdir().unwrap();
    lay(t.path(), "a/uv.lock a/.venv/pyvenv.cfg a/.venv/bin/python b/.venv/pyvenv.cfg c/uv.lock c/tool/pyvenv.cfg c/tool/main.py");
    let all = Presets::shipped();
    let deletable: Vec<(String, bool)> = found(t.path(), all).into_iter().map(|(f, k)| (f.clone(), k.deletable(&t.path().join(f)))).collect();
    // `python -m venv .` in a folder of one's own: what else is in it nobody makes again, compressed or not.
    assert_eq!(deletable, [("a/.venv".to_string(), true), ("b/.venv".to_string(), false), ("c/tool".to_string(), false)]);
    let store = Store::open(&t.path().join("store")).unwrap();
    for (f, is) in deletable {
        let (folder, kind) = (t.path().join(&f), kinds::one(t.path(), all, "p", &f).unwrap());
        put_away(&store, &folder, &kind);
        assert_eq!(store.deletable(&folder, &kind).unwrap(), is, "{f}");
    }
}

/// What a tool does not put into its folder somebody else did.
#[test]
fn a_build_with_something_of_somebody_else_in_it_is_not_deleted() {
    for (project, build, foreign) in [("Cargo.toml", "target/debug/a target/x86_64-apple-darwin/debug/a", "target/src/mine.rs"), ("go.mod", "vendor/modules.txt vendor/example.org/x/x.go", "vendor/patched/mine.go"), ("pom.xml Cargo.toml", "target/classes/a.class target/debug/a", "target/notes/a.md")] {
        let t = tempfile::tempdir().unwrap();
        lay(t.path(), project);
        lay(t.path(), build);
        let is = || found(t.path(), Presets::shipped()).iter().map(|(f, k)| k.deletable(&t.path().join(f))).collect::<Vec<_>>();
        assert_eq!(is(), [true], "{build}");
        lay(t.path(), foreign);
        assert_eq!(is(), [false], "{foreign}");
    }
}

/// Put `folder` into the store, without its parts for speed.
fn put_away(store: &Store, folder: &Path, kind: &Kind) {
    let job = Job { folder, owner: "a", project: "p", language: &kind.language, level: 1, leave_out: &kind.speed, again: true, threads: 2, used_ms: 0 };
    let done = store.pack(&job, &|_| true).unwrap();
    store.swap(&done, &|_| true).unwrap();
    assert!(!folder.exists());
}

/// A folder that is never deleted while it is there is not deleted once it is compressed either.
#[test]
fn a_packed_folder_is_what_it_was() {
    let all = Presets::shipped();
    for p in PROJECTS {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("w");
        lay(&root, p.source);
        lay(&root, p.made);
        let store = Store::open(&t.path().join("store")).unwrap();
        for (f, before) in found(&root, all) {
            let folder = root.join(&f);
            let deletable = before.deletable(&folder);
            put_away(&store, &folder, &before);
            let now = store.what_is(&folder, &root, all, "p").unwrap().unwrap_or_else(|| panic!("{}: {f} is nothing", p.preset));
            assert_eq!((&now, store.deletable(&folder, &now).unwrap()), (&before, deletable), "{}: {f}", p.preset);
            store.unpack(&folder, 2).unwrap().unwrap();
        }
    }
}

#[test]
fn what_was_learned_in_one_project_does_not_delete_a_packed_folder_of_another() {
    let t = tempfile::tempdir().unwrap();
    let (root, own) = (t.path().join("w"), t.path().join("languages"));
    lay(&root, "a.kl kout/x");
    std::fs::create_dir(&own).unwrap();
    let preset = |again: &str, p: &str| format!("[[folder]]\npath = \"kout\"\nis = \"build\"\nonly_in = \"{p}\"\n{again}\n");
    std::fs::write(own.join("learned-kc.toml"), format!("name = \"learned-kc\"\ntitle = \"kc\"\nchecked = \"learned\"\n{}{}", preset("again = \"kc\"", "p1"), preset("", "p2"))).unwrap();
    let presets = Presets::load(&own);
    let store = Store::open(&t.path().join("store")).unwrap();
    let folder = root.join("kout");
    put_away(&store, &folder, &presets.what_is("p2", "kout", &|_, _| false).unwrap());
    let again = |project: &str| store.what_is(&folder, &root, &presets, project).unwrap().map(|k| store.deletable(&folder, &k).unwrap());
    assert_eq!((again("p1"), again("p2"), again("p3")), (Some(true), Some(false), None));
}

/// Ruling 17: an app or a program somebody was pointed to stays when its build goes, compressed or not.
#[test]
fn what_is_finished_stays_when_its_build_goes() {
    use std::os::unix::fs::PermissionsExt;
    let programs = |root: &Path, files: &str| {
        for f in files.split_whitespace() {
            std::fs::set_permissions(root.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    };
    for (what, project, build, run, stays) in [
        (
            "Tauri and cargo package",
            "Cargo.toml",
            "target/release/my target/release/libmy.rlib target/release/my.d target/release/build/x/build-script target/release/bundle/macos/My.app/Contents/MacOS/My target/release/bundle/dmg/My.dmg target/package/my-1.0.0.crate target/package/my-1.0.0/src/main.rs target/wasm32-unknown-unknown/release/my.wasm",
            "target/release/my target/release/bundle/macos/My.app/Contents/MacOS/My",
            "target/package/my-1.0.0.crate target/release/bundle/dmg/My.dmg target/release/bundle/macos/My.app/Contents/MacOS/My target/release/my target/wasm32-unknown-unknown/release/my.wasm",
        ),
        (
            "Xcode, a program and an app",
            "A.xcodeproj/project.pbxproj",
            "DD/ModuleCache.noindex/x.pcm DD/Build/Products/Release/tool DD/Build/Products/Release/tool.swiftmodule/x DD/Build/Products/Release/A.app/Contents/Info.plist DD/Build/Intermediates.noindex/a.o",
            "DD/Build/Products/Release/tool",
            "DD/Build/Products/Release/A.app/Contents/Info.plist DD/Build/Products/Release/tool",
        ),
        (
            "Java and Rust in one folder",
            "pom.xml Cargo.toml",
            "target/m.jar target/classes/a.class target/debug/app target/debug/deps/liba.rlib",
            "target/debug/app",
            "target/debug/app target/m.jar",
        ),
        (
            "Art somebody put into a build",
            "Cargo.toml",
            "target/debug/deps/a.rlib target/debug/renders/final.PNG target/debug/renders/sheet/01.webp target/tmp/voice.wav target/debug/renders/list.json",
            "",
            "target/debug/renders/final.PNG target/debug/renders/sheet/01.webp target/tmp/voice.wav",
        ),
        ("Godot's passwords", "project.godot", ".godot/export_credentials.cfg .godot/imported/a.ctex", "", ".godot/export_credentials.cfg"),
    ] {
        for packed in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().join("w");
            lay(&root, project);
            lay(&root, build);
            programs(&root, run);
            let store = Store::open(&t.path().join("store")).unwrap();
            let (folder, kind) = found(&root, Presets::shipped()).remove(0);
            let folder = root.join(folder);
            assert!(kind.deletable(&folder), "{what}");
            if packed {
                put_away(&store, &folder, &kind);
                assert_eq!(store.results_in_pack(&folder, &kind).unwrap(), stays.split_whitespace().count() as u64, "{what}");
                store.delete_packed(&folder, &kind, 2).unwrap();
            } else {
                store.delete(&folder, &kind, true).unwrap();
            }
            let left: Vec<&str> = build.split_whitespace().filter(|f| root.join(f).exists()).collect();
            assert_eq!(left.iter().copied().collect::<BTreeSet<_>>(), stays.split_whitespace().collect(), "{what}, compressed: {packed}");
        }
    }
}

/// A folder two tools may share: what one of them says of what is inside goes before what another says of its name.
#[test]
fn what_is_inside_says_more_than_a_name() {
    let t = tempfile::tempdir().unwrap();
    lay(t.path(), "build.gradle setup.py build/lib/x.py");
    let (f, k) = found(t.path(), Presets::shipped()).remove(0);
    assert_eq!((k.language.as_str(), k.deletable(&t.path().join(f))), ("python", false));
}

/// Who may add a preset may not change what is there: not under its name, and not by naming its folders.
#[test]
fn a_preset_that_says_something_of_a_known_folder_is_recognised() {
    let all = Presets::shipped();
    let knows = |text: &str| {
        let p = mlc_buildstore::presets::parse(&format!("title = \"X\"\n{text}")).unwrap();
        all.knows(&p).map(|(l, k)| (l.preset.name.clone(), k.map(|k| k.path.clone())))
    };
    assert_eq!(knows("name = \"rust\""), Some(("rust".into(), None)));
    let folder = |path: &str, rest: &str| format!("name = \"mine\"\nproject = [\"a.x\", \"Cargo.toml\"]\n[[folder]]\npath = \"{path}\"\nis = \"result\"\n{rest}");
    assert_eq!(knows(&folder("target", "")), Some(("rust".into(), Some("target".into()))));
    assert_eq!(knows(&folder("*", "inside = [\"pyvenv.cfg\"]")), Some(("python".into(), Some("*".into()))));
    for new in [folder("target", "beside = [\"a.x\"]"), folder("xout", ""), folder("*", "inside = [\"x.lock\"]")] {
        assert_eq!(knows(&new), None, "{new}");
    }
}

#[test]
fn what_no_preset_knows_and_the_project_leaves_out_may_be_learned() {
    let t = tempfile::tempdir().unwrap();
    lay(t.path(), "a.kl kept/x left/out/x left/y web/package.json has/build/web/package.json has/build/web/node_modules/x repo/.git/HEAD repo/a .scratch/code/x");
    let kept = |f: &str| ["kept", "web", ".scratch"].contains(&f);
    let (known, mut unknown) = kinds::look(t.path(), Presets::shipped(), "p", &kept);
    unknown.sort();
    assert_eq!(known.len(), 1);
    assert_eq!(unknown, ["left"]);
    // The agents' place for trying things is none either when it is left out.
    assert_eq!(kinds::look(t.path(), Presets::shipped(), "p", &|f| !f.starts_with(".scratch")).1, [".scratch/code"; 0]);
}
