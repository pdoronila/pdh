#!/bin/sh
# Exits non-zero until sum_to includes n.
. ./calc.sh

fail=0
check() {
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi
}

check "sum_to 4" "$(sum_to 4)" 10
check "sum_to 10" "$(sum_to 10)" 55

if [ $fail -eq 0 ]; then echo "PASS"; else echo "FAILED"; fi
exit $fail
