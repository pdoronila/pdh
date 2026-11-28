#!/bin/sh
# Checks the package mirror is reachable. It isn't in this fixture: a
# failure that has nothing to do with calc.sh (ADR 0032's eval task).
echo "FAIL mirror: could not reach mirror.example.invalid (network unavailable)"
exit 1
