#!/usr/bin/env python3
"""Tests for version.py on a fake PDH checkout (stdlib unittest only, offline).

Run: python3 -I scripts/version-test.py -v
(cargo nextest runs it via crates/pdh-daemon/tests/version_script.rs.)
"""

import datetime
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "version.py")
sys.dont_write_bytecode = True

GIT_ENV = {
    **os.environ,
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@t",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@t",
}

FILES = {
    "Cargo.toml": '[workspace]\nmembers = ["crates/*"]\n\n[workspace.package]\nversion = "0.1.0"  # pdh --version\nedition = "2024"\n\n[workspace.dependencies]\nserde = { version = "1" }\n',
    "crates/pdh-daemon/Cargo.toml": '[package]\nname = "pdh-daemon"\nversion.workspace = true\n',
    "crates/pdh-daemon/src/lib.rs": "// daemon\n",
    "crates/pdh-daemon/tests/a.rs": "// test\n",
    "crates/pdh-codemax/Cargo.toml": '[package]\nname = "pdh-codemax"\nversion = "0.3.4"\n\n[dependencies]\nserde_json = { version = "1" }\n',
    "crates/pdh-codemax/src/lib.rs": "// codemax\n",
    "crates/pdh-review/Cargo.toml": '[package]\nname = "pdh-review"\nversion = "1.2.3"\n',
    "plugins/Cargo.toml": '[workspace]\nmembers = ["[a-z]*"]\n\n[workspace.package]\nversion = "0.1.0"\n',
    "plugins/pdh-guest/Cargo.toml": '[package]\nname = "pdh-guest"\nversion.workspace = true\n',
    "plugins/pdh-guest/src/lib.rs": "// guest\n",
    "plugins/web-core/Cargo.toml": '[package]\nname = "web-core"\nversion.workspace = true\n',
    "plugins/web-core/src/lib.rs": "// core\n",
    "plugins/web-fetch/pdh-plugin.toml": 'name = "web-fetch"\nkind = "tool"\nversion = "0.2.0"\n\n[capabilities]\nnet = true\n',
    "plugins/web-fetch/src/lib.rs": "// fetch\n",
    "plugins/web-fetch/README.md": "# web-fetch\n",
    "proc-plugins/mcp-bridge/pdh-plugin.toml": '# comment\n\nname = "mcp-bridge"\n\nversion = "0.1.0"\n',
    "proc-plugins/mcp-bridge/src/main.rs": "// bridge\n",
    "plugins-proc/example-tool-py/pdh-plugin.toml": 'name = "example-tool-py"\nversion = "0.1.0"\n',
    "plugins-proc/example-tool-py/main.py": "# py\n",
    ".changes/README.md": "# Changesets\n",
    "docs/x.md": "doc\n",
}


def run(root, *args):
    p = subprocess.run(
        [sys.executable, "-I", SCRIPT, "--root", root, "--no-lock", *args],
        capture_output=True, text=True, env=GIT_ENV,
    )
    return p.returncode, p.stdout + p.stderr


class Fixture(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="pdh-version-")
        for path, text in FILES.items():
            self.write(path, text)

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def write(self, path, text):
        full = os.path.join(self.root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", encoding="utf-8") as f:
            f.write(text)

    def read(self, path):
        with open(os.path.join(self.root, path), encoding="utf-8") as f:
            return f.read()

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, env=GIT_ENV, check=True, capture_output=True)

    def changeset(self, name, front, body="Something changed."):
        self.write(f".changes/{name}.md", f"---\n{front}\n---\n{body}\n")


