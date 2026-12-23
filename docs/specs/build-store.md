# The build store: builds of agents take little space

Status: built (crate `mlc-buildstore`, `mlcd`, `mlc storage builds`, the row `mlc_ui_nav::BuildSpace`).
What it is for: what agents build takes little space and is still there when they need it, and the owner chooses how much
space against how much speed (DECISIONS 428, 429).

A build folder nobody uses is **packed**: cut into pieces, each distinct piece kept once for all agents and projects, and
compressed. It is **unpacked** before the next command of its agent that needs it, so exactly that the build tool finds
nothing to do. People read "compressed" and "restored": *pack* is a word of the storage (DECISIONS 41). Only a build that is
gone and can be made again takes no space at all; the texts never promise more.

## 1. What a build is

`crates/mlc-buildstore/src/kinds.toml`: Rust `target`, Node `node_modules`, Python `.venv` and `venv`, Swift `.build`. A
folder counts when something beside or in it says so (`known_by`) and the version history has nothing in it, whatever it
is called and whatever the ignore files say (`mlc_vcs::records_from`, `Repo::list_files`). Per kind the file also names
the parts that only speed up the next build (`speed`), the finished results that stay when a build is deleted
(`results`), and how it is made again (`again`; a folder without it is never deleted).

Builds belong to one agent: its `CARGO_TARGET_DIR` (`categories/<id>/target/<agent>/`) and the folders in its working copy.
Before, the target dir was deleted when a task finished; now it stays, and is packed. Agents of a workflow never build
again once their work is merged: their target dir still goes when their task ends. sccache is shared as before and is not
stored a second time.

## 2. The store (`<data>/builds/`)

* `pieces/<n>`: files of at most 256 MB with **frames**. A frame is about 1 MB of new pieces compressed together with zstd.
* `index.db` (SQLite): segments, frames, pieces (BLAKE3 hash, frame, place, number of packs that refer to it) and packs (the
  folder, its agent, project and language, and the list of its entries).
* `making/`: folders on their way in or out. Emptied when the store opens.

Pieces are cut by content (FastCDC, 16 to 256 KB, 64 KB on average), so what moved inside a file is still found. An entry
holds contents, permissions, times (with nanoseconds, also of folders), links, hard links, flags and extended attributes.

**Packing** (`Store::pack`, then `Store::swap`): read, cut, write new pieces, write them through to the disk, read every
piece back and compare it with its hash, record the pack, look again whether the folder is as it was read, move it aside
with one rename, delete it. **Unpacking** (`Store::unpack`): make the folder in `making/`, check every piece against its
hash, move it into place with one rename.

**A crash at any moment leaves the folder or its pack whole.** What is there wins: a pack whose folder exists is dropped
when the store opens. An unpacked folder keeps its pack until its files are on the disk itself (`sync_volume_np`); if the
power goes before that, the pack is unpacked again. `tests/store.rs` kills the program at each step and looks.

**A damaged pack** is found by its hash. The build is made again; the agent's room gets one line that says so and that no
work is lost. Other packs that do not use the damaged piece are not touched.

**Space comes back** when the last pack that refers to a piece goes. A file of pieces that is less than 70% in use is
written again (`Store::tidy`).

## 3. When (`mlcd`, `src/builds.rs`)

* **Never a build in use.** Packing asks, before it begins and again right before the folder goes: does the agent work or
  have something waiting, does a workflow need the build, does it wait for a build slot, does any program have its working
  directory, a listening server or an open file in the working copy or the build (`in_use.rs`, libproc)? A command that wants
  the build stops the pack at once; the folder was not touched yet.
* **Before a command** (`bash`, `run_code`, a workflow's check, a shell command of Claude Code) all packed builds of the agent
  come back, unless the command only looks at files that are in none of them (`only_looks`: `ls`, `cat`, `rg`, `grep` without
  `-r`, …). A file tool that reaches into a packed folder brings back that one.
* **Once a minute**, and when an agent comes to rest: pack what is due, delete what the owner's choices say, tidy. One folder
  at a time, on half of the cores, in the background class of macOS. With less than 20 GB free, builds at rest are packed
  without waiting.
* A folder that would free less than 8 MB, or that shares three quarters of its bytes with others (clones and hard links of
  pnpm or uv), stays as it is.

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
is too high where there are many: with a sample of 128 MB it was too high in every case measured (§7). What was really saved is `compressed_from − compressed_to`: the space the
folders took, and the size of the store with its index.

## 6. Where it is seen

* `mlc storage builds`, `estimate`, `set <level> [--limit …] [--compress-after …] [--delete-after …] [--compression …] [--language l |
  --project p] [--clear]`, `compress [agent]`, `restore <agent>`, `delete <agent>…`; `--json`. What changes something is refused to
  agents, by `mlc` and by the policy.
* `mlc_ui_nav::BuildSpace`: the row for Settings, an entity a page makes when it opens.
* Protocol: `Request::Builds`, `Response::Builds` (capability `builds.v1`). A request to compress answers with what stayed and why.

## 7. Numbers

Measured 2026-12-22 on the owner's Mac (10 cores, 16 GB) under the load of other builds, on copies, with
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

Tried with the real tools after packing and unpacking: `cargo build` compiles nothing (`tests/cargo.rs`, also without
`incremental`), `npm install` says "up to date", `pip` in the environment works, `swift build` finds nothing to do in a `.build`
whose files are new copies with their old times.
