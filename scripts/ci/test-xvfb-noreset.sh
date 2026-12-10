#!/bin/bash
# Every Xvfb the scripts in scripts/ start must run with -noreset.
#
# Without it Xvfb resets the server each time its last client disconnects. The scripts stop the app,
# check the server with xdpyinfo (the last client again) and start the app at once: a connection that
# arrives while the server resets is closed, and the app panics with "Failed to initialize X11
# client. Caused by: Unknown connection error". On CI this failed 18 e2e jobs in about 200 runs
# (8 scripts). A loop of xdpyinfo then a new client under CPU load lost 3 and 13 connections in two
# runs of 1000 without -noreset and none with it.
#
# Not covered: crates/nekoterm-core/tests/ssh_x11.rs starts its own Xvfb with an authority file and
# tests a server restart on purpose; it never starts a client right after a check, so it keeps resets.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
fail=0
n=0
# A start: on a line that is not a comment, the word Xvfb as a command (line start, after ; & | ( ,
# then, do, or after exec/nohup/command/sudo/setsid/env), or any line that names Xvfb together with
# -screen (a start whose display comes later); in Python, "Xvfb" or 'Xvfb' as a list item.
starts=$(cd "$ROOT" && {
  grep -nE '(^|[;&|(]|then|do)[[:space:]]*((exec|nohup|command|sudo|setsid|env)[[:space:]]+)*Xvfb[[:space:]]' scripts/*.sh scripts/ci/*.sh
  grep -nE 'Xvfb.*-screen' scripts/*.sh scripts/ci/*.sh
  grep -nE "[\"']Xvfb[\"']" scripts/*.py scripts/ci/*.py
} 2>/dev/null | grep -v "^scripts/ci/test-xvfb-noreset.sh:" | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#' | grep -vE ':[0-9]+:[[:space:]]*(for |command -v)' | sort -u)
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  n=$((n + 1))
  case "$hit" in
    *-noreset*) ;;
    *) echo "FAIL Xvfb without -noreset: $hit"; fail=1 ;;
  esac
done <<<"$starts"
# The scripts start Xvfb in 5 places today (scripts/lib-e2e.sh and lib-xvfb.sh among them); fewer found means the patterns stopped matching.
if [ "$n" -lt 5 ]; then echo "FAIL only $n Xvfb starts found (expected at least 5): the patterns no longer match the scripts"; fail=1; fi
[ "$fail" -eq 0 ] && echo "ok   all $n Xvfb starts in scripts/ use -noreset"
exit "$fail"
