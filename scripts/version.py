#!/usr/bin/env python3
"""Changesets and versions for PDH (stdlib only).

  python3 scripts/version.py [status]          pending changesets, merged levels, errors
  python3 scripts/version.py check [--base B]  fail when shipped code changed without a changeset
  python3 scripts/version.py apply             bump, refresh lock files, write CHANGELOG.md
  python3 scripts/version.py bump <level> [target]

`--root DIR` works on another checkout (the tests' fixtures); `--no-lock`
skips the lock file refresh. The format is in .changes/README.md; the rule in
CLAUDE.md, Rules -> Versions. Versions are edited line by line (regex), so
every file keeps its formatting.
"""

import argparse
import datetime
import os
import re
import subprocess
import sys

LEVELS = ("patch", "minor", "major")
RANK = {level: i for i, level in enumerate(LEVELS)}
PLUGIN_DIRS = ("plugins", "proc-plugins", "plugins-proc")
CHANGES = ".changes"
VERSION_RE = r'^(\s*version\s*=\s*")(\d+)\.(\d+)\.(\d+)(")'


class Fail(Exception):
    """A clear error for the user; `code` is the exit status."""

    def __init__(self, message, code=1):
        super().__init__(message)
        self.code = code


# ---- targets -------------------------------------------------------------


def targets(root):
    """Every target: name -> (file relative to root, section or None).

    A section names the TOML table whose `version` line counts; None means
    the first `version` line in the file (plugin manifests).
    """
    found = {
        "workspace": ("Cargo.toml", "workspace.package"),
        "plugins-workspace": (os.path.join("plugins", "Cargo.toml"), "workspace.package"),
        "pdh-codemax": (os.path.join("crates", "pdh-codemax", "Cargo.toml"), "package"),
        "pdh-review": (os.path.join("crates", "pdh-review", "Cargo.toml"), "package"),
    }
    for parent in PLUGIN_DIRS:
        base = os.path.join(root, parent)
        if not os.path.isdir(base):
            continue
        for name in sorted(os.listdir(base)):
            manifest = os.path.join(parent, name, "pdh-plugin.toml")
            if os.path.isfile(os.path.join(root, manifest)) and name not in found:
                found[name] = (manifest, None)
    return found


def version_line(lines, section):
    """Index of the `version` line in `section` (None: the first anywhere)."""
    current = None
    for i, line in enumerate(lines):
        header = re.match(r"^\s*\[([^\[\]]+)\]\s*(#.*)?$", line)
        if header:
            current = header.group(1).strip()
            continue
        if (section is None or current == section) and re.match(VERSION_RE, line):
            return i
    return None


def read_version(root, target):
    path, section = targets(root)[target]
    with open(os.path.join(root, path), encoding="utf-8") as f:
        lines = f.read().splitlines(keepends=True)
    i = version_line(lines, section)
    if i is None:
        where = f"[{section}]" if section else "the file"
        raise Fail(f"{path}: no version = \"x.y.z\" line in {where}")
    m = re.match(VERSION_RE, lines[i])
    return path, lines, i, m


def get_version(root, target):
    _, _, _, m = read_version(root, target)
    return f"{m.group(2)}.{m.group(3)}.{m.group(4)}"


def next_version(version, level):
    major, minor, patch = (int(p) for p in version.split("."))
    if level == "major":
        return f"{major + 1}.0.0"
    if level == "minor":
        return f"{major}.{minor + 1}.0"
    return f"{major}.{minor}.{patch + 1}"


def check_target(root, target, level):
    if level not in LEVELS:
        raise Fail(f"unknown level {level!r}: use patch, minor or major", 2)
    known = targets(root)
    if target not in known:
        raise Fail(
            f"unknown target {target!r}: use workspace, plugins-workspace, pdh-codemax, "
            "pdh-review or a plugin folder name (plugins/, proc-plugins/, plugins-proc/)",
            2,
        )


