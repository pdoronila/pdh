#!/bin/sh
# PDH cargo shim (written by exec@1): runs the next `cargo` on PATH and
# records cargo's lock waits in $PDH_CARGO_NOTICES, whatever the command
# does with stderr. stdout and the exit status pass through untouched.
pdh_self=$(dirname -- "$0")
pdh_path=
pdh_ifs=$IFS
set -f
IFS=:
for pdh_dir in $PATH; do
  [ "$pdh_dir" = "$pdh_self" ] && continue
  pdh_path=${pdh_path:+$pdh_path:}$pdh_dir
done
IFS=$pdh_ifs
set +f
PATH=$pdh_path
export PATH
[ -n "${PDH_CARGO_NOTICES:-}" ] || exec cargo "$@"
pdh_tmp=$(mktemp -d "${TMPDIR:-/tmp}/pdh-cargo.XXXXXX" 2>/dev/null) || exec cargo "$@"
pdh_fifo=$pdh_tmp/stderr
if ! mkfifo "$pdh_fifo" 2>/dev/null; then
  rm -rf "$pdh_tmp"
  exec cargo "$@"
fi
(
  pdh_since=
  while IFS= read -r pdh_line || [ -n "$pdh_line" ]; do
    printf '%s\n' "$pdh_line" >&2
    case $pdh_line in
      *"Blocking waiting for file lock"*)
        printf '%s\n' "$pdh_line" >> "$PDH_CARGO_NOTICES"
        [ -n "$pdh_since" ] || pdh_since=$(date +%s)
        ;;
      *)
        if [ -n "$pdh_since" ]; then
          printf 'lock acquired after %ss\n' "$(( $(date +%s) - pdh_since ))" >> "$PDH_CARGO_NOTICES"
          pdh_since=
        fi
        ;;
    esac
  done < "$pdh_fifo"
) &
pdh_reader=$!
cargo "$@" 2> "$pdh_fifo"
pdh_status=$?
wait "$pdh_reader"
rm -rf "$pdh_tmp"
exit "$pdh_status"
