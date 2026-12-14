---
workspace: patch
---
Automatic updates: installing refuses a release whose `bin/` holds anything but regular files (a symlink or folder would skip signature checks), a failed same-protocol update is logged as `daemon.update.failed` (not `daemon.upgrade.failed`), and `install_release`'s restart-needed, rollback and handover paths are tested.