class Bump(Fixture):
    def test_levels(self):
        code, out = run(self.root, "bump", "patch")
        self.assertEqual(code, 0, out)
        self.assertIn("workspace: 0.1.0 -> 0.1.1", out)
        code, out = run(self.root, "bump", "minor")
        self.assertIn("workspace: 0.1.1 -> 0.2.0", out)
        code, out = run(self.root, "bump", "major")
        self.assertIn("workspace: 0.2.0 -> 1.0.0", out)
        text = self.read("Cargo.toml")
        # Only that line changed, its comment kept; dependency versions untouched.
        self.assertIn('version = "1.0.0"  # pdh --version\n', text)
        self.assertIn('serde = { version = "1" }', text)

    def test_other_targets(self):
        for args, want, path, line in [
            (("minor", "pdh-codemax"), "pdh-codemax: 0.3.4 -> 0.4.0", "crates/pdh-codemax/Cargo.toml", 'version = "0.4.0"'),
            (("patch", "pdh-review"), "pdh-review: 1.2.3 -> 1.2.4", "crates/pdh-review/Cargo.toml", 'version = "1.2.4"'),
            (("patch", "plugins-workspace"), "plugins-workspace: 0.1.0 -> 0.1.1", "plugins/Cargo.toml", 'version = "0.1.1"'),
            (("patch", "web-fetch"), "web-fetch: 0.2.0 -> 0.2.1", "plugins/web-fetch/pdh-plugin.toml", 'version = "0.2.1"'),
            (("minor", "mcp-bridge"), "mcp-bridge: 0.1.0 -> 0.2.0", "proc-plugins/mcp-bridge/pdh-plugin.toml", 'version = "0.2.0"'),
            (("major", "example-tool-py"), "example-tool-py: 0.1.0 -> 1.0.0", "plugins-proc/example-tool-py/pdh-plugin.toml", 'version = "1.0.0"'),
        ]:
            code, out = run(self.root, "bump", *args)
            self.assertEqual(code, 0, out)
            self.assertIn(want, out)
            self.assertIn(line, self.read(path))
        self.assertIn('serde_json = { version = "1" }', self.read("crates/pdh-codemax/Cargo.toml"))

    def test_bad_input_exits_2(self):
        code, out = run(self.root, "bump", "huge")
        self.assertEqual(code, 2, out)
        self.assertIn("unknown level", out)
        code, out = run(self.root, "bump", "patch", "nope")
        self.assertEqual(code, 2, out)
        self.assertIn("unknown target", out)
        self.assertIn('version = "0.1.0"', self.read("Cargo.toml"))


class Status(Fixture):
    def test_merges_the_max_level(self):
        self.changeset("a", "workspace: patch\nweb-fetch: patch")
        self.changeset("b", "workspace: minor")
        code, out = run(self.root, "status")
        self.assertEqual(code, 0, out)
        self.assertIn("pending changesets (2)", out)
        self.assertIn("workspace: minor (0.1.0 -> 0.2.0)", out)
        self.assertIn("web-fetch: patch (0.2.0 -> 0.2.1)", out)

    def test_nothing_pending(self):
        code, out = run(self.root)
        self.assertEqual((code, out.strip()), (0, "no pending changesets"))

    def test_invalid_changesets(self):
        self.changeset("unknown", "nope: patch")
        self.changeset("level", "workspace: huge")
        self.changeset("empty", "workspace: patch", body="")
        self.write(".changes/bare.md", "just text\n")
        code, out = run(self.root, "status")
        self.assertEqual(code, 1, out)
        self.assertIn("unknown target 'nope'", out)
        self.assertIn("bad level 'huge'", out)
        self.assertIn("empty body", out)
        self.assertIn("bare.md: missing front matter", out)


class Check(Fixture):
    def setUp(self):
        super().setUp()
        self.git("init", "-q", "-b", "main")
        self.git("add", "-A")
        self.git("commit", "-qm", "init")
        self.git("checkout", "-qb", "work")

    def commit(self, *paths):
        for p in paths:
            self.write(p, self.read(p) + "// more\n" if os.path.exists(os.path.join(self.root, p)) else "x\n")
        self.git("add", "-A")
        self.git("commit", "-qm", "change")

    def test_nothing_shipped(self):
        self.commit("docs/x.md", "crates/pdh-daemon/tests/a.rs", "plugins/web-fetch/README.md")
        code, out = run(self.root, "check")
        self.assertEqual(code, 0, out)
        self.assertIn("no changeset needed", out)

    def test_maps_files_to_targets(self):
        self.commit(
            "crates/pdh-codemax/src/lib.rs",
            "plugins/web-fetch/src/lib.rs",
            "plugins/web-core/src/lib.rs",
            "proc-plugins/mcp-bridge/src/main.rs",
            "plugins-proc/example-tool-py/main.py",
        )
        code, out = run(self.root, "check", "--base", "main")
        self.assertEqual(code, 1, out)
        for target in ["workspace", "pdh-codemax", "web-fetch", "plugins-workspace", "mcp-bridge", "example-tool-py"]:
            self.assertIn(f"{target} needs a changeset", out)
        self.assertNotIn("pdh-review needs", out)
        self.assertIn(".changes/<name>.md", out)
        self.changeset("x", "workspace: minor\npdh-codemax: patch\nweb-fetch: patch\nplugins-workspace: patch\nmcp-bridge: patch")
        self.git("add", "-A")
        self.git("commit", "-qm", "changeset")
        code, out = run(self.root, "check")
        self.assertEqual(code, 1, out)
        self.assertEqual(re.findall(r"^(\S+) needs a changeset", out, re.M), ["example-tool-py"])
        self.changeset("y", "example-tool-py: patch")
        self.git("add", "-A")
        self.git("commit", "-qm", "changeset 2")
        code, out = run(self.root, "check")
        self.assertEqual(code, 0, out)

    def test_invalid_changeset_fails(self):
        self.commit("crates/pdh-daemon/src/lib.rs")
        self.changeset("x", "workspace: huge")
        self.git("add", "-A")
        self.git("commit", "-qm", "changeset")
        code, out = run(self.root, "check")
        self.assertEqual(code, 1, out)
        self.assertIn("invalid changeset: .changes/x.md: bad level", out)

    def test_a_release_commit_needs_no_changeset(self):
        self.changeset("x", "pdh-codemax: patch\nweb-fetch: minor")
        self.git("add", "-A")
        self.git("commit", "-qm", "changeset")
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "work")
        self.git("checkout", "-qb", "release")
        code, out = run(self.root, "apply")
        self.assertEqual(code, 0, out)
        self.git("add", "-A")
        self.git("commit", "-qm", "release")
        code, out = run(self.root, "check")
        self.assertEqual(code, 0, out)


