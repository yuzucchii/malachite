#!/usr/bin/env bash
# Build, sign and assemble a Malachite release feed tree. It NEVER publishes anything: copying the result to a
# server is a separate, deliberate step (docs/RELEASING.md).
#
#   MLC_RELEASE_KEY=~/keys/malachite-release.key script/release.sh --channel stable
#   MLC_RELEASE_KEY=...  script/release.sh --channel beta --notes-file notes.md --expires-days 30
#   MLC_RELEASE_KEY=...  script/release.sh --channel stable --reissue --version 0.3.0     # fresh dates, same files
#
# Result:  <out>/<channel>/<platform>/
#              release.json  release.json.sig  [release.json.asc  SHA256SUMS  SHA256SUMS.asc]
#              files/<version>/bin/{mlcd,mlc,malachite,malachite-ui,subzero}
#              files/<version>/assets/...                   (when there are assets)
#
# Options
#   --channel stable|beta       the release channel (or MLC_CHANNEL)                          [required]
#   --out DIR                   where the feed tree goes (default: <target>/release-feed)
#   --expires-days N            how long release.json stays valid (default 45)
#   --notes-file FILE           changelog, markdown
#   --assets-dir DIR            assets to ship (default: release/assets, when that directory exists)
#   --store-schema N            the database schema of this mlcd (default: counted from the MIGRATIONS list in
#                               crates/mlc-store/src/schema.rs; or MLC_STORE_SCHEMA)
#   --min-updater V             oldest updater that may install this release
#   --reissue                   re-sign the ALREADY PUBLISHED files under <out>/<channel>/<platform>/files/<version>
#                               with fresh dates (the expiry re-sign): no build, no codesign. Needs --version.
#   --version V                 with --reissue: which files/<version> to re-issue
#   --allow-dirty               release from a tree with uncommitted changes (the commit hash will not describe it)
#   -h, --help                  this text
#
# Environment
#   MLC_RELEASE_KEY      path of the release SECRET key file (required; made by `mlc-release keygen`). Never printed.
#   MLC_SIGN_IDENTITY    code-signing identity for the binaries (default "Malachite Release"); without it in the
#                        keychain the binaries are signed ad hoc with a stable --identifier, as script/sign-dev.sh
#   MLC_SIGN_ID_PREFIX   codesign identifier prefix (default dev.malachite, as sign-dev.sh)
#   MLC_GPG_KEY          a GPG key id: also writes release.json.asc, SHA256SUMS and SHA256SUMS.asc
#   MLC_PLATFORM         macos-aarch64 | macos-x86_64 (default: this machine; cross builds are not supported)
#   MLC_RELEASE_TRUSTED  key set to verify against (default release/trusted-keys.json: what clients will embed)
#   MLC_RELEASE_TOOL     an already built mlc-release binary (default: built here with --features sign)
#   CARGO_TARGET_DIR     as for cargo
#
# The binaries are code-signed BEFORE they are hashed, and nothing re-signs them afterwards: the digest in the
# manifest is the digest of the signed file (docs/specs/updates.md §12).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BINS="mlcd mlc malachite malachite-ui subzero"

die() { echo "release.sh: error: $*" >&2; exit 1; }
note() { echo "release.sh: $*"; }

usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; }

CHANNEL="${MLC_CHANNEL:-}"
OUT=""
EXPIRES_DAYS=45
NOTES_FILE=""
ASSETS_DIR=""
STORE_SCHEMA="${MLC_STORE_SCHEMA:-}"
MIN_UPDATER=""
REISSUE=0
VERSION=""
ALLOW_DIRTY=0

while [ $# -gt 0 ]; do
  case "$1" in
    --channel)       [ $# -ge 2 ] || die "--channel needs a value"; CHANNEL="$2"; shift 2 ;;
    --out)           [ $# -ge 2 ] || die "--out needs a value"; OUT="$2"; shift 2 ;;
    --expires-days)  [ $# -ge 2 ] || die "--expires-days needs a value"; EXPIRES_DAYS="$2"; shift 2 ;;
    --notes-file)    [ $# -ge 2 ] || die "--notes-file needs a value"; NOTES_FILE="$2"; shift 2 ;;
    --assets-dir)    [ $# -ge 2 ] || die "--assets-dir needs a value"; ASSETS_DIR="$2"; shift 2 ;;
    --store-schema)  [ $# -ge 2 ] || die "--store-schema needs a value"; STORE_SCHEMA="$2"; shift 2 ;;
    --min-updater)   [ $# -ge 2 ] || die "--min-updater needs a value"; MIN_UPDATER="$2"; shift 2 ;;
    --version)       [ $# -ge 2 ] || die "--version needs a value"; VERSION="$2"; shift 2 ;;
    --reissue)       REISSUE=1; shift ;;
    --allow-dirty)   ALLOW_DIRTY=1; shift ;;
    -h|--help)       usage; exit 0 ;;
    *)               die "unknown option $1 (see --help)" ;;
  esac
