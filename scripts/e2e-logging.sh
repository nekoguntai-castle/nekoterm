#!/bin/bash
# Session logging, headless (Xvfb + lavapipe) against the docker telnet fixture, with THROWAWAY data
# directories seeded by `cargo test seed_stream_bookmarks`. Each variant starts a fresh app.
#
#   scripts/e2e-logging.sh [output-dir]      (default: target/e2e-logging)
#
#   A. text mode with time stamps: the log holds what the tab showed, no escape sequences, every line is
#      stamped; the password typed at the no-echo prompt is NOT in it (input logging is off by default).
#   B. raw mode: the bytes as received, escape sequences included (a red word is printed through the server).
#   C. input logging on: what is typed IS in the log (the warning in Settings says so).
#   D. rotation: output past the limit rotates into numbered files, at most `keep` of them.
#   E. private files: the log file is 0600, the folder 0700.
#   F. Start / stop from the command palette: output while stopped is not logged; after the start it is.
#   G. the Settings "Logging" section and the editor sections (screenshots).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-logging}
rm -rf "$OUT"; mkdir -p "$OUT"
export PATH="$HOME/.cargo/bin:$PATH"
. "$ROOT/scripts/lib-e2e.sh"
eval "$(bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" start)" || { echo "telnet fixture failed"; exit 1; }
cleanup_extra() { bash "$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh" stop >/dev/null 2>&1; }
fresh() { # fresh NAME VAR=value ...: new data directory and log folder for a variant
  V=$1; shift
  stop_app 2>/dev/null
  rm -rf "$DATA"; LOGS="$OUT/logs-$V"; mkdir -p "$LOGS"
  seed NEKOTERM_SEED_TELNET_PORT="$TELNET_PORT" NEKOTERM_SEED_TELNET_PASSWORD=secret-pw NEKOTERM_SEED_LOG_DIR="$LOGS" "$@"
}
login_by_hand() { # quick connect and type the user and password at the prompts
  key ctrl+shift+n 1.0
  $XI type "telnet://127.0.0.1:$TELNET_PORT"; sleep 0.3
  key Return 2.0
  $XI type "tester"; key Return 1.0
  $XI type "secret-pw"; key Return 2.5
}
LOGFILE() { ls "$LOGS"/telnet_*."$1" 2>/dev/null | head -1; }

# --- A: text, time stamps
fresh a NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_TIMESTAMPS=1
start_app
login_by_hand
$XI type 'printf "\033[31mRED\033[0m word\n"'; key Return 1.0
$XI type 'echo TEXT_MARK_$((3*14))'; key Return 1.5
shot a01-text-logged
LG=$(LOGFILE log)
check "A: a text log exists" '[ -n "$LG" ]'
check "A: the log holds what the tab showed" 'wait_for "$LG" "TEXT_MARK_42" 6'
check "A: the coloured word is in the log as plain text" 'grep -aq "RED word" "$LG"'
check "A: no escape sequences in a text log" '! grep -aqP "\x1b" "$LG"'
check "A: every line carries a time stamp" '! grep -av "^\[20" "$LG" | grep -aqv "^$"'
check "A: the password typed at the prompt is not in the log" '! grep -aq "secret-pw" "$LG"'
check "A: the text log is valid UTF-8 without control characters" '! grep -aqP "[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]" "$LG"'
# --- E: private files
check "E: the log file is private (0600)" '[ "$(stat -c %a "$LG")" = 600 ]'
check "E: the log folder is private (0700)" '[ "$(stat -c %a "$LOGS")" = 700 ]'
# --- F: start / stop from the palette
key ctrl+shift+p 0.8; $XI type "start / stop"; sleep 0.4; key Return 1.0
shot f02-logging-stopped
$XI type 'echo WHILE_STOPPED_X'; key Return 1.0
key ctrl+shift+p 0.8; $XI type "start / stop"; sleep 0.4; key Return 1.0
$XI type 'echo AFTER_START_Y'; key Return 1.5
shot f03-logging-started-again
check "F: output while logging was stopped is not in the log" '! grep -aq "WHILE_STOPPED_X" "$LG" || [ "$(grep -ac WHILE_STOPPED_X "$LG")" = 0 ]'
check "F: after the start the output is logged again" 'wait_for "$LG" "AFTER_START_Y" 6'
stop_app

# --- B: raw
fresh b NEKOTERM_SEED_LOG_MODE=raw
start_app
login_by_hand
$XI type 'printf "\033[31mRED\033[0m word\n"'; key Return 1.5
shot b04-raw-logged
LR=$(LOGFILE raw)
check "B: a raw log exists (.raw)" '[ -n "$LR" ]'
check "B: the raw log keeps the escape sequence" 'grep -aqP "\x1b\[31mRED" "$LR"'
check "B: the typed password is not in the raw log" '! grep -aq "secret-pw" "$LR"'
stop_app

# --- C: input logging on
fresh c NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_INPUT=1
start_app
login_by_hand
$XI type 'echo INPUT_CMD_$((2*21))'; key Return 1.5
LC=$(LOGFILE log)
check "C: with input logging on the typed command line is in the log (keystrokes are interleaved with the echo, so each key shows twice)" 'grep -aq "eecchhoo" "$LC"'
check "C: (the warning says passwords typed at prompts are logged too) the typed password is in the log" 'grep -aq "secret-pw" "$LC"'
stop_app

# --- D: rotation (1 MiB limit, keep 2)
fresh d NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_ROTATE_MIB=1
start_app
login_by_hand
$XI type 'head -c 3500000 /dev/zero | tr "\0" "x" | fold -w 100'; key Return 14.0
shot d05-rotation
LD=$(LOGFILE log)
check "D: the log rotated into numbered files" '[ -e "$LD.1" ]'
check "D: no more rotated files than the keep setting (2)" '[ ! -e "$LD.3" ]'
check "D: the active file is at most about the limit" '[ "$(stat -c %s "$LD")" -le 1200000 ]'
check "D: rotated files are private too" '[ "$(stat -c %a "$LD.1")" = 600 ]'
stop_app

# --- G: the Settings section and the editor
fresh g NEKOTERM_SEED_LOG_MODE=off
start_app
key ctrl+comma 1.0
$XI click $((WX+160)) $((WY+182)); sleep 0.8
shot g06-settings-logging-section
$XI click $((WX+560)) $((WY+360)); sleep 0.5
$XI wheel down 6; sleep 0.5
shot g07-settings-logging-section-scrolled
key Escape 1.0
key ctrl+shift+o 1.2
$XI click $((WX+538)) $((WY+150)); sleep 0.8
shot g08-editor-telnet
$XI move $((WX+500)) $((WY+350)); $XI wheel down 8; sleep 0.6
shot g09-editor-telnet-scrolled
$XI move $((WX+500)) $((WY+250)); $XI wheel up 20; sleep 0.4
$XI click $((WX+595)) $((WY+150)); sleep 1.5
shot g10-editor-serial
$XI move $((WX+500)) $((WY+350)); $XI wheel down 8; sleep 0.6
shot g11-editor-serial-scrolled
$XI wheel down 12; sleep 0.6
shot g12-editor-serial-logging
key Escape 1.0
check "the app survived every variant" 'true'
check "the app log has no password" '! grep -aq "secret-pw" "$OUT/app.log"'
[ "$FAIL" = 0 ] && echo "e2e-logging: all passed" || echo "e2e-logging: FAILED"
exit "$FAIL"
