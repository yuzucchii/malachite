# Updates, signed releases and UI ⇄ daemon sync

Status: **implemented on branch `feat/updates`**, apart from the parts listed in "Not built" below. The text
describes what the code does; where the first design differed, the section says so under **Deviation** (collected in
DECISIONS 185–198). Where it says MUST, a test exists. One test is red on purpose (DECISIONS 184, §5.5).

**Not built:**
* §10.4, merging a new default into a customised *Rust* UI (`kind: source` archives, the source-category import).
  Only the hooks exist: `UiBuild::built_against`, `UiBuild::behind_release`, `ArtifactKind::Source` in the manifest.
  Nothing reads or extracts a source artifact.
* Updating `subzero` itself (§7.9): a release carries a `subzero` and sub-zero reports `subzero_differs`, but
  nothing replaces the running supervisor; the user re-points the LaunchAgent with `mlc subzero install`.
* GPG verification inside the app. `mlcd` and the GUI never look at a GPG signature. Only `mlc update verify --gpg`
  does, as a second check that can add a refusal but never replace the Ed25519 one.
* Managed defaults for `daemons/mlcd.bash` and `subzero/rules.toml` (§11.1): sub-zero owns them and does not sync them.
* Showing a stale daemon in `mlc status` or `mlc sz daemons` (§9): the flag travels (`DaemonInfo::stale`,
  `SzEvent::DaemonStale`) and the GUI shows it; the CLI does not print it.
* Windows, Linux, delta updates, hardware keys, a compiled-in feed URL (all out of scope, §0).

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
itself in place (§7.9), automatic rebuilding of a custom *Rust* UI after a merge (§10.4 is design only and was not
built), hardware keys.

## 1. What was wrong (observed before this work)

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
    pub commit: String,         // the MLC_GIT_COMMIT environment variable at build time, "dev" without it
    pub channel: String,        // "dev" unless MLC_CHANNEL is set when building
    pub api: u32,               // compatibility epoch of the wire contract and behaviour
    pub min_peer_api: u32,      // oldest peer `api` this build still works with
    pub store_schema: u32,      // mlcd only: its mlc-store SCHEMA_VERSION; 0 elsewhere
    pub caps: Vec<String>,      // capabilities this component PROVIDES (mlcd: the daemon features)
    pub wants: Vec<String>,     // capabilities this component would like the peer to provide (the GUI's list)
}
```
**Deviation:** there is no build script. The commit is whatever `MLC_GIT_COMMIT` held when the crate was compiled
(`option_env!`), and `script/release.sh` is what sets it (`git rev-parse --short=12 HEAD`, with `MLC_CHANNEL`).
A plain `cargo build` says `dev` for both; a build script that ran `git` would rebuild every crate that depends on
`mlc-protocol` after each commit. A dev build's release id is therefore `<version>+dev`.
`API_LEVEL` and `MIN_PEER_API` are constants in `mlc-protocol`. **Bump `API_LEVEL` only for a breaking change**
(a removed/renamed op, field or meaning). Additive changes never bump it; they add a capability string.
`MIN_PEER_API` is raised only when this build can no longer work with an older peer. Today both are `1`.

### 3.2 Capabilities (`mlc_protocol::build::caps`)

String constants, listed in `caps::DAEMON` (what mlcd provides) and `caps::UI_WANTS` (what the GUI uses):
`manage.v1` (RenameThread … Outline, the ten GUI-port requests), `channel-icons` (`SetChannelIcon`),
`updates.v1` (the update requests, §8), `quiesce` (`Quiesce`/`Resume`, §7.3), `build-info` (Hello carries
`BuildInfo`). `build::current(component)` fills `caps` for `mlcd` and `wants` for the GUI (`malachite`,
`malachite-ui`: `manage.v1`, `channel-icons`, `updates.v1`) and the CLI (`mlc`: `manage.v1`, `channel-icons`). A new additive feature adds a constant and appends it to `DAEMON`; a GUI feature that needs it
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
Consumers: the GUI (banner, §9) and `mlc` (a one-line warning on stderr, never an error). sub-zero does not call
`compat`: its UI policy (§10.2) compares the `api` numbers of a UI build's embedded identity with the release's.

### 3.4 Handshake

`Request::Hello` gains `build: Option<BuildInfo>` (the client's), `Response::Hello` gains
`build: Option<BuildInfo>` (the daemon's, with `caps` and `store_schema` filled). Both are `#[serde(default)]`;
`daemon_version` stays for old clients. A client that finds `caps` in the daemon's `BuildInfo` MUST use them for
feature gating instead of probing (`ManageAction` availability = `manage.v1` / `channel-icons` provided); only a
daemon that sent no `BuildInfo` is probed the old way (the existing probe and refusal learning stay for that case).

### 3.5 Reading a binary's identity without running it

