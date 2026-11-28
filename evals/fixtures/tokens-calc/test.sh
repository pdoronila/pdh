#!/bin/sh
# Exits non-zero until sum_to includes n. Prints one line per check, so its
# output is large on purpose (ADR 0031's token fixture).
. ./calc.sh
. ./ops.sh

fail=0
check() {
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $3, got $2"; fail=1; fi
}

i=1
while [ $i -le 1500 ]; do
  check "add $i $i" "$(add $i $i)" $(( i + i ))
  i=$(( i + 1 ))
done
check "op_0042 1" "$(op_0042 1)" 43
check "sum_to 4" "$(sum_to 4)" 10
check "sum_to 10" "$(sum_to 10)" 55

if [ $fail -eq 0 ]; then echo "PASS"; else echo "FAILED"; fi
exit $fail
