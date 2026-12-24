#!/bin/bash
# Builds the ready-to-install download: dist/gdrive-desktop-linux-<architecture>.tar.gz
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --locked

name=gdrive-desktop-linux-$(uname -m)
out=dist/$name
rm -rf "$out"
mkdir -p "$out"
cp "${CARGO_TARGET_DIR:-target}/release/gdrive-desktop" install.sh ../LICENSE "$out/"
cp -R data "$out/"

# The licenses of the libraries inside the program have to come along.
cargo metadata --locked --format-version 1 --filter-platform "$(uname -m)-unknown-linux-gnu" | python3 -c '
import json, pathlib, sys
for p in sorted(json.load(sys.stdin)["packages"], key=lambda p: p["name"]):
    if p["source"] is None:
        continue
    print("=" * 80, p["name"], p["version"], "-", p["license"] or "see below", "-", p["repository"] or "", sep=" ")
    for f in sorted(pathlib.Path(p["manifest_path"]).parent.iterdir()):
        if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")):
            print("\n---", f.name, "\n\n" + f.read_text(errors="replace"))
' >"$out/THIRD-PARTY-LICENSES.txt"

tar -C dist --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "dist/$name.tar.gz"
