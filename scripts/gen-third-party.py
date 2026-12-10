#!/usr/bin/env python3
"""Generate THIRD-PARTY-RUST.txt for the macOS or Linux builds of NekoTerm.

Mirrors scripts/windows/gen-third-party.ps1 for the targets of one platform
(macOS: aarch64-apple-darwin and x86_64-apple-darwin; Linux: x86_64-unknown-linux-gnu and
aarch64-unknown-linux-gnu):
  - Collects every non-workspace runtime crate via `cargo metadata --offline --locked`
    and `cargo tree --offline --locked -p nekoterm --target <triple> -e normal,no-proc-macro`.
  - Refuses GPL/LGPL-only crates (picks permissive options in dual-licensed OR expressions).
  - Deduplicates identical licence texts into Part 2 and references them from Part 1.
  - Falls back to SPDX texts in packaging/windows/licenses/spdx/ when a crate ships no file.
  - Appends the Rust standard library copyright/notices from the pinned toolchain sysroot (Part 3).

Usage:
  scripts/gen-third-party.py --platform linux|macos --output <path> [--target <triple>...] [--check]
"""

from __future__ import annotations

import argparse
import hashlib
import html
import json
import os
import re
import subprocess
import sys
from pathlib import Path

PLATFORMS = {
    "linux": ("Linux", [("x64", "x86_64-unknown-linux-gnu"), ("arm64", "aarch64-unknown-linux-gnu")]),
    "macos": ("macOS", [("arm64", "aarch64-apple-darwin"), ("x64", "x86_64-apple-darwin")]),
}

RANK = {
    "MIT": 0,
    "MIT-0": 1,
    "0BSD": 1,
    "Apache-2.0": 2,
    "BSD-2-Clause": 3,
    "BSD-3-Clause": 4,
    "ISC": 5,
    "Zlib": 6,
    "Unicode-3.0": 8,
    "BSL-1.0": 9,
    "Unlicense": 10,
    "CC0-1.0": 11,
    "MPL-2.0": 20,
}

LICENCE_NAME_RE = re.compile(
    r"^(LICEN[CS]E|COPYING|COPYRIGHT|AUTHORS|UNLICEN[CS]E|NOTICE)", re.IGNORECASE
)
CODE_EXT_RE = re.compile(r"\.(rs|toml|py|json|yml|yaml|sh|c|h)$", re.IGNORECASE)
GPL_NAME_RE = re.compile(r"GPL|LESSER", re.IGNORECASE)
TREE_LINE_RE = re.compile(r"^(\S+) v(\S+)")


def fail(msg: str) -> None:
    print(f"gen-third-party.py: {msg}", file=sys.stderr)
    sys.exit(1)


def run_cmd(cmd: list[str], cwd: Path) -> str:
    env = os.environ.copy()
    env["RUSTUP_AUTO_INSTALL"] = "0"
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    if proc.returncode != 0:
        err = proc.stderr.strip() or proc.stdout.strip()
        fail(f"command failed ({' '.join(cmd)}): {err}")
    return proc.stdout


def get_rank(spdx_id: str) -> int:
    if "GPL" in spdx_id.upper():
        return 1000
    return RANK.get(spdx_id, 500)


def resolve_expression(expr: str) -> list[str]:
    text = expr.replace("/", " OR ")
    tokens = re.findall(r"\(|\)|[^\s()]+", text)
    pos = 0

    def peek() -> str | None:
        return tokens[pos] if pos < len(tokens) else None

    def take() -> str | None:
        nonlocal pos
        if pos >= len(tokens):
            return None
        tok = tokens[pos]
        pos += 1
        return tok

    def parse_or() -> tuple[list[str], int]:
        best_ids, best_score = parse_and()
        while peek() == "OR":
            take()
            alt_ids, alt_score = parse_and()
            if alt_score < best_score:
                best_ids, best_score = alt_ids, alt_score
        return best_ids, best_score

    def parse_and() -> tuple[list[str], int]:
        ids, score = parse_atom()
        ids = list(ids)
        while peek() == "AND":
            take()
            n_ids, n_score = parse_atom()
            for i in n_ids:
                if i not in ids:
                    ids.append(i)
            if n_score > score:
                score = n_score
        return ids, score

    def parse_atom() -> tuple[list[str], int]:
        tok = take()
        if tok is None:
            fail(f"bad licence expression '{expr}'")
        if tok == "(":
            res = parse_or()
            if take() != ")":
                fail(f"bad licence expression '{expr}' (missing ')')")
            return res
        if tok in ("AND", "OR", "WITH", ")"):
            fail(f"bad licence expression '{expr}'")
        spdx_id = tok.rstrip("+")
        if peek() == "WITH":
            take()
            take()
        return [spdx_id], get_rank(spdx_id)

    ids, _ = parse_or()
    if pos != len(tokens):
        fail(f"bad licence expression '{expr}'")
    return ids