done

case "$CHANNEL" in
  stable|beta) ;;
  "") die "no channel: pass --channel stable|beta (or set MLC_CHANNEL)" ;;
  *) die "channel must be stable or beta, not '$CHANNEL' (dev builds have no feed)" ;;
esac
case "$EXPIRES_DAYS" in ''|*[!0-9]*) die "--expires-days needs a whole number" ;; esac
[ "$(uname -s)" = "Darwin" ] || die "releases are built on macOS (this is $(uname -s))"

HOST_PLATFORM=""
case "$(uname -m)" in
  arm64|aarch64) HOST_PLATFORM="macos-aarch64" ;;
  x86_64)        HOST_PLATFORM="macos-x86_64" ;;
  *) die "unsupported machine $(uname -m)" ;;
esac
PLATFORM="${MLC_PLATFORM:-$HOST_PLATFORM}"
[ "$PLATFORM" = "$HOST_PLATFORM" ] || die "this machine builds $HOST_PLATFORM releases; $PLATFORM would need a cross build, which is not supported"

KEY="${MLC_RELEASE_KEY:-}"
[ -n "$KEY" ] || die "MLC_RELEASE_KEY is not set: it names the release secret key file (make one with: mlc-release keygen --out <file>)"
[ -f "$KEY" ] || die "MLC_RELEASE_KEY=$KEY is not a file"

TRUSTED="${MLC_RELEASE_TRUSTED:-$ROOT/release/trusted-keys.json}"
[ -f "$TRUSTED" ] || die "$TRUSTED not found"
OUT="${OUT:-$TARGET_DIR/release-feed}"
FEED="$OUT/$CHANNEL/$PLATFORM"

if [ -n "$NOTES_FILE" ]; then [ -f "$NOTES_FILE" ] || die "--notes-file $NOTES_FILE not found"; fi
if [ -z "$ASSETS_DIR" ] && [ -d "$ROOT/release/assets" ]; then ASSETS_DIR="$ROOT/release/assets"; fi
if [ -n "$ASSETS_DIR" ]; then [ -d "$ASSETS_DIR" ] || die "assets directory $ASSETS_DIR not found"; fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/malachite-release.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# Pull one top-level string value out of the pretty JSON `mlc-release --json` prints.
json_str() { sed -n "s/^ *\"$1\": *\"\\([^\"]*\\)\".*/\\1/p" | head -n 1; }

# ── the commit this release is built from ───────────────────────────────────────────────────────────────────
cd "$ROOT"
if [ "$REISSUE" -eq 0 ]; then
  git rev-parse --git-dir >/dev/null 2>&1 || die "not a git checkout: the release commit comes from git"
  COMMIT="$(git rev-parse --short=12 HEAD)"
  if [ -n "$(git status --porcelain --ignore-submodules=dirty)" ]; then
    if [ "$ALLOW_DIRTY" -eq 1 ]; then
      note "warning: the working tree has uncommitted changes; commit $COMMIT does not describe these binaries"
    else
      die "the working tree has uncommitted changes, so commit $COMMIT would not describe the binaries (commit first, or pass --allow-dirty)"
    fi
  fi
  # Fail early, before a long build, if this version has already been assembled (published files are immutable).
  WS_VERSION="$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)".*/\1/p;}' "$ROOT/Cargo.toml" 2>/dev/null | head -n 1)"
  if [ -n "$WS_VERSION" ] && [ -e "$FEED/files/$WS_VERSION" ]; then
    die "$FEED/files/$WS_VERSION already exists: published files are immutable. Bump the version in Cargo.toml, or use --reissue --version $WS_VERSION to refresh only the dates"
  fi
  export MLC_GIT_COMMIT="$COMMIT"
  export MLC_CHANNEL="$CHANNEL"
  note "building $CHANNEL / $PLATFORM from commit $COMMIT"
else
  [ -n "$VERSION" ] || die "--reissue needs --version <the version whose files to re-issue>"
  case "$VERSION" in *[!0-9A-Za-z.+-]*|"") die "--version looks wrong: $VERSION" ;; esac
  note "re-issuing $VERSION on $CHANNEL / $PLATFORM from the published files (no build, no codesign)"
fi

# ── the signing tool ───────────────────────────────────────────────────────────────────────────────────────
if [ -n "${MLC_RELEASE_TOOL:-}" ]; then
  TOOL="$MLC_RELEASE_TOOL"
  [ -x "$TOOL" ] || die "MLC_RELEASE_TOOL=$TOOL is not an executable"
