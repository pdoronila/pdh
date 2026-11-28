#!/bin/sh
# Runs every test script.
status=0
for t in test.sh mirror_test.sh; do
  echo "== $t"
  sh "$t" || status=1
done
exit $status
