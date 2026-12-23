#!/usr/bin/env bash
# Runs inside the build image. `sync` reads a tar of the sources on stdin; the others work on that copy in /work/src.
set -euo pipefail
SRC=/work/src
export RUSTFLAGS_LINUX="-C link-arg=-fuse-ld=mold"

pack() { # pack <platform dir> <file…>: checksums beside the files
  cd "/dist/$1"; shift
  sha256sum "$@" > SHA256SUMS
  ls -l "$@"
}

case "${1:?sync | linux | windows | check | test}" in
  sync)
    new="$(mktemp -d /work/src.XXXXXX)"; chmod 755 "$new"; trap 'rm -rf "$new"' EXIT
    mkdir -p "$SRC"
    tar xf - -C "$new"
    # By content, so an unchanged file keeps its time and cargo rebuilds only what changed.
    rsync -r --links --perms --checksum --delete "$new/" "$SRC/"
    ;;
  linux)
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX" CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
    cargo build --release --locked -p mlc-daemon --bin mlcd -p mlc-cli --bin mlc -p mlc-ui-app --bin malachite-ui
    mkdir -p /dist/linux
    cp /work/target/release/{mlcd,mlc} /dist/linux/
    cp /work/target/release/malachite-ui /dist/linux/malachite
    pack linux mlcd mlc malachite
    ;;
  windows)
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/wintarget GPUI_SHADERS_DIR="$SRC/script/build/shaders" CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
    x86_64-w64-mingw32-windres -I script/build script/build/malachite.rc -O coff -o /work/malachite-res.o
    # The icon and the version go into the program only, so the dependencies keep their build.
    cargo rustc --release --locked --target x86_64-pc-windows-gnu -p mlc-ui-app --bin malachite-ui -- \
      -C link-arg=/work/malachite-res.o -C link-arg=-Wl,--subsystem,windows
    mkdir -p /dist/windows
    cp /work/wintarget/x86_64-pc-windows-gnu/release/malachite-ui.exe /dist/windows/malachite.exe
    pack windows malachite.exe
    ;;
  check)
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX"
    cargo check --locked -p mlc-daemon -p mlc-cli -p mlc-ui-app --all-targets
    ;;
  test)
    # test <crate…>: all the test programs are built once, then they run side by side. (One `cargo test -p` per crate
    # builds each crate again with other features.)
    cd "$SRC"; shift
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX"
    crates=("$@")
    [ ${#crates[@]} -gt 0 ] || crates=(mlc-protocol mlc-store mlc-client mlc-ui-theme mlc-ui-scroll mlc-ui-kit mlc-ui-workspace mlc-ui-state mlc-ui-system mlc-ui-nav mlc-ui-chat mlc-ui-kdl mlc-ui-app)
    logs="$(mktemp -d)"; chmod 755 "$logs"
    # Not under /tmp, where agents may write: a test that says "not in the home folder" would mean nothing.
    homes=/work/target/homes; rm -rf "$homes"; mkdir -p "$homes"
    cargo test --locked --no-run "${crates[@]/#/--package=}" 2>&1 | tee "$logs/build"
    # As an ordinary user: root opens folders that a test has locked.
    user=(setpriv --reuid=1000 --regid=1000 --clear-groups)
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="${user[*]}" CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
    install -d /work/target/tmp && chown -R 1000:1000 /work/target/tmp
    for c in "${crates[@]}"; do
      (dir="$SRC/crates/$c"
       # This user is in no passwd file, and a shell on a terminal wants to know who it is for.
       export USER=builder SHELL=/bin/sh HOME="$homes/$c" MLC_HOME="$logs/home-$c" CARGO_MANIFEST_DIR="$dir" CARGO_PKG_NAME="$c"
       cd "$dir"
       # Eight programs of a crate at a time: the daemon has more than a hundred, and most of them wait.
       mkdir "$logs/$c.parts"
       sed -nE "s/^ *Executable .*\((.*\/$c\/.*)\)$/\1/p" "$logs/build" | xargs -r -P 8 -I{} bash -c '
         name="$(basename "$1")"; out="$0/$name"; shift 1
         export HOME="$HOME/$name" MLC_HOME="$MLC_HOME/$name"; install -d -o 1000 -g 1000 "$HOME" "$MLC_HOME"
         "$@" --test-threads=6 > "$out" 2>&1' "$logs/$c.parts" {} "${user[@]}" {} && ok=1 || ok=0
       cat "$logs/$c.parts"/* > "$logs/$c.log"
       [ $ok = 0 ] || touch "$logs/$c.ok") &
    done
    wait
    failed=0
    for c in "${crates[@]}"; do
      passed="$(grep -c '^test .* ok$' "$logs/$c.log" || true)"
      echo "$c: $passed passed, $(grep -c '^test .*FAILED$' "$logs/$c.log" || true) failed"
      [ "$passed" -gt 0 ] || { failed=1; echo "$c: no test ran"; }
      [ -e "$logs/$c.ok" ] || { failed=1; grep -E '^test .*FAILED|panicked at|^error' -A4 "$logs/$c.log" | cut -c1-300 | head -120; }
    done
    echo "documentation examples:"
    HOME="$homes/docs" cargo test --locked --doc "${crates[@]/#/--package=}" > "$logs/docs" 2>&1 || { failed=1; grep -E '^test .*FAILED|^error' -A4 "$logs/docs" | cut -c1-300 | head -60; }
    echo "  $(grep -c '^test .* ok$' "$logs/docs" || true) passed"
    exit $failed
    ;;
  *) echo "unknown step $1" >&2; exit 2 ;;
esac