else
  note "building mlc-release (feature sign)"
  cargo build --release -p mlc-release --features sign
  TOOL="$TARGET_DIR/release/mlc-release"
  [ -x "$TOOL" ] || die "$TOOL was not produced"
fi

ASSET_ARGS=()
MANIFEST_ARGS=()
if [ "$REISSUE" -eq 0 ]; then
  # ── build ────────────────────────────────────────────────────────────────────────────────────────────────
  cargo build --release -p mlc-daemon -p mlc-cli -p mlc-ui-app -p mlc-subzero
  mkdir -p "$WORK/bin"
  for name in $BINS; do
    [ -f "$TARGET_DIR/release/$name" ] || die "cargo did not produce $TARGET_DIR/release/$name"
    # Signed copies: target/release keeps exactly what cargo built.
    cp "$TARGET_DIR/release/$name" "$WORK/bin/$name"
    chmod 755 "$WORK/bin/$name"
  done

  # ── codesign BEFORE hashing (same identity logic as script/sign-dev.sh) ──────────────────────────────────────
  command -v codesign >/dev/null 2>&1 || die "codesign not found (xcode-select --install)"
  IDENTITY="${MLC_SIGN_IDENTITY:-Malachite Release}"
  ID_PREFIX="${MLC_SIGN_ID_PREFIX:-dev.malachite}"
  SIGN_WITH="-"
  # `find-identity` without -v also lists untrusted self-signed identities, which codesign can still use.
  if security find-identity -p codesigning 2>/dev/null | grep -Fq "\"$IDENTITY\""; then
    SIGN_WITH="$IDENTITY"
    note "code-signing with identity \"$IDENTITY\""
  else
    note "warning: no code-signing identity \"$IDENTITY\" in the keychain: signing ad hoc (macOS may re-ask for privacy approvals after each update; see script/sign-dev.sh for how to make a stable identity)"
  fi
  for name in $BINS; do
    codesign --force --sign "$SIGN_WITH" --identifier "$ID_PREFIX.$name" --timestamp=none "$WORK/bin/$name"
    codesign --verify "$WORK/bin/$name" || die "codesign --verify failed for $name"
  done
  BIN_DIR="$WORK/bin"

  # ── the database schema this mlcd writes ─────────────────────────────────────────────────────────────────
  if [ -z "$STORE_SCHEMA" ]; then
    # Counted from the source, never by running the freshly built mlcd (it could touch the real data dir).
    # Counts the entries of `pub(crate) const MIGRATIONS: &[&str] = &[V1, V2, ...];`.
    STORE_SCHEMA="$(sed -n 's/^.*const MIGRATIONS[^=]*=[^[]*\[\(.*\)\];.*$/\1/p' "$ROOT/crates/mlc-store/src/schema.rs" | head -n 1 | tr ',' '\n' | grep -c '[A-Za-z0-9_]' || true)"
  fi
  case "$STORE_SCHEMA" in ''|*[!0-9]*|0) die "could not work out the database schema version: pass --store-schema N" ;; esac
  note "database schema $STORE_SCHEMA"
  MANIFEST_ARGS+=(--store-schema "$STORE_SCHEMA")
else
  FILES="$FEED/files/$VERSION"
  [ -d "$FILES/bin" ] || die "$FILES/bin not found: nothing published under that version in $FEED"
  BIN_DIR="$FILES/bin"
  if [ -d "$FILES/assets" ]; then ASSETS_DIR="$FILES/assets"; else ASSETS_DIR=""; fi
  [ -f "$FEED/release.json" ] || die "$FEED/release.json not found: a re-issue needs the previous manifest for its notes and schema"
  # The old manifest supplies notes, store schema and min_updater; the new one is built from the files.
  cp "$FEED/release.json" "$WORK/previous-release.json"
  MANIFEST_ARGS+=(--reuse "$WORK/previous-release.json")
  [ -z "$STORE_SCHEMA" ] || MANIFEST_ARGS+=(--store-schema "$STORE_SCHEMA")
fi

if [ -n "$ASSETS_DIR" ]; then ASSET_ARGS+=(--assets-dir "$ASSETS_DIR"); fi
[ -z "$NOTES_FILE" ] || MANIFEST_ARGS+=(--notes-file "$NOTES_FILE")
[ -z "$MIN_UPDATER" ] || MANIFEST_ARGS+=(--min-updater "$MIN_UPDATER")

# ── manifest (built into a scratch directory; the feed's own manifest is replaced only after verification) ──
mkdir -p "$WORK/feed"
"$TOOL" manifest --bin-dir "$BIN_DIR" ${ASSET_ARGS[@]+"${ASSET_ARGS[@]}"} --channel "$CHANNEL" --platform "$PLATFORM" \
  --expires-days "$EXPIRES_DAYS" ${MANIFEST_ARGS[@]+"${MANIFEST_ARGS[@]}"} --out "$WORK/feed" --json > "$WORK/manifest.out"
