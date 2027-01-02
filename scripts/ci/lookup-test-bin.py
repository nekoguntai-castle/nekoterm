#!/usr/bin/env python3
"""Look up a compiled test binary path from `cargo test --no-run --message-format=json`."""
import json
import sys

if len(sys.argv) != 4:
    sys.stderr.write("usage: lookup-test-bin.py <artifacts.json> <kind:lib|test> <target_name>\n")
    sys.exit(2)

src, want_kind, want_name = sys.argv[1], sys.argv[2], sys.argv[3]
found = ""
with open(src, "r", encoding="utf-8", errors="replace") as f:
    for line in f:
        if not line.startswith("{"):
            continue
        try:
            d = json.loads(line)
        except ValueError:
            continue
        if d.get("reason") != "compiler-artifact":
            continue
        prof = d.get("profile")
        if not isinstance(prof, dict) or prof.get("test") is not True:
            continue
        exe = d.get("executable")
        if not exe:
            continue
        tgt = d.get("target") or {}
        kinds = tgt.get("kind") or []
        name = tgt.get("name") or ""
        if want_kind in kinds and name == want_name:
            found = exe

if not found:
    sys.stderr.write(f"lookup-test-bin: no {want_kind} test executable named {want_name!r} in {src}\n")
    sys.exit(1)

print(found)