def read_normalised(path: Path) -> str:
    raw = path.read_bytes().decode("utf-8", errors="replace").lstrip("\ufeff")
    raw = raw.replace("\r\n", "\n").replace("\r", "\n")
    lines = [line.rstrip() for line in raw.split("\n")]
    return "\n".join(lines).strip("\n") + "\n"


def get_licence_files(crate_dir: Path, pkg: dict) -> list[str]:
    names: list[str] = []
    for entry in crate_dir.iterdir():
        if not entry.is_file():
            continue
        name = entry.name
        if not LICENCE_NAME_RE.match(name):
            continue
        if CODE_EXT_RE.search(name):
            continue
        if GPL_NAME_RE.search(name):
            continue
        names.append(name)
    lf = pkg.get("license_file")
    if lf:
        root = crate_dir.resolve()
        full = (crate_dir / lf).resolve()
        try:
            rel = full.relative_to(root).as_posix()
        except ValueError:
            rel = None
        if rel and full.is_file() and rel not in names:
            names.append(rel)
    names.sort()
    return names


def html_to_plain(text: str) -> str:
    text = re.sub(r"<style[^>]*>.*?</style>", "", text, flags=re.IGNORECASE | re.DOTALL)
    text = re.sub(r"<script[^>]*>.*?</script>", "", text, flags=re.IGNORECASE | re.DOTALL)
    text = re.sub(r"<br\s*/?>", "\n", text, flags=re.IGNORECASE)
    text = re.sub(r"</(p|div|li|h[1-6]|pre|tr)>", "\n", text, flags=re.IGNORECASE)
    text = re.sub(r"<[^>]+>", "", text)
    text = html.unescape(text)
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    lines = [line.rstrip() for line in text.split("\n")]
    out = re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip("\n") + "\n"
    return out


def wrap_line(prefix: str, items: list[str], sep: str, width: int = 78) -> str:
    indent = " " * len(prefix)
    lines: list[str] = []
    cur = prefix
    first = True
    for i, item in enumerate(items):
        piece = item + (sep.rstrip() if i < len(items) - 1 else "")
        if not first and len(cur) + 1 + len(piece) > width:
            lines.append(cur)
            cur = indent + piece
        else:
            cur = (cur + piece) if first else (cur + " " + piece)
        first = False
    lines.append(cur)
    return "\n".join(lines) + "\n"


