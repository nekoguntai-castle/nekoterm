#!/bin/bash
# Every Xvfb the scripts start must run with -noreset.
#
# Without it Xvfb resets the server each time its last client disconnects. The scripts stop the app,
# check the server with xdpyinfo (the last client again) and start the app at once: a connection that
# arrives while the server resets is closed, and the app panics with "Failed to initialize X11
# client. Caused by: Unknown connection error". On CI this failed 18 e2e jobs in about 200 runs
# (e2e-update, e2e-telnet, e2e-logging, e2e-secrets and others). A loop of xdpyinfo then a new
# client under CPU load lost 3 to 13 connections in 1000 without -noreset and none with it.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
fail=0
n=0
# A line that starts a server: the command word Xvfb followed by a display argument.
while IFS= read -r hit; do
  n=$((n + 1))
  case "$hit" in
    *-noreset*) ;;
    *) echo "FAIL Xvfb without -noreset: $hit"; fail=1 ;;
  esac
done < <(cd "$ROOT" && grep -nE '(^|[;&|(]|then|do)[[:space:]]*Xvfb[[:space:]]+"?[$:]' scripts/*.sh scripts/ci/*.sh 2>/dev/null)
if [ "$n" -eq 0 ]; then echo "FAIL no Xvfb start found (the pattern no longer matches the scripts)"; fail=1; fi
[ "$fail" -eq 0 ] && echo "ok   all $n Xvfb starts in scripts/ use -noreset"
exit "$fail"
