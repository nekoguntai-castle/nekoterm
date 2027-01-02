#!/usr/bin/env bash
# Print the exact comma-separated `nekoterm-core` feature set declared by `crates/nekoterm/Cargo.toml`
# (optionally appending `update-test-hooks` when `--with-update-hooks` is passed).
# Using this shared feature set across `build`, `test-update-hooks`, and `docker` lets Cargo and
# WebDAV sccache reuse a single `libnekoterm_core` compilation instead of rebuilding it 3-5 times.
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
import sys, tomllib
path, with_hooks = sys.argv[1], sys.argv[2] == "1"
with open(path, "rb") as f:
    data = tomllib.load(f)
dep = (data.get("dependencies") or {}).get("nekoterm-core")
if not isinstance(dep, dict) or not isinstance(dep.get("features"), list):
    sys.stderr.write(f"core-features: could not find dependencies.nekoterm-core.features in {path}\n")
    sys.exit(1)
feats = [str(x) for x in dep["features"]]
if not feats:
    sys.stderr.write(f"core-features: empty nekoterm-core feature list in {path}\n")
    sys.exit(1)
if with_hooks and "update-test-hooks" not in feats:
    feats.append("update-test-hooks")
print(",".join(feats))
PY
