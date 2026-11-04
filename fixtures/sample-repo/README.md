# sample-repo

Acceptance fixture for `pdh run`: `add` in `calc.sh` has a bug and
`sh test.sh` fails until it is fixed.

`.pdh/mock-fix.json` scripts model-mock to read the file, fix it and run the
tests, so the whole agent path can be tested without a real model.
