#!/usr/bin/env python3
"""Delete cargo build units nothing has used for a few days.

Cargo writes each compiled unit under a hash of its dependencies, features
and flags (`.fingerprint/<name>-<hash>/`, `deps/<name>-<hash>[.ext]`,
`build/<name>-<hash>/`, `examples/<name>-<hash>[.ext]`) and never deletes old ones, so target/ grows by
gigabytes a day. Every build reads the fingerprint of every unit in its
graph, which updates the files' access time; a unit whose files nobody has
read or written for `--days` is not part of any build that ran since. Such a
unit is deleted whole (fingerprint, deps files and build folder together, as
cargo-sweep does), so cargo sees it as never built rather than half there.

`incremental/` is a cache cargo rebuilds as needed; its folders get the same
age rule.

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

Usage: sweep-target.py [--dry-run] [--days N] [--bin-hours H]
                       [--min-free-gb G] [--keep-minutes M] <target dir>...
"""

import argparse
import os
import re
import shutil
import sys
import time
from pathlib import Path

HASHED = re.compile(r"^.+-(?P<hash>[0-9a-f]{16})(\..*)?$")
INCR = re.compile(r"^.+-[0-9a-z]{13}$")


def last_use(path: Path) -> float:
    """Newest access or modification time of a file, or of anything in a folder."""
    newest = 0.0
    paths = [path] if not path.is_dir() else [
        Path(root) / f for root, _, files in os.walk(path) for f in files
    ] or [path]
    for p in paths:
        try:
            st = p.lstat()
        except OSError:
            continue
        newest = max(newest, st.st_atime, st.st_mtime)
    return newest


def disk(path: Path) -> int:
    if not path.is_dir() or path.is_symlink():
        try:
            return path.lstat().st_blocks * 512
        except OSError:
            return 0
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_blocks * 512
            except OSError:
                pass
    return total


def remove(path: Path) -> None:
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    else:
        path.unlink()


def profiles(target: Path):
    """Profile folders: target/<profile>/ and target/<triple>/<profile>/."""
    for child in target.iterdir():
        if not child.is_dir():
            continue
        if (child / ".fingerprint").is_dir():
            yield child
        else:
            for sub in child.iterdir():
                if sub.is_dir() and (sub / ".fingerprint").is_dir():
                    yield sub


def is_linked_binary(p: Path) -> bool:
    try:
        return p.is_file() and "." not in p.name and os.access(p, os.X_OK)
    except OSError:
        return False


def stale_units(profile: Path, cutoff: float, bin_cutoff: float) -> list[Path]:
    units: dict[str, list[Path]] = {}
    for sub in (".fingerprint", "deps", "build", "examples"):
        folder = profile / sub
        if not folder.is_dir():
            continue
        for entry in folder.iterdir():
            m = HASHED.match(entry.name)
            if m:
                units.setdefault(m["hash"], []).append(entry)
    out = []
    deps = profile / "deps"
    if deps.is_dir():
        out += [e for e in deps.iterdir() if is_linked_binary(e) and last_use(e) < bin_cutoff]
    for entries in units.values():
        # Only units cargo still tracks: without a fingerprint we can't tell.
        if not any(e.parent.name == ".fingerprint" for e in entries):
            continue
        if max(last_use(e) for e in entries) < cutoff:
            out.extend(e for e in entries if e not in out)
    incremental = profile / "incremental"
    if incremental.is_dir():
        out += [
            e for e in incremental.iterdir()
            if INCR.match(e.name) and last_use(e) < cutoff
        ]
    return out


def all_units(profile: Path) -> list[tuple[float, int, list[Path]]]:
    """Every deletable thing in a profile as (last use, rank, paths): rank 0
    for linked executables (cargo relinks them cheaply), 1 for the rest."""
    units: dict[str, list[Path]] = {}
    for sub in (".fingerprint", "deps", "build", "examples"):
        folder = profile / sub
        if folder.is_dir():
            for entry in folder.iterdir():
                m = HASHED.match(entry.name)
                if m and not is_linked_binary(entry):
                    units.setdefault(m["hash"], []).append(entry)
    out = []
    deps = profile / "deps"
    if deps.is_dir():
        out += [(last_use(e), 0, [e]) for e in deps.iterdir() if is_linked_binary(e)]
    for entries in units.values():
        if any(e.parent.name == ".fingerprint" for e in entries):
            out.append((max(last_use(e) for e in entries), 1, entries))
    incremental = profile / "incremental"
    if incremental.is_dir():
        out += [(last_use(e), 1, [e]) for e in incremental.iterdir() if INCR.match(e.name)]
    return out


def free_bytes(path: Path) -> int:
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--days", type=float, default=2)
    ap.add_argument("--bin-hours", type=float, default=6)
    ap.add_argument("--min-free-gb", type=float, default=0)
    ap.add_argument("--keep-minutes", type=float, default=30)
    ap.add_argument("targets", nargs="+", type=Path)
    args = ap.parse_args()

    cutoff = time.time() - args.days * 86400
    freed = count = 0
    for target in args.targets:
        if not target.is_dir():
            continue
        for profile in profiles(target):
            for p in stale_units(profile, cutoff, time.time() - args.bin_hours * 3600):
                n = disk(p)
                if not args.dry_run:
                    try:
                        remove(p)
                    except OSError as e:
                        print(f"skip {p}: {e}", file=sys.stderr)
                        continue
                freed += n
                count += 1
    verb = "would free" if args.dry_run else "freed"
    print(f"sweep: {count} entries unused for {args.days:g} days, {verb} {freed / 1e9:.1f} GB")

    targets = [t for t in args.targets if t.is_dir()]
    want = int(args.min_free_gb * 1e9)
    if want and targets and free_bytes(targets[0]) - (freed if args.dry_run else 0) < want:
        recent = time.time() - args.keep_minutes * 60
        pool = sorted(
            (u for t in targets for p in profiles(t) for u in all_units(p) if u[0] < recent),
            key=lambda u: (u[1], u[0]),
        )
        short = want - free_bytes(targets[0])
        more = n_more = 0
        for _, _, paths in pool:
            if short - more <= 0:
                break
            for p in paths:
                size = disk(p)
                if not args.dry_run:
                    try:
                        remove(p)
                    except OSError as e:
                        print(f"skip {p}: {e}", file=sys.stderr)
                        continue
                more += size
                n_more += 1
        left = free_bytes(targets[0]) / 1e9
        print(f"sweep: under {args.min_free_gb:g} GB free; {verb} {more / 1e9:.1f} GB more "
              f"({n_more} entries, least recently used first); {left:.1f} GB free")
    return 0


if __name__ == "__main__":
    sys.exit(main())
