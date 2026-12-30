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

took=""
stage() { # stage <name> <command…>: how long each one took is said at the end, also of a run that failed
  local name="$1" from=$SECONDS; shift
  "$@"
  took+="  $name $((SECONDS - from)) s"
}

# Each build with another choice of crates leaves programs of its own and cargo takes none away. The volume shares its disk with
# every other container, and a database stops when that disk is full.
make_room() {
  local free code=0
  exec 9>/work/building.lock
  # Every build has a share of the lock until it ends; parts are taken away only while there is no other one.
  if flock -n 9; then
    python3 "$SRC/script/build/make-room.py" "${MLC_BUILD_MAX_GB:-150}" "${MLC_BUILD_KEEP_GB:-100}" || code=$?
    if [ $code = 3 ]; then
      echo "that is not enough: taking away all of our own crates"
      (cd "$SRC" && CARGO_TARGET_DIR=/work/target cargo clean --offline --locked --workspace)
    fi
  fi
  flock -s 9
  free="$(df --output=avail --block-size=1G /work | tail -1 | tr -d ' ')"
  [ "$free" -ge 60 ] || { echo "only $free GB are free on Docker's disk: not building" >&2; exit 1; }
}

with_dependants() { # with_dependants <crate…>: these and every crate that uses one of them
  cargo metadata --no-deps --locked --offline --format-version 1 | python3 -c '
import json, sys
uses = {p["name"]: {d["name"] for d in p["dependencies"]} for p in json.load(sys.stdin)["packages"]}
found = set(sys.argv[1:])
while more := {name for name, used in uses.items() if used & found} - found:
    found |= more
print(*sorted(found))' "$@"
}

tests=/work/target/tests # what test-build built, and how long each program took the last time
homes=/work/target/homes # not under /tmp, where agents may write: a test that says "not in the home folder" would mean nothing
threads=6                # of one test program

test_build() { # all at once: one `cargo test -p` per crate builds each crate again with other features
  rm -f "$tests/programs"; touch "$tests/started"
  cargo test --locked --no-run "${crates[@]/#/--package=}" 2>&1 | tee "$tests/build"
  sed -nE 's|^ *Executable .*\((/.*/build/([^/]+)/.*)\)$|\2 \1|p' "$tests/build" > "$tests/programs"
  [ "$(grep -c "^ *Executable " "$tests/build")" = "$(wc -l < "$tests/programs")" ] || { echo "cargo names its programs in a way that container.sh does not know" >&2; rm "$tests/programs"; exit 1; }
}

# As an ordinary user: root opens folders that a test has locked.
as_user() {
  user=(setpriv --reuid=1000 --regid=1000 --clear-groups)
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="${user[*]}" CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
  install -d /work/target/tmp && chown -R 1000:1000 /work/target/tmp
}

run_program() { # run_program <crate> <program>
  local name="${2##*/}" code=0 count used TIMEFORMAT='%R %U %S'
  local out="$logs/$1/$name"
  # A shell on a terminal wants to know who it is for.
  export USER=builder SHELL=/bin/sh HOME="$homes/$1/$name" MLC_HOME="$logs/home-$1/$name" CARGO_MANIFEST_DIR="$SRC/crates/$1" CARGO_PKG_NAME="$1"
  install -d -o 1000 -g 1000 "$HOME" "$MLC_HOME"
  cd "$CARGO_MANIFEST_DIR"
  { time "${user[@]}" "$2" --test-threads=$threads > "$out" 2>&1 < /dev/null 8>&- 9>&-; } 2> "$logs/time.$name" || code=$?
  count="$(sed -nE 's/^running ([0-9]+) tests?$/\1/p' "$out" | head -1)"
  # The last line: before it bash names the signal that ended a program.
  used="$(awk 'END { printf "%.1f %.1f", $1, $2 + $3 }' "$logs/time.$name")"
  echo "$1/${name%-*} ${used:-0 0} ${count:-0} $code $1 $name" >> "$logs/done"
}

