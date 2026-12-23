# The build store: builds of agents take little space

**Built and in use:** the crate `mlc-buildstore`, packing by `mlcd`, `mlc storage builds`, "Builds of agents" in Settings → Storage.

**Planned:** nothing. Limits: the estimate is only an estimate (§5), and most presets are written from the tools' documentation and not tried with the
real tool (`checked` in each file says which).

What agents build takes little space and is still there when they need it, and the owner chooses how much space against how much speed. The code
cites the section numbers.

A build folder nobody uses is **packed**: cut into pieces, each distinct piece kept once for all agents and projects, and
compressed. It is **unpacked** before the next command of its agent that needs it, so exactly that the build tool finds
nothing to do. People read "compressed" and "restored": *pack* is a word of the storage (DECISIONS 41). Only a build that is
gone and can be made again takes no space at all; the texts never promise more.

## 1. What a build is

What is known about a language or a tool is data: one file each in `crates/mlc-buildstore/presets/`, read by `presets.rs`. The
owner's files are in `<data>/languages/<name>.toml` and hold as soon as they are written. A file with the name of a shipped one
replaces it as a whole; one that cannot be read is named, and the shipped one holds. `mlc storage languages show <name>` prints one
to start from.

```toml
name = "kc"                      # the file's name, and what rules per language go by
title = "Klingon"
covers = ["kpm"]                 # what else people call it
checked = "documentation"        # or "run": tried with the real tool (then checked_with = "kc 1.2, 2026-12-22")
sources = ["https://…"]          # the tool's own pages
project = ["kc.toml", "*.kcproj"] # one of these says that a folder is such a project

[[folder]]
path = "out"                     # a name, or a path below the project; * is any part of a name
is = "build"                     # build, dependencies, cache; result: finished work, neither packed nor deleted
beside = ["kc.toml"]             # one of these is beside it (missing: `project`; []: does not matter)
inside = ["kc.lock"]             # and one of these is in it
unless = ["main.kl"]             # and none of these
speed = ["cache"]                # parts that only make the next build faster; needs `again`, they are deleted
results = ["bin/**"]             # what stays when it is deleted
programs = ["bin/*"]             # and of these the ones that can be run
again = "kc build makes it again" # without this it is packed and never deleted
again_needs = ["kc.lock"]        # and it is deleted only with one of these beside it
only = ["bin", "kc.lock"]        # and only when nothing but these lies directly in it (an environment in a folder of one's own)
compression = 1                  # for files that are compressed already; the owner's own choice goes first

[[setting]]                      # an environment variable that saves space or work and changes no result
name = "KC_FRUGAL"
value = "1"
why = "…"
program = "kcache"               # only where this is installed
workflow_only = true             # only for agents of a workflow

[[cache]]                        # one outside of projects
name = "modules"
places = ["~/.kc"]               # the user's own: shown, never touched
env = "KC_HOME"                  # or a list, when versions read different names; agents share another one instead, <data>/sandbox/cache/<agents>
agents = "kc"
clean = "kc clean --all"         # the tool's own command
```

