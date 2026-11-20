#!/bin/sh
# Acceptance for the mini-pdh tasks, run in the task's workspace:
#   sh checks/mini-pdh.sh <task>
# Puts the task's held-out tests (checks/mini-pdh/<task>/) in place, over any
# the agent wrote or changed, then the whole workspace must build and pass.
set -e
here=$(cd "$(dirname "$0")" && pwd)
held="$here/mini-pdh/$1"
[ -n "$1" ] && [ -d "$held" ] || { echo "no held-out tests for '$1'" >&2; exit 2; }
cp -R "$held/." .
cp "$here/../fixtures/mini-pdh/crates/kernel/tests/bus.rs" crates/kernel/tests/bus.rs
cargo test --workspace --offline -q
