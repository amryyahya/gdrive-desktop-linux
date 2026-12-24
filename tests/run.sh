#!/bin/bash
# Runs every test, one process per test case (each has its own HOME), a few at a time.
cd "$(dirname "$0")/.." || exit 1
export QT_QPA_PLATFORM=offscreen
python3 - <<'PY' | xargs -P "${JOBS:-6}" -I{} bash -c 'out=$(timeout 90 python3 -m unittest {} 2>&1) && echo "ok   {}" || { echo "FAIL {}"; echo "$out"; exit 1; }'
import unittest
def walk(s):
    for t in s:
        if isinstance(t, unittest.TestSuite): yield from walk(t)
        else: yield t.id()
print("\n".join(walk(unittest.defaultTestLoader.discover("tests", top_level_dir="."))))
PY
