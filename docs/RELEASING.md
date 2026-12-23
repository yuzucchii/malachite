# Releasing Malachite

How the maintainer makes a signed release, in order, and what to do when something goes wrong. The rules behind it are in
`docs/specs/updates.md` (sections 4 to 7, 12 and 13, called "the spec" here). Nothing here publishes anything by itself: every upload is a step
you take on purpose.

**Built:** the tool `mlc-release`, `script/release.sh`, the updater that checks all this.

**Not done yet:** no key exists (`release/trusted-keys.json` is empty, serial 0), no feed exists, and no release has been published. Until section 3 is
done, no installed copy accepts an update from the network.

**Checked with a debug build and throwaway keys:** `keygen`, `fingerprint`, `rotate`; `manifest`, `sign` and `verify` in the tool's tests
(`cargo test -p mlc-release --features sign --test tool_cli`). A whole run of `script/release.sh`, code signing with an identity, GPG and uploading
have not been tried: rehearse them first (section 4, step 5).

## 1. How trust works, in one paragraph

Every Malachite binary has the maintainer's **public** key set compiled in (`release/trusted-keys.json`). A release is
a `release.json` manifest (sizes and SHA-256 of every file) plus `release.json.sig`, an Ed25519 signature over the exact
bytes of that manifest. The updater downloads the manifest, checks the signature against the compiled-in keys, checks
that it has not expired, is for this machine, and is not older than anything seen before, and only then downloads and
re-hashes the files. **Whoever holds the private key controls what every installed copy will run.** Everything below
follows from that.

Apple notarization is not used and nothing depends on it (section 11). GPG signatures are published for humans, never
trusted by the app (section 9).

## 2. The tool

```sh
cargo build --release -p mlc-release --features sign      # -> target/release/mlc-release
mlc-release --help          # and: mlc-release <command> --help
```

| command | what it does |
|---|---|
| `keygen --out F [--comment T] [--append-trusted JSON] [--json]` | makes a key; the secret goes to file `F` (mode 0600, never overwritten, **never printed**); prints key id, public key, fingerprint |
| `manifest --bin-dir D --channel C --store-schema N -o OUT [...]` | builds `OUT/release.json` from the five binaries (and assets) |
| `sign --key F [--key F2] OUT/release.json` | writes `OUT/release.json.sig` |
| `verify DIR [--trusted JSON] [--files D] [--json]` | does what the updater does, including every file's hash |
| `rotate --old-key F --keys-file JSON --current JSON -o OUT` | signs a new key set: `OUT/keys.json` and `OUT/keys.json.sig` |
| `fingerprint [--trusted JSON] [--key F]` | shows key ids and fingerprints |

Exit codes: 0 success, 1 the operation failed (a signature or hash that does not verify, a refused file), 2 wrong usage.

## 3. One-time setup

### 3.1 Generate the keys (offline)

Generate on a machine you trust, ideally offline (not the machine that builds releases every day). You make **two** keys
on day one:

* the **release key**, used by `script/release.sh` for every release;
* the **standby key**, generated now, kept offline, never used to sign a release. Its only job is to sign a rotation
  statement if the release key is lost or stolen (section 7). A key can only rotate a set it is already part of, so the
  standby key must be in the set *before* you need it.

```sh
mkdir -p ~/malachite-keys && chmod 700 ~/malachite-keys           # NOT inside the repository
mlc-release keygen --out ~/malachite-keys/release.key --comment "release key, <your name>, <year>" \
    --append-trusted release/trusted-keys.json
mlc-release keygen --out ~/malachite-keys/standby.key --comment "standby key, offline, <your name>, <year>" \
    --append-trusted release/trusted-keys.json
```

Each run prints the key id, the public key and the **fingerprint**, and adds the public key to
`release/trusted-keys.json`, raising its `serial` by one (the file is replaced atomically). After both runs the file
holds two keys at serial 2 with `threshold` 1 (any one valid signature is enough). Check it:

