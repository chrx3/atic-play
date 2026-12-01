#!/bin/sh
# Computes the sha256 of the compiled play-adapter-archive binary and writes it
# into provider.json. Run after `cargo build -p play-adapter-archive`.
set -eu
cd "$(dirname "$0")"

BIN="${1:-}"
if [ -z "$BIN" ]; then
  for dir in "${CARGO_TARGET_DIR:-}" ../../target ./target; do
    if [ -n "$dir" ] && [ -x "$dir/debug/play-adapter-archive" ]; then
      BIN="$dir/debug/play-adapter-archive"
      break
    fi
  done
fi
if [ -z "$BIN" ] || [ ! -x "$BIN" ]; then
  echo "usage: make-manifest.sh [/path/to/play-adapter-archive]" >&2
  exit 1
fi

if command -v shasum >/dev/null 2>&1; then
  HASH="$(shasum -a 256 "$BIN" | awk '{print $1}')"
else
  HASH="$(sha256sum "$BIN" | awk '{print $1}')"
fi

python3 - "$HASH" <<'EOF'
import json, sys
path = "provider.json"
with open(path, encoding="utf-8") as handle:
    manifest = json.load(handle)
manifest["sha256"] = sys.argv[1]
with open(path, "w", encoding="utf-8") as handle:
    json.dump(manifest, handle, indent=2, ensure_ascii=False)
    handle.write("\n")
print("sha256:", sys.argv[1])
EOF
