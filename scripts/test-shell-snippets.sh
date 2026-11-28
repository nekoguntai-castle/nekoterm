#!/bin/bash
# The bash snippet of assets/shell-integration under a real interactive bash (a pty from script(1)),
# no application and no display needed:
#   1. PROMPT_COMMAND that rewrites PS1 on every prompt: A and B marks still reach every prompt, D
#      carries the status, and a later PROMPT_COMMAND entry still sees the status in $?.
#   2. `set -u`: no "unbound variable", marks sent.
#   3. Sourced twice: hooked once.
#   4. PROMPT_COMMAND as an array (bash 5.1+).
#   5. A child bash that inherits an exported PROMPT_COMMAND without the functions: no errors.
#   6. No PROMPT_COMMAND at all.
#   0. The PowerShell snippet under pwsh, when installed (PWSH_ONLY=1 runs only this part; no pty needed).
# zsh and fish are not installed on the machines this runs on: those snippets are not exercised here.
#
#   scripts/test-shell-snippets.sh [snippet]      (default: assets/shell-integration/nekoterm.bash)
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SNIP=${1:-$ROOT/assets/shell-integration/nekoterm.bash}
TMP=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-snip.XXXXXX")
[ -n "${KEEP:-}" ] || trap 'rm -rf "$TMP"' EXIT
FAIL=0
ESC=$'\e'; BEL=$'\a'
A="${ESC}]133;A${BEL}"; B="${ESC}]133;B${BEL}"

ok() { echo "ok:   $1"; }
bad() { echo "FAIL: $1"; FAIL=1; }
has() { grep -qaF -- "$2" "$1"; }
count() { grep -oaF -- "$2" "$1" | wc -l; }

# run NAME RCTEXT CMD...: an interactive bash started with RCTEXT as its rc file (it sources the
# snippet where the text says `SOURCE`), each CMD typed at a prompt; the raw output is $TMP/NAME.out.
run() {
    local name=$1 rc=$2; shift 2
    printf '%s\n' "${rc//SOURCE/source \"$SNIP\"}" > "$TMP/$name.rc"
    {
        sleep 1
        for c in "$@"; do printf '%s\n' "$c"; sleep 0.5; done
        sleep 0.5
    } | timeout 30 script -qefc "env HOME=$TMP TERM=xterm bash --noprofile --rcfile $TMP/$name.rc -i" /dev/null > "$TMP/$name.out" 2>&1
}


# 0. The PowerShell snippet under pwsh (skipped when pwsh is not installed; the Windows PowerShell
#    5.1 and pwsh runs are in crates/nekoterm-core/tests/pwsh_snippet.rs). No pty needed.
PS1SNIP=$ROOT/assets/shell-integration/nekoterm.ps1; PS1DIR="$TMP/p w"
if command -v cygpath >/dev/null 2>&1; then PS1SNIP=$(cygpath -w "$PS1SNIP"); PS1DIR="$(cygpath -w "$TMP")\p w"; fi
if command -v pwsh >/dev/null 2>&1; then
    mkdir -p "$TMP/p w"
    TERM_PROGRAM=NekoTerm pwsh -NoProfile -NonInteractive -Command ". '$PS1SNIP'; Set-Location -LiteralPath '$PS1DIR'; [Console]::Out.Write((prompt)); \$null = Get-Item nope -ErrorAction Ignore; [Console]::Out.Write((prompt))" > "$TMP/pwsh.out" 2>&1 < /dev/null
    f=$TMP/pwsh.out
    has "$f" "p%20w${BEL}" && ok "pwsh: OSC 7 with the encoded directory" || bad "pwsh: OSC 7"
    [ "$(count "$f" "$A")" -ge 2 ] && [ "$(count "$f" "$B")" -ge 2 ] && ok "pwsh: A and B marks" || bad "pwsh: marks"
    has "$f" "${ESC}]133;D;1${BEL}" && ok "pwsh: D carries the status of a failed command" || bad "pwsh: D;1"
else
    echo "skip: pwsh not installed (PowerShell snippet not run)"