```sh
mlc-release fingerprint --trusted release/trusted-keys.json
git diff release/trusted-keys.json        # only public keys: review it, then commit it
```

`release/trusted-keys.json` is embedded in every binary built from that commit. A build only trusts what was in the file
when it was built, so **commit the file before the first release** and release from that commit.

The secret file contains the key as unencrypted base64. It has no passphrase. Protection is the place it lives (3.2).

### 3.2 Custody

* The secret keys are **never** in the repository, in a cloud-synced folder, in a chat, in CI logs or in your shell
  history. `mlc-release` only ever reads a secret from a file you name, and never writes it to a terminal or log.
* Keep the release key on an encrypted volume (FileVault is the minimum; an encrypted disk image or a hardware-encrypted
  USB stick is better). Mode `0600`; `mlc-release sign` warns if it is more open than that.
* Keep **two backups** of each key on separate offline encrypted media in separate places. A lost key with no backup means
  every installed copy can only be updated by reinstalling a new build (nothing else can sign for it), unless the standby
  key still exists, in which case you rotate (section 7).
* The standby key lives offline only: not on the build machine, not mounted day to day. Restore it from backup to rotate.
* Write the **fingerprints** of both keys down somewhere that is not the repository (a printed page with the backups).
  You will need them to confirm a restored backup is the right key: `mlc-release fingerprint --key <file>`.

The **fingerprint** is the SHA-256 of the raw 32-byte public key, 64 hex characters (the tool prints it in eight groups
of eight). The key id is its first 16 characters.

### 3.3 Publish the fingerprints out of band

People installing the first time by browser or `curl` have nothing to compare a download against except what you tell
them. Publish the release key's and the standby key's fingerprints in the README, in every release's notes and on the
project page, so they can compare them with `mlc update keys` (and with `mlc-release fingerprint`).

### 3.4 Code-signing identity (once)

`script/release.sh` code-signs the binaries before hashing them. With a named identity in your keychain (default name
`Malachite Release`, override with `MLC_SIGN_IDENTITY`) macOS keeps privacy (TCC) and Keychain approvals across updates.
Without it the binaries are signed ad hoc, which runs fine on Apple Silicon but may make macOS re-ask for approvals
after every update. To create the identity, follow the instructions `script/sign-dev.sh` prints, using the name
`Malachite Release` (a self-signed code-signing certificate is enough; it does not need to be trusted).

### 3.5 GPG (optional)

If you have a GPG key you want to publish (section 9), set `MLC_GPG_KEY=<key id>` when you release. Publish its
fingerprint next to the Ed25519 ones.

## 4. Making a release

1. Decide the version. It is `[workspace.package] version` in `Cargo.toml`. Bump it, update the changelog, commit. A
   version, once published, is **never rebuilt**: files under `files/<version>/` are immutable (section 6).
   Bump `API_LEVEL` in `mlc-protocol` only for a breaking wire change (spec section 3.1).
2. The working tree must be clean: the commit hash that goes into every binary (`git rev-parse --short=12 HEAD`) has to
   describe the code that was built. (`--allow-dirty` exists for rehearsals; never publish its output.)
3. Run, from the repository root:

   ```sh
   MLC_RELEASE_KEY=~/malachite-keys/release.key \
   script/release.sh --channel stable --notes-file notes.md
   ```

   Options: `--channel stable|beta` (required), `--out DIR` (default `target/release-feed`), `--expires-days N`
   (default 45), `--assets-dir DIR` (default `release/assets` if it exists), `--min-updater V`, `--store-schema N`
   (normally counted from `crates/mlc-store/src/schema.rs`). Environment: `MLC_SIGN_IDENTITY`, `MLC_GPG_KEY`,
   `MLC_RELEASE_TRUSTED`, `MLC_RELEASE_TOOL`. `script/release.sh --help` lists them all.

   It: builds the five release binaries with `MLC_GIT_COMMIT` and `MLC_CHANNEL` set; copies them and code-signs the copies
   **before anything is hashed**; builds `release.json` (every binary must report the same version, commit, channel,
   `api` and `min_peer_api`, or nothing is built); signs it; assembles the tree; runs `mlc-release verify` against
   `release/trusted-keys.json`; and, if `MLC_GPG_KEY` is set, adds the GPG files. It uploads nothing and does not print the
   key.