Whatever a preset says, a folder is no build when the version history has or would take something of it
(`mlc_vcs::recorded_in`, `Repo::list_files`). A folder that is a result for one preset is one for all; then what is
inside it says more than its name, and a name more than any name (`*`). Where several fit equally (a `target` of Cargo and Maven), the
results of all of them stay. Pictures, sound, films, models and printed pages in a build stay like its results, whatever the preset says
(`kinds::WORKS`): nobody can tell which of them a tool made and which an agent put there. What a tool does not put into its folder somebody else did: with such a name directly in it (`only`: cargo's and Maven's `target`, Go's `vendor`) a build is packed and never deleted. A packed folder is asked about in the same way, with the names its pack has. Every shipped preset has a made-up project in `tests/presets.rs`, sources with the names of builds included.
`tests/tools.rs` tries the ones whose tools are here: build, pack, unpack, nothing to do again, delete, build again.

This is the only place that says which folders are builds. `Presets::what_is(project, path, has)` answers for one folder from names
alone, for whoever else has to tell builds from work: the look at the disk (`mlc-daemon/src/storage/index.rs`), which looks at
everything again when a preset changed. A cleaning deletes a build as this store does (`builds::delete_one`), with the same checks:
at rest and not in a workflow that goes on, not in use, nothing of the project in it, nothing locked, and its results stay.

**What no preset knows is learned** (`learn.rs`). While an agent rests, the outermost folders of its copy that the project ignores
and nobody knows are looked at, from 8 MB on. The time each file last changed is compared with the commands that ran; the system
sets that time, not the program. When every file was written by commands, and none of them only fetches, copies or edits
(`builds::made_by`):

* the same command wrote in it again: `learned-<program>.toml` is written; the folder is packed from now on, never deleted;
* it was gone, or another agent's copy never had it, and the same command made it again, much like before: the file also says
  `again`, and what the owner chose about deleting holds for it.

It holds for that place in that project. A file in it that no command wrote takes that copy out: it is not deleted until it was
made afresh. The owner can change the file (then it is theirs and not written again) or delete it (then it is not learned again).
What was seen so far is in `.learned.toml` beside it. The commands themselves are remembered only while `mlcd` runs: after a
restart a folder that was not learned yet has to be made afresh to be learned.

**Settings and shared caches** go into the environment of agents' commands (`mlc-daemon/src/languages.rs`). Most tools have no setting
that saves something without changing the result, and then the preset has none. A cache whose
documentation says that several programs must not use it at once (Terraform's plugins, Conan's) is not shared.

Builds belong to one agent: its `CARGO_TARGET_DIR` (`categories/<id>/target/<agent>/`) and the folders in its working copy.
Before, the target dir was deleted when a task finished; now it stays, and is packed. Agents of a workflow never build
again once their work is merged: their target dir still goes when their task ends. sccache is shared as before and is not
stored a second time.

## 2. The store (`<data>/builds/`)

* `pieces/<n>`: files of at most 256 MB with **frames**. A frame is about 1 MB of new pieces compressed together with zstd.
* `index.db` (SQLite): segments, frames, pieces (BLAKE3 hash, frame, place, number of packs that refer to it) and packs (the
  folder, its agent, project and language, and the list of its entries).
* `packs/<id>`: the agent and the folder of each pack, so that one the index has lost can still be named.
* `making/`: folders on their way in (`out-<pack>`) or out (`in-<pack>`). Emptied when the store opens, but for a folder that has to go back
  to its place first.

Pieces are cut by content (FastCDC, 16 to 256 KB, 64 KB on average), so what moved inside a file is still found. An entry
holds contents, permissions, times (with nanoseconds, also of folders), links, hard links, flags, extended attributes and access lists. Holes
of 64 KB and more stay holes. What shares its bytes with files outside of the folder (hard links, clones) comes back as a copy.

**Packing** (`Store::pack`, then `Store::swap`): read, cut, write new pieces, write them through to the disk, read every
piece back and compare it with its hash, record the pack, look again whether the folder is as it was read, move it aside
with one rename. Nobody finds it any more then: does its agent want it, has a program something of it open, or did anything change since?
Then it goes back to its place, with what was written meanwhile. Else the pack counts from here on, and the folder is deleted.
**Unpacking** (`Store::unpack`): make the folder in `making/`, check every piece against its
hash, move it into place with one rename. **What somebody put in the place of a packed folder stays**, and what is packed comes in
beside it, one file after the other; where a file has the name of a folder, both stay (`x (restored)`). When its place is a file or a
link, the pack waits. Unpacking begins only with room for what the files take on the disk (by blocks, not by length)
and 256 MB more. Packing asks for the length of the files and 1 GB: that is more than their pieces need, as small files share frames.
A folder that cannot be moved away (its parent may not be written) is no pack: it stays, and `mlcd` tries again when it was used.

When an agent is removed its packs go with its working copy. Where that is kept, because its work could not be saved, the packed
folders in it are unpacked first; one that cannot be stays in the store, and the notice names it and the command that brings it back.

**A crash at any moment leaves the folder or its pack whole.** A folder that was on its way out goes back to its place when the store
opens; one that was filled in part is filled further the next time. An unpacked folder keeps its pack until its files are on the disk itself (`sync_volume_np`); if the
power goes before that, the files that nobody changed since are compared with the pack. The ones that are not whole are taken away and
come back out of the pack; everything written since stays. `tests/store.rs` kills the program at each step and looks.

**A damaged pack** is found by its hash, after it was read twice. What can be made again as a whole (packages, a build without finished
results) goes and is made again; the agent's room gets one line that says so and that no
work is lost. Of any other folder everything comes back but the files the damage is in, and the line names them. Other packs that do not use the damaged piece are not touched. **Any other error keeps the pack** (a full disk, a file
that cannot be read just now): the command that needs the build does not run, and its agent is told why.

**A damaged index** (`PRAGMA quick_check` when the store opens) is read row by row into a new one (`repair.rs`). Packs that need
what cannot be read are gone, their agents' rooms get the same line, and the space of their pieces comes back.

**Space comes back** when the last pack that refers to a piece goes. A file of pieces that is less than 70% in use is
written again (`Store::tidy`).

## 3. When (`mlcd`, `src/builds.rs`)

* **Never a build in use.** Packing asks, before it begins and again right before the folder goes: does the agent work or
  have something waiting, does a workflow need the build, does it wait for a build slot, does any program have its working
  directory, a listening server or an open file in the working copy or the build (`in_use.rs`, libproc)? A command that wants
  the build stops the pack at once; the folder was not touched yet.
* **Before a command** (`bash`, `run_code`, a workflow's check, a shell command of Claude Code) all packed builds of the agent
  come back, unless the command only looks at files that are in none of them (`needs`: `cat`, `rg`, `grep` without `-r`, …). An `ls`
  of the folder a packed one is in brings back that one. So does every tool that reaches into it: files, pictures, conversions,
  files sent to another agent (also with a folder it is in), a pattern that names it (`**/*.js` does not). `list_dir` names packed folders and leaves them packed.
* **Other agents** (`src/builds/shared.rs`). Agents of a project read, link to and run what lies in each other's working copies. A
  command, `run_code` or file tool of any agent that names a path in the copy of another, below a folder that `ls` would show, or
  through a link, is served like one of the agent the copy belongs to, with the same gate. What a command names is read from its
  text, from the paths in it with their links worked out, and from the files it names up to 1 MB (a script says itself where it goes).
  A folder that holds the working copies of all agents (`find ..`) brings nothing back.
  Whatever runs a program also gets the folders that links in its own working copy lead to.
* **A folder was used last when its agent, or an agent whose working copy has a link to it, was last active.** So one that is linked
  from a copy that was active in the last hour is not packed. While an agent that has such a link, or came for something in the copy, is
  at work, nothing there is packed or deleted, whatever the level. Links are looked up again before anything is packed, in the
  copies whose agent did something since. A link that a program makes to a folder that is packed already is known after a minute.
* **Once a minute**, and when an agent comes to rest: pack what is due, delete what the owner's choices say, tidy. One folder
  at a time, on half of the cores, in the background class of macOS. With less than 20 GB free, builds at rest are packed
  without waiting.
* A folder that would free less than 8 MB, or that shares three quarters of its bytes with others (clones and hard links of
  pnpm or uv), stays as it is. One below 1 MB is not even listed.

## 4. What the owner chooses

| Level | Packed | Deleted |
|---|---|---|
| Fastest | never | never |
| **Balanced** (default) | after an hour without use, zstd 3 | never |
| Small | as soon as the agent rests, zstd 10, without the parts that only speed up | never |
| Smallest | as Small between two turns | when the agent's task ends or it goes offline; results stay |

Settings `storage.builds.*` (`mlc_protocol::buildstore`): `level`, `compress_after_min`, `delete_after_days`, `compression` (1 to
19), `limit_gb`, and rules of the same shape per language (`languages`) and per project (`projects`, goes first). `null` takes
a choice back. Choosing a level forgets the packing time and the compression that were chosen for the one before. A value that
cannot be read counts as not chosen: nothing is ever deleted for one.

`limit_gb` is for all builds together, packed or not. Over it, builds of agents at rest are deleted, the ones unused the longest
first. The space of a deleted one is won back before the next is judged (`Store::over`).

## 5. Estimate and truth

Before a level is chosen, `BuildsRequest::Estimate` reads about 128 MB of the real files (in one to four seconds) and says what
each level would take if every agent rested. It is always called an estimate. What repeats is sampled together: files with the
same path or the same length are taken all or not at all. Repeats between files of other lengths are not seen, so the estimate
is too high where there are many: with a sample of 128 MB it was too high in every case measured (§7), and too low for two small builds (61 MB: 4 instead of 13).
"Smallest" counts finished results as compressed when they are as large as a build that is packed (8 MB). What was really saved is `compressed_from − compressed_to`: the space the
folders took, and the size of the store with its index.

## 6. Where it is seen

* `mlc storage builds`, `estimate`, `set <level> [--limit …] [--compress-after …] [--delete-after …] [--compression …] [--language l |
  --project p] [--clear]`, `compress [agent]`, `restore [agent | folder]`, `delete <agent>…`; `--json`. What changes something is refused to
  agents, by `mlc` and by the policy.
* **A terminal and the Finder** are served by nobody: a packed folder is missing there. `mlc storage builds restore <agent>` brings an
  agent's folders back, `… restore <folder>` (with a `/`) what is packed in it, at it or around it, and `mlc storage builds restore` everything, also
  packs in the kept working copy of an agent that is gone. What was restored is not packed by itself for an hour, at any level; `set
  fastest` keeps it for good. It ends with 1 when something stayed packed. **Before going back to a version without a build store**, run it
  without a name and stop `mlcd`: that is all.
* `mlc storage languages` (`--caches`: how large the Mac's own caches are, and each tool's command that clears it), `show <name>`,
  `check <file> [--in <folder>]`, `add <file>`, `remove <name>`. An agent may add a preset that names folders no preset knows yet, under a
  name that is not taken. What lets a build or a part of it be deleted (`again`, `speed`), settings, caches, a file that is there already and `remove` are the owner's. The shell of an agent in the
  sandbox does not reach `mlcd`: there the agent tells the owner.
* Settings → Storage: "Builds of agents" (`mlc_ui_nav::BuildSpace`, an entity the page makes when it opens). The list of a cleaning names
  the compressed builds and leaves them.
* Protocol: `Request::Builds`, `Request::Languages` and their answers (capability `builds.v1`). A request to compress answers with what stayed and why.

## 7. Numbers

Measured on a Mac with 10 cores and 16 GB under the load of other builds, on copies, with
`cargo run -p mlc-buildstore --example measure`. MB are 10^6 bytes.

| Folder | On the disk | Packed (zstd 3, with index) | Pack / unpack |
|---|---|---|---|
| Malachite, release build, 7,377 files | 5,376 | 888 (6.1×) | 19.0 s / 9.0 s |
| three core crates, debug build, agent 1 | 921 | 227 (4.1×) | 4.5 s / 1.6 s |
| the same project, agent 2, another folder | 921 | **76 more** (both together 6×) | 3.5 s / 1.6 s |
| global `node_modules`, 72,105 files | 957 | 148 (6.5×) | 16.3 s / 8.2 s |
| the same packages, agent 2 | 957 | **0 more** (13×) | 14.3 s / 9.8 s |
| a fresh Python `.venv` | 14 | 3.8 (3.6×) | 0.2 s / 0.2 s |
| a debug build of everything with all tests, 82,908 files | 30,768 | 8,452 (3.6×) | 130 s / not measured (too little free space, and the store said so) |

Memory: at most 391 MB while packing (the largest folder), the same while unpacking.

* **Piece size** (release build, zstd 3, 1 MB frames): 16 KB 831, 32 KB 843, **64 KB 861**, 128 KB 884, 256 KB 922. 64 KB costs 4%
  against 16 KB and needs a quarter of the index.
* **Frame size** (64 KB pieces): alone 964, 256 KB 910, **1 MB 861**, 4 MB 831. A larger one makes every small read longer.
* **Compression**: level 1 956 (18 s), **3 861 (35 s)**, 6 824 (35 s), **10 816 (40 s)**, 15 812 (70 s); 19 was not finished after
  several minutes. Above 10 there is nothing to win. Most of what is saved comes from what repeats, not from the level.
* **APFS's own compression** (`ditto --hfsCompression`) made 1,893 MB of the release build (2.7×) in 27 s, and reading all files
  took 11.0 s instead of 3.9 s. It would be simpler, but it saves less than half as much for one build, shares nothing between
  agents, and makes every read of a build in use slower. The store is used for everything.
* **Estimates from 128 MB**: two debug builds 332 MB (really 303), one 293 (227), the packages 156 (137), the large debug build
  8,837 (8,452), the release build 1,304 (888). From 34 MB the large one read 8,138, which is too low: a smaller sample is not
  enough.

The caches outside of projects on the same Mac (GB, `du`): Xcode's derived data 14, uv 6.9, Gradle 6.4, Go 2.3 modules and 1.9 builds,
Dart 1.8, Bun 1.4, SwiftPM 1.2, Playwright 1.2, cargo 1.0, npm 0.8, pip 0.6. They belong to the user and are only shown.

Tried with the real tools after packing and unpacking: `cargo build` compiles nothing (`tests/cargo.rs`, also without
`incremental`), `npm install` says "up to date", `pip` in the environment works, `swift build` finds nothing to do in a `.build`
whose files are new copies with their old times.
