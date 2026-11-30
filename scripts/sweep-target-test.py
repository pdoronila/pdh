#!/usr/bin/env python3
"""Tests for sweep-target.py on fake cargo target dirs (stdlib unittest only).

Run: python3 -I scripts/sweep-target-test.py -v
(cargo nextest runs it via crates/pdh-daemon/tests/sweep_target.rs.)
"""

import contextlib
import fcntl
import hashlib
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "sweep-target.py")
sys.dont_write_bytecode = True  # no scripts/__pycache__
_spec = importlib.util.spec_from_file_location("sweep_target", SCRIPT)
mod = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(mod)

DAY = 86400
HOUR = 3600
MIB = 1 << 20
STALE = 5 * DAY
FRESH = 60


def write(path, data=b"x"):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def age(path, atime_age, mtime_age=None):
    now = time.time()
    if mtime_age is None:
        mtime_age = atime_age
    os.utime(path, (now - atime_age, now - mtime_age))


def run_sweep(*args, free=None):
    """main() in-process; returns (exit code, stdout)."""
    out = io.StringIO()
    held = []
    real_lock = mod.lock

    def lock(target):
        # main() holds the lock until the process exits; close it here.
        f = real_lock(target)
        held.append(f)
        return f

    patches = [
        mock.patch.object(sys, "argv", ["sweep-target.py", *args]),
        mock.patch.object(mod, "lock", lock),
    ]
    if free is not None:
        patches.append(mock.patch.object(mod, "free_bytes", free))
    with contextlib.ExitStack() as stack:
        for p in patches:
            stack.enter_context(p)
        stack.enter_context(contextlib.redirect_stdout(out))
        code = mod.main()
    for f in held:
        if hasattr(f, "close"):
            f.close()
    return code, out.getvalue()


def run_subprocess(*args):
    """The script end to end; returns (exit code, stdout + stderr)."""
    p = subprocess.run(
        [sys.executable, "-I", SCRIPT, *args],
        capture_output=True,
        text=True,
        timeout=120,
    )
    return p.returncode, p.stdout + p.stderr


def snapshot(target):
    """Relative paths of every file and folder under target (not the lock)."""
    found = set()
    for root, dirs, files in os.walk(target):
        for n in dirs + files:
            rel = os.path.relpath(os.path.join(root, n), target)
            if rel != ".sweep-lock":
                found.add(rel)
    return found


def under(paths, roots, target):
    """The entries of `paths` at or below any of `roots` (absolute)."""
    rels = [os.path.relpath(r, target) for r in roots]
    return {p for p in paths if any(p == r or p.startswith(r + os.sep) for r in rels)}


def hash16(name):
    return hashlib.sha256(name.encode()).hexdigest()[:16]


class SweepCase(unittest.TestCase):
    def setUp(self):
        self.target = tempfile.mkdtemp(prefix="sweep-test-")
        self.addCleanup(shutil.rmtree, self.target, True)

    def profile(self, *parts):
        p = os.path.join(self.target, *parts)
        os.makedirs(os.path.join(p, ".fingerprint"), exist_ok=True)
        return p

    def unit(self, profile, name, h=None, age_s=STALE,
             deps=(".rlib", ".rmeta", ".d"), build=True, binary=False,
             fingerprint=True, executable=True):
        """One cargo unit; returns {kind: path} of its top-level entries.
        `binary`: False, or the age of an extensionless deps/<name>-<hash>
        (executable unless `executable=False`)."""
        h = h or hash16(name)
        u = {}
        if fingerprint:
            fp = os.path.join(profile, ".fingerprint", f"{name}-{h}")
            for f in (f"lib-{name}", f"lib-{name}.json"):
                write(os.path.join(fp, f), b"fp")
                age(os.path.join(fp, f), age_s)
            age(fp, age_s)
            u["fingerprint"] = fp
        for ext in deps:
            if ext == ".d":
                p = os.path.join(profile, "deps", f"{name}-{h}.d")
                write(p, b"deps: x\n")
            else:
                p = os.path.join(profile, "deps", f"lib{name}-{h}{ext}")
                write(p, b"x" * MIB if ext == ".rlib" else b"meta")
            age(p, age_s)
            u[ext] = p
        if build:
            b = os.path.join(profile, "build", f"{name}-{h}")
            write(os.path.join(b, "out", "x"), b"x" * 4096)
            age(os.path.join(b, "out", "x"), age_s)
            age(os.path.join(b, "out"), age_s)
            age(b, age_s)
            u["build"] = b
        if binary is not False:
            p = os.path.join(profile, "deps", f"{name}-{h}")
            write(p, b"x" * MIB)
            os.chmod(p, 0o755 if executable else 0o644)
            age(p, binary)
            u["binary"] = p
        return u

    def incr(self, profile, name, id13, folder_age, s_atime_age, s_mtime_age):
        folder = os.path.join(profile, "incremental", f"{name}-{id13}")
        s = os.path.join(folder, "s-abc123-def456")
        write(os.path.join(s, "file"), b"x" * 4096)
        age(os.path.join(s, "file"), s_mtime_age)
        age(s, s_atime_age, s_mtime_age)
        age(folder, folder_age)
        return folder

    def assertGone(self, *paths):
        for p in paths:
            self.assertFalse(os.path.lexists(p), f"{p} should be deleted")

    def assertKept(self, *paths):
        for p in paths:
            self.assertTrue(os.path.lexists(p), f"{p} should be kept")