4. Read the output: the signing key id must be one you expect, and "expires in" must be what you intended.
5. Check the result once more from a clean shell: `mlc-release verify <out>/<channel>/<platform> --trusted release/trusted-keys.json`
   (exit 0 means signature, freshness and every file's size, hash and identity check out). For a full rehearsal,
   serve the tree on `http://127.0.0.1:<port>` (`python3 -m http.server` in `<out>`) and point a throwaway `MLC_HOME`
   at it: the updater accepts plain `http` only for localhost, and only with `MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1`
   (spec section 6). Never use the real data directory for this.
6. Publish (section 6).
7. Tag the commit (`git tag v<version>`), and keep the notes.

Re-run `script/release.sh` for the other channel the same way; each channel and platform has its own tree. Releases are
built natively: an Apple Silicon machine builds `macos-aarch64`, an Intel machine `macos-x86_64`.

## 5. Expiry and the re-sign cadence

Every manifest has `expires_ms` (45 days after it is built, by default). After that time **no client accepts it**
(`Expired`), so a feed that nobody re-signs stops delivering updates. Already installed software is unaffected; there is
no kill switch.

* **Re-issue every two to three weeks**, so there are always at least three weeks of validity left. Put a recurring
  reminder in your calendar; a lapsed manifest is the most likely failure of this whole system.
* A re-issue changes only dates (and signs again). It never rebuilds or re-signs binaries (that would change their
  digests). It reuses the notes, `store_schema` and `min_updater` of the previous manifest:

  ```sh
  MLC_RELEASE_KEY=~/malachite-keys/release.key \
  script/release.sh --channel stable --reissue --version 0.3.0
  ```

  (`--out` must point at the same tree as before.) The version stays the same; clients accept a manifest equal to the
  highest version they have seen (it is only an update if it is newer than what they have installed), so a re-issue is
  safe. The script verifies the new manifest before it replaces the old one.
* Upload `release.json.sig`, then `release.json` (section 6). Nothing else changes.
* Do not choose a long expiry to avoid the chore: the expiry is what limits the damage of a stolen key plus a hijacked
  server (an attacker cannot serve an old, vulnerable release indefinitely). `--expires-days` is capped at 400 as a typo
  guard; 30 to 60 is sensible.
* If you let it lapse: re-issue as above. Clients recover on their next check; nothing needs to be reset.

## 6. Publishing

The tree `script/release.sh` makes is the feed layout clients read (spec section 5.1):

```text
<base>/stable/macos-aarch64/release.json
<base>/stable/macos-aarch64/release.json.sig
<base>/stable/macos-aarch64/files/0.3.0/bin/{mlcd,mlc,malachite,malachite-ui,subzero}
<base>/stable/macos-aarch64/files/0.3.0/assets/...
<base>/stable/macos-aarch64/{release.json.asc,SHA256SUMS,SHA256SUMS.asc}      only with MLC_GPG_KEY
<base>/keys.json  <base>/keys.json.sig                                        only after a rotation (section 7)
```

`<base>` must be an `https` URL; it is what users put in the setting `updates.url`. There is no default compiled in.

Upload order matters, because `release.json` is the freshness anchor clients fetch first:

1. `files/<version>/...` (all of it). Immutable: never overwrite or delete the files of a published version while any
   client might still be downloading (keep at least the last two versions).
2. `release.json.sig`, then `release.json` **last**. A client that sees the new manifest must find every file already there.
3. The GPG files, if any.

Serve `release.json` and `release.json.sig` with a short cache lifetime (minutes), and `files/` with a long one. The
feed needs no server software, only static files over HTTPS: any object store or static host works.

A quick consistency check of what is actually live, from a different machine:

```sh
mkdir /tmp/check && cd /tmp/check
curl -fsSLO https://<base>/stable/macos-aarch64/release.json
curl -fsSLO https://<base>/stable/macos-aarch64/release.json.sig
mlc-release verify /tmp/check --trusted release/trusted-keys.json --files <a directory with the downloaded files/<version>/ tree>
```

(`verify` without `--files` looks for `files/<version>/` next to the manifest, which is the layout of the tree you
built; to check a live server, mirror `files/<version>` with `curl` or `rsync` first.)

## 7. Rotating and revoking keys

The key set is versioned by `serial`. A **rotation statement** (`keys.json` + `keys.json.sig`) is the complete new set,
signed by a key of the set clients currently trust, with a higher `serial` (spec section 5.5). Clients apply it, store it
in `$MLC_HOME/updates/trusted-keys.json`, and from then on trust the set with the highest serial (the embedded one wins a
tie). **Revoking a key is rotating to a set without it**; the statement that removes a key is signed by the old set
(which still contains the key), so a removed key cannot be used afterwards to forge its own replacement.

A statement is refused (by `rotate` and by every client) unless at least `threshold` distinct keys of the **new** set
are usable *at the moment it is checked*: a set whose keys are all expired, not yet valid, or fewer than the threshold
could never sign anything, and nothing could ever correct it. A key whose `not_before_ms` is in the future therefore
cannot be rotated in early; publish the statement once its window has opened.

### 7.1 Planned rotation (the release key is fine, you want a new one)

1. Keep a copy of what clients trust *now*:
   `cp release/trusted-keys.json /tmp/current-keys.json`
2. Make the new key and add it (this raises the serial by one):
   `mlc-release keygen --out ~/malachite-keys/release2.key --comment "release key 2" --append-trusted release/trusted-keys.json`
3. To retire the old release key in the same step, delete its entry from `release/trusted-keys.json` by hand (keep the
   standby key and the new one; `serial` was already raised by step 2). To keep both for an overlap, leave it. If you
   only *remove* a key and add none, raise `"serial"` by one by hand yourself: a statement is ignored unless its serial is
   higher than the one clients have, and `rotate` refuses it too.
4. Sign the new set with the old release key (it is in the *current* set):

   ```sh
   mlc-release rotate --old-key ~/malachite-keys/release.key \
       --keys-file release/trusted-keys.json --current /tmp/current-keys.json -o /tmp/rotation
   ```

   The tool refuses unless the serial is higher than `--current`'s, the new set is well formed (1 to 64 keys, no
   duplicates, a valid threshold), and the statement verifies against `--current` the way a client will verify it.
