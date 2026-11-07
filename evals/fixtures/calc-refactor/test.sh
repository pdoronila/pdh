#!/bin/sh
# Behaviour must not change; the refactor must introduce arith().
. ./calc.sh

fail=0
check() {
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi
}

check "add 2 3" "$(add 2 3)" 5
check "mul 4 5" "$(mul 4 5)" 20
if grep -q '^arith()' calc.sh; then echo "ok   arith helper"; else echo "FAIL arith helper missing"; fail=1; fi

if [ $fail -eq 0 ]; then echo "PASS"; else echo "FAILED"; fi
exit $fail