VERSION_BUILT="$(json_str version < "$WORK/manifest.out")"
[ -n "$VERSION_BUILT" ] || die "mlc-release manifest did not report a version"
if [ "$REISSUE" -eq 1 ] && [ "$VERSION_BUILT" != "$VERSION" ]; then
  die "the files under files/$VERSION are version $VERSION_BUILT"
fi
VERSION="$VERSION_BUILT"

# ── sign ─────────────────────────────────────────────────────────────────────────────────────────────────────
"$TOOL" sign --key "$KEY" "$WORK/feed/release.json"

# ── assemble the feed tree ─────────────────────────────────────────────────────────────────────────────────────
mkdir -p "$FEED"
if [ "$REISSUE" -eq 0 ]; then
  [ ! -e "$FEED/files/$VERSION" ] || die "$FEED/files/$VERSION already exists: published files are immutable. Bump the version in Cargo.toml, or use --reissue to refresh only the dates"
  mkdir -p "$FEED/files/$VERSION/bin"
  for name in $BINS; do
    cp "$BIN_DIR/$name" "$FEED/files/$VERSION/bin/$name"
    chmod 755 "$FEED/files/$VERSION/bin/$name"
  done
  if [ -n "$ASSETS_DIR" ]; then
    mkdir -p "$FEED/files/$VERSION/assets"
    # Copy exactly what the manifest lists (no .DS_Store and such).
    (cd "$ASSETS_DIR" && find . -type f ! -name .DS_Store -print) | while IFS= read -r rel; do
      rel="${rel#./}"
      mkdir -p "$FEED/files/$VERSION/assets/$(dirname "$rel")"
      cp "$ASSETS_DIR/$rel" "$FEED/files/$VERSION/assets/$rel"
      chmod 644 "$FEED/files/$VERSION/assets/$rel"
    done
  fi
fi
# Verify the candidate exactly as an updater would, against the keys the binaries embed, BEFORE it replaces the
# manifest of the tree (a failed re-issue leaves the previous, still valid, manifest in place).
note "verifying the release against $TRUSTED"
if ! "$TOOL" verify "$WORK/feed" --files "$FEED/files/$VERSION" --trusted "$TRUSTED"; then
  die "the release does not verify. Is the public half of the signing key in $TRUSTED (mlc-release keygen --append-trusted)? Nothing was published; the files are in $FEED/files/$VERSION"
fi
# The manifest goes last: it is the freshness anchor clients fetch first. (Copy next to it, then rename.)
rm -f "$FEED/release.json.asc" "$FEED/SHA256SUMS" "$FEED/SHA256SUMS.asc"
cp "$WORK/feed/release.json.sig" "$FEED/release.json.sig.new"
cp "$WORK/feed/release.json" "$FEED/release.json.new"
mv "$FEED/release.json.sig.new" "$FEED/release.json.sig"
mv "$FEED/release.json.new" "$FEED/release.json"
"$TOOL" verify "$FEED" --trusted "$TRUSTED" >/dev/null || die "the assembled tree at $FEED does not verify (this is a bug in release.sh)"

# ── GPG companions for humans and packagers (never a trust anchor inside the app) ────────────────────────────────
if [ -n "${MLC_GPG_KEY:-}" ]; then
  command -v gpg >/dev/null 2>&1 || die "MLC_GPG_KEY is set but gpg is not installed"
  note "writing GPG signatures with key $MLC_GPG_KEY"
  gpg --batch --yes --armor --detach-sign --local-user "$MLC_GPG_KEY" --output "$FEED/release.json.asc" "$FEED/release.json"
  (cd "$FEED" && find release.json release.json.sig files -type f -print | LC_ALL=C sort | while IFS= read -r f; do shasum -a 256 "$f"; done > SHA256SUMS)
  gpg --batch --yes --armor --detach-sign --local-user "$MLC_GPG_KEY" --output "$FEED/SHA256SUMS.asc" "$FEED/SHA256SUMS"
  gpg --verify "$FEED/release.json.asc" "$FEED/release.json" 2>/dev/null || die "gpg could not verify its own signature on release.json"
  (cd "$FEED" && shasum -a 256 -c SHA256SUMS >/dev/null) || die "SHA256SUMS does not match the tree"
fi

echo
note "done: $FEED"
note "release $VERSION ($CHANNEL / $PLATFORM) is assembled and verified. NOTHING was published."
note "to publish: upload files/$VERSION first, then release.json.sig and release.json last (docs/RELEASING.md)"
