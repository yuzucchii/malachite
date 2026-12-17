#!/usr/bin/env bash
# Sign the Malachite dev binaries (mlcd, mlc, malachite) with a STABLE code
# identity, so macOS privacy (TCC) approvals and Keychain access granted to
# them survive rebuilds.
#
#   script/sign-dev.sh              # sign target/debug/{mlcd,mlc,malachite}
#   script/sign-dev.sh --release    # sign target/release/...
#   script/sign-dev.sh path/to/bin… # sign explicit binaries
#
# Identity: the code-signing certificate named "Malachite Dev" in your
# keychain (override with MLC_SIGN_IDENTITY). Without it the binaries are
# signed ad hoc with a stable --identifier, which is better than nothing but
# macOS may still re-prompt after each rebuild (ad-hoc signatures change with
# the binary's hash). Instructions to create the identity are printed below.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IDENTITY="${MLC_SIGN_IDENTITY:-Malachite Dev}"
ID_PREFIX="${MLC_SIGN_ID_PREFIX:-dev.malachite}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
PROFILE="debug"
BINS=()

for arg in "$@"; do
  case "$arg" in
    --release) PROFILE="release" ;;
    --debug) PROFILE="debug" ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) BINS+=("$arg") ;;
  esac
done

if [[ ${#BINS[@]} -eq 0 ]]; then
  for name in mlcd mlc malachite; do
    BINS+=("$TARGET_DIR/$PROFILE/$name")
  done
fi

if ! command -v codesign >/dev/null 2>&1; then
  echo "error: codesign not found (install the Xcode command line tools: xcode-select --install)" >&2
  exit 1
fi

print_instructions() {
  cat <<EOF

No code-signing identity named "$IDENTITY" was found; signing ad hoc instead.
To get stable signatures (recommended), create a self-signed code-signing
certificate once:

  Option A, Keychain Access:
    1. Keychain Access → Certificate Assistant → Create a Certificate…
    2. Name: $IDENTITY    Identity Type: Self-Signed Root
       Certificate Type: Code Signing    → Create
    3. Re-run: script/sign-dev.sh

  Option B, command line:
    tmp=\$(mktemp -d) && cd "\$tmp"
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \\
      -keyout key.pem -out cert.pem -subj "/CN=$IDENTITY" \\
      -addext "keyUsage=critical,digitalSignature" \\
      -addext "extendedKeyUsage=critical,codeSigning"
    openssl pkcs12 -export -legacy -inkey key.pem -in cert.pem \\
      -out dev.p12 -passout pass:malachite     # drop -legacy on LibreSSL
    security import dev.p12 -k ~/Library/Keychains/login.keychain-db \\
      -P malachite -T /usr/bin/codesign
    cd - && rm -rf "\$tmp"
    script/sign-dev.sh

The certificate does not need to be trusted for codesign to use it.
EOF
}

# `find-identity` without -v also lists untrusted self-signed identities,
# which codesign can still use.
SIGN_WITH="-"
if security find-identity -p codesigning 2>/dev/null | grep -Fq "\"$IDENTITY\""; then
  SIGN_WITH="$IDENTITY"
  echo "Signing with identity \"$IDENTITY\""
else
  print_instructions
  echo
  echo "Signing ad hoc (identifier prefix $ID_PREFIX)"
fi

signed=0
for bin in "${BINS[@]}"; do
  if [[ ! -f "$bin" ]]; then
    echo "skip: $bin (not built)"
    continue
  fi
  name="$(basename "$bin")"
  ident="$ID_PREFIX.$name"
  codesign --force --sign "$SIGN_WITH" --identifier "$ident" --timestamp=none "$bin"
  echo "signed: $bin ($ident)"
  codesign -dv "$bin" 2>&1 | grep -E '^(Identifier|Authority|Signature)=' | sed 's/^/    /' || true
  signed=$((signed + 1))
done

if [[ $signed -eq 0 ]]; then
  echo "nothing signed: build first (cargo build -p mlc-daemon -p mlc-cli -p mlc-ui-app)" >&2
  exit 1
fi