def set_version(root, target, level):
    """Bumps `target` by `level`; returns (old, new). No lock refresh."""
    check_target(root, target, level)
    path, lines, i, m = read_version(root, target)
    old = f"{m.group(2)}.{m.group(3)}.{m.group(4)}"
    new = next_version(old, level)
    lines[i] = m.group(1) + new + m.group(5) + lines[i][m.end():]
    with open(os.path.join(root, path), "w", encoding="utf-8") as f:
        f.write("".join(lines))
    return old, new


def lock_dirs(root, bumped):
    """The directories whose Cargo.lock records a bumped package."""
    dirs = []
    if bumped & {"workspace", "pdh-codemax", "pdh-review"}:
        dirs.append(".")
    plugins_lock = os.path.join(root, "plugins", "Cargo.lock")
    if "plugins-workspace" in bumped:
        dirs.append("plugins")
    elif os.path.isfile(plugins_lock):
        # codemax-guard depends on pdh-codemax by path: the plugins' lock records it.
        with open(plugins_lock, encoding="utf-8") as f:
            text = f.read()
        if any(f'name = "{t}"' in text for t in bumped & {"pdh-codemax", "pdh-review"}):
            dirs.append("plugins")
    return [d for d in dirs if os.path.isfile(os.path.join(root, d, "Cargo.lock"))]


def refresh_locks(root, bumped, no_lock):
    """`cargo update --workspace --offline`: rewrites only the workspace's own
    (and path) packages' versions, fetches nothing."""
    if no_lock:
        return
    for d in lock_dirs(root, set(bumped)):
        where = os.path.normpath(os.path.join(d, "Cargo.lock"))
        cmd = ["cargo", "update", "--workspace", "--offline", "--quiet"]
        try:
            r = subprocess.run(cmd, cwd=os.path.join(root, d), capture_output=True, text=True)
        except OSError as e:
            raise Fail(f"could not refresh {where}: {e}")
        if r.returncode != 0:
            raise Fail(
                f"could not refresh {where} ({' '.join(cmd)} in {d}):\n{r.stderr.strip()}"
            )
        print(f"refreshed {where}")


# ---- changesets ----------------------------------------------------------


def parse_changeset(text, known):
    """Returns ({target: level}, body, [errors])."""
    errors = []
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return {}, "", ["missing front matter (start with a --- line)"]
    try:
        end = next(i for i in range(1, len(lines)) if lines[i].strip() == "---")
    except StopIteration:
        return {}, "", ["front matter is not closed (no second --- line)"]
    levels = {}
    for line in lines[1:end]:
        if not line.strip() or line.strip().startswith("#"):
            continue
        m = re.match(r"^\s*([A-Za-z0-9._-]+)\s*:\s*(\S+)\s*$", line)
        if not m:
            errors.append(f"bad front matter line {line.strip()!r} (want `<target>: <level>`)")
            continue
        target, level = m.group(1), m.group(2)
        if target not in known:
            errors.append(f"unknown target {target!r}")
        elif level not in LEVELS:
            errors.append(f"bad level {level!r} for {target} (patch, minor or major)")
        elif target in levels:
            errors.append(f"{target} is listed twice")
        else:
            levels[target] = level
    if not levels and not errors:
        errors.append("no targets in the front matter")
    body = "\n".join(lines[end + 1:]).strip()
    if not body:
        errors.append("empty body (add a line for the changelog)")
    return levels, body, errors


def pending_files(root):
    d = os.path.join(root, CHANGES)
    if not os.path.isdir(d):
        return []
    return sorted(
        os.path.join(CHANGES, n)
        for n in os.listdir(d)
        if n.endswith(".md") and n != "README.md"
    )


def load_pending(root):
    """[(path, levels, body, errors)] for every pending changeset."""
    known = targets(root)
    out = []
    for path in pending_files(root):
        with open(os.path.join(root, path), encoding="utf-8") as f:
            levels, body, errors = parse_changeset(f.read(), known)
        out.append((path, levels, body, errors))
    return out