class Units(SweepCase):
    def test_stale_and_fresh_units(self):
        prof = self.profile("debug")
        stale = self.unit(prof, "stale")
        fresh = self.unit(prof, "fresh", age_s=FRESH)
        fresh_rlib = self.unit(prof, "freshrlib")
        age(fresh_rlib[".rlib"], FRESH)
        orphan = self.unit(prof, "orphan", fingerprint=False, build=False)
        build_atime = self.unit(prof, "buildatime")
        age(build_atime["build"], FRESH, STALE)
        wasm = self.profile("wasm32-wasip2", "release")
        wasm_stale = self.unit(wasm, "wasmstale")
        wasm_fresh = self.unit(wasm, "wasmfresh", age_s=FRESH)

        code, out = run_sweep(self.target)
        self.assertEqual(code, 0, out)
        self.assertGone(*stale.values(), *build_atime.values(), *wasm_stale.values())
        self.assertKept(*fresh.values(), *fresh_rlib.values(), *orphan.values(),
                        *wasm_fresh.values())
        self.assertIn(os.path.join("wasm32-wasip2", "release"), out)


class Binaries(SweepCase):
    def test_linked_binaries(self):
        prof = self.profile("debug")
        old_bin = self.unit(prof, "oldbin", age_s=FRESH, binary=8 * HOUR)
        new_bin = self.unit(prof, "newbin", age_s=FRESH, binary=HOUR)
        not_exec = self.unit(prof, "notexec", age_s=FRESH, binary=8 * HOUR,
                             executable=False)
        stale = self.unit(prof, "staleunit", binary=STALE)

        code, out = run_sweep(self.target)
        self.assertEqual(code, 0, out)
        self.assertGone(old_bin["binary"], *stale.values())
        kept_unit = [p for k, p in old_bin.items() if k != "binary"]
        self.assertKept(*kept_unit, *new_bin.values(), *not_exec.values())


class Incremental(SweepCase):
    def test_incremental_folders(self):
        prof = self.profile("debug")
        # The s-* folder was only listed (fresh atime), not written.
        stale = self.incr(prof, "stale", "0123456789abc", STALE, FRESH, STALE)
        fresh = self.incr(prof, "fresh", "abcdefghijklm", STALE, STALE, FRESH)
        odd = os.path.join(prof, "incremental", "foo-short")
        write(os.path.join(odd, "s-x", "file"))
        age(os.path.join(odd, "s-x"), STALE)
        age(odd, STALE)

        code, out = run_sweep(self.target)
        self.assertEqual(code, 0, out)
        self.assertGone(stale)
        self.assertKept(fresh, odd)


class DryRunThenReal(SweepCase):
    def test_dry_run_then_real_run(self):
        prof = self.profile("debug")
        stale = self.unit(prof, "stale")
        bin_unit = self.unit(prof, "binunit", age_s=FRESH, binary=8 * HOUR)
        stale_incr = self.incr(prof, "staleinc", "0123456789abc", STALE, STALE, STALE)
        self.unit(prof, "fresh", age_s=FRESH, binary=HOUR)
        self.incr(prof, "freshinc", "abcdefghijklm", FRESH, FRESH, FRESH)
        before = snapshot(self.target)

        code, out = run_sweep("--dry-run", self.target)
        self.assertEqual(code, 0, out)
        self.assertEqual(snapshot(self.target), before)

        # What listing does on a filesystem that updates atime strictly.
        now = time.time()
        dirs = [root for root, _, _ in os.walk(self.target)]
        for d in dirs:
            os.utime(d, (now, os.stat(d).st_mtime))

        code, out = run_sweep(self.target)
        self.assertEqual(code, 0, out)
        expected = under(before, [*stale.values(), bin_unit["binary"], stale_incr],
                         self.target)
        self.assertEqual(before - snapshot(self.target), expected)