fi
[ -n "${PWSH_ONLY:-}" ] && { [ "$FAIL" = 0 ] && echo "test-shell-snippets: all passed" || echo "test-shell-snippets: FAILED"; exit "$FAIL"; }
# 1. a prompt tool that builds PS1 from scratch before every prompt
run rewrite 'PROMPT_COMMAND='"'"'echo "PC=$?"; PS1="\$ "'"'"'
SOURCE' 'true' 'false' 'true' 'exit'
f=$TMP/rewrite.out
n=$(count "$f" "$A")
[ "$n" -ge 4 ] && ok "a PS1-rewriting PROMPT_COMMAND still gets an A mark at every prompt ($n)" || bad "A marks with a PS1-rewriting PROMPT_COMMAND ($n)"
[ "$(count "$f" "$B")" -ge 4 ] && ok "and the B marks" || bad "B marks with a PS1-rewriting PROMPT_COMMAND"
has "$f" "${ESC}]133;D;1${BEL}" && ok "D carries the status of 'false'" || bad "D;1 after false"
has "$f" "PC=1" && ok "a PROMPT_COMMAND entry after ours still sees \$? of the command" || bad "\$? seen by a later entry"
has "$f" "${ESC}]7;file://" && ok "the directory is sent" || bad "OSC 7"
# an A mark never twice in a row (PS1 must not grow a mark per prompt)
grep -qaF -- "$A$A" "$f" && bad "A marks piled up in PS1" || ok "PS1 does not collect marks"

# 2. set -u
run setu 'set -u
SOURCE' 'true' 'false' 'exit'
f=$TMP/setu.out
has "$f" "unbound variable" && bad "set -u: unbound variable" || ok "set -u: no unbound variable"
[ "$(count "$f" "$A")" -ge 3 ] && has "$f" "${ESC}]133;D;1${BEL}" && ok "set -u: marks are sent" || bad "set -u: marks"

# 3. sourced twice
run twice 'SOURCE
SOURCE' 'printf "HOOKS=%s\n" "$(printf "%s" "$PROMPT_COMMAND" | grep -o "declare -F __nekoterm_precmd" | wc -l)"' 'exit'
has "$TMP/twice.out" "HOOKS=1" && ok "sourced twice: hooked once" || bad "sourced twice: $(grep -a HOOKS "$TMP/twice.out")"

# 4. array PROMPT_COMMAND (bash 5.1+)
if [ "${BASH_VERSINFO[0]}" -gt 5 ] || { [ "${BASH_VERSINFO[0]}" -eq 5 ] && [ "${BASH_VERSINFO[1]}" -ge 1 ]; }; then
    run array 'PROMPT_COMMAND=('"'"'PS1="\$ "'"'"' '"'"'echo "PC=$?"'"'"')
SOURCE' 'false' 'exit'
    f=$TMP/array.out
    [ "$(count "$f" "$A")" -ge 2 ] && has "$f" "${ESC}]133;D;1${BEL}" && has "$f" "PC=1" && ok "array PROMPT_COMMAND: marks and status" || bad "array PROMPT_COMMAND"
fi

# 5. a child shell that inherits the exported PROMPT_COMMAND and has no functions
run child 'SOURCE
export PROMPT_COMMAND' 'bash --noprofile --norc -i' 'false' 'echo child-ok' 'exit' 'exit'
f=$TMP/child.out
has "$f" "command not found" && bad "child shell: command not found" || ok "a child shell without the functions prints no errors"
has "$f" "child-ok" && ok "(the child ran)" || bad "the child did not run"

# 6. no PROMPT_COMMAND at all, no PS1 tools
run plain 'unset PROMPT_COMMAND
SOURCE' 'true' 'exit'
[ "$(count "$TMP/plain.out" "$A")" -ge 2 ] && ok "no PROMPT_COMMAND before: marks sent" || bad "marks without a previous PROMPT_COMMAND"

[ "$FAIL" = 0 ] && echo "test-shell-snippets: all passed" || echo "test-shell-snippets: FAILED"
exit "$FAIL"
