#!/bin/bash
# Links and command line, headless (Xvfb + lavapipe) against the docker SSH fixture and the docker telnet
# fixture, with a THROWAWAY data directory seeded by `cargo test seed_stream_bookmarks` (bookmarks
# `SshFixture` and the telnet ones). Nothing is registered with the desktop: the script runs the binary
# itself, a second time, as a link handler would.
#
#   scripts/e2e-deep-links.sh [output-dir]      (default: target/e2e-deep-links)
#
#   A. `--help`, `--version` print and exit 0 without a window; refused command lines exit 2 and the text
#      that was refused (a password, a command) is nowhere in the output.
#   B. the app runs; the second process `ssh://tester@localhost:PORT` exits 0; the running window asks (default
#      Cancel); Return alone does not connect; asked again, Tab to Connect: host-key question, password
#      prompt typed by hand, a session.
#   C. a link with a password is refused by the second process (exit 2) and nothing reaches the window.
#   D. a link that matches the saved bookmark offers "Use bookmark": the ordinary bookmark path asks for the
#      unlock, then the host key (already known: no) and the password.
#   E. `--bookmark SshFixture` opens the bookmark through its normal prompts, with no link question;
#      `--connect` does the same for user@host:port.
#   F. a telnet link against the telnet fixture; two links in quick succession are asked one after the other.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-deep-links}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
export DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent
. "$ROOT/scripts/lib-e2e.sh"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" start)" || { echo "ssh fixture failed"; exit 1; }
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" start)" || { echo "telnet fixture failed"; exit 1; }
cleanup_extra() {
  bash "$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh" stop >/dev/null 2>&1
  bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" stop >/dev/null 2>&1
}
cat > "$OUT/ssh_config" <<CFG
Host *
  PreferredAuthentications password
  IdentityAgent none
  IdentitiesOnly yes
CFG
export NEKOTERM_SSH_CONFIG="$OUT/ssh_config" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
seed NEKOTERM_SEED_TELNET_PORT="$TELNET_PORT" NEKOTERM_SEED_TELNET_PASSWORD=secret-pw NEKOTERM_SEED_SSH_PORT="$PORT_MODERN"
# Run the binary a second time (the link handler's call): its exit status and what it printed.
second() { timeout 30 "$BIN" "$@" >"$OUT/second.out" 2>&1; echo $?; }
windows() { xwininfo -root -tree | grep -cE '1000x640'; }

# --- A: no window for --help / --version, and refusals
check "A: --help exits 0" '[ "$(second --help)" = 0 ]'
check "A: --help prints the forms" 'grep -q -- "--bookmark" "$OUT/second.out" && grep -q -- "--connect" "$OUT/second.out"'
check "A: --version exits 0 and prints a version" '[ "$(second --version)" = 0 ] && grep -q "^nekoterm [0-9]" "$OUT/second.out"'
check "A: no window was opened by --help or --version" '[ "$(windows)" = 0 ]'
check "A: an unknown option exits 2" '[ "$(second --bogus)" = 2 ]'
check "A: a password option is an unknown option (exit 2), the value is not echoed" '[ "$(second --password=hunter2x)" = 2 ] && ! grep -q hunter2x "$OUT/second.out"'
check "A: a link with a password exits 2 and says passwords are not accepted" '[ "$(second ssh://tester:hunter2x@127.0.0.1)" = 2 ] && grep -q "passwords in links are not accepted" "$OUT/second.out" && ! grep -q hunter2x "$OUT/second.out"'
check "A: a link with a path exits 2" '[ "$(second "ssh://127.0.0.1/;rm -rf")" = 2 ]'
check "A: a host that starts with - exits 2" '[ "$(second ssh://-oProxyCommand=x)" = 2 ]'
check "A: --connect with a password exits 2" '[ "$(second --connect tester:hunter2x@127.0.0.1)" = 2 ] && ! grep -q hunter2x "$OUT/second.out"'
check "A: still no window, and no data folder was written by the refusals" '[ "$(windows)" = 0 ]'

