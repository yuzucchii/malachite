# Updates, signed releases and UI ⇄ daemon sync

Status: **design, being implemented on branch `feat/updates`** (the swarm plan is §14). This document is
normative: code, tests and review all answer to it. Where it says MUST, a test should exist.

## 0. Scope and non-goals

In scope:
1. Every Malachite component knows its own **build identity**, learns its peers', and the app says plainly when
   they don't fit (§3). No more silent feature loss when the UI is newer than mlcd (it happened: DECISIONS 182 was
   invisible because a Dec 17 mlcd kept running after the UI was rebuilt).
2. A **signed release system** that keeps `mlcd` (and `mlc`, `malachite`, `malachite-ui`, `subzero`) up to date
   without Apple notarization (§4–§7, §12): SHA-256 digests inside a manifest signed with Ed25519, keys pinned in
   the binaries, anti-rollback, atomic activation, rollback.
3. **Custom UI vs default UI** stop overwriting or lagging each other: defaults are merged into the user's
   customised copy through Malachite's own VCS (§10–§11).

Not in scope (now): Apple notarization (not usable yet, §12), Windows/Linux, delta updates, updating `subzero`
itself in place (§7.9), automatic rebuilding of a custom *Rust* UI after a merge (§10.4 is design only), hardware
keys.

## 1. What is wrong today (observed)

| # | Fact | Where |
|---|------|-------|
| 1 | `cargo build --release` replaces `target/release/mlcd` on disk; the running mlcd process keeps the old code. Nothing notices. | sub-zero runs `$MLC_BIN_DIR/mlcd`, restarts only on crash |
| 2 | A newer UI asks an older mlcd a probe question, gets "unsupported request … older than the client", and switches **every** management feature off with no visible sign. | `mlc-ui-state` `predates_management`, DECISIONS 170 |
| 3 | A *shipped* UI import refreshes when the shipped binary changes, but a UI staged by an agent (a custom build) is **never** replaced. After one staging, shipped UI and daemon updates stop reaching that user. | `mlc-subzero/src/ui.rs` module doc |
| 4 | Defaults written once and never updated: `routing.toml`, `agents/chordinator.md`, `daemons/mlcd.bash` (DECISION 36). They lag forever. | mlc-daemon `chordinator::write_defaults`, sub-zero install |
| 5 | The store migrates one way; an older mlcd refuses the database (`SchemaTooNew`). A failed upgrade cannot go back. | `mlc-store` |

## 2. Principles

* **Verify, then trust, then run.** Nothing downloaded is executed, linked, or made `current` before its signature
  and digests verify, and it is re-hashed immediately before activation.
* **Fail closed, say why.** Every refusal has a typed error and a sentence a person can act on.
* **Never leave the user without a working UI/daemon.** Activation is atomic and reversible; a custom UI that does
  not fit falls back to the default UI instead of failing.
* **No silent downgrade of data.** The database is backed up before any migration (§7.5).
* **Anonymous.** Update checks send no identity: plain HTTPS GETs with `User-Agent: malachite-updater/<version>`.
* **Small trust base.** One pinned key set, one signature algorithm, files not archives.

## 3. Component identity and compatibility

### 3.1 `BuildInfo` (`mlc_protocol::build`)

```rust
pub struct BuildInfo {
    pub product: String,        // "malachite"
    pub component: String,      // "mlcd" | "mlc" | "malachite" | "malachite-ui" | "subzero"
    pub version: String,        // CARGO_PKG_VERSION (semver)
    pub commit: String,         // `git rev-parse --short=12 HEAD` at build time, "unknown" without git
    pub channel: String,        // "dev" unless MLC_CHANNEL is set when building
    pub api: u32,               // compatibility epoch of the wire contract and behaviour
    pub min_peer_api: u32,      // oldest peer `api` this build still works with
    pub store_schema: u32,      // mlcd only: its mlc-store SCHEMA_VERSION; 0 elsewhere
    pub caps: Vec<String>,      // capabilities this component PROVIDES (mlcd: the daemon features)
    pub wants: Vec<String>,     // capabilities this component would like the peer to provide (the GUI's list)
}
```
`API_LEVEL` and `MIN_PEER_API` are constants in `mlc-protocol`. **Bump `API_LEVEL` only for a breaking change**
(a removed/renamed op, field or meaning). Additive changes never bump it; they add a capability string.
`MIN_PEER_API` is raised only when this build can no longer work with an older peer. Today both are `1`.

