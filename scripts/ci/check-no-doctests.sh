#!/usr/bin/env bash
# Guard: verify the workspace has zero runnable Rust doctests so the CI `test` job can skip
# `cargo test --workspace --doc` (which otherwise forces compiling `libnekoterm.rlib` and
# running `rustdoc` across all workspace crates for 0 doctests). If someone adds a runnable
# doctest in the future, this check fails in `test` and reminds them to re-enable `--doc`.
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

def is_runnable_fence(info):
    tokens = [t.strip() for t in re.split(r'[,\s]+', info.strip().lower()) if t.strip()]
    return not any(t in skip_langs for t in tokens)

found = []
for path in sorted(glob.glob(os.path.join(root, "crates", "*", "src", "**", "*.rs"), recursive=True)):
    rel = os.path.relpath(path, root)
    with open(path, encoding="utf-8", errors="replace") as f:
        lines = f.readlines()

    # 1. Line doc comments (/// and //!): fenced (``` or ~~~) and 4-space indented code blocks.
    in_fence = None  # fence char ('`' or '~')
    prev_doc_blank = False
    for lineno, line in enumerate(lines, 1):
        # Catch #[doc = "..."] / #![doc = "..."] containing code fences or include_str!
        if re.match(r'^[ \t]*#!?\[doc\b', line):
            if "```" in line or "~~~" in line or "include_str!" in line:
                found.append(f"{rel}:{lineno}: doc attribute may contain doctest: {line.strip()}")
            in_fence = None
            prev_doc_blank = False
            continue

        dm = re.match(r'^[ \t]*(?:///|//!)(.*)$', line)
        if not dm:
            # Non-doc line always resets fence/indent state so unclosed fences cannot flip polarity.
            in_fence = None
            prev_doc_blank = False
            continue

        body = dm.group(1)
        # Strip the single conventional leading space after /// or //!
        content = body[1:] if body.startswith(" ") else body

        fm = re.match(r'^[ \t]*(`{3,}|~{3,})([^\n]*)$', content)
        if fm:
            fchar = fm.group(1)[0]
            if in_fence is None:
                in_fence = fchar
                info = fm.group(2)
                if is_runnable_fence(info):
                    found.append(f"{rel}:{lineno}: {fm.group(1)}{info.strip()}")
            elif in_fence == fchar and fm.group(2).strip() == "":
                in_fence = None
            prev_doc_blank = False
            continue

        if in_fence is not None:
            continue

        if content.strip() == "":
            prev_doc_blank = True
            continue

        # CommonMark 4-space indented code block after a blank doc line (rustdoc runs these!).
        if prev_doc_blank and (content.startswith("    ") or content.startswith("\t")):
            # Ignore list item continuations (not strictly indented code blocks after blank if preceded by list,
            # though rustdoc only treats 4-space after blank paragraph break as code).
            found.append(f"{rel}:{lineno}: indented doc code block: {content.strip()[:60]}")
            prev_doc_blank = False
            continue

        prev_doc_blank = False

    # 2. Block doc comments (/** ... */ and /*! ... */).
    text = "".join(lines)
    for bm in re.finditer(r'/\*[*!](?!\*)(.*?)\*/', text, re.DOTALL):
        start_line = text.count("\n", 0, bm.start()) + 1
        in_bfence = None
        for offset, raw in enumerate(bm.group(1).splitlines()):
            cleaned = re.sub(r'^[ \t]*\*?[ \t]?', '', raw)
            fm = re.match(r'^[ \t]*(`{3,}|~{3,})([^\n]*)$', cleaned)
            if fm:
                fchar = fm.group(1)[0]
                if in_bfence is None:
                    in_bfence = fchar
                    info = fm.group(2)
                    if is_runnable_fence(info):
                        found.append(f"{rel}:{start_line + offset}: block-doc {fm.group(1)}{info.strip()}")
                elif in_bfence == fchar and fm.group(2).strip() == "":
                    in_bfence = None

if found:
    sys.stderr.write("FAIL: found runnable Rust doctest block(s) while CI `test` skips `--doc`:\n")
    for item in found:
        sys.stderr.write(f"  {item}\n")
    sys.stderr.write("Either mark non-runnable examples ```text / ```ignore or re-enable `cargo test --doc` in .forgejo/workflows/ci.yml.\n")
    sys.exit(1)

print("ok: 0 runnable Rust doctests across crates/*/src")
PY