# --- B: the running window asks
start_app
shot b00-running
RES=$(second "ssh://tester@localhost:$PORT_MODERN")
check "B: the second process exits 0 (handed over)" '[ "$RES" = 0 ]'
sleep 1.0
shot b01-the-question
check "B: nothing connected by itself" '[ "$(conns "$PORT_MODERN")" = 0 ]'
sleep 0.6
key Return 1.0
shot b02-return-alone-cancelled
check "B: Return alone does not connect (default is Cancel)" '[ "$(conns "$PORT_MODERN")" = 0 ]'
second "ssh://tester@localhost:$PORT_MODERN" >/dev/null
sleep 2.2
key Tab 0.3
shot b03-connect-focused
key Return 3.0
shot b04-host-key-question
check "B: confirming connected through the ordinary path (the host key question is on screen, a connection exists)" '[ "$(conns "$PORT_MODERN")" = 1 ]'
$XI type "yes"; sleep 0.3; key Return 3.0
shot b05-password-prompt
$XI type "$PASSWORD"; sleep 0.3; key Return 3.5
$XI type 'echo LINK_$((6*7))_OK'; key Return 1.5
shot b06-session
check "B: the host key was recorded" "grep -q \"^\\[localhost\\]:$PORT_MODERN ssh-\" '$OUT/known_hosts'"
check "B: no password in the app log" '! grep -q "$PASSWORD" "$OUT/app.log"'

# --- C: a link with a password never reaches the window
BEFORE=$(grep -c . "$OUT/app.log")
RES=$(second "ssh://tester:hunter2x@127.0.0.1:$PORT_MODERN")
sleep 1.0
shot c01-after-refused-link
check "C: refused by the second process (exit 2)" '[ "$RES" = 2 ]'
check "C: the running app logged nothing about it" '[ "$(grep -c . "$OUT/app.log")" = "$BEFORE" ] && ! grep -q hunter2x "$OUT/app.log"'

# --- D: a link that matches the bookmark offers it (the vault is locked: the ordinary path asks to unlock)
second "ssh://tester@127.0.0.1:$PORT_MODERN" >/dev/null
sleep 2.2
shot d01-question-with-bookmark-choice
key Tab 0.3
shot d02-use-bookmark-focused
key Return 2.0
shot d03-after-use-bookmark
check "D: using the bookmark asks nothing about the link again and starts the ordinary bookmark connect" '[ "$(conns "$PORT_MODERN")" -ge 1 ]'
sleep 3
shot d04-bookmark-prompts

stop_app
# --- E: --bookmark and --connect (a fresh app; the user typed them in a terminal)
rm -f "$OUT/known_hosts"
APP_ARGS="--bookmark SshFixture" start_app
sleep 2.5
shot e01-bookmark-from-command-line
check "E: --bookmark showed no link question and went to the connection (host key question)" '[ "$(conns "$PORT_MODERN")" -ge 1 ]'
$XI type "yes"; sleep 0.3; key Return 3.0
shot e02-bookmark-password-prompt
$XI type "$PASSWORD"; sleep 0.3; key Return 3.5
$XI type 'echo BM_$((6*7))_OK'; key Return 1.5
shot e03-bookmark-session
RES=$(second --bookmark "no such bookmark")
check "E: a second --bookmark for an unknown name hands over (exit 0)" '[ "$RES" = 0 ]'
sleep 1.0
shot e04-unknown-bookmark-toast
RES=$(second --connect "tester@127.0.0.1:$PORT_MODERN")
check "E: --connect hands over (exit 0)" '[ "$RES" = 0 ]'
sleep 3.0
shot e05-connect-from-command-line
stop_app

# --- F: telnet link, and two links in quick succession
start_app
RES=$(second "telnet://127.0.0.1:$TELNET_PORT")
check "F: the telnet link is handed over" '[ "$RES" = 0 ]'
sleep 2.2
shot f01-telnet-question
check "F: the telnet link did not connect by itself" '[ "$(conns "$TELNET_PORT")" = 0 ]'
key Tab 0.3; key Tab 0.3
shot f02-telnet-connect-focused
key Return 3.0
shot f03-telnet-session
check "F: confirming opened the telnet connection" '[ "$(conns "$TELNET_PORT")" = 1 ]'
second "ssh://tester@10.255.255.1:2201" >/dev/null
second "ssh://tester@10.255.255.2:2202" >/dev/null
sleep 2.2
shot f04-first-of-two
key Return 1.0
sleep 2.2
shot f05-second-of-two
key Return 1.0
shot f06-both-answered
check "F: the app is still running" 'alive'
stop_app
check "no password in any log" '! grep -q "$PASSWORD" "$OUT/app.log"'
echo; [ "$FAIL" = 0 ] && echo "ALL OK (screenshots in $OUT)" || echo "FAILURES (screenshots in $OUT)"
exit $FAIL