class MinFree(SweepCase):
    WANT = int(1e9)

    def free(self, cap):
        return lambda path: cap - mod.disk(self.target)

    def test_a_oldest_binaries_first(self):
        prof = self.profile("debug")
        units = [self.unit(prof, f"b{h}", age_s=HOUR, binary=h * HOUR) for h in (1, 2, 3)]
        cap = self.WANT - int(1.5 * MIB) + mod.disk(self.target)
        code, out = run_sweep("--min-free-gb", "1", "--keep-minutes", "30", self.target,
                              free=self.free(cap))
        self.assertEqual(code, 0, out)
        self.assertGone(units[2]["binary"], units[1]["binary"])
        self.assertKept(units[0]["binary"])
        for u in units:
            self.assertKept(*[p for k, p in u.items() if k != "binary"])
        self.assertIn("under 1 GB free", out)

    def test_b_everything_old_goes(self):
        prof = self.profile("debug")
        old = self.unit(prof, "old", age_s=HOUR, binary=HOUR)
        inc = self.incr(prof, "inc", "0123456789abc", HOUR, HOUR, HOUR)
        recent = self.unit(prof, "recent", age_s=600, binary=600)
        cap = mod.disk(self.target)
        code, out = run_sweep("--min-free-gb", "1", "--keep-minutes", "30", self.target,
                              free=self.free(cap))
        self.assertEqual(code, 0, out)
        self.assertGone(*old.values(), inc)
        self.assertKept(*recent.values())
        self.assertIn("under 1 GB free", out)

    def _enough_by_age(self):
        prof = self.profile("debug")
        self.unit(prof, "stale")
        self.unit(prof, "fresh", age_s=HOUR)
        return self.WANT - MIB // 2 + mod.disk(self.target)

    def test_c_age_sweep_frees_enough(self):
        cap = self._enough_by_age()
        code, out = run_sweep("--min-free-gb", "1", self.target, free=self.free(cap))
        self.assertEqual(code, 0, out)
        self.assertNotIn("under", out)

        # A fresh identical target, dry run: what would be freed counts.
        shutil.rmtree(self.target)
        os.makedirs(self.target)
        cap = self._enough_by_age()
        before = snapshot(self.target)
        code, out = run_sweep("--dry-run", "--min-free-gb", "1", self.target,
                              free=self.free(cap))
        self.assertEqual(code, 0, out)
        self.assertNotIn("under", out)
        self.assertEqual(snapshot(self.target), before)

    def test_d_dry_run_extra_pass_deletes_nothing(self):
        prof = self.profile("debug")
        self.unit(prof, "old", age_s=HOUR, binary=HOUR)
        self.incr(prof, "inc", "0123456789abc", HOUR, HOUR, HOUR)
        before = snapshot(self.target)
        code, out = run_sweep("--dry-run", "--min-free-gb", "1", self.target,
                              free=lambda path: 0)
        self.assertEqual(code, 0, out)
        self.assertEqual(snapshot(self.target), before)
        line = next((l for l in out.splitlines() if "under 1 GB free" in l), "")
        self.assertTrue(line, out)
        n = int(line.split("(", 1)[1].split(" entries", 1)[0].replace(",", ""))
        self.assertGreater(n, 0, line)


class Lock(SweepCase):
    def test_second_sweep_skips(self):
        prof = self.profile("debug")
        stale = self.unit(prof, "stale")
        before = snapshot(self.target)
        with open(os.path.join(self.target, ".sweep-lock"), "w") as f:
            fcntl.flock(f, fcntl.LOCK_EX)
            code, out = run_subprocess(self.target)
            self.assertEqual(code, 0, out)
            self.assertIn("another sweep is running; skipped", out)
            self.assertEqual(snapshot(self.target), before)
            fcntl.flock(f, fcntl.LOCK_UN)
        code, out = run_subprocess(self.target)
        self.assertEqual(code, 0, out)
        self.assertGone(*stale.values())


if __name__ == "__main__":
    unittest.main()