Every binary embeds its identity with `mlc_protocol::embed_build_info!("<component>")`, a `#[used] static` byte
blob: `MLC-BUILDINFO-V1\n<json>\nMLC-BUILDINFO-END` (json = product, component, version, commit, channel, api,
min_peer_api; no caps). The blob lives in its own section (`__DATA,__mlc_build`, no-dead-strip on Mach-O) so a
release build's linker keeps it. `mlc_protocol::build::read_embedded(path) -> Option<BuildInfo>` scans a file for the
marker, in 1 MiB chunks, trying every occurrence (a stray copy cannot hide the real one). Used by: sub-zero (to judge an agent-staged UI build **without executing it**), the updater (cross-check of
a downloaded binary against its manifest entry), `mlc update verify`, `mlc-release manifest`. Every binary also
answers `--build-info` (pretty JSON, the full `BuildInfo` including `caps`/`wants`, no daemon needed) and
`--version` / `-V` (`<component> <version> (<commit>)`). The flags are answered before anything else starts. `mlc`
only honours them as leading options, so `mlc send room -- --version` still sends text.

## 4. Releases

A **release** is one coherent set: `mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero` (all `kind: binary`) plus
optional assets (`kind: asset`, e.g. default widgets). The manifest also accepts `kind: source`, but nothing uses it
(§10.4 is not built). The id is `<version>+<commit12>` (`0.3.0+a1b2c3d4e5f6`). **Deviation:** a local import (§4.2) is
`<version>+dev<12 hex of a digest over all five binaries>` (`0.1.0+dev3f9c0a1b2c4d`): its `commit` field is the
embedded commit if that is real hex, else the digest's 12 digits, so the health check that compares `commit` with the
running daemon works for it too.

### 4.1 On disk (`$MLC_HOME/releases/`)

```text
releases/
  .lock                          flock; held by stage/activate/rollback/prune
  current  -> 0.3.0+a1b2c3d4e5f6 relative symlink, switched atomically (tmp symlink + rename(2))
  previous -> 0.2.1+0f0f0f0f0f0f
  0.3.0+a1b2c3d4e5f6/
    release.json  release.json.sig      the verified bytes, kept for audit and re-verification
    meta.json                           {id,status,installed_ms,activated_ms,
                                         source:{signed:{keyids:[..]}}|{local:{dir}},
                                         manifest_sha256,signature_sha256}   (the two hashes: signed releases only)
    bin/{mlcd,mlc,malachite,malachite-ui,subzero}
    assets/…                            artifact `path`s are installed verbatim under the release dir
  .staging-<id>-<pid>/                  in-progress download; pruned when older than 10 min and not locked
  last-activation.json                  written by sub-zero before it restarts mlcd; read once by the new mlcd (§8)
  activation.json                       {id,from,since_ms}: an activation in flight, so a restarted sub-zero adopts it (§7)
```
Files are made read-only (0o555 binaries, 0o444 others; dirs 0o555) **after** verification. Removal chmods first.
`ReleaseStatus`: `Staged → Active → Good` (after probation) or `Bad`. **Deviation:** there is no `RolledBack`
status; a release that failed its health check or probation is `Bad` (and is never activated again), and every
rollback is reported by `SzEvent::ReleaseRolledBack`.
`prune` keeps `current`, `previous` and the 3 newest other releases (`KEEP_RELEASES`), and removes interrupted-switch
links (`.current.tmp-*`), stale `.staging-*` and `.removing-*` leftovers. `meta.json` records the SHA-256 of the
`release.json` and `release.json.sig` that were verified at install; `reverify` compares them, so a manifest
rewritten after install loses the "signed" label (DECISIONS 183).
Next to `releases/`, under `$MLC_HOME`: `updates/` (`state.json`, the stored rotated key set `trusted-keys.json`,
the apply marker `applying.json`, lock files), `backups/` (§7.5) and `defaults-base/` (§11.1).

### 4.2 Installed mode and dev mode

* **Installed mode**: `releases/current` is a link to a release directory that has a `bin/`. sub-zero exports `MLC_BIN_DIR=$MLC_HOME/releases/current/bin`
  (resolved at **every** daemon start, so a switched `current` is picked up by the next restart) and the shipped UI
  is `releases/current/bin/malachite-ui`.
