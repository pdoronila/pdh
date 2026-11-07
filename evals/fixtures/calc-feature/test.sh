#!/bin/sh
# Exits non-zero until calc.sh has sub().
. ./calc.sh

fail=0
check() {
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi
}

check "add 2 3" "$(add 2 3)" 5
check "sub 7 4" "$(sub 7 4 2>/dev/null)" 3

if [ $fail -eq 0 ]; then echo "PASS"; else echo "FAILED"; fi
exit $fail
