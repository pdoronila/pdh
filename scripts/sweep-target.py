#!/usr/bin/env python3
"""Delete cargo build units nothing has used for a few days.

Cargo writes each compiled unit under a hash of its dependencies, features
and flags (`.fingerprint/<name>-<hash>/`, `deps/<name>-<hash>[.ext]`,
`build/<name>-<hash>/`, `examples/<name>-<hash>[.ext]`) and never deletes old
ones, so target/ grows by gigabytes a day. Every build reads the fingerprint
of every unit in its graph, which updates those files' access time; a unit
none of whose files was read or written for `--days` is not part of any build
that ran since. Such a unit is deleted whole (fingerprint first, then its
deps files and build folder, as cargo-sweep does), so cargo sees it as never
built rather than half there.

A unit's last use is the newest access or modification time among the files
in its `.fingerprint/<unit>/` folder, the flat `deps/` and `examples/` entries
and the `build/<unit>/` folder itself (its `out/` is never walked). A unit
without a fingerprint is kept: cargo no longer tracks it, so we can't tell.
Folders the sweep lists itself count by modification time only, since
listing them updates their access time.

`incremental/` is a cache cargo rebuilds as needed; a `<crate>-<hash>/`
folder gets the same age rule, judged by the modification time only of the
folder and the `s-*` session folders directly inside it (cargo writes a new
`s-*` session folder when it uses the cache).

Linked executables in `deps/` (test binaries, 100-200 MB each) go sooner,
after `--bin-hours` (default 6) unused: every rebuild links a new one under a
new hash, and cargo relinks a missing one from the libraries it keeps.

With `--min-free-gb G`, when the disk still has less than G GB free after
that, it keeps deleting, least recently used first and linked executables
before everything else, until G GB are free or nothing older than
`--keep-minutes` (default 30, so a running build keeps its files) is left.
Builds link a fresh set of test binaries under new hashes, so age alone can
let a busy day fill the disk. (Agent worktrees build into target/ dirs of
their own, seeded from this one by copy-on-write clone.)

Each profile folder is listed once; sizes are measured only for what is
deleted. One sweep at a time: it holds a non-blocking lock on the first target's
`.sweep-lock` and skips (exit 0) when another sweep holds it.

Usage: sweep-target.py [--dry-run] [--days N] [--bin-hours H]
                       [--min-free-gb G] [--keep-minutes M] <target dir>...
"""

import argparse
import fcntl
import os
import re
import shutil
import stat
import sys
import time

HASHED = re.compile(r"^.+-(?P<hash>[0-9a-f]{16})(\..*)?$")
INCR = re.compile(r"^.+-[0-9a-z]{13}$")
UNIT_DIRS = (".fingerprint", "deps", "build", "examples")


def say(text: str) -> None:
    print(text, flush=True)


def used(st: os.stat_result) -> float:
    return max(st.st_atime, st.st_mtime)


def entries(folder: str) -> list[os.DirEntry]:
    try:
        with os.scandir(folder) as it:
            return list(it)
    except OSError:
        return []


def entry_stat(e: os.DirEntry):
    try:
        return e.stat(follow_symlinks=False)
    except OSError:
        return None


def listed_folder_use(e: os.DirEntry, inner=None) -> float:
    """A folder we list ourselves and the entries `inner` keeps count by
    modification time only, since listing them (or sizing them in a dry run)
    updates their access time."""
    st = entry_stat(e)
    newest = st.st_mtime if st else 0.0
    for child in entries(e.path):
        if inner is None or inner(child):
            cst = entry_stat(child)
            if cst:
                newest = max(newest, cst.st_mtime)
    return newest


def fingerprint_use(e: os.DirEntry) -> float:
    """Newest use of the files in `.fingerprint/<unit>/` (the folder's own
    modification time when it has none)."""
    files = [c for c in entries(e.path) if not c.is_dir(follow_symlinks=False)]
    if not files:
        st = entry_stat(e)
        return st.st_mtime if st else 0.0
    return max((used(st) for st in map(entry_stat, files) if st), default=0.0)


