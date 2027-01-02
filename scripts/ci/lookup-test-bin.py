#!/usr/bin/env python3
"""Helpers for Cargo `--no-run --message-format=json` output.

Usage:
  lookup-test-bin.py <artifacts.json> <kind:lib|test> <target_name> [--package <pkg>]
  lookup-test-bin.py --render-errors <artifacts.json>
"""
import json
import os
import sys


def render_errors(path: str) -> int:
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                if not line.startswith("{"):
                    continue
                try:
                    d = json.loads(line)
                except ValueError:
                    continue
                if d.get("reason") == "compiler-message":
                    rendered = (d.get("message") or {}).get("rendered")
                    if rendered:
                        sys.stderr.write(rendered)
    except OSError as e:
        sys.stderr.write(f"lookup-test-bin: cannot read {path}: {e}\n")
        return 1
    return 0


def main() -> int:
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--render-errors":
        return render_errors(args[1])

    want_pkg = None
    pos = []
    i = 0
    while i < len(args):
        if args[i] == "--package" and i + 1 < len(args):
            want_pkg = args[i + 1]
            i += 2
        else:
            pos.append(args[i])
            i += 1

    if len(pos) != 3:
        sys.stderr.write(
            "usage: lookup-test-bin.py <artifacts.json> <kind:lib|test> <target_name> [--package <pkg>]\n"
            "       lookup-test-bin.py --render-errors <artifacts.json>\n"
        )
        return 2

    src, want_kind, want_name = pos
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
            if want_pkg is not None:
                pkg_id = d.get("package_id") or ""
                # Match `#pkg@ver` or `/pkg#ver` or `pkg ver`
                if f"/{want_pkg}#" not in pkg_id and f"#{want_pkg}@" not in pkg_id and not pkg_id.startswith(f"{want_pkg} "):
                    continue
            tgt = d.get("target") or {}
            kinds = tgt.get("kind") or []
            name = tgt.get("name") or ""
            if want_kind in kinds and name == want_name:
                found = exe

    if not found:
        sys.stderr.write(f"lookup-test-bin: no {want_kind} test executable named {want_name!r} in {src}\n")
        return 1
    if not os.access(found, os.X_OK):
        sys.stderr.write(f"lookup-test-bin: executable {found!r} is not executable\n")
        return 1

    print(found)
    return 0


if __name__ == "__main__":
    sys.exit(main())