def merged(changesets):
    result = {}
    for _, levels, _, _ in changesets:
        for target, level in levels.items():
            if target not in result or RANK[level] > RANK[result[target]]:
                result[target] = level
    return result


def ordered(names):
    return sorted(names, key=lambda t: (t != "workspace", t))


# ---- check: what a diff needs ------------------------------------------


def git(root, *args):
    r = subprocess.run(["git", *args], cwd=root, capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"git {' '.join(args)}: {r.stderr.strip()}")
    return r.stdout


def ignored(path):
    parts = path.split("/")
    return path.endswith(".md") or any(p in ("tests", "benches", "examples") for p in parts[:-1])


def targets_for(path, root):
    """The targets a change to `path` needs a changeset for."""
    if ignored(path):
        return set()
    parts = path.split("/")
    top = parts[0]
    is_plugin = lambda d: len(parts) > 2 and os.path.isfile(  # noqa: E731
        os.path.join(root, d, parts[1], "pdh-plugin.toml")
    )
    if top in ("crates", "clients", "proc-plugins") and len(parts) > 1:
        needs = {"workspace"}
        if top == "crates" and parts[1] in ("pdh-codemax", "pdh-review") and len(parts) > 2:
            needs.add(parts[1])
        if top == "proc-plugins" and is_plugin(top):
            needs.add(parts[1])
        return needs
    if top == "plugins":
        if path == "plugins/Cargo.toml":
            return {"plugins-workspace"}
        if len(parts) > 2 and parts[1] == "pdh-guest":
            return {"plugins-workspace"}
        if is_plugin(top):
            return {parts[1]}
        # A library crate of the plugins workspace (e.g. web-core) ships with
        # the plugins that use it and inherits the workspace version.
        if len(parts) > 2 and os.path.isfile(os.path.join(root, "plugins", parts[1], "Cargo.toml")):
            return {"plugins-workspace"}
        return set()
    if top == "plugins-proc" and is_plugin(top):
        return {parts[1]}
    return set()


def only_versions(root, base, path):
    """Whether the diff of `path` only changes `version = ...` lines (a release)."""
    diff = git(root, "diff", "-U0", "--no-renames", base, "HEAD", "--", path)
    changed = [
        l for l in diff.splitlines()
        if l[:1] in "+-" and not l.startswith(("+++", "---"))
    ]
    return bool(changed) and all(re.match(r"^[+-]\s*version\s*=", l) for l in changed)


def check(root, base):
    mb = git(root, "merge-base", base, "HEAD").strip()
    files = [f for f in git(root, "diff", "--name-only", "--no-renames", mb, "HEAD").splitlines() if f]
    needed = {}
    for path in files:
        for target in targets_for(path, root):
            if target in needed:
                continue
            if only_versions(root, mb, path):
                continue
            needed[target] = path
    known = targets(root)
    added = [
        f for f in git(root, "diff", "--name-only", "--no-renames", "--diff-filter=AM", mb, "HEAD").splitlines()
        if f.startswith(CHANGES + "/") and f.endswith(".md") and f != f"{CHANGES}/README.md"
    ]
    covered, errors = set(), []
    for path in added:
        levels, _, errs = parse_changeset(git(root, "show", f"HEAD:{path}"), known)
        covered |= set(levels)
        errors += [f"{path}: {e}" for e in errs]
    for path, _, _, errs in load_pending(root):
        if path not in added:
            errors += [f"{path}: {e}" for e in errs]
    missing = [t for t in ordered(needed) if t not in covered]
    for target in missing:
        print(
            f"{target} needs a changeset ({needed[target]} changed): add "
            f".changes/<name>.md with `{target}: patch|minor` and a changelog line"
        )
    for e in errors:
        print(f"invalid changeset: {e}")
    if missing or errors:
        return 1
    if needed:
        print(f"changesets cover {', '.join(ordered(needed))}")
    else:
        print("no shipped code changed: no changeset needed")
    return 0


# ---- commands ------------------------------------------------------------