5. Upload `/tmp/rotation/keys.json` and `keys.json.sig` to `<base>/` (next to the channel directories).
6. Commit `release/trusted-keys.json` and ship the next release from that commit, so that fresh installs embed the new
   set. Its `serial` equals the statement's, which is intended (embedded wins ties).
7. During the overlap, sign releases with both keys: `mlc-release sign --key old.key --key new.key release.json`
   (the signature file carries both entries; either one satisfies threshold 1). Once clients have had time to fetch the
   statement (a few weeks; the update check runs about every 6 hours), sign with the new key only, and retire the old
   key from the set with another rotation if it was kept for the overlap.

### 7.2 Time-limited keys

An entry may carry `not_before_ms` and `not_after_ms` (milliseconds since the epoch; `null` means open ended). Outside
its window a key verifies nothing. You can use `not_after_ms` to retire a key on a known date with no rotation at all,
by editing the entry **before** the build that embeds it. A key that is already deployed can only be retired by rotation.

## 8. If a key is compromised

Assume whoever has the secret can sign any release for as long as clients trust the key. A signature alone is not enough
to attack a client: the attacker also has to deliver the files (the feed, or a hijacked connection), and a manifest cannot
outlive its `expires_ms`. Act in this order:

1. **Stop the feed from serving anything the attacker could have changed.** Take the feed down, or rotate the
   credentials of the host and CDN, and check what is live against your own build (`shasum -a 256`, section 10). If a
   release you did not make is live, remove it. This comes first because a stolen key with write access to the feed is
   the real danger.