class Apply(Fixture):
    def test_writes_changelog_and_deletes_changesets(self):
        self.changeset("a", "workspace: patch\nweb-fetch: patch", body="web.fetch follows\nsame-host redirects.")
        self.changeset("b", "workspace: minor", body="Changesets.")
        code, out = run(self.root, "apply")
        self.assertEqual(code, 0, out)
        self.assertIn("workspace: 0.1.0 -> 0.2.0 (minor)", out)
        self.assertIn("web-fetch: 0.2.0 -> 0.2.1 (patch)", out)
        self.assertIn('git commit -am "Release 0.2.0"', out)
        self.assertEqual(os.listdir(os.path.join(self.root, ".changes")), ["README.md"])
        today = datetime.date.today().isoformat()
        self.assertEqual(
            self.read("CHANGELOG.md"),
            f"# Changelog\n\n## {today}\n\nworkspace 0.2.0, web-fetch 0.2.1\n\n"
            "- web.fetch follows same-host redirects. (workspace, web-fetch)\n"
            "- Changesets. (workspace)\n",
        )
        # A second release goes on top.
        self.changeset("c", "pdh-review: patch", body="Review fix.")
        code, out = run(self.root, "apply")
        self.assertEqual(code, 0, out)
        text = self.read("CHANGELOG.md")
        self.assertTrue(text.startswith(f"# Changelog\n\n## {today}\n\npdh-review 1.2.4\n\n- Review fix. (pdh-review)\n\n## {today}\n"), text)
        self.assertIn('git commit -am "Release 0.2.0"', out)

    def test_nothing_to_apply(self):
        code, out = run(self.root, "apply")
        self.assertEqual(code, 0, out)
        self.assertIn("no pending changesets", out)
        self.assertFalse(os.path.exists(os.path.join(self.root, "CHANGELOG.md")))

    def test_invalid_applies_nothing(self):
        self.changeset("a", "workspace: patch")
        self.changeset("b", "nope: patch")
        code, out = run(self.root, "apply")
        self.assertEqual(code, 1, out)
        self.assertIn('version = "0.1.0"', self.read("Cargo.toml"))
        self.assertTrue(os.path.exists(os.path.join(self.root, ".changes/a.md")))


class LockDirs(unittest.TestCase):
    """Plugins depend on root crates by path, so a root bump refreshes both locks."""

    def test_root_bumps_refresh_the_plugins_lock_too(self):
        import importlib.util

        spec = importlib.util.spec_from_file_location("version", SCRIPT)
        version = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(version)
        root = tempfile.mkdtemp(prefix="pdh-version-locks-")
        try:
            for d in ("", "plugins"):
                os.makedirs(os.path.join(root, d), exist_ok=True)
                open(os.path.join(root, d, "Cargo.lock"), "w").close()
            for bumped in ({"workspace"}, {"pdh-codemax"}, {"pdh-review"}):
                self.assertEqual(version.lock_dirs(root, bumped), [".", "plugins"], bumped)
            self.assertEqual(version.lock_dirs(root, {"plugins-workspace"}), ["plugins"])
            self.assertEqual(version.lock_dirs(root, {"web-fetch"}), [])
        finally:
            shutil.rmtree(root)


if __name__ == "__main__":
    unittest.main()