* **Dev mode** (today's workflow: binaries in `target/release`): no `releases/current`; behaviour is unchanged
  (`MLC_BIN_DIR` = directory of `subzero`). Remote updates are **not** applied to a dev-mode setup unless the user
  runs `mlc update install-local <bin-dir>` (imports a local build as an *unsigned local release*, `meta.source =
  {local:{dir}}`, shown as such everywhere) and then `mlc update apply`. A dev-mode sub-zero never switches to
  installed mode by itself; it does so once a release is activated. If the first activation is rolled back, the UI
  supervisor drops the release import it made and goes back to the mtime logic of dev mode.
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
carry an absolute `https` `url`; otherwise the path above is used. **Addition:** the same tree can be read from a
directory (`FileFeed`: `updates.url = file:///abs/dir`, or `MLC_UPDATE_FEED_DIR` for `mlc update`), for mirrors, a USB
stick and the tests. Nothing is verified less because of it. A signed `url` may not be an IP address (any spelling)
or an internal name (`localhost`, `*.local`, `*.internal`) (DECISIONS 183).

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
`kind: binary` and `path == "bin/<name>"`; `url`, if present, is an absolute `https` URL without credentials. Added
by the implementation: no path is also a directory of another path (`bin/x` and `bin/x/y`), no path may land on the
release's own files (`release.json`, `release.json.sig`, `meta.json`), and untrusted text echoed in an error is
truncated and escaped. `Manifest::parse` never panics on input.

### 5.3 `release.json.sig`

```json
{"format":1,"signatures":[{"keyid":"<16 hex>","alg":"ed25519","sig":"<base64 std padded, 64 bytes>"}]}
```
`keyid` = first 16 hex chars of SHA-256 of the raw 32-byte public key. A signature file may carry several entries
(rotation overlap); verification needs **`threshold`** (default 1) distinct trusted keys with valid signatures.
Unknown `alg`, unknown `keyid`, duplicate `keyid`, wrong length → that entry is ignored (not an error); too few
valid entries → `BadSignature`. A key is usable only if its `public` is canonical padded base64 of 32 bytes, its
`keyid` really is the hash of those bytes, it is not a small-order or non-canonical Ed25519 point, and it is inside
its validity window.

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
The stored set is looked up on every check; a rotation file that is missing or older than the serial this
installation already accepted (`state.keys_serial`) is `BadKeys`, never a silent fall back to the embedded set.

**Open problem (DECISIONS 184).** With `threshold` 1, any key of the set may sign a rotation. A stolen day-to-day key
can therefore sign a statement with a very high `serial` that replaces the set everywhere it is seen, and nothing the
standby key signs afterwards can win. `docs/RELEASING.md` section 8.7 describes the manual repair. The fix is a
product choice (rotation roles, a higher threshold for rotations, or a delay) and has not been made;
`crates/mlc-release/tests/review_1.rs` stays red until it is.

### 5.6 Verification algorithm (normative, in this order)

`verify_manifest(trusted, manifest_bytes, sig_bytes, ctx) -> Result<Manifest, VerifyError>`:
1. `manifest_bytes.len() <= 1 MiB`, `sig_bytes.len() <= 16 KiB` → else `TooLarge`.
2. Trusted set non-empty → else `NoTrustedKeys`.
3. Verify the signature file over `manifest_bytes` (§5.3) → else `BadSignature`.
4. Parse and validate the manifest (§5.2) → `BadManifest(reason)`.
5. `platform == ctx.platform`, `channel == ctx.channel`, `product` → `WrongTarget`.
6. `ctx.updater_version >= min_updater` → `UpdaterTooOld { need }` (the updater must itself be updated first).
7. Freshness: `published_ms <= ctx.now + skew` (`FromTheFuture`), `ctx.now < expires_ms` (`Expired`). Skew = 10 min.
   **Deviation:** the updater passes `now = max(system clock, state.last_check_ms)`, so setting the clock back
   cannot revive an expired manifest.
8. Anti-rollback: `version >= highest_seen[channel]` (`Rollback { seen, offered }`) and, unless
   `ctx.allow_downgrade`, `version > installed` for "available" decisions (`NotNewer`). Equal to `highest_seen`
   is accepted (re-publication) but is only "available" if `> installed`.
   **Deviation:** `state.json` also keeps `highest_published_ms` (the `published_ms` of the highest version seen). A
   validly signed *earlier* publication of that same version is a `Rollback` too (the updater's check, on top of
   `verify_manifest`).
9. Only after 1–8 succeed may the caller `record_seen(channel, version)` in `updates/state.json` (atomic write). The
   state is never silently reset: a file that exists but cannot be used is an error naming the file, and `save` keeps
   the higher floor of the two when two processes (mlcd, the CLI) write.

Artifact verification (`verify_artifact_file(path, &Artifact)`): open without following symlinks, regular file
only, `len == size`, streaming SHA-256 equals `sha256` (constant-time compare), then (binaries) `read_embedded`
`version`/`component` MUST match the manifest (`ArtifactMismatch`). All counted bytes are capped by `size`; a server
that sends more is cut off and the download fails. A signed release must also carry a signature file in the
`release.json.sig` format (`Staging::commit` refuses an install labelled signed without one).

### 5.7 Crypto choices

Ed25519 (`ring::signature`) and SHA-256 (`ring::digest`); no new dependency, both already in the lockfile through
rustls. **GPG**: not a trust anchor inside the app (it would need an OpenPGP implementation or a user keyring).
`script/release.sh` also publishes `release.json.asc` and `SHA256SUMS(.asc)` signed with the maintainer's GPG key
(when `MLC_GPG_KEY` is set) so that humans and packagers can verify out of band, and
`mlc update verify --gpg <fingerprint-file>` shells out to `gpg --verify` as a *second* check, requiring the signer's
fingerprint to be one in the file; it skips (with a note) when `gpg` is not installed. A failed `gpg` check can only
add a refusal. mlcd and the GUI never run it.

## 6. The updater (library `mlc-release`, feature `fetch`)

Cargo features of `mlc-release`: `fetch` (the network feed, the file feed and the updater: `reqwest`, `tokio`,
`url`; enabled by `mlc-daemon` and `mlc-cli`), `sign` (the maintainer tooling and the `mlc-release` binary: key
generation, manifests, signing). With neither, the crate is the manifest, keys, verification, state, layout and
managed-defaults code, with no network code at all; **`mlc-subzero` depends on it that way** (its `sign` use is a
dev-dependency for tests).

`Updater::check()` → (a key rotation statement first, if the feed has one, §5.5) fetch manifest + sig (`Feed`),
verify (§5.6), compare with the installed `BuildInfo` → `CheckOutcome::UpToDate | Available(..)`.
`Updater::stage(&available)` → re-checks the raw bytes it is handed (signature, freshness, rollback floor) before
the first download, then downloads every artifact whose `(path, sha256, size, kind, mode)` is not already identical
in an installed release (**hard-link or copy from that release instead of downloading**, verified like a download; a
damaged installed copy is downloaded instead), into `.staging-…/`, verifies each (§5.6), writes `release.json(.sig)`,
then `Staging::commit` (re-verifies all files, sets permissions, strips `com.apple.quarantine`, renames into
`releases/<id>`). It holds `releases/.lock` from before the first download to after the commit. It never switches
`current`. All or nothing: any failure drops the staging directory.

Network rules (`HttpFeed`): `https` only; `http` allowed solely for `127.0.0.1`/`localhost` when
`MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1` (tests; mlcd's `updates.url` never accepts `http`, only the CLI/tests reach this);
≤ 3 redirects, each `https`; connect timeout 10 s, request timeout 10 min, idle timeout 60 s, no cookies, no
`Referer`, no proxies from env beyond reqwest defaults, response bodies streamed (never buffered whole),
`Content-Length` and bytes read both bounded by the manifest `size`; GET only; headers: `User-Agent` only. **Addition
(DECISIONS 183):** a feed base or a redirect that names loopback, a private, link-local or unique-local address,
`localhost`, `*.local` or `*.internal` is refused (the localhost switch still lets a developer reach loopback).
Downloaded files are created `create_new`, mode 0600, never through a symlink, and removed again on failure.

## 7. Activation and rollback (sub-zero)

`SzRequest::ActivateRelease { id, drain_ms }`, orchestrated by sub-zero (`mlc-subzero::releases`; it can stop and
start processes; mlcd and the CLI cannot safely replace their own binary). Together with `RollbackRelease`,
`ListReleases` and `RestartUi` it runs on the blocking pool, off the supervisor mutex. `drain_ms` is capped at 30 min.

1. **Preconditions** (else refuse with a reason; nothing changed): release exists, is not current already and is
   `Staged|Good` (a `Bad` release is never activated again); `reverify` (every file's size+SHA-256 against its own
   `release.json`, and for a signed release the stored manifest and signature hashes); `store_schema >=` the running
   mlcd's `store_schema` (a release may never lower the database schema; `0` means unknown, as for a local import,
   and the rule then does not apply); no other activation holds `releases/.lock` and none of this process is still in
   its health check or probation (`Conflict`). Then `releases/activation.json` `{id, from, since_ms}` is written.
2. **Quiesce** mlcd (blocking wire request, §7.3). If mlcd is unreachable, continue (it is down or too old).
   **Deviation:** the request does not wait for the whole drain. It answers when the switch is committed or refused,
   or after `accept_window` (5 s) with the release as it is; the quiesce, the switch and everything after run on a
   background thread and are reported through `SzEvent::ReleaseChanged`, `UiFellBack`, `ReleaseRolledBack` and
   `releases/last-activation.json`. An activation survives its client disconnecting (mlcd, the usual caller, is
   killed by the restart it asked for).
3. **Switch** `current` (`previous` ← old current). `meta.status = Active`, `activated_ms`.
4. **Restart mlcd** through the daemon supervisor (`restart` logic that exists); `MLC_BIN_DIR` is re-resolved.
   `releases/last-activation.json` (`{id, outcome, reason, ms, to?}`) is written first, so the mlcd that comes up
   can report the outcome. This needs mlcd to run under sub-zero (`daemons/enabled/mlcd`); a sub-zero that does not
   run mlcd, or an mlcd started by hand, only gets the link switched and the UI policy applied, and the unmanaged
   mlcd `Resume`s with its old code.
5. **Health check** (default 45 s): mlcd's socket answers `Hello` with `component == mlcd` and its `build.version`
   equal to the release's, and (signed release) its `commit` equal to the manifest's (an abbreviation of at least 7 hex
   digits counts as equal) or (local import) its `api` equal, and it stays up for 10 s. Failure → step 8.
6. **UI**: apply the UI policy (§10.2) and restart the UI onto the right binary.
7. **Probation**: after 120 s with mlcd and the UI alive, `status = Good`; emit `SzEvent::ReleaseChanged`.
   **Deviation:** there is no `SzEvent::ReleaseActivated`; `ReleaseChanged(ReleaseInfo)` carries every status change.
   Two crashes of mlcd or the UI inside probation (`PROBATION_CRASHES`) → step 8. A sub-zero that is restarted during
   an activation (crash, launchd, `subzero install`) finds `activation.json` at start (`releases::reconcile`) and
   takes the activation over: a current release that is not yet verified goes through health check, UI step and
   probation again, and rolls back if it fails. An activation that never switched just resumes mlcd.
8. **Rollback**: switch `current` back to the old release, mark the failed one `Bad` (a rollback a person asked for
   does not condemn the release: it stays `Good`, or goes back to `Staged` if it was still in probation), restore the
   database backup **iff** mlcd migrated during this activation (§7.5), restart mlcd and UI, emit
   `SzEvent::ReleaseRolledBack { from, to, reason }`. A first activation out of dev mode rolls back to "no
   `current`" (dev mode again).

`SzRequest::RollbackRelease` (manual rollback, `mlc update rollback`, the GUI's Roll back) goes to `previous` through
the same flow. It refuses when `previous` is `Bad`, no longer matches its manifest, or cannot open the database
(`previous` understands a lower schema than the database has, or does not say which schema it understands and the
release being left migrated). It restores a snapshot **only while the release being left is still `Active` and this
sub-zero is the one running its probation**; after that the database holds newer data than any backup.

### 7.3 Quiesce

`Request::Quiesce { deadline_ms }` → mlcd stops accepting new human sends/agent turns/scheduled deliveries
(refused with `ErrorCode::Unavailable`, "mlcd is restarting for an update"), waits until no agent turn is
running or `deadline_ms` passes (never more than 30 min), answers `Response::Quiesced { busy_agents, waited_ms }`. It
stays quiesced until the process exits or `Request::Resume`. The flag lives in memory, so a new mlcd starts
un-quiesced. Reads, `Hello`, `Subscribe`, `Shutdown` and `CancelMessage` are never gated. An agent's message to a
room is posted and shown, but its forwarding to the other agents is held and done at `Resume`; a fired schedule run
stays in sub-zero's outbox and the next mlcd delivers it; a merge's request for proposals is not sent while quiesced
(the merge stays pending). In-flight turns that outlive the deadline are cut by the restart and end as
`Failed` like any other restart. `drain_ms` default: the setting `updates.drain_minutes` (10).

### 7.5 Database safety

`Store::open` takes a consistent snapshot (`VACUUM INTO`) to `$MLC_HOME/backups/malachite-v<old>-<unixms>.db`
**before applying any migration**, keeps the newest 3, and writes `$MLC_HOME/backups/last-migration.json`
`{from, to, backup, ms}`. **Deviation:** the marker is written right after the snapshot and *before* the first
migration step, with `pending: true`, and rewritten when the whole migration committed. A migration that fails
half-way leaves a database at an intermediate version no older release can open, and the rollback still finds the
snapshot. A migration that keeps failing takes one snapshot, not one per attempt (a recent pending marker whose
snapshot still exists is reused). Concurrent openers serialise on a lock file in `backups/`. If the snapshot cannot be
taken, the open fails and the database is untouched. `MLC_SKIP_MIGRATION_BACKUP=1` skips it (tests, emergencies).
Rollback restores the snapshot when `last-migration.json.ms >=` the activation start and `to > from`. sub-zero never
replaces the database while mlcd runs: mlcd is stopped and kept down, the backup is copied to a temporary file next
to the database, the migrated file is kept aside as `malachite.db.migrated-<ms>` (with its `-wal`/`-shm`, so a stale
WAL can never be applied to the restored file), and the restored file takes its place with one `rename(2)`. A fresh
database (no migration) takes no backup.

### 7.9 Out of scope: replacing `subzero`

**Not built.** The LaunchAgent points at one `subzero` path. This iteration updates mlcd, `mlc`, `malachite`,
`malachite-ui`. If the release's `subzero` differs from the running one, `ReleaseInfo::subzero_differs` is true (a
size and SHA-256 comparison with the running executable) and the GUI's Updates page says so. `mlc subzero install`,
run from inside a release directory, writes the stable `releases/current/bin/subzero` into the LaunchAgent, never a
versioned directory that `prune` may delete (`releases::launch_agent_binary`); it is a user action (agents cannot run
`launchctl`). Nothing restarts sub-zero for the user.

## 8. The daemon's update service (`mlc-daemon::updates`)

Settings (`SetSetting`/`GetSetting`): `updates.url` (feed base; **unset = remote updates off**, no default is
compiled in), `updates.channel` (`stable`), `updates.check` (`daily` default | `startup` | `never`),
`updates.apply` (`ask` default | `when-idle`), `updates.drain_minutes` (10, 0 to 30). They are read when used, never
cached, so a change needs no restart (`mlc setting updates.url https://…`, or the Updates page); one that cannot be
used falls back to its default, is named in `last_error`, and a bad `updates.url` keeps remote updates off. `updates.url` is an
`https://` URL or an absolute `file:///dir` URL (a local mirror, verified exactly like https); plain `http` is never
accepted by mlcd.

Behaviour: when enabled (`url` set, installed mode, trusted keys present) mlcd checks shortly after start (10 s) and
then about every 6 h (±10 % jitter; `updates.check = startup` checks once, `never` not at all), **stages** an
available release automatically (download + verify; cheap and safe), emits `Event::UpdateChanged`, and waits. A
failed check or download never forgets what was available or staged before; a staged release is restored at start if
it is still on disk and still newer. Update requests refuse with `Unavailable` in dev mode (no `releases/current`)
and without a feed, and with `Conflict` while a switch is running. `apply = ask`: a human `UpdateApply`. `apply = when-idle`: apply once no agent
is busy (re-checked every minute; never during a human's message stream). `UpdateApply { when: Now|WhenIdle }`
forwards `SzRequest::ActivateRelease` over the daemon's existing sub-zero link and returns at once with
`phase: Applying`; the rest happens in sub-zero and the *new* mlcd reports the outcome (`UpdateStatus.last_outcome`),
read from `releases/last-activation.json` and the marker `updates/applying.json` that was written before the switch.
One state machine, persisted in `updates/state.json` (`staged`, `notified`, `last_check_ms`, `last_error`) next to
the anti-rollback memory. Test knobs: `MLC_UPDATES_TICK_MS`, `MLC_UPDATES_START_DELAY_MS`,
`MLC_UPDATES_INTERVAL_MS`, `MLC_UPDATES_IDLE_POLL_MS`.

Requests/events (`mlc_protocol::update`): `UpdateStatus`, `UpdateCheck`, `UpdateDownload`, `UpdateApply {when}`,
`UpdateRollback`, `UpdateCancel` → `Response::Update(UpdateStatus)`; `Event::UpdateChanged(UpdateStatus)`.
An mlcd without a configured feed answers `UpdateStatus` fine (`feed_configured: false`) and `UpdateCheck` with
`ErrorCode::Unavailable("no update feed is configured: set updates.url")`. `UpdateStatus` also carries
`installed_mode`, `trusted_keys` (how many keys are usable now; 0 means nothing can be verified), the staged and
available `ReleaseSummary` (with `signed_by`, `download_bytes`, `changes`), `last_outcome` and the resolved settings.
Changing any `updates.*` setting publishes a new status.

## 9. Surfaces

* **GUI** (`mlc-ui-state` `compat.rs` and `updates.rs`; `mlc-ui-app` `app/compat_banner.rs` and `app/updates.rs`): a
  compatibility banner (not a toast; one row under the titlebar, dismissible for the session) whenever `compat != Ok`
  or the daemon is stale, with the action that fixes it ("mlcd is older than this app. Restart it" →
  `SzRequest::RestartDaemon`; "A newer app is needed" → `SzRequest::RestartUi`, which re-runs the §10.2 policy and
  records no acceptance of a build; "Open Updates"); a status-bar chip ("Updating…", "Update ready", "Update
  available", "mlcd needs restart"); Settings → *Updates & About* (`Page::Updates`, cmd-4: versions of UI, mlcd and
  sub-zero and whether they fit, the active release and its signature state *signed by key abcd… / local dev build*,
  the feed and last check, release notes (cut at 16 000 characters, links only if `https`), [Check now] [Download]
  [Apply now / when idle] [Roll back] [Cancel], download progress, how the last activation ended, which UI is current
  and whether a custom one is behind); notices for `ReleaseRolledBack` and `UiFellBack`; feature gating from `caps`
  (§3.4). Roll back asks first. It all works on the mock (`malachite --mock`), whose fake release walks through
  Check → Download → Apply → Roll back (`mock.dev_build` and `mock.trusted_keys` settings show the other states).
* **CLI** (`mlc-cli` `version.rs`, `update.rs`): `mlc version [--json]` (this mlc, mlcd and sub-zero, and whether they
  fit; it never needs either to be up), `mlc update status|check|download|apply [--when-idle] [--drain-minutes N]|
  rollback|install-local <bin-dir>|verify <release-dir> [--gpg <fingerprint-file>]|keys`, and the existing
  `mlc daemon --restart`. The CLI performs check/download/stage itself (it must work when mlcd is too old to know the
  update requests) and asks sub-zero to activate; `apply` names the release, waits for the verdict (`Good` or a
  rollback) and exits non-zero when it did not stay. Feed: `MLC_UPDATE_FEED_DIR`, then `MLC_UPDATE_URL`, then mlcd's
  `updates.url`; channel `MLC_UPDATE_CHANNEL`, then `updates.channel`, then `stable`. Other commands print a one-line
  compatibility warning on stderr when mlcd does not fit.
* **sub-zero**: `DaemonInfo.stale` (the running mlcd's binary file is newer than the process start, or differs from
  the binary a start would use now, i.e. `releases/current` moved) and `SzEvent::DaemonStale` (once per stale
  episode). **Deviation:** shown in the GUI (banner and chip) only, not in `mlc status` or `mlc sz daemons`.

## 10. Custom UI versus default UI

### 10.1 Two kinds of UI

* **Default UI**: `releases/current/bin/malachite-ui` (imported into `ui/builds/` as a *shipped* build).
* **Custom UI**: a build an agent staged (`StageUiBuild`). Today it is pinned forever (§1.3).
* **KDL widgets** are interpreted, need no build and are not subject to build compatibility; they merge as
  *managed defaults* (§11).

### 10.2 Policy (sub-zero `ui.rs`, evaluated at sub-zero start, at activation and rollback, and on `RestartUi`)

`UiBuild` records `origin: shipped|staged`, `built_against: Option<BuildInfo>` (from `read_embedded`, never by
executing the binary) and `release: Option<String>` (shipped imports). With `R` = the active release's
`(api, min_peer_api, version)`:
1. `current` is a shipped import → follow the release (import the new binary when it changes; as today but sourced
   from `releases/current/bin`).
2. `current` is staged and **compatible** (`built.api >= R.min_peer_api && R.api >= built.min_peer_api`) → keep it.
   If `built.version < R.version` the build is `behind`; `UiBuild.behind_release = Some(R.version)` and the GUI says
   *Custom UI based on 0.2, behind*. The "Merge the new default UI" action of the design (§10.4) is not built.
   Nothing is replaced.
3. `current` is staged and **incompatible** or unreadable → **fall back**: import the release's shipped UI as
   `current`, keep the custom build as `previous` with status `Stale`, emit `SzEvent::UiFellBack{from,to,reason}`.
   The custom build is never deleted for this.
4. A custom build with no embedded identity is treated as incompatible after a release change, compatible
   otherwise (we know nothing), and is flagged `unverified`. **Deviation:** the flag is a note on the build
   ("unverified: no embedded build identity"), not a field. "Otherwise" means "still the release it was staged
   under" (`staged_under`).
5. (Addition.) A person's explicit choice is respected until the next release change: applying a custom build
   (`ApplyUiBuild`, even a `Stale` one) sets `accepted_release`, and the policy keeps that build while the same release is
   active. A custom build whose binary is not a usable Mach-O is incompatible. Imports of the shipped UI are reused
   per release. Back in dev mode (no active release), a shipped import that belonged to a release is replaced by the
   `target/release` binary again.
The policy runs at sub-zero start (`init_release_policy`, without restarting the UI), at activation and rollback, and
on `RestartUi`. A UI whose build did not change is not restarted by an activation. `SzEvent::UiFellBack` and
`UiBuildChanged` are the notices.

### 10.3 Overlap

There is exactly one UI binary running. The default and the custom UI never run side by side, so they cannot
overlap; "which one" is decided by §10.2 and shown (`Updates & About`: *Default UI 0.3* / *Custom UI based on 0.2,
behind*).

### 10.4 Merging a new default into a customised Rust UI (design only: NOT BUILT)

Everything in this section is the original design. No code implements it: the manifest parser accepts `kind: source`,
and `UiBuild::behind_release` is computed and shown, but there is no source import, no merge into a source
category, and no "Merge the new default UI" action.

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
All writes atomic (tmp + rename, fsync), mode preserved; the target is written before the base is recorded (a crash in
between is recorded as `Unchanged` next time; the other order would make an edited file look unedited). A target that
is a symlink or not a regular file is refused, and a FIFO planted in its place cannot hang the open
(`O_NONBLOCK`). **Addition (DECISIONS 183):** the merge is a `Conflict` when an input exceeds 256 KiB or 8000 lines
(the line diff is unbounded) or when a clean merge of a `.toml` file no longer parses. Wired to: `routing.toml` and
`agents/chordinator.md` (`mlc-daemon` `chordinator::write_defaults`, at every start). **Not wired:**
`daemons/mlcd.bash` and `subzero/rules.toml` (sub-zero owns them; follow-ups).

### 11.2 The system category (KDL widgets and friends)

Release assets under `assets/defaults/**` are the *upstream* of the system category's VCS (`mlc-daemon::defaults`):
1. branch `upstream` holds the shipped defaults; each release imports a changeset there from
   `releases/current/assets/defaults`. **Deviation:** the branch has its own root and holds *only* shipped files, so
   a file the user created under the same name shows up as a conflict instead of being silently replaced, and files
   only the user has are never touched. The assets are read defensively (regular files only, no symlinks or dot
   files; at most 1024 files, 2 MiB each, 32 MiB, depth 8; a bad tree is refused as a whole).
2. `main` not diverged from the previous `upstream` head → fast-forward `main` to the new head (materialise).
3. otherwise `merge(upstream → main)`: per-file rules; non-conflicting files land, conflicting files make a waiting
   merge (existing decision machinery); `main` does not move until the merge is finished; the running widgets keep
   running unchanged. A notice is posted to `Malachite/#ui`: "Default widgets updated to 0.3: 2 merged, 1 needs a
   decision".
4. The setting `defaults.synced_release` records the release last synced; the sync runs at mlcd start (an activation
   restarts mlcd, so it runs after one too), never blocks the start, and is idempotent. A merge that waits counts as
   synced and is not announced twice. Nothing runs in dev mode, without the system category, or when the release
   ships no `assets/defaults`.

## 12. macOS without notarization

* Notarization is **not available** and nothing here may depend on it. Authenticity is **our** signature (§5).
* Files fetched by the updater (not via a browser / LaunchServices) carry no `com.apple.quarantine`, so Gatekeeper
  does not assess them. After verification `Staging::commit` removes the attribute if present (`removexattr`, not
  following symlinks), never before. It never removes quarantine from anything unverified.
* arm64 requires at least an ad-hoc code signature to run; release binaries are signed **before** they are hashed
  (`script/release.sh` signs with the stable release identity, as `script/sign-dev.sh` does for dev), and the
  updater never re-signs (that would change the digest). A stable identity keeps TCC/Keychain approvals across
  updates; without the `Malachite Release` identity `script/release.sh` signs ad hoc. `codesign --verify` is run by
  `mlc update verify` as a *diagnostic* (a failure is a warning, not authenticity); mlcd does not run it.
* First install by a browser download is quarantined; the maintainer documents `xattr -dr com.apple.quarantine`
  or a `curl`-based installer, and publishes the key fingerprint out of band (README, release notes) so a human
  can compare it with `mlc update keys`.

## 13. Maintainer workflow (`mlc-release`, feature `sign`)

`cargo build --release -p mlc-release --features sign` builds the tool. Nothing in it uploads anything. Exit codes:
0 success, 1 the operation failed, 2 wrong usage. The secret key is only read from a file named on the command line
and is never printed or logged.

* `mlc-release keygen --out <secret-file> [--comment …] [--append-trusted release/trusted-keys.json] [--json]` →
  writes the secret (0600, created exclusively, never overwritten, never in the repo), prints the public key, keyid
  and fingerprint (SHA-256 of the raw public key), and with `--append-trusted` adds the public key to the key set,
  bumping `serial` by one.
* `mlc-release manifest --bin-dir target/release --channel … (--store-schema N | --reuse old/release.json) -o dir/
  [--assets-dir …] [--expires-days 45] [--notes …] [--min-updater …]` builds `release.json` from files (sizes,
  SHA-256, modes), reading api/min_peer_api/version/commit/channel from the identity embedded in each binary
  (`read_embedded`, never by running it) and refusing binaries that disagree. **`--reuse`** is a re-issue with fresh
  dates: it refuses (writing nothing) when any file differs from the earlier manifest (DECISIONS 183).
* `mlc-release sign --key <secret-file> [--key …] dir/release.json` → `release.json.sig` (refuses an expired or invalid
  manifest; verifies its own signature before writing). `mlc-release verify dir/ [--trusted …]` runs the verification
  the updater does, including every file's size, hash and identity.
* `mlc-release rotate --old-key … --keys-file new-set.json --current <set> -o dir/` → `keys.json(.sig)`, checked with
  the verifier clients use. `mlc-release fingerprint [--trusted …] [--key …]` shows key ids and fingerprints.
* `script/release.sh --channel stable|beta [--notes-file …] [--expires-days N] [--reissue --version V]` = build the
  five binaries with `MLC_GIT_COMMIT` and `MLC_CHANNEL` set, codesign copies **before anything is hashed**,
  manifest, sign (`MLC_RELEASE_KEY`), verify against `release/trusted-keys.json`, GPG `.asc` + `SHA256SUMS(.asc)` if
  `MLC_GPG_KEY` is set, assemble the feed tree under `target/release-feed` (or `--out`). It needs a clean tree
  (`--allow-dirty` for rehearsals) and builds natively for this machine's platform. `--reissue` re-signs the already
  published files with fresh dates (no build). `docs/RELEASING.md` documents key custody (offline, backed up, a
  second key held for rotation), the re-sign cadence implied by `expires_ms`, and publishing.
* `release/trusted-keys.json` ships with `serial: 0` and an empty key list: **until the maintainer runs `keygen` and
  commits the public half, no remote update can be verified** (`NoTrustedKeys`).

## 14. Work packages (the swarm; historical record)

This is the plan the work was built from, kept for the record: every package below was delivered, then reviewed
adversarially, and the review's fixes are DECISIONS 183 and 184. File ownership no longer applies.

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
2. **Key custody**: the maintainer generates and holds the Ed25519 key; this repository never sees it. No key is
   in the repository yet (`release/trusted-keys.json` is empty).
3. **Apply policy default**: `ask`. Auto-apply when idle is opt-in (`updates.apply = when-idle`).
4. **GPG**: companion signatures only (§5.7); say so if it should become a hard second check.
5. **Open (DECISIONS 184):** who may sign a key rotation (§5.5).