2. **Rotate the key out** (7.1) using a key that is still yours. If only the release key leaked, restore the standby key from
   its backup, and make a new release key, then:

   ```sh
   cp release/trusted-keys.json /tmp/current-keys.json
   mlc-release keygen --out ~/malachite-keys/release3.key --comment "release key 3" --append-trusted release/trusted-keys.json
   # delete the compromised key's entry from release/trusted-keys.json by hand (and the one you retire, if any)
   mlc-release rotate --old-key ~/malachite-keys/standby.key --keys-file release/trusted-keys.json \
       --current /tmp/current-keys.json -o /tmp/rotation
   ```

   Publish `keys.json(.sig)`, ship a release signed by the new key, and re-create a fresh standby key through a second
   rotation. **Be quick: with threshold 1 any key of the set can sign a rotation statement, including the stolen one.** An
   attacker who also controls the feed can publish a statement of their own first; clients apply the statement with the
   highest serial that verifies against the set they trust. This is why step 1 comes first, and why the expiry matters.
3. Re-issue every channel (section 5) so that the manifests the clients fetch are the ones you signed after the rotation.
4. **Tell users.** Publish the incident, the new fingerprints and the date. Tell anyone who may have taken an update in
   the window to compare `mlc update keys` with the published fingerprints.
5. If the **standby** key leaked (but not the release key), rotate it out the same way, signing with the release key.
6. If **both** keys are gone or stolen, no rotation can be trusted: publish new fingerprints out of band, build a release
   with a new `release/trusted-keys.json` (empty the old keys, add new ones) and have users reinstall it by hand
   (section 11). Clients cannot be repaired remotely, by design.
7. A client that applied a hostile statement keeps trusting it: for such a machine, delete
   `$MLC_HOME/updates/trusted-keys.json` and reset `keys_serial` in `$MLC_HOME/updates/state.json` (or delete the file
   if you accept forgetting the highest version seen), then reinstall a build with the right embedded keys.
8. Afterwards: new backups, new fingerprint page, and find out how the key leaked.

## 9. GPG companions

The app does not use GPG; it exists so that a human or a distribution packager can check a release without trusting
Malachite's own tooling. When `MLC_GPG_KEY` is set, `script/release.sh` also writes:

* `release.json.asc`: a detached, ASCII-armored signature of `release.json`;
* `SHA256SUMS`: `shasum -a 256` lines for `release.json`, `release.json.sig` and everything under `files/` (paths relative
  to the platform directory), sorted;
* `SHA256SUMS.asc`: a detached signature of `SHA256SUMS`.

The script verifies its own GPG signature and the checksums before it finishes. Upload them with the release.
`mlc update verify --gpg <fingerprint-file>` (spec section 5.7) uses `gpg` as a second, optional check; the update
decision never depends on it.

## 10. Verifying a release by hand

A person who wants to check what they are about to install needs only the files and the published fingerprints.

```sh
# 1. the hashes: every artifact is listed in release.json with its sha256 and size
shasum -a 256 files/0.3.0/bin/mlcd
grep -A4 '"name": "mlcd"' release.json

# 2. all of them at once, from the signed checksum list (when GPG files are published)
cd <platform directory> && shasum -a 256 -c SHA256SUMS

# 3. the GPG signatures (when published; import the fingerprint you were given first)
gpg --verify release.json.asc release.json
gpg --verify SHA256SUMS.asc SHA256SUMS

# 4. the real check, the one the updater does: signature, freshness, every file's hash and identity
mlc-release verify <platform directory> --trusted release/trusted-keys.json     # maintainer / auditor
mlc update verify <release directory>                                           # on an installed machine
mlc update keys                                                                 # the keys this install trusts

# 5. compare the key fingerprint with the one published out of band
mlc-release fingerprint --trusted release/trusted-keys.json
```