### 3.2 Capabilities (`mlc_protocol::build::caps`)

String constants, listed in `caps::DAEMON` (what mlcd provides) and `caps::UI_WANTS` (what the GUI uses):
`manage.v1` (RenameThread … Outline, the ten GUI-port requests), `channel-icons` (`SetChannelIcon`),
`updates.v1` (the update requests, §8), `quiesce` (`Quiesce`/`Resume`, §7.3), `build-info` (Hello carries
`BuildInfo`). A new additive feature adds a constant and appends it to `DAEMON`; a GUI feature that needs it
appends to `UI_WANTS`.

### 3.3 Compatibility rule (`mlc_protocol::build::compat`)

```text
compat(me, peer):
  peer.api < me.min_peer_api   -> PeerTooOld { need: me.min_peer_api, have: peer.api }
  me.api   < peer.min_peer_api -> SelfTooOld { need: peer.min_peer_api, have: me.api }
  missing = me.wants \ peer.caps ; non-empty -> Degraded { missing }
  otherwise Ok
compat_with(me, None) -> PeerUnknown        // the peer predates the handshake
```
Consumers: the GUI (banner, §9), `mlc` (a one-line warning on stderr), sub-zero (§10.2).

### 3.4 Handshake

`Request::Hello` gains `build: Option<BuildInfo>` (the client's), `Response::Hello` gains
`build: Option<BuildInfo>` (the daemon's, with `caps` and `store_schema` filled). Both are `#[serde(default)]`;
`daemon_version` stays for old clients. A client that finds `caps` in the daemon's `BuildInfo` MUST use them for
feature gating instead of probing (`ManageAction` availability = `manage.v1` / `channel-icons` provided); only a
daemon that sent no `BuildInfo` is probed the old way (the existing probe and refusal learning stay for that case).

### 3.5 Reading a binary's identity without running it

Every binary embeds its identity with `mlc_protocol::embed_build_info!("<component>")`, a `#[used] static` byte
blob: `MLC-BUILDINFO-V1\n<json>\nMLC-BUILDINFO-END` (json = product, component, version, commit, channel, api,
min_peer_api; no caps). `mlc_protocol::build::read_embedded(path) -> Option<BuildInfo>` scans a file for the
marker. Used by: sub-zero (to judge an agent-staged UI build **without executing it**), the updater (cross-check of
a downloaded binary against its manifest entry), `mlc update verify`. Every binary also answers `--build-info`
(pretty JSON, no daemon needed) and `--version`.

## 4. Releases

A **release** is one coherent set: `mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero` (all `kind: binary`) plus
optional assets (`kind: asset`, e.g. default widgets) and optional `kind: source` archives (§10.4). The id is
`<version>+<commit12>` (`0.3.0+a1b2c3d4e5f6`; `dev` builds: `0.1.0+<commit12>`).

### 4.1 On disk (`$MLC_HOME/releases/`)

```text
releases/
  .lock                          flock; held by stage/activate/rollback/prune
  current  -> 0.3.0+a1b2c3d4e5f6 relative symlink, switched atomically (tmp symlink + rename(2))
  previous -> 0.2.1+0f0f0f0f0f0f
  0.3.0+a1b2c3d4e5f6/
    release.json  release.json.sig      the verified bytes, kept for audit and re-verification
    meta.json                           {id,status,installed_ms,activated_ms,source:{signed:[keyid..]}|{local:true}}
    bin/{mlcd,mlc,malachite,malachite-ui,subzero}
    assets/…                            artifact `path`s are installed verbatim under the release dir
  .staging-<id>-<pid>/                  in-progress download; pruned when older than 10 min and not locked
```
Files are made read-only (0o555 binaries, 0o444 others; dirs 0o555) **after** verification. Removal chmods first.
`ReleaseStatus`: `Staged → Active → Good` (after probation) or `Bad`/`RolledBack`.

### 4.2 Installed mode and dev mode

* **Installed mode**: `releases/current` exists. sub-zero exports `MLC_BIN_DIR=$MLC_HOME/releases/current/bin`
  (resolved at **every** daemon start, so a switched `current` is picked up by the next restart) and the shipped UI
  is `releases/current/bin/malachite-ui`.
* **Dev mode** (today's workflow: binaries in `target/release`): no `releases/current`; behaviour is unchanged
  (`MLC_BIN_DIR` = directory of `subzero`). Remote updates are **not** applied to a dev-mode setup unless the user
  runs `mlc update install-local <bin-dir>` (imports a local build as an *unsigned local release*, `meta.source =
  {local:true}`, shown as such everywhere) or `mlc update apply` after a first remote install.
* A local import is only ever created from a path on this machine, never from the network. Unsigned releases can
  never be produced by the updater.

## 5. The feed, the manifest and the signatures

### 5.1 Feed layout

```text
<base>/<channel>/<platform>/release.json        the manifest (the freshness anchor; fixed URL)
<base>/<channel>/<platform>/release.json.sig    signature file (JSON, §5.3)
<base>/<channel>/<platform>/files/<version>/<artifact.path>   immutable artifact bytes
<base>/keys.json  <base>/keys.json.sig          optional key rotation statement (§5.5)
```
`platform` = `macos-aarch64` | `macos-x86_64`. `channel` = `stable` | `beta` (`dev` has no feed). An artifact may
carry an absolute `https` `url`; otherwise the path above is used.

### 5.2 `release.json`

UTF-8 JSON object, unknown fields ignored. The **signature covers the exact bytes**; the verifier checks the
bytes first and parses the same bytes afterwards (no canonicalisation).

```json
{
  "format": 1, "product": "malachite", "channel": "stable", "platform": "macos-aarch64",
  "version": "0.3.0", "commit": "a1b2c3d4e5f6",
  "published_ms": 1766000000000, "expires_ms": 1768592000000,
  "api": 1, "min_peer_api": 1, "store_schema": 4, "min_updater": "0.1.0",
  "notes": "markdown changelog",
  "artifacts": [
    {"name":"mlcd","kind":"binary","path":"bin/mlcd","size":35254152,"sha256":"<64 lowercase hex>","mode":493},
    {"name":"mlc","kind":"binary","path":"bin/mlc", "size":0,"sha256":"…","mode":493},
    {"name":"malachite","kind":"binary","path":"bin/malachite", "size":0,"sha256":"…","mode":493},
    {"name":"malachite-ui","kind":"binary","path":"bin/malachite-ui","size":0,"sha256":"…","mode":493},
    {"name":"subzero","kind":"binary","path":"bin/subzero","size":0,"sha256":"…","mode":493},
    {"name":"defaults/widgets/hello.kdl","kind":"asset","path":"assets/defaults/widgets/hello.kdl","size":0,"sha256":"…","mode":420}
  ]
}
```
Manifest validation (all MUST be enforced by `Manifest::parse`/`verify_manifest`): `format == 1`;
`product == "malachite"`; `version` is semver; `commit` is 7–40 lowercase hex; `artifacts` is non-empty and ≤ 4096
entries; **names unique**; every `path` is relative, normalised, ≤ 200 bytes, only `[A-Za-z0-9._+/-]`, no empty,
`.` or `..` component, no leading `/`, and unique after case-folding (APFS is case-insensitive); `sha256` is 64
lowercase hex; `size` ≤ 2 GiB and total ≤ 4 GiB; `mode ∈ {0o644, 0o755}`; the five binaries are all present with
`kind: binary` and `path == "bin/<name>"`; `url`, if present, is an absolute `https` URL.

### 5.3 `release.json.sig`

```json
{"format":1,"signatures":[{"keyid":"<16 hex>","alg":"ed25519","sig":"<base64 std padded, 64 bytes>"}]}
```
`keyid` = first 16 hex chars of SHA-256 of the raw 32-byte public key. A signature file may carry several entries
(rotation overlap); verification needs **`threshold`** (default 1) distinct trusted keys with valid signatures.
Unknown `alg`, unknown `keyid`, duplicate `keyid`, wrong length → that entry is ignored (not an error); too few
valid entries → `BadSignature`.

### 5.4 Trusted keys

`release/trusted-keys.json` (in the repo, embedded in every binary with `include_str!`):
`{"format":1,"serial":N,"threshold":1,"keys":[{"keyid":"…","alg":"ed25519","public":"<base64 32 bytes>","not_before_ms":0,"not_after_ms":null,"comment":"…"}]}`.
An **empty key list is valid and means "no remote update can be verified"**: the updater refuses with
`NoTrustedKeys`. A key is usable at time `t` iff `not_before_ms <= t` and (`not_after_ms` is null or
`t < not_after_ms`). The repository ships the file with an empty list until the maintainer runs
`mlc-release keygen` and commits the public half (§13). **The private key is never in the repository.**

### 5.5 Rotation

`keys.json` = `{"format":1,"serial":M,"issued_ms":…,"threshold":1,"keys":[…complete new set…]}` plus `keys.json.sig`
(same signature file format). It is accepted iff (a) its signature verifies against the **currently effective**
set, (b) `M >` the effective serial, (c) `issued_ms` is not in the future beyond skew. The accepted set is stored
as `$MLC_HOME/updates/trusted-keys.json`. **Effective set** = whichever of {embedded, stored} has the higher
`serial` (embedded wins ties). Revocation = rotating to a set without the key; the statement that removes a key is signed by the old set
(which still contains it), so a revoked key cannot be used to forge its own replacement after the fact.

### 5.6 Verification algorithm (normative, in this order)

`verify_manifest(trusted, manifest_bytes, sig_bytes, ctx) -> Result<Manifest, VerifyError>`:
1. `manifest_bytes.len() <= 1 MiB`, `sig_bytes.len() <= 16 KiB` → else `TooLarge`.
2. Trusted set non-empty → else `NoTrustedKeys`.
3. Verify the signature file over `manifest_bytes` (§5.3) → else `BadSignature`.
4. Parse and validate the manifest (§5.2) → `BadManifest(reason)`.
5. `platform == ctx.platform`, `channel == ctx.channel`, `product` → `WrongTarget`.
6. `ctx.updater_version >= min_updater` → `UpdaterTooOld { need }` (the updater must itself be updated first).
7. Freshness: `published_ms <= ctx.now + skew` (`FromTheFuture`), `ctx.now < expires_ms` (`Expired`). Skew = 10 min.
8. Anti-rollback: `version >= highest_seen[channel]` (`Rollback { seen, offered }`) and, unless
   `ctx.allow_downgrade`, `version > installed` for "available" decisions (`NotNewer`). Equal to `highest_seen`
   is accepted (re-publication) but is only "available" if `> installed`.
9. Only after 1–8 succeed may the caller `record_seen(channel, version)` in `updates/state.json` (atomic write).

Artifact verification (`verify_artifact_file(path, &Artifact)`): open without following symlinks, regular file
only, `len == size`, streaming SHA-256 equals `sha256` (constant-time compare), then (binaries) `read_embedded`
`version`/`component` MUST match the manifest (`ArtifactMismatch`). All counted bytes are capped by `size`; a server
that sends more is cut off and the download fails.

### 5.7 Crypto choices

Ed25519 (`ring::signature`) and SHA-256 (`ring::digest`); no new dependency, both already in the lockfile through
rustls. **GPG**: not a trust anchor inside the app (it would need an OpenPGP implementation or a user keyring).
The release tool also publishes `release.json.asc` and `SHA256SUMS(.asc)` signed with the maintainer's GPG key so
that humans and packagers can verify out of band, and `mlc update verify --gpg <fingerprint-file>` shells out to
`gpg` as a *second* check when present. The in-app decision never depends on it.

## 6. The updater (library `mlc-release`, features `fetch`)

`Updater::check()` → fetch manifest + sig (`Feed`), verify (§5.6), compare with the installed `BuildInfo` →
`UpToDate | Available{..}`. `Updater::stage(&checked)` → download every artifact whose `(path, sha256)` is not
already identical in an installed release (**hard-link or copy from the current release instead of downloading**),
into `.staging-…/`, verify each (§5.6), write `release.json(.sig)`, then `Staging::commit` (re-verifies all files,
sets permissions, strips `com.apple.quarantine`, renames into `releases/<id>`). It never switches `current`.

Network rules (`HttpFeed`): `https` only; `http` allowed solely for `127.0.0.1`/`localhost` when
`MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1` (tests); ≤ 3 redirects, each `https`; connect timeout 10 s, request timeout
10 min, no cookies, no proxies from env beyond reqwest defaults, response bodies streamed (never buffered whole),
`Content-Length` and bytes read both bounded by the manifest `size`; GET only; headers: `User-Agent` only.

## 7. Activation and rollback (sub-zero)

`SzRequest::ActivateRelease { id, drain_ms }`, orchestrated by sub-zero (it can stop and start processes; mlcd and
the CLI cannot safely replace their own binary).

1. **Preconditions** (else refuse with a reason; nothing changed): release exists and is `Staged|Good`;
   `reverify` (every file's size+SHA-256 against its own `release.json`); `store_schema >=` the running mlcd's
   `store_schema` (a release may never lower the database schema); no other activation holds `releases/.lock`.
2. **Quiesce** mlcd (blocking wire request, §7.3). If mlcd is unreachable, continue (it is down or too old).
3. **Switch** `current` (`previous` ← old current). `meta.status = Active`, `activated_ms`.
4. **Restart mlcd** through the daemon supervisor (`restart` logic that exists); `MLC_BIN_DIR` is re-resolved.
5. **Health check** (default 45 s): mlcd's socket answers `Hello` and its `build.version`/`commit` equal the
   release's, and it stays up for 10 s. Failure → step 8.
6. **UI**: apply the UI policy (§10.2) and restart the UI onto the right binary.
7. **Probation**: after 120 s with mlcd and the UI alive, `status = Good`; emit `SzEvent::ReleaseActivated`.
   A crash of mlcd or the UI inside probation that the existing crash logic cannot cure (two crashes) → step 8.
8. **Rollback**: switch `current` back to the old release, mark the failed one `Bad`/`RolledBack`, restore the
   database backup **iff** mlcd migrated during this activation (§7.5), restart mlcd and UI, emit
   `SzEvent::ReleaseRolledBack { from, to, reason }`.

### 7.3 Quiesce

`Request::Quiesce { deadline_ms }` → mlcd stops accepting new human sends/agent turns/scheduled deliveries
(refused with `ErrorCode::Unavailable`, "mlcd is restarting for an update"), waits until no agent turn is
running or `deadline_ms` passes, answers `Response::Quiesced { busy_agents, waited_ms }`. It stays quiesced until
the process exits or `Request::Resume`. In-flight turns that outlive the deadline are cut by the restart and end as
`Failed` like any other restart. `drain_ms` default: the setting `updates.drain_minutes` (10).

### 7.5 Database safety

`Store::open` takes a consistent snapshot (`VACUUM INTO`) to `$MLC_HOME/backups/malachite-v<old>-<unixms>.db`
**before applying any migration**, keeps the newest 3, and writes `$MLC_HOME/backups/last-migration.json`
`{from, to, backup, ms}`. Rollback (§7.8) restores the snapshot when `last-migration.json.ms >=` the activation
start and `to > from`; the migrated file is kept aside as `malachite.db.migrated-<ms>`. A fresh database (no
migration) takes no backup.

### 7.9 Out of scope: replacing `subzero`

The LaunchAgent points at one `subzero` path. This iteration updates mlcd, `mlc`, `malachite`, `malachite-ui`.
If the release's `subzero` differs from the running one, status shows "restart sub-zero to finish updating" and
`mlc subzero install` re-points the LaunchAgent at `releases/current/bin/subzero` (a user action; agents cannot
run `launchctl`).

## 8. The daemon's update service (`mlc-daemon::updates`)

Settings (`SetSetting`/`GetSetting`): `updates.url` (feed base; **unset = remote updates off**, no default is
compiled in), `updates.channel` (`stable`), `updates.check` (`daily` default | `startup` | `never`),
`updates.apply` (`ask` default | `when-idle`), `updates.drain_minutes` (10).

Behaviour: when enabled (`url` set, installed mode, trusted keys present) mlcd checks at start and then about
every 6 h (±10 % jitter), **stages** an available release automatically (download + verify; cheap and safe), emits
`Event::UpdateChanged`, and waits. `apply = ask`: a human `UpdateApply`. `apply = when-idle`: apply once no agent
is busy (re-checked every minute; never during a human's message stream). `UpdateApply { when: Now|WhenIdle }`
forwards `SzRequest::ActivateRelease` and returns at once with `phase: Applying`; the rest happens in sub-zero and
the *new* mlcd reports the outcome (`UpdateStatus.last_outcome`). One state machine, persisted in
`updates/state.json`.

Requests/events (`mlc_protocol::update`): `UpdateStatus`, `UpdateCheck`, `UpdateDownload`, `UpdateApply {when}`,
`UpdateRollback`, `UpdateCancel` → `Response::Update(UpdateStatus)`; `Event::UpdateChanged(UpdateStatus)`.
An mlcd without a configured feed answers `UpdateStatus` fine (`feed_configured: false`) and `UpdateCheck` with
`ErrorCode::Unavailable("no update feed is configured: set updates.url")`.

## 9. Surfaces

* **GUI**: a compatibility banner (not a toast) whenever `compat != Ok` with the action that fixes it ("mlcd is
  older than this app. Restart it" → `SzRequest::RestartDaemon`; "A newer app is needed" → relaunch the UI);
  status-bar chip "Update ready"; Settings → *Updates & About* (versions of UI/mlcd/sub-zero, channel, last check,
  notes, [Check] [Apply] [Rollback], the active release's signature state: *signed by key abcd… / local dev
  build*); feature gating from `caps` (§3.4). Works on the mock.
* **CLI**: `mlc version [--json]`, `mlc update status|check|download|apply [--when-idle]|rollback|install-local
  <dir>|verify <release-dir>|keys`, `mlc daemon --restart`. The CLI performs check/download/stage itself (it must
  work when mlcd is too old to know the update requests) and asks sub-zero to activate.
* **sub-zero**: `DaemonInfo.stale` (the running mlcd's binary file is newer than the process start, or differs from
  `releases/current`), shown in `mlc status` / `mlc sz daemons` and in the GUI banner.

## 10. Custom UI versus default UI

### 10.1 Two kinds of UI

* **Default UI**: `releases/current/bin/malachite-ui` (imported into `ui/builds/` as a *shipped* build).
* **Custom UI**: a build an agent staged (`StageUiBuild`). Today it is pinned forever (§1.3).
* **KDL widgets** are interpreted, need no build and are not subject to build compatibility; they merge as
  *managed defaults* (§11).

### 10.2 Policy (sub-zero `ui.rs`, evaluated at launch, at activation and at stage time)

`UiBuild` records `origin: shipped|staged`, `built_against: Option<BuildInfo>` (from `read_embedded`, never by
executing the binary) and `release: Option<String>` (shipped imports). With `R` = the active release's
`(api, min_peer_api, version)`:
1. `current` is a shipped import → follow the release (import the new binary when it changes; as today but sourced
   from `releases/current/bin`).
2. `current` is staged and **compatible** (`built.api >= R.min_peer_api && R.api >= built.min_peer_api`) → keep it.
   If `built.version < R.version` the build is `behind`; `UiBuild.behind_release = Some(R.version)` and the GUI
   offers "Merge the new default UI" (§10.4). Nothing is replaced.
3. `current` is staged and **incompatible** or unreadable → **fall back**: import the release's shipped UI as
   `current`, keep the custom build as `previous` with status `Stale`, emit `SzEvent::UiFellBack{from,to,reason}`.
   The custom build is never deleted for this.
4. A custom build with no embedded identity is treated as incompatible after a release change, compatible
   otherwise (we know nothing), and is flagged `unverified`.

### 10.3 Overlap

There is exactly one UI binary running. The default and the custom UI never run side by side, so they cannot
overlap; "which one" is decided by §10.2 and shown (`Updates & About`: *Default UI 0.3* / *Custom UI based on 0.2,
behind*).

### 10.4 Merging a new default into a customised Rust UI (design; later phase)

The release may carry `kind: source` (`ui-source.tar.zst`). The daemon imports it on a VCS branch `upstream` of the
*Malachite source category* (a category whose root contains `crates/mlc-ui-app`), then `merge(upstream → main)`
with the VCS's per-file rules; files that cannot merge wait for decisions (agent proposals, human final);
afterwards an agent builds, runs the UI tests and calls `stage_ui_build` as today (human clicks Apply). Until that
finishes nothing changes for the user. This phase needs source archives and a hardened extractor and is **not**
built now; the hooks (`built_against`, `behind_release`, `kind: source`) are.

## 11. Managed defaults

Files Malachite ships and the user may edit.

### 11.1 Plain files (`mlc_release::managed`)

`Managed::sync_file(rel_name, target_path, new_default_bytes)`; the last shipped version of each file is kept at
`$MLC_HOME/defaults-base/<rel_name>`:
* `target` missing → write it, record base (`Installed`).
* `target == new_default` → record base (`Unchanged`).
* `target == base` (user never edited) → replace, record base (`Updated`).
* otherwise 3-way merge with `diffy` (base = recorded, ours = target, theirs = new default): clean → write merged,
  record base (`Merged`); conflict → **leave the user's file untouched**, write `<target>.new`, record nothing
  (`Conflict { new_path }`). No base recorded yet (a file written by an older Malachite) → treat `base = new
  default's previous release` unknown: if `target != new default` write `<target>.new` (`Conflict`), never overwrite.
All writes atomic (tmp + rename), mode preserved. Wired to: `routing.toml`, `agents/chordinator.md` (daemon).
`daemons/mlcd.bash` and `subzero/rules.toml` are follow-ups (sub-zero owns them).

### 11.2 The system category (KDL widgets and friends)

Release assets under `assets/defaults/**` are the *upstream* of the system category's VCS (`mlc-daemon::defaults`):
1. branch `upstream` holds the shipped defaults; each release imports a changeset there (`import_dir` into a temp
   copy of `releases/current/assets/defaults`).
2. `main` not diverged from the previous `upstream` head → fast-forward `main` to the new head (materialise).
3. otherwise `merge(upstream → main)`: per-file rules; non-conflicting files land, conflicting files make a waiting
   merge (existing decision machinery); `main` does not move until the merge is finished; the running widgets keep
   running unchanged. A notice is posted to `Malachite/#ui`: "Default widgets updated to 0.3: 2 merged, 1 needs a
   decision".
4. The setting `defaults.synced_release` records the release last synced; the sync runs at mlcd start and after an
   activation, and is idempotent.

## 12. macOS without notarization

* Notarization is **not available** and nothing here may depend on it. Authenticity is **our** signature (§5).
* Files fetched by the updater (not via a browser / LaunchServices) carry no `com.apple.quarantine`, so Gatekeeper
  does not assess them. After verification the updater removes the attribute if present (`removexattr`), never
  before. It never removes quarantine from anything unverified.
* arm64 requires at least an ad-hoc code signature to run; release binaries are signed **before** they are hashed
  (`script/release.sh` signs with the stable release identity, as `script/sign-dev.sh` does for dev), and the
  updater never re-signs (that would change the digest). A stable identity keeps TCC/Keychain approvals across
  updates. `codesign --verify` is run after staging as a *diagnostic* (a failure is a warning in `mlc update
  verify`, not authenticity).
* First install by a browser download is quarantined; the maintainer documents `xattr -dr com.apple.quarantine`
  or a `curl`-based installer, and publishes the key fingerprint out of band (README, release notes) so a human
  can compare it with `mlc update keys`.

## 13. Maintainer workflow (`mlc-release`, features `sign`)

* `mlc-release keygen --out <secret-file> [--comment …]` → writes the secret (0600, never in the repo), prints the
  public key + keyid, and appends the public key to `release/trusted-keys.json` (bumping `serial`).
* `mlc-release manifest --bin-dir target/release --assets-dir … --version … --channel … --expires-days 45 -o dir/`
  builds `release.json` from files (sizes, SHA-256, modes), embedding api/min_peer_api/store_schema read from the
  binaries (`read_embedded`) and refusing inconsistent binaries.
* `mlc-release sign --key <secret-file> dir/release.json` → `release.json.sig`. `mlc-release verify dir/` runs the
  same verification the updater does against `release/trusted-keys.json`.
* `mlc-release rotate --old-key … --new-public …` → `keys.json(.sig)`.
* `script/release.sh` = build, sign binaries (codesign), manifest, sign, GPG `.asc` + `SHA256SUMS(.asc)` if a GPG
  key is configured, assemble the feed tree. `docs/RELEASING.md` documents key custody (offline, backed up, a
  second key held for rotation), the re-sign cadence implied by `expires_ms`, and publishing.

## 14. Work packages (the swarm)

Rules for every agent (also in each prompt):
1. Edit **only** the files your package owns. `mlc-protocol`, `Cargo.toml`/`Cargo.lock`, `docs/specs/updates.md`
   and the Phase-0 stubs' *signatures* are frozen. Need a contract change? Do not make it: put the exact diff in
   `contract_requests` of your report.
2. No state-changing git commands. Read-only git is fine.
3. Shared `target/`: `cargo check|test|clippy -p <crate>` only; never `--workspace`, never `cargo clean`. If cargo
   waits on a lock, wait. Tests use a temp `MLC_HOME`; never touch `~/Library/Application Support/malachite`, the real
   `mlcd.sock`/`subzero.sock`, or signal real mlcd/subzero/UI processes.
4. A crate you depend on may fail to compile while its owner is mid-edit: wait 60–90 s and retry (≤ 5×), don't fix it.
5. Untrusted input never panics. No `unwrap`/`expect`/indexing on data from a manifest, feed, file or socket.
6. Tests are part of the package: positive, negative and edge cases; run them; keep clippy clean for your crate.

| WP | Owner files | Depends on |
|----|-------------|------------|
| A `rel-core` | `mlc-release/src/{error,manifest,keys,verify,state}.rs`, `tests/core_*.rs` | contracts |
| B `rel-layout` | `mlc-release/src/{layout,managed}.rs`, `tests/layout_*.rs`, `tests/managed_*.rs` | contracts |
| C `store-backup` | `mlc-store/src/backup.rs` (+ the open/migrate hook in `lib.rs`/`schema.rs`), tests | contracts |
| D `buildinfo` | `mlc-daemon/src/{quiesce,hello}.rs` + bin `--build-info`/`--version`/`embed_build_info!` in `mlc-daemon/src/bin`, `mlc-ui-app/src/bin`, `mlc-subzero/src/bin` | contracts |
| E `sz-ui` | `mlc-subzero/src/ui.rs`, `tests/ui_policy.rs` | contracts |
| F `defaults` | `mlc-daemon/src/defaults.rs`, `chordinator.rs` (managed hook only), `tests/defaults.rs` | contracts, B (managed) |
| G `ui-state` | `mlc-ui-state/src/{updates,compat}.rs`, store/state/mock hooks listed in the package, tests | contracts |
| H `rel-feed` | `mlc-release/src/{feed,http,updater}.rs`, `tests/updater_*.rs` | A, B |
| I `rel-tool` | `mlc-release/src/sign.rs`, `src/bin/mlc-release.rs`, `release/`, `script/release.sh`, `docs/RELEASING.md` | A |
| J `sz-activate` | `mlc-subzero/src/{releases,daemons,server,supervisor}.rs`, `tests/activate_*.rs` | B, E-stubs |
| K `daemon-updates` | `mlc-daemon/src/updates.rs`, `tests/updates.rs` | H |
| L `cli` | `mlc-cli/src/{update,version}.rs` + the `cli.rs`/`commands.rs` hooks, tests | H |
| M `ui-app` | `mlc-ui-app/src/app/{updates,compat_banner}.rs` + Settings page hook, tests | G |

Acceptance (every package): its tests pass; `cargo clippy -p <crate> --all-targets` clean; dependents still
`cargo check`; the report lists what is real vs stubbed.

## 15. Decisions that are the owner's (defaults chosen, all overridable)

1. **Where releases live** (`updates.url`): no default compiled in; remote updates stay off until set.
2. **Key custody**: the maintainer generates and holds the Ed25519 key; this repository never sees it.
3. **Apply policy default**: `ask`. Auto-apply when idle is opt-in (`updates.apply = when-idle`).
4. **GPG**: companion signatures only (§5.7); say so if it should become a hard second check.
