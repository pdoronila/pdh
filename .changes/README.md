# Changesets

Branches never edit versions. A change to shipped code adds a changeset here,
`.changes/<kebab-name>.md`:

```
---
workspace: minor
web-fetch: patch
---
web.fetch follows same-host redirects.
```

The front matter has one `<target>: patch|minor|major` per line; the body is a line (or a few)
for CHANGELOG.md. Patch for fixes, minor for features or behaviour changes.

| Target | Version it bumps | For changes in |
| --- | --- | --- |
| `workspace` | root `Cargo.toml` `[workspace.package] version` (`pdh --version`) | crates/, clients/, proc-plugins/ |
| `<plugin>` (folder name) | `version` in its `pdh-plugin.toml` | plugins/, proc-plugins/, plugins-proc/ |
| `plugins-workspace` | `plugins/Cargo.toml` `[workspace.package] version` | plugins/pdh-guest, plugins/Cargo.toml, plugin library crates (web-core) |
| `pdh-codemax`, `pdh-review` | `version` in their own Cargo.toml | crates/pdh-codemax, crates/pdh-review |

No changeset for docs, ADRs, tests only, evals/, CI, skills/, agents/, profiles/, pipelines/ or
catalog/.

- `just changes`: pending changesets, the merged level per target (the highest wins), errors.
- `just changes-check [base]`: fails when the branch changed shipped code without a changeset
  (CI runs it on pull requests).
- `just version`: at release, bumps every target, refreshes the lock files, prepends
  CHANGELOG.md and deletes the changesets; commit, then `just release`.
- `just bump <level> [target]`: bump by hand.

All of them are `scripts/version.py` (tests: `scripts/version-test.py`).