run_queue() { # reads "<crate> <program>". Together they have as many threads as there are cores: a test with a time limit needs its core.
  local crate program weight cores; cores="$(nproc)"
  mkfifo "$logs/free"; exec 8<>"$logs/free"; rm "$logs/free"
  printf '%*s' "$cores" '' >&8
  # The longest first, so that none of them runs on alone at the end. What has no time yet may be long.
  while read -r _ weight crate program; do
    IFS= read -rN "$weight" -u 8
    { run_program "$crate" "$program" || true; printf '%*s' "$weight" '' >&8; } &
  done < <(awk -v most="$((threads < cores ? threads : cores))" '
    FILENAME == ARGV[1] { time[$1] = $2; count[$1] = $4; next }
    { key = $2; sub(/.*\//, "", key); sub(/-[0-9a-f]+$/, "", key); key = $1 "/" key
      weight = key in count && count[key] < most ? count[key] : most
      print (key in time ? time[key] : 1e9), (weight < 1 ? 1 : weight), $0 }' "$tests/took" - | sort -k1,1nr)
  wait
  exec 8>&-
}

test_run() {
  local crate names program code
  [ -s "$tests/programs" ] || { echo "no tests are built: test-build first" >&2; exit 1; }
  [ -z "$(find "$SRC" -newer "$tests/started" -print -quit)" ] || { echo "the sources changed after the tests were built: test-build again" >&2; exit 1; }
  [ ${#crates[@]} -gt 0 ] || mapfile -t crates < <(cut -d' ' -f1 "$tests/programs" | sort -u)
  logs="$(mktemp -d)"; chmod 755 "$logs"
  rm -rf "$homes"; mkdir -p "$homes" "${crates[@]/#/$logs/}"
  touch "$tests/took" "$logs/done"
  as_user
  names=" ${crates[*]} "
  # Sub-zero's tests end what they take for leftovers, the ADK runners of other tests too (docs/DECISIONS.md 518): last, alone.
  awk -v names="$names" 'index(names, " " $1 " ")' "$tests/programs" > "$logs/wanted"
  awk '$1 != "mlc-subzero"' "$logs/wanted" | run_queue
  awk '$1 == "mlc-subzero"' "$logs/wanted" | run_queue
  awk '{ last[$1] = $1 " " $2 " " $3 " " $4 } END { for (key in last) print last[key] }' "$tests/took" "$logs/done" > "$tests/took.new"
  mv "$tests/took.new" "$tests/took"

  while read -r _ _ _ _ code crate program; do
    [ "$code" != 0 ] || continue
    failed=1
    printf '== %s: %s ended with %s\n' "$crate" "$program" "$code"
    grep -vE '^test .* ok$' "$logs/$crate/$program" | cut -c1-600 | tail -400 || true
    # The names stand alone in the second list of failures.
    names="$(awk -v crate="$crate" '/^failures:$/ { names = "" } /^    [^ ]+$/ { names = names "  " crate ": " $1 "\n" } END { printf "%s", names }' "$logs/$crate/$program")"
    failures+="${names:-  $crate: $program ended with $code and named no test}"$'\n'
  done < "$logs/done"
  [ "$(wc -l < "$logs/done")" = "$(wc -l < "$logs/wanted")" ] || { failed=1; failures+="  not every test program was run"$'\n'; }
  for crate in "${crates[@]}"; do
    { cat "$logs/$crate"/* 2>/dev/null || true; } | awk -v crate="$crate" '
      /^test result: / { passed += $4; failed += $6; ignored += $8 }
      END { printf "%s: %d passed, %d failed, %d ignored\n", crate, passed, failed, ignored; exit !passed }' \
      || { failed=1; failures+="  $crate: no test ran"$'\n'; }
  done
}

test_doc() {
  local out; out="$(mktemp)"
  as_user
  if ! HOME="$homes/docs" cargo test --locked --doc "${crates[@]/#/--package=}" > "$out" 2>&1; then
    failed=1
    grep -E '^test .*FAILED|^error' -A4 "$out" | cut -c1-300 | head -60 || true
    failures+="$(grep -E '^test .*FAILED$' "$out" || echo "  the documentation examples")"$'\n'
  fi
  echo "documentation examples: $(grep -c '^test .* ok$' "$out" || true) passed"
}

report() {
  [ -z "$failures" ] || printf 'failed:\n%s' "$failures"
  [ -z "$took" ] || echo "time:$took"
}

case "${1:?}" in
  linux|engine|windows|windows-quick|check|test|test-build|test-doc) stage "making room" make_room ;;
  test-run) exec 9>/work/building.lock; flock -s 9 ;; # a cleaning would take the programs away
esac

case "${1:?sync | linux | engine | windows | windows-quick | pack-windows | check | test | test-build | test-run | test-doc}" in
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
  windows|windows-quick)
    cd "$SRC"; to="/dist/$1" profile=release; [ "$1" = windows ] || profile=quick
    export CARGO_TARGET_DIR=/work/wintarget GPUI_SHADERS_DIR="$SRC/script/build/shaders" CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
    x86_64-w64-mingw32-windres -I script/build script/build/malachite.rc -O coff -o /work/malachite-res.o
    # The icon and the version go into the program only, so the dependencies keep their build.
    cargo rustc --profile "$profile" --locked --target x86_64-pc-windows-gnu -p mlc-ui-app --bin malachite-ui -- \
      -C link-arg=/work/malachite-res.o -C link-arg=-Wl,--subsystem,windows
    mkdir -p "$to"
    # Windows lets nobody write over a program that runs, but it can be moved aside. The next build takes that one away.
    rm -f "$to"/malachite-running.exe "$to"/malachite.exe 2>/dev/null || true
    [ ! -e "$to/malachite.exe" ] || mv -f "$to/malachite.exe" "$to/malachite-running.exe"
    cp "/work/wintarget/x86_64-pc-windows-gnu/$profile/malachite-ui.exe" "$to/malachite.exe"
    ;;
  pack-windows)
    # A tar of the same programs and files is not made again. This script is one of them: it says how the tar is made.
    made=/dist/malachite-engine.made
    parts="$(cd "$SRC/script/build" && sha256sum /dist/linux/{mlcd,mlc,subzero} wsl/* container.sh)"
    if [ "$(cat "$made" 2>/dev/null)" != "$parts" ] || [ ! -e /dist/windows/malachite-engine.sha256 ] || [ ! -e /dist/windows/malachite-engine.tar ] || [ /dist/windows/malachite-engine.tar -nt "$made" ]; then
      rm -f "$made"
      stage="$(mktemp -d)"; chmod 755 "$stage"; trap 'rm -rf "$stage"' EXIT
      cp /dist/linux/{mlcd,mlc,subzero} "$SRC"/script/build/wsl/* "$stage/"
      (cd "$stage" && sed -i 's/\r$//' ./*.sh ./*.conf ./*.service && chmod 755 mlcd mlc subzero install.sh)
      # Sorted, without times: the same programs give the same checksum, and the app installs the engine only when it changed.
      tar -C "$stage" --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf /dist/windows/malachite-engine.tar .
      (cd /dist/windows && sha256sum malachite-engine.tar > malachite-engine.sha256)
      echo "$parts" > "$made"
    fi
    # The checksums of the two tars are known: to read them again takes longer than all the rest.
    cd /dist/windows
    { sha256sum malachite.exe; cat malachite-engine.sha256; sha256sum malachite-engine.sha256; tail -1 /dist/malachite-linux.made; } > SHA256SUMS
    ls -l malachite.exe malachite-engine.tar malachite-engine.sha256 malachite-linux.tar
    ;;
  check)
    # check [--dependants] <crate…>
    cd "$SRC"; shift
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX"
    crates=("$@")
    [ ${#crates[@]} -gt 0 ] || crates=(mlc-engine mlc-grok mlc-daemon mlc-cli mlc-subzero mlc-ui-app)
    if [ "${crates[0]}" = --dependants ]; then
      read -ra crates <<< "$(with_dependants "${crates[@]:1}")"
      echo "with those that use them: ${crates[*]}"
    fi
    cargo check --locked "${crates[@]/#/--package=}" --all-targets
    ;;
  test|test-build|test-run|test-doc)
    step="$1"; cd "$SRC"; shift
    export CARGO_TARGET_DIR=/work/target RUSTFLAGS="$RUSTFLAGS_LINUX"
    crates=("$@") failed=0 failures=""
    [ ${#crates[@]} -gt 0 ] || [ "$step" = test-run ] ||
      crates=(mlc-protocol mlc-store mlc-client mlc-grok mlc-ui-theme mlc-ui-scroll mlc-ui-kit mlc-ui-workspace mlc-ui-state mlc-ui-system mlc-ui-nav mlc-ui-chat mlc-ui-kdl mlc-ui-app)
    mkdir -p "$tests"
    trap report EXIT
    case "$step" in test|test-build) stage "building" test_build ;; esac
    case "$step" in test|test-run) stage "running" test_run ;; esac
    case "$step" in test|test-doc) stage "documentation examples" test_doc ;; esac
    exit $failed
    ;;
  *) echo "unknown step $1" >&2; exit 2 ;;
esac
