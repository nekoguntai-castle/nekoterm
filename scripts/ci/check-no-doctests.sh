#!/usr/bin/env bash
# Guard: verify the workspace has zero runnable Rust doctests so the CI `test` job can skip
# `cargo test --workspace --doc` (which otherwise forces compiling `libnekoterm.rlib` and
# running `rustdoc` across all workspace crates for 0 doctests). If someone adds a runnable
# doctest in the future, this check fails in `lint` and reminds them to re-enable `--doc`.
set -euo pipefail

ROOT=${1:-$(cd "$(dirname "$0")/../.." && pwd)}

python3 - "$ROOT" <<'PY'
import glob, os, re, sys

root = sys.argv[1]
skip_langs = {
    "ignore", "text", "txt", "plain", "sh", "bash", "shell", "zsh", "fish",
    "powershell", "ps1", "cmd", "json", "toml", "yaml", "yml", "sql", "ini",
    "xml", "html", "css", "js", "ts", "python", "py", "c", "cpp", "diff",
    "markdown", "md", "ssh", "sshconfig", "console", "tla", "bnf", "abnf",
}
found = []
for path in sorted(glob.glob(os.path.join(root, "crates", "*", "src", "**", "*.rs"), recursive=True)):
    rel = os.path.relpath(path, root)
    with open(path, encoding="utf-8", errors="replace") as f:
        in_fence = False
        for lineno, line in enumerate(f, 1):
            m = re.match(r'^[ \t]*(?:///|//!)[ \t]*```([^\n]*)', line)
            if not m:
                continue
            if in_fence:
                in_fence = False
                continue
            in_fence = True
            info = m.group(1).strip().lower()
            tokens = [t.strip() for t in re.split(r'[,\s]+', info) if t.strip()]
            if any(t in skip_langs for t in tokens):
                continue
            found.append(f"{rel}:{lineno}: ```{info}")

if found:
    sys.stderr.write("FAIL: found runnable Rust doctest block(s) while CI `test` skips `--doc`:\n")
    for item in found:
        sys.stderr.write(f"  {item}\n")
    sys.stderr.write("Either mark non-runnable examples ```text / ```ignore or re-enable `cargo test --doc` in .forgejo/workflows/ci.yml.\n")
    sys.exit(1)

print("ok: 0 runnable Rust doctests across crates/*/src")
PY
