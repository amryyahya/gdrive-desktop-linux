#!/bin/bash
# Runs every test in a process of its own (each has its own HOME), several at a time.
# Plain "cargo test" works too, but runs them one after another.
cd "$(dirname "$0")/.." || exit 1
bins=$(cargo test --no-run --message-format=json 2>/dev/null |
    python3 -c 'import json,sys
for l in sys.stdin:
    m = json.loads(l)
    if m.get("executable") and m["profile"]["test"]: print(m["executable"])')
[ -n "$bins" ] || { cargo test --no-run; exit 1; }
for bin in $bins; do "$bin" --list --format terse | sed -n "s|^\(.*\): test$|$bin \1|p"; done |
    xargs -P "${JOBS:-6}" -L1 bash -c 'out=$(timeout 90 "$0" --exact "$1" 2>&1) && echo "ok   $1" || { echo "FAIL $1"; echo "$out"; exit 1; }'
