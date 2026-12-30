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

# Each build of all the tests leaves some 40 GB of programs and cargo takes none away. The volume shares its disk with every other
# container, and a database stops when that disk is full.
make_room() {
  local used free
  used="$({ du -s --block-size=1G /work/target 2>/dev/null || true; } | cut -f1)"
  if [ "${used:-0}" -gt "${MLC_BUILD_MAX_GB:-150}" ]; then
    echo "the builds take $used GB: taking away those of our own crates"
    (cd "$SRC" && CARGO_TARGET_DIR=/work/target cargo clean --offline --locked --workspace)
  fi
  free="$(df --output=avail --block-size=1G /work | tail -1 | tr -d ' ')"
  [ "$free" -ge 60 ] || { echo "only $free GB are free on Docker's disk: not building" >&2; exit 1; }
}

case "${1:?}" in linux|engine|windows|check|test) make_room ;; esac

case "${1:?sync | linux | engine | windows | pack-windows | check | test}" in
  sync)
    new="$(mktemp -d /work/src.XXXXXX)"; chmod 755 "$new"; trap 'rm -rf "$new"' EXIT
    mkdir -p "$SRC"
    tar xf - -C "$new"
    # By content, so an unchanged file keeps its time and cargo rebuilds only what changed.
    rsync -r --links --perms --checksum --delete "$new/" "$SRC/"
    ;;
  linux|engine) # engine: without the app, for the Linux the Windows app brings
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX" CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
    app=(-p mlc-ui-app --bin malachite-ui); [ "$1" = linux ] || app=()
    cargo build --release --locked -p mlc-daemon --bin mlcd -p mlc-cli --bin mlc -p mlc-subzero --bin subzero "${app[@]}"
    mkdir -p /dist/linux
    cp /work/target/release/{mlcd,mlc,subzero} /dist/linux/
    [ "$1" = linux ] || exit 0
    cp /work/target/release/malachite-ui /dist/linux/malachite
    pack linux mlcd mlc subzero malachite
    ;;
  windows)
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/wintarget GPUI_SHADERS_DIR="$SRC/script/build/shaders" CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
    x86_64-w64-mingw32-windres -I script/build script/build/malachite.rc -O coff -o /work/malachite-res.o
    # The icon and the version go into the program only, so the dependencies keep their build.
    cargo rustc --release --locked --target x86_64-pc-windows-gnu -p mlc-ui-app --bin malachite-ui -- \
      -C link-arg=/work/malachite-res.o -C link-arg=-Wl,--subsystem,windows
    mkdir -p /dist/windows
    # Windows lets nobody write over a program that runs, but it can be moved aside. The next build takes that one away.
    rm -f /dist/windows/malachite-running.exe /dist/windows/malachite.exe 2>/dev/null || true
    [ ! -e /dist/windows/malachite.exe ] || mv -f /dist/windows/malachite.exe /dist/windows/malachite-running.exe
    cp /work/wintarget/x86_64-pc-windows-gnu/release/malachite-ui.exe /dist/windows/malachite.exe
    ;;
  pack-windows)
    # Sorted, without times: the same programs give the same checksum, and the app installs the engine only when it changed.
    stage="$(mktemp -d)"; chmod 755 "$stage"; trap 'rm -rf "$stage"' EXIT
    cp /dist/linux/{mlcd,mlc,subzero} "$SRC"/script/build/wsl/* "$stage/"
    (cd "$stage" && sed -i 's/\r$//' ./*.sh ./*.conf ./*.service && chmod 755 mlcd mlc subzero install.sh)
    tar -C "$stage" --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf /dist/windows/malachite-engine.tar .
    cd /dist/windows && sha256sum malachite-engine.tar > malachite-engine.sha256
    pack windows malachite.exe malachite-engine.tar malachite-engine.sha256 malachite-linux.tar
    ;;
  check)
    cd "$SRC"
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX"
    cargo check --locked -p mlc-engine -p mlc-daemon -p mlc-cli -p mlc-subzero -p mlc-ui-app --all-targets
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
    # Sub-zero's tests end what they take for leftovers, the ADK runners of other tests too (docs/DECISIONS.md 518): last, alone.
    in_order=(); for c in "${crates[@]}"; do [ "$c" = mlc-subzero ] || in_order+=("$c"); done
    [[ " ${crates[*]} " != *" mlc-subzero "* ]] || in_order+=(mlc-subzero)
    for c in "${in_order[@]}"; do
      [ "$c" != mlc-subzero ] || wait
      (dir="$SRC/crates/$c"
       # A shell on a terminal wants to know who it is for.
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