def disk(path: str) -> int:
    try:
        st = os.lstat(path)
    except OSError:
        return 0
    if not stat.S_ISDIR(st.st_mode):
        return st.st_blocks * 512
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_blocks * 512
            except OSError:
                pass
    return total


def remove(path: str, st=None) -> None:
    if st is not None and not stat.S_ISDIR(st.st_mode):
        os.unlink(path)
    elif os.path.isdir(path) and not os.path.islink(path):
        shutil.rmtree(path)
    else:
        os.unlink(path)


def profiles(target: str):
    """Profile folders: target/<profile>/ and target/<triple>/<profile>/."""
    for child in entries(target):
        if not child.is_dir(follow_symlinks=False):
            continue
        if os.path.isdir(os.path.join(child.path, ".fingerprint")):
            yield child.path
        else:
            for sub in entries(child.path):
                if sub.is_dir(follow_symlinks=False) and os.path.isdir(
                    os.path.join(sub.path, ".fingerprint")
                ):
                    yield sub.path


class Scan:
    """One listing of a profile: every deletable thing with its last use.

    `units`: (last use, paths) of each fingerprinted unit, fingerprint
    first, linked executables left out; `binaries` and `incremental`:
    (last use, path)."""

    # `stats` gets the stat of every flat deps/, build/ and examples/ entry,
    # so the sweeper deletes a file without a second one.
    def __init__(self, profile: str, stats: dict[str, os.stat_result]):
        groups: dict[str, list[tuple[str, str, float, bool]]] = {}
        self.binaries: list[tuple[float, str]] = []
        for sub in UNIT_DIRS:
            for e in entries(os.path.join(profile, sub)):
                m = HASHED.match(e.name)
                if not m:
                    continue
                binary = False
                if sub == ".fingerprint":
                    t = fingerprint_use(e)
                else:
                    st = entry_stat(e)
                    if st is None:
                        continue
                    stats[e.path] = st
                    # A folder (build/<unit>/) by modification time only:
                    # sizing it in a dry run walks it, which bumps its atime.
                    t = st.st_mtime if stat.S_ISDIR(st.st_mode) else used(st)
                    binary = (
                        sub == "deps"
                        and stat.S_ISREG(st.st_mode)
                        and "." not in e.name
                        and bool(st.st_mode & 0o111)
                    )
                    if binary:
                        self.binaries.append((t, e.path))
                groups.setdefault(m["hash"], []).append((sub, e.path, t, binary))
        self.units: list[tuple[float, list[str]]] = []
        self.unit_bins: list[list[str]] = []
        for group in groups.values():
            # Only units cargo still tracks: without a fingerprint we can't tell.
            if not any(sub == ".fingerprint" for sub, *_ in group):
                continue
            last = max(t for _, _, t, _ in group)
            self.units.append((last, [p for _, p, _, b in group if not b]))
            self.unit_bins.append([p for _, p, _, b in group if b])
        self.incremental = [
            (listed_folder_use(e, lambda c: c.name.startswith("s-")), e.path)
            for e in entries(os.path.join(profile, "incremental"))
            if INCR.match(e.name) and e.is_dir(follow_symlinks=False)
        ]


class Sweeper:
    def __init__(self, dry_run: bool, stats: dict[str, os.stat_result]):
        self.dry_run = dry_run
        self.listed: set[str] = set()
        # The scans' stats of flat entries: a file's size comes from there;
        # only folders are walked.
        self.stats = stats

    def delete(self, paths: list[str]) -> tuple[int, int]:
        """Deletes (or in a dry run, only measures) the paths not listed yet;
        returns (bytes, entries)."""
        freed = count = 0
        for p in paths:
            if p in self.listed:
                continue
            self.listed.add(p)
            st = self.stats.get(p)
            if st is not None and not stat.S_ISDIR(st.st_mode):
                n = st.st_blocks * 512
            else:
                n = disk(p)
            if not self.dry_run:
                try:
                    remove(p, st)
                except FileNotFoundError:
                    continue
                except OSError as e:
                    print(f"skip {p}: {e}", file=sys.stderr, flush=True)
                    continue
            freed += n
            count += 1
        return freed, count