def cmd_bump(root, level, target, no_lock):
    old, new = set_version(root, target, level)
    print(f"{target}: {old} -> {new}")
    refresh_locks(root, {target}, no_lock)
    return 0


def cmd_status(root):
    changesets = load_pending(root)
    if not changesets:
        print("no pending changesets")
        return 0
    print(f"pending changesets ({len(changesets)}):")
    for path, levels, _, _ in changesets:
        print(f"  {path}: " + ", ".join(f"{t} {levels[t]}" for t in ordered(levels)))
    print("merged:")
    for target, level in ((t, merged(changesets)[t]) for t in ordered(merged(changesets))):
        version = get_version(root, target)
        print(f"  {target}: {level} ({version} -> {next_version(version, level)})")
    errors = [f"{p}: {e}" for p, _, _, errs in changesets for e in errs]
    if errors:
        print("errors:")
        for e in errors:
            print(f"  {e}")
        return 1
    return 0


def cmd_apply(root, no_lock):
    changesets = load_pending(root)
    if not changesets:
        print("no pending changesets: nothing to apply")
        return 0
    errors = [f"{p}: {e}" for p, _, _, errs in changesets for e in errs]
    if errors:
        raise Fail("invalid changesets, nothing applied:\n" + "\n".join(f"  {e}" for e in errors))
    levels = merged(changesets)
    versions = {}
    for target in ordered(levels):
        old, new = set_version(root, target, levels[target])
        versions[target] = new
        print(f"{target}: {old} -> {new} ({levels[target]})")
    refresh_locks(root, set(levels), no_lock)

    section = [f"## {datetime.date.today().isoformat()}", ""]
    section.append(", ".join(f"{t} {versions[t]}" for t in ordered(versions)))
    section.append("")
    for path, lv, body, _ in changesets:
        text = " ".join(l.strip() for l in body.splitlines() if l.strip())
        section.append(f"- {text} ({', '.join(ordered(lv))})")
    section.append("")
    changelog = os.path.join(root, "CHANGELOG.md")
    created = not os.path.isfile(changelog)
    old = "# Changelog\n" if created else open(changelog, encoding="utf-8").read()
    lines = old.splitlines()
    if lines and lines[0].startswith("# "):
        rest = "\n".join(lines[1:]).lstrip("\n")
        new = lines[0] + "\n\n" + "\n".join(section) + ("\n" + rest if rest else "")
    else:
        new = "\n".join(section) + ("\n" + old if old else "")
    with open(changelog, "w", encoding="utf-8") as f:
        f.write(new.rstrip("\n") + "\n")
    print(("created" if created else "updated") + " CHANGELOG.md")

    for path, _, _, _ in changesets:
        os.remove(os.path.join(root, path))
        print(f"removed {path}")
    release = versions.get("workspace") or get_version(root, "workspace")
    add = "git add CHANGELOG.md && " if created else ""
    print(f'next: {add}git commit -am "Release {release}"')
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(prog="version.py", description=__doc__.split("\n")[0])
    parser.add_argument("--root", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    parser.add_argument("--no-lock", action="store_true", help="skip the Cargo.lock refresh")
    sub = parser.add_subparsers(dest="cmd")
    b = sub.add_parser("bump", help="bump one target by hand")
    b.add_argument("level")
    b.add_argument("target", nargs="?", default="workspace")
    sub.add_parser("status", help="pending changesets (default)")
    c = sub.add_parser("check", help="every shipped change since --base has a changeset")
    c.add_argument("--base", default="main")
    sub.add_parser("apply", help="apply the pending changesets")
    args = parser.parse_args(argv)
    root = os.path.abspath(args.root)
    try:
        if args.cmd == "bump":
            return cmd_bump(root, args.level, args.target, args.no_lock)
        if args.cmd == "check":
            return check(root, args.base)
        if args.cmd == "apply":
            return cmd_apply(root, args.no_lock)
        return cmd_status(root)
    except Fail as e:
        print(f"error: {e}", file=sys.stderr)
        return e.code


if __name__ == "__main__":
    sys.exit(main())
