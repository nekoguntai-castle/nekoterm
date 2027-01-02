#!/usr/bin/env bash
# Print comma-separated nekoterm-core feature list from crates/nekoterm/Cargo.toml.
# Usage: scripts/ci/core-features.sh [--with-update-hooks]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
with_hooks=0
for arg in "$@"; do
  case "$arg" in
    --with-update-hooks) with_hooks=1 ;;
    *) echo "usage: $0 [--with-update-hooks]" >&2; exit 2 ;;
  esac
done

python3 - "$ROOT/crates/nekoterm/Cargo.toml" "$with_hooks" <<'PY'
import re, sys
txt = open(sys.argv[1], encoding="utf-8").read()
with_hooks = sys.argv[2] == "1"
m = re.search(r'nekoterm-core\s*=\s*\{[^}]*features\s*=\s*\[([^\]]*)\]', txt, re.S)
if not m:
    sys.stderr.write("core-features: could not locate nekoterm-core features in crates/nekoterm/Cargo.toml\n")
    sys.exit(1)
feats = re.findall(r'"([^"]+)"', m.group(1))
if not feats:
    sys.stderr.write("core-features: extracted 0 features\n")
    sys.exit(1)
if with_hooks and "update-test-hooks" not in feats:
    feats.append("update-test-hooks")
print(",".join(feats))
PY