def free_bytes(path: str) -> int:
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def lock(target: str):
    """A non-blocking exclusive lock on `<target>/.sweep-lock`, or None when
    another sweep holds it. A lock file we can't open doesn't stop the sweep."""
    try:
        f = open(os.path.join(target, ".sweep-lock"), "w")
    except OSError as e:
        print(f"sweep: no lock ({e}); going on unlocked", file=sys.stderr, flush=True)
        return True
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        f.close()
        return None
    return f


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--days", type=float, default=2)
    ap.add_argument("--bin-hours", type=float, default=6)
    ap.add_argument("--min-free-gb", type=float, default=0)
    ap.add_argument("--keep-minutes", type=float, default=30)
    ap.add_argument("targets", nargs="+")
    args = ap.parse_args()

    started = time.monotonic()
    targets = [t for t in args.targets if os.path.isdir(t)]
    # One lock on the first target is enough: every sweep names the same ones.
    held = lock(targets[0]) if targets else None
    if targets and held is None:
        say("sweep: another sweep is running; skipped")
        return 0

    now = time.time()
    cutoff = now - args.days * 86400
    bin_cutoff = now - args.bin_hours * 3600
    stats: dict[str, os.stat_result] = {}
    sweeper = Sweeper(args.dry_run, stats)
    verb = "would free" if args.dry_run else "freed"
    scans: list[Scan] = []
    freed = count = 0
    for target in targets:
        for profile in profiles(target):
            t0 = time.monotonic()
            scan = Scan(profile, stats)
            scans.append(scan)
            n_bytes = n_stale = 0
            stale = [[p] for t, p in scan.binaries if t < bin_cutoff]
            stale += [
                paths + bins
                for (t, paths), bins in zip(scan.units, scan.unit_bins)
                if t < cutoff
            ]
            stale += [[p] for t, p in scan.incremental if t < cutoff]
            for paths in stale:
                b, c = sweeper.delete(paths)
                n_bytes += b
                n_stale += 1 if c else 0
                count += c
            freed += n_bytes
            total = len(scan.units) + len(scan.incremental)
            say(f"sweep: {profile}: {total:,} units, {n_stale:,} stale, "
                f"{n_bytes / 1e9:.1f} GB, {time.monotonic() - t0:.1f} s")
    say(f"sweep: {count:,} entries unused for {args.days:g} days, {verb} {freed / 1e9:.1f} GB, "
        f"{time.monotonic() - started:.1f} s")

    want = int(args.min_free_gb * 1e9)
    if want and targets:
        # In a dry run nothing was deleted yet: count what would have been.
        free = free_bytes(targets[0]) + (freed if args.dry_run else 0)
        if free < want:
            recent = time.time() - args.keep_minutes * 60
            pool = [(0, t, [p]) for s in scans for t, p in s.binaries]
            pool += [(1, t, paths) for s in scans for t, paths in s.units]
            pool += [(1, t, [p]) for s in scans for t, p in s.incremental]
            pool = sorted(
                (u for u in pool if u[1] < recent and not set(u[2]) <= sweeper.listed),
                key=lambda u: (u[0], u[1]),
            )
            short = want - free
            more = n_more = 0
            for _, _, paths in pool:
                if more >= short:
                    break
                b, c = sweeper.delete(paths)
                more += b
                n_more += c
            left = (free_bytes(targets[0]) + (freed + more if args.dry_run else 0)) / 1e9
            say(f"sweep: under {args.min_free_gb:g} GB free; {verb} {more / 1e9:.1f} GB more "
                f"({n_more:,} entries, least recently used first); {left:.1f} GB free")
    say(f"sweep: done in {time.monotonic() - started:.1f} s")
    return 0


if __name__ == "__main__":
    sys.exit(main())
