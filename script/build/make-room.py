"""Takes away what the builds have not used for the longest time, when the build volume is over its limit (docs/BUILDING.md).

    make-room.py <limit in GB> <GB to come down to>

Exit code 3: still over the limit, because all the rest was used just now.
"""
import fcntl
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOTS = [root for root in (Path("/work/target"), Path("/work/wintarget")) if root.is_dir()]
GOING = Path("/work/going")
RECENT = 900  # a test program that did not come through container.sh may still run


def used():
    sizes = subprocess.run(["du", "-s", "--block-size=1M", *ROOTS], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True).stdout
    return sum(int(line.split()[0]) for line in sizes.splitlines()) / 1024


def megabytes(folder):
    return sum(os.lstat(os.path.join(at, f)).st_blocks for at, _, files in os.walk(folder) for f in files) / 2048


def fingerprints(unit):
    """The files that cargo reads each time it asks whether the unit is fresh."""
    return [f for f in unit.glob("fingerprint/*") if (f.parent / f"{f.name}.json").exists()]


def last_use(unit):
    return max((max(f.stat().st_atime, f.stat().st_mtime) for f in fingerprints(unit)), default=unit.stat().st_mtime)


limit, keep = map(int, sys.argv[1:])
profiles = [lock.parent for root in ROOTS for pattern in ("*/.cargo-lock", "*/*/.cargo-lock") for lock in root.glob(pattern)]

# Cargo's own locks, for a build that did not come through container.sh. They go when this program ends.
held = []
for lock in (lock for profile in profiles for lock in profile.glob(".cargo*lock")):
    held.append(open(lock, "rb"))
    try:
        fcntl.flock(held[-1], fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("another build is running: nothing is taken away")
        sys.exit()

units = [unit for profile in profiles for unit in profile.glob("build/*/*")]
before = now = used()
if before > limit:
    # rustc makes a new folder in an incremental folder each time it uses it.
    ages = {unit: last_use(unit) for unit in units}
    ages |= {folder: folder.stat().st_mtime for profile in profiles for folder in profile.glob("incremental/*")}
    gone = 0
    shutil.rmtree(GOING, ignore_errors=True)  # of a run that was interrupted
    for path, age in sorted(ages.items(), key=lambda item: item[1]):
        if now <= keep or age > time.time() - RECENT:
            break
        now -= megabytes(path) / 1024
        # Moved first, in one step: cargo must never find half a unit.
        path.rename(GOING)
        shutil.rmtree(GOING)
        gone += 1
    now = used()
    print(f"the builds took {before:.0f} GB: {gone} parts that were not used for the longest time are gone, {now:.0f} GB are left")

# The disk notes a read only when the last one is older than the last change of the file (relatime). This is such a change, so
# the next build that uses a unit is noted.
for f in (f for unit in units if unit.exists() for f in fingerprints(unit)):
    at = f.stat()
    if at.st_atime_ns > at.st_ctime_ns:
        os.utime(f, ns=(at.st_atime_ns, at.st_mtime_ns))

sys.exit(3 if now > limit else 0)