Without `--trusted`, `mlc-release verify` uses the key set compiled into that copy of the tool, so a tool built before
the keys were committed trusts nothing and says so. `mlc-release verify` and `mlc update verify` exit 0 only if the signature, the manifest and every file check out.
(Both commands use the same library code.)

`mlc update verify` on a directory under `$MLC_HOME/releases/` (one with a `meta.json` that names it) judges the
manifest as of the moment the release was installed, because a manifest is only fresh for its `expires_ms` (45 days by
default); an old but intact installed release therefore verifies and the output says so. The same files copied anywhere
else are judged today and report `expired`.

### Repairing an installed release

If an installed release no longer matches its manifest (bit rot, tampering), sub-zero refuses to activate it. Staging it
again (`mlc update download`) or importing the same local build again (`mlc update install-local <dir>`) replaces the
damaged copy with a verified one, unless that release is `current` or `previous` (those are never replaced under a
running process; activate another release first). Old releases beyond the newest three (plus `current` and `previous`)
and abandoned `.staging-*` directories older than 10 minutes are removed automatically after a download and after an
activation passes its probation.

## 11. macOS without notarization

Malachite is not notarized, and nothing in the update system relies on it (spec section 12). What stands in for it:

* **Authenticity is the Ed25519 signature** over the manifest and the SHA-256 of every file in it, with keys pinned in the
  binaries (sections 1 and 3). A modified file fails the hash; a modified manifest fails the signature.
* **Updater downloads are not quarantined.** The updater fetches files itself, not through a browser or LaunchServices,
  so macOS does not attach `com.apple.quarantine` and Gatekeeper never assesses them. After verification the updater
  removes the attribute if it is somehow present. It never removes it from anything unverified.
* **Apple Silicon needs a code signature to run**, so every release binary is code-signed (ad hoc at minimum) by
  `script/release.sh` **before** it is hashed. The updater never re-signs a file (that would change its digest, and the
  signature is part of the hashed bytes). A stable signing identity keeps privacy and Keychain approvals across updates
  (3.4). `codesign --verify` runs after staging as a diagnostic only: a failure there is a warning, not an authenticity
  verdict.
* **The first install is the weak point.** A binary downloaded with a browser is quarantined, and an un-notarized app
  triggers Gatekeeper. Say so in the README, and give users one of:

  ```sh
  xattr -dr com.apple.quarantine /path/to/Malachite      # after checking the download (section 10)
  ```

  or a `curl`-based install that does not set the attribute (`curl -fsSLO ...`, then verify with `shasum -a 256` against
  the signed `SHA256SUMS`, or with `mlc-release verify`). Publish the key fingerprints with it (3.3): the person
  installing compares them with `mlc update keys`, and from then on the updater does the verifying.
* If Apple notarization becomes available later, it is an addition; the signature check stays the authority.

## 12. Checklist

Once:
- [ ] release key and standby key generated offline; both public keys committed in `release/trusted-keys.json`
- [ ] two offline backups of each key; fingerprints written down and published (README, notes)
- [ ] code-signing identity `Malachite Release` in the keychain
- [ ] a calendar reminder to re-issue every 2 to 3 weeks

Each release:
- [ ] version bumped, committed, tree clean, tests pass
- [ ] `script/release.sh --channel ... --notes-file ...` finished with `verified`
- [ ] key id printed is the intended release key; "expires in" is right
- [ ] upload `files/<version>/`, then `release.json.sig`, then `release.json`, then the GPG files
- [ ] live check from another machine; tag the commit

Each re-issue:
- [ ] `script/release.sh --channel ... --reissue --version <current>`; upload `release.json.sig` then `release.json`
