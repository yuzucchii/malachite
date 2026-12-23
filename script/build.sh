#!/usr/bin/env bash
# Build Malachite for Linux, Windows and macOS (docs/BUILDING.md). Results go to dist/<platform>/ with their SHA256SUMS.
#
#   script/build.sh linux            # mlcd, mlc and the app, in Docker
#   script/build.sh windows          # malachite.exe, in Docker
#   script/build.sh linux windows    # both at the same time
#   script/build.sh mac              # mlcd, mlc, subzero and the app; only on a Mac
#   script/build.sh check            # cargo check of everything, tests included
#   script/build.sh test [crate…]    # the tests that run on Linux
#
# On Windows run it from Git Bash, or as script\build.ps1 from PowerShell. CARGO_BUILD_JOBS limits the compiler's jobs.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
die() { echo "build.sh: $*" >&2; exit 1; }
[ $# -gt 0 ] || { sed -n '2,12p' "$0"; exit 2; }
[ -f gpui/Cargo.toml ] || die "gpui/ is empty: run \"git submodule update --init\" first"

IMAGE=malachite-build
VOLUMES=(-v malachite_work:/work -v malachite_cargo_registry:/usr/local/cargo/registry -v malachite_cargo_git:/usr/local/cargo/git)
# Git Bash turns /work into a Windows path unless told not to; Docker Desktop wants D:/…, not /d/….
export MSYS_NO_PATHCONV=1
HOST_ROOT="$ROOT"
if command -v cygpath >/dev/null 2>&1; then HOST_ROOT="$(cygpath -m "$ROOT")"; fi

image() { docker build -q --target "$1" -t "$IMAGE:$1" "$HOST_ROOT/script/build" >/dev/null; }

in_container() { # in_container <image> <step…>
  local target="$1"; shift
  docker run --rm -i "${VOLUMES[@]}" -v "$HOST_ROOT/dist:/dist" ${CARGO_BUILD_JOBS:+-e "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS"} \
    "$IMAGE:$target" bash /work/src/script/build/container.sh "$@"
}

sync() { # what git tracks and what is new, without what it ignores
  image linux
  git ls-files -z -co --exclude-standard | while IFS= read -r -d '' f; do [ ! -e "$f" ] || printf '%s\0' "$f"; done \
    | tar --null -T - -cf - \
    | docker run --rm -i "${VOLUMES[@]}" -v "$HOST_ROOT/script/build/container.sh:/container.sh:ro" "$IMAGE:linux" bash /container.sh sync
}

shaders() { # the compiled shaders must belong to shaders.hlsl; only Windows can make new ones
  local now; now="$(sha256sum gpui/crates/gpui_renderer_d3d11/src/shaders.hlsl | cut -d' ' -f1)"
  [ "$now" = "$(tr -d '\r\n' < script/build/shaders/shaders.sha256)" ] && return
  command -v powershell.exe >/dev/null 2>&1 || die "shaders.hlsl changed: run script/build/compile-shaders.ps1 on Windows first"
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$HOST_ROOT/script/build/compile-shaders.ps1"
}

mac() {
  [ "$(uname -s)" = Darwin ] || die "the Mac programs are built on a Mac (Metal and Apple's SDK exist only there); this is $(uname -s)"
  cargo build --release --locked -p mlc-daemon -p mlc-cli -p mlc-subzero -p mlc-ui-app
  local out="${CARGO_TARGET_DIR:-target}/release"
  script/sign-dev.sh "$out"/{mlcd,mlc,subzero,malachite,malachite-ui}
  mkdir -p dist/mac
  cp "$out"/{mlcd,mlc,subzero,malachite,malachite-ui} dist/mac/
  (cd dist/mac && shasum -a 256 mlcd mlc subzero malachite malachite-ui > SHA256SUMS)
}

case "$1" in
  check) sync; in_container linux check; exit ;;
  test) shift; sync; in_container linux test "$@"; exit ;;
esac
for p in "$@"; do case "$p" in linux|windows|mac) ;; *) die "unknown platform $p" ;; esac; done
[[ " $* " != *" windows "* ]] || shaders
if [[ " $* " == *" linux "* || " $* " == *" windows "* ]]; then sync; fi
jobs=()
for p in "$@"; do
  case "$p" in
    mac) mac ;;
    *) image "$p"; in_container "$p" "$p" & jobs+=($!) ;;
  esac
done
for j in "${jobs[@]:-}"; do [ -z "$j" ] || wait "$j"; done