def generate(repo_root: Path, targets: list[tuple[str, str]], os_name: str) -> str:
    spdx_dir = repo_root / "packaging" / "windows" / "licenses" / "spdx"
    meta_packages: list[dict] = []
    own_ids: set[str] = set()
    for _, triple in targets:
        raw = run_cmd(
            ["cargo", "metadata", "--format-version", "1", "--offline", "--locked", "--filter-platform", triple],
            repo_root,
        )
        m = json.loads(raw)
        meta_packages.extend(m.get("packages", []))
        own_ids.update(m.get("workspace_members", []))

    rust_version = run_cmd(["rustc", "--version"], repo_root).strip()
    sysroot = Path(run_cmd(["rustc", "--print", "sysroot"], repo_root).strip())

    sets: dict[str, set[str]] = {}
    for arch, triple in targets:
        out = run_cmd(
            [
                "cargo",
                "tree",
                "--offline",
                "--locked",
                "-p",
                "nekoterm",
                "--target",
                triple,
                "-e",
                "normal,no-proc-macro",
                "--prefix",
                "none",
            ],
            repo_root,
        )
        s: set[str] = set()
        for line in out.splitlines():
            m = TREE_LINE_RE.match(line.strip())
            if m:
                s.add(f"{m.group(1)} {m.group(2)}")
        if not s:
            fail(f"cargo tree listed no crates for nekoterm on {triple}")
        sets[arch] = s

    by_key = {f"{p['name']} {p['version']}": p for p in meta_packages}
    crates: dict[str, dict] = {}
    for s in sets.values():
        for k in s:
            pkg = by_key.get(k)
            if not pkg:
                fail(f"{k} is in the dependency tree but not in cargo metadata")
            if pkg["id"] in own_ids:
                continue
            crates[k] = pkg

    text_id_by_hash: dict[str, str] = {}
    texts: dict[str, dict] = {}
    next_id = 1
    spdx_cache: dict[str, str] = {}
    infos: list[dict] = []
    fallbacks: list[str] = []

    def add_text(body: str, label: str, crate_key: str, is_fb: bool) -> str:
        nonlocal next_id
        h = hashlib.sha256(body.encode("utf-8")).hexdigest()
        if h not in text_id_by_hash:
            tid = f"T{next_id:03d}"
            next_id += 1
            text_id_by_hash[h] = tid
            texts[tid] = {"text": body, "labels": set(), "crates": [], "fallback": is_fb}
        tid = text_id_by_hash[h]
        texts[tid]["labels"].add(label)
        if crate_key not in texts[tid]["crates"]:
            texts[tid]["crates"].append(crate_key)
        return tid

    for k in sorted(crates.keys()):
        p = crates[k]
        crate_dir = Path(p["manifest_path"]).parent
        declared = p.get("license") or ""
        used = resolve_expression(declared) if declared else []
        for u in used:
            if "GPL" in u.upper():
                fail(
                    f"{k} is used under {u} (declared '{declared}'): GPL/LGPL is not allowed in {os_name} builds"
                )
        files = get_licence_files(crate_dir, p)
        refs: list[str] = []
        is_fb = False
        for fname in files:
            body = read_normalised(crate_dir / fname)
            if not body.strip():
                continue
            tid = add_text(body, fname, k, False)
            refs.append(f"{tid} ({fname})")
        if not refs:
            if not used:
                fail(f"{k} declares no licence and ships no licence file")
            is_fb = True
            for u in used:
                if u not in spdx_cache:
                    sp = spdx_dir / f"{u}.txt"
                    if not sp.is_file():
                        fail(f"{k} needs standard SPDX text '{u}' but {sp} does not exist")
                    spdx_cache[u] = read_normalised(sp)
                tid = add_text(spdx_cache[u], f"SPDX standard text: {u}", k, True)
                refs.append(f"{tid} (standard {u} text)")
            fallbacks.append(k)

        source = p.get("source") or ""
        norm_dir = crate_dir.as_posix()
        if source.startswith("registry+"):
            src_desc = "crates.io"
        elif source:
            src_desc = source
        elif (m := re.search(r"(third_party/[^/]+)$", norm_dir)):
            src_desc = f"path {m.group(1)} (patched copy kept in this repository)"
        else:
            fail(f"{k} is a path dependency outside third_party/: {norm_dir}")

        infos.append(
            {
                "key": k,
                "name": p["name"],
                "version": p["version"],
                "declared": declared or "(none declared; see the licence file)",
                "used": " AND ".join(used),
                "source": src_desc,
                "repo": p.get("repository") or "",
                "authors": p.get("authors") or [],
                "refs": refs,
                "fallback": is_fb,
            }
        )

    rule = "=" * 78
    thin = "-" * 78
    parts: list[str] = []
    parts.append(
        f"NekoTerm: third-party Rust crates in the {os_name} builds\n"
        f"{rule}\n\n"
        f"This file lists every Rust crate compiled into the {os_name} nekoterm binary,\n"
        f"with the licence each crate declares and the licence texts and notices that\n"
        f"come with it. Generated by scripts/gen-third-party.py.\n\n"
        f"NekoTerm itself is under the PolyForm Noncommercial License 1.0.0 (NekoTerm-LICENSE.txt).\n\n"
        f"Targets:\n"
    )
    for arch, triple in targets:
        cnt = sum(1 for k in sets[arch] if k in crates)
        parts.append(f"  {arch:<8} {triple:<26} nekoterm       {cnt:4d} crates\n")
    parts.append(f"  {'union':<8} {'':<26} {'':<14} {len(crates):4d} crates\n")
    parts.append(f"\nToolchain: {rust_version}\n")
    if fallbacks:
        parts.append(
            f"\nCrates without a bundled licence file (standard SPDX text supplied): "
            f"{', '.join(fallbacks)}\n"
        )

    parts.append(f"\nPART 1: CRATES ({len(infos)})\n{rule}\n\n")
    for info in infos:
        parts.append(f"{info['name']} {info['version']}\n")
        parts.append(f"  Declared: {info['declared']}\n")
        if info["used"]:
            parts.append(f"  Used:     {info['used']}\n")
        parts.append(f"  Source:   {info['source']}\n")
        if info["repo"]:
            parts.append(f"  Repo:     {info['repo']}\n")
        parts.append(wrap_line("  Texts:    ", info["refs"], ", "))
        parts.append("\n")

    parts.append(f"\nPART 2: LICENCE TEXTS AND NOTICES ({len(texts)})\n{rule}\n\n")
    for tid in sorted(texts.keys()):
        entry = texts[tid]
        labels = ", ".join(sorted(entry["labels"]))
        parts.append(f"{thin}\n{tid}: {labels}\n")
        parts.append(wrap_line("Used by: ", entry["crates"], ", "))
        parts.append(f"{thin}\n\n{entry['text']}\n")

    parts.append(f"\nPART 3: RUST STANDARD LIBRARY\n{rule}\n\n")
    stdlib_candidates = [
        sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html",
        sysroot / "share" / "doc" / "rust" / "COPYRIGHT",
    ]
    stdlib_text = None
    for cand in stdlib_candidates:
        if cand.is_file():
            raw = read_normalised(cand)
            stdlib_text = html_to_plain(raw) if cand.suffix == ".html" else raw
            break
    if stdlib_text is None:
        parts.append(
            f"Rust standard library ({rust_version}) is dual-licensed under MIT OR Apache-2.0.\n"
            f"Toolchain sysroot did not include COPYRIGHT-library.html (minimal profile without rust-docs).\n"
            f"See https://github.com/rust-lang/rust/blob/master/COPYRIGHT.\n"
        )
    else:
        parts.append(stdlib_text)

    return "".join(parts)


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate THIRD-PARTY-RUST.txt for macOS or Linux")
    parser.add_argument("--platform", required=True, choices=sorted(PLATFORMS), help="Platform whose builds the file covers")
    parser.add_argument("--output", required=True, help="Output file path")
    parser.add_argument(
        "--target",
        action="append",
        help="Target triple (repeatable; defaults to the platform's two targets)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Fail if --output does not match generated contents",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parents[1]
    os_name, targets = PLATFORMS[args.platform]
    if args.target:
        targets = []
        for t in args.target:
            arch = "arm64" if t.startswith("aarch64-") else ("x64" if t.startswith("x86_64-") else t)
            targets.append((arch, t))

    content = generate(repo_root, targets, os_name)
    out_path = Path(args.output)
    if args.check:
        if not out_path.is_file():
            fail(f"{out_path} does not exist")
        existing = out_path.read_text(encoding="utf-8")
        if existing != content:
            fail(f"{out_path} is out of date; regenerate with scripts/gen-third-party.py --platform {args.platform}")
        print(f"ok: {out_path} is up to date")
        return

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(content.encode("utf-8"))
    print(f"wrote {out_path} ({len(content.encode('utf-8'))} bytes)")


if __name__ == "__main__":
    main()
