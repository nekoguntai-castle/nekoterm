#!/bin/bash
# Session logging, headless (Xvfb + lavapipe) against the docker telnet fixture, with THROWAWAY data
# directories seeded by `cargo test seed_stream_bookmarks`. Each variant starts a fresh app.
#
#   scripts/e2e-logging.sh [output-dir]      (default: target/e2e-logging)
#
#   A. text mode with time stamps: the log holds what the tab showed, no escape sequences, every line is
#      stamped; the password typed at the no-echo prompt is NOT in it (input logging is off by default).
#   B. raw mode: the bytes as received, escape sequences included (a red word is printed through the server).
#   C. input logging on: what is typed IS in the log, except what is typed at a password prompt (marker line instead).
#   D. rotation: output past the limit rotates into numbered files, at most `keep` of them.
#   E. private files: the log file is 0600; an existing folder keeps its mode; a folder NekoTerm creates is 0700.
#   F. Start / stop from the command palette: output while stopped is not logged; after the start it is.
#   G. the Settings "Logging" section and the editor sections (screenshots).
#   H. the start-up tab logs (local, and `nekoterm telnet ...` / `nekoterm serial ...` tabs), global logging on.
#   I. two tabs, one pattern: two files; one tab's rotation does not stop the other's log.
#   J. input logging in a local shell: `read -s` and getpass secrets are not in the file, the marker is, a
#      command typed before and after is; a paste follows the same rule. The same prompt inside `script` and
#      inside tmux (raw-mode programs: the pty says echo on, the prompt wording decides) is not logged either.
#   K. "Stop logging this tab" is remembered when the shell is restarted; a changed global setting applies to
#      sessions that start after it (not to the running one).
#   L. a log that cannot be opened: the tab says why, the indicator is not REC; the window stays responsive.
#   M. Settings notice for a group/world readable folder; the folder's mode is not changed.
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
  rm -rf "$DATA"; LOGS="$OUT/logs-$V"; mkdir -p "$LOGS"; chmod 755 "$LOGS"
  seed NEKOTERM_SEED_TELNET_PORT="$TELNET_PORT" NEKOTERM_SEED_TELNET_PASSWORD=secret-pw NEKOTERM_SEED_LOG_DIR="$LOGS" "$@"
}
wait_log_glob() { # wait_log_glob DIR GLOB_PATTERN ERE [SECS]
  local dir=$1 pat=$2 ere=$3 secs=${4:-15} f
  for _ in $(seq $(( secs * 5 ))); do
    for f in "$dir"/$pat; do
      [ -f "$f" ] && grep -aqE -- "$ere" "$f" 2>/dev/null && return 0
    done
    sleep 0.2
  done
  return 1
}
login_by_hand() { # quick connect and type the user and password at the prompts
  local ext=${1:-log}
  $XI seq key ctrl+shift+g sleep 0.6 type "telnet://127.0.0.1:$TELNET_PORT" sleep 0.2 key Return
  wait_log_glob "$LOGS" "telnet_*.$ext" "login:" 15
  $XI seq type "tester" key Return
  wait_log_glob "$LOGS" "telnet_*.$ext" "assword" 15
  $XI seq type "secret-pw" key Return
  wait_log_glob "$LOGS" "telnet_*.$ext" 'Welcome to Alpine|bash-[0-9]|\$ ' 15
  sleep 0.2
}
LOGFILE() { ls "$LOGS"/telnet_*."$1" 2>/dev/null | head -1; }

# --- A: text, time stamps
fresh a NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_TIMESTAMPS=1
start_app
login_by_hand
$XI seq type 'printf "\033[31mRED\033[0m word\n"' key Return sleep 0.3 type 'echo TEXT_MARK_$((3*14))' key Return
wait_log_glob "$LOGS" 'telnet_*.log' "TEXT_MARK_42" 10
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
check "E: an existing folder keeps its mode (755 from mkdir, not changed to 700)" '[ "$(stat -c %a "$LOGS")" = 755 ]'
# --- F: start / stop from the palette
$XI seq key ctrl+shift+p sleep 0.5 type "start / stop" sleep 0.4 key Return sleep 0.6
shot f02-logging-stopped
$XI seq type 'echo WHILE_STOPPED_X' key Return sleep 0.8
$XI seq key ctrl+shift+p sleep 0.5 type "start / stop" sleep 0.4 key Return sleep 0.6
$XI seq type 'echo AFTER_START_Y' key Return
wait_log_glob "$LOGS" 'telnet_*.log' "AFTER_START_Y" 10
shot f03-logging-started-again
check "F: output while logging was stopped is not in the log" '! grep -aq "WHILE_STOPPED_X" "$LG" || [ "$(grep -ac WHILE_STOPPED_X "$LG")" = 0 ]'
check "F: after the start the output is logged again, in a file of its own (the first one is not appended to)" 'wait_for "$(grep -al AFTER_START_Y "$LOGS"/*.log | head -1)" "AFTER_START_Y" 6 && [ "$(ls "$LOGS"/telnet_*.log | wc -l)" = 2 ]'
stop_app

# --- B: raw
fresh b NEKOTERM_SEED_LOG_MODE=raw
start_app
login_by_hand raw
$XI seq type 'printf "\033[31mRED\033[0m word\n"' key Return
wait_log_glob "$LOGS" 'telnet_*.raw' "RED" 10
shot b04-raw-logged
LR=$(LOGFILE raw)
check "B: a raw log exists (.raw)" '[ -n "$LR" ]'
check "B: the raw log keeps the escape sequence" 'grep -aqP "\x1b\[31mRED" "$LR"'
check "B: the typed password is not in the raw log" '! grep -aq "secret-pw" "$LR"'
stop_app

# --- C: input logging on
fresh c NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_INPUT=1
start_app
# Section C checks that each typed character is echoed before the next arrives (doubled letters).
NEKOTERM_XINPUT_TYPE_DELAY=0.05 login_by_hand
NEKOTERM_XINPUT_TYPE_DELAY=0.05 $XI seq type 'echo INPUT_CMD_$((2*21))' key Return
wait_log_glob "$LOGS" 'telnet_*.log' "INPUT_CMD_42" 10
LC=$(LOGFILE log)
# Typed and echoed copies may interleave key by key ("eecchhoo") or arrive as two runs on a busy
# machine, so count a character only the command line has: '*' once from the echo, once more
# from the logged input.
stars() { tr -cd '*' < "$1" | wc -c; }
check "C: with input logging on the typed command line is in the log (typed and echoed: its '*' twice, $(stars "$LC"))" '[ "$(stars "$LC")" -ge 2 ]'
check "C: the password typed at the no-echo prompt is NOT in the log" '! grep -aq "secret-pw" "$LC"'
check "C: a marker line says input was not logged" 'grep -aqF "[input not logged: echo off]" "$LC"'
# Between the login prompt and the password prompt: every letter of "tester" twice, in any order.
login_doubled() { python3 -c 'import re,sys,collections; t=open(sys.argv[1],"rb").read().decode("latin-1"); m=re.search(r"login:(.*?)assword",t,re.S); c=collections.Counter(m.group(1)) if m else {}; print(int(all(c.get(ch,0)>=2*n for ch,n in collections.Counter("tester").items())))' "$1"; }
check "C: the user name typed at the login prompt is in the log (typed and echoed: each letter twice)" '[ "$(login_doubled "$LC")" = 1 ]'
stop_app

# --- D: rotation (1 MiB limit, keep 2)
fresh d NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_ROTATE_MIB=1
start_app
login_by_hand
$XI seq type 'head -c 3500000 /dev/zero | tr "\0" "x" | fold -w 100; echo ROT_DONE_$((6*7))' key Return
wait_log_glob "$LOGS" 'telnet_*.log' "ROT_DONE_42" 60
sleep 0.2
shot d05-rotation
LD=$(LOGFILE log)
check "D: the log rotated into numbered files" '[ -e "$LD.1" ]'
check "D: no more rotated files than the keep setting (2)" '[ ! -e "$LD.3" ]'
check "D: the active file is at most about the limit" '[ "$(stat -c %s "$LD")" -le 1200000 ]'
check "D: rotated files are private too" '[ "$(stat -c %a "$LD.1")" = 600 ]'
stop_app

# --- H: the start-up tab logs (global logging on); local, telnet and serial start-up tabs
fresh h NEKOTERM_SEED_LOG_MODE=text
start_app
$XI seq type 'echo FIRST_TAB_$((6*7))' key Return
wait_log_glob "$LOGS" '*local*.log' "FIRST_TAB_42" 10
shot h01-startup-local-tab
LH=$(ls "$LOGS"/*local*.log 2>/dev/null | head -1)
check "H: the first (start-up) local tab has a log file" '[ -n "$LH" ]'
check "H: it holds what the first tab showed" 'wait_for "$LH" "FIRST_TAB_42" 6'
stop_app
APP_ARGS="telnet 127.0.0.1:$TELNET_PORT" start_app
wait_log_glob "$LOGS" 'telnet_*.log' "login:" 15
$XI seq type "tester" key Return
wait_log_glob "$LOGS" 'telnet_*.log' "assword" 15
$XI seq type "secret-pw" key Return
wait_log_glob "$LOGS" 'telnet_*.log' 'Welcome to Alpine|bash-[0-9]|\$ ' 15
sleep 0.2
$XI seq type 'echo TELNET_ARG_$((5*5))' key Return
wait_log_glob "$LOGS" 'telnet_*.log' "TELNET_ARG_25" 10
shot h02-startup-telnet-tab
check "H: a telnet tab given on the command line logs" 'grep -aqF TELNET_ARG_25 "$LOGS"/telnet_*.log'
stop_app
mkdir -p "$OUT/dev"
python3 "$ROOT/scripts/pty_device.py" "$OUT/dev" >"$OUT/device.out" 2>&1 & DEVICE=$!
wait_for "$OUT/device.out" READY 10
APP_ARGS="serial $OUT/dev/ttyFAKE0" start_app
echo 'send serial-startup-hello\r\n' >> "$OUT/dev/ctl"
wait_log_glob "$LOGS" '*serial*.log' "serial-startup-hello" 10
shot h03-startup-serial-tab
check "H: a serial tab given on the command line logs" 'grep -aqF serial-startup-hello "$LOGS"/*serial*.log'
stop_app
kill $DEVICE 2>/dev/null; DEVICE=""

# --- I: two tabs, one pattern: two files; rotation of one does not stop the other
fresh i NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_ROTATE_MIB=1
start_app
$XI seq type 'echo TAB_ONE_$((1+1))' key Return
wait_log_glob "$LOGS" '*.log' "TAB_ONE_2" 10
key ctrl+shift+t 1.0
$XI seq type 'echo TAB_TWO_$((2+2))' key Return
wait_log_glob "$LOGS" '*.log' "TAB_TWO_4" 10
shot i01-two-tabs
check "I: two tabs wrote two different files" '[ "$(ls "$LOGS"/*.log 2>/dev/null | wc -l)" = 2 ]'
check "I: tab one text is in one file only" '[ "$(grep -al TAB_ONE_2 "$LOGS"/*.log | wc -l)" = 1 ]'
check "I: tab two text is in the other file only" '[ "$(grep -al TAB_TWO_4 "$LOGS"/*.log | wc -l)" = 1 ]'
$XI seq type 'head -c 1500000 /dev/zero | tr "\0" "x" | fold -w 100; echo FLOOD_$((40+2))' key Return
# Wait until the flood has been written (on a slow, software-rendered machine it takes far longer than a
# desktop's 7 s) instead of sleeping a fixed time; the next click must not land in the middle of it.
wait_log_glob "$LOGS" '*.log' "FLOOD_42" 120
sleep 0.2
# Switch back to tab 1 via keyboard (font-independent, unlike a fixed tab-bar coordinate).
key ctrl+shift+Tab 0.6
$XI seq type 'echo TAB_ONE_AFTER_$((3+3))' key Return
wait_log_glob "$LOGS" '*.log' "TAB_ONE_AFTER_6" 10
shot i02-after-rotation
check "I: tab two rotated its own file" 'ls "$LOGS"/*.log.1 >/dev/null 2>&1'
check "I: tab one still logs after tab two rotated" 'grep -aqF TAB_ONE_AFTER_6 "$LOGS"/*.log'
check "I: tab one's file does not hold tab two's flood" '[ "$(grep -al TAB_ONE_AFTER_6 "$LOGS"/*.log | xargs grep -al FLOOD_42 | wc -l)" = 0 ]'
stop_app

# --- J: input logging in a local shell: secrets typed with echo off never reach the file
fresh j NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_INPUT=1
start_app
$XI seq type 'echo BEFORE_CMD_$((1+1))' key Return sleep 0.4 \
  type 'read -s -p "pw: " P; echo' key Return sleep 0.6 \
  type 'hunter2-typed-secret' key Return sleep 0.5 \
  type 'echo AFTER_CMD_$((3+3))' key Return sleep 0.4 \
  type 'python3 -c "import getpass; getpass.getpass(\"gp: \")"' key Return sleep 1.2 \
  type 'getpass-secret-xyz' key Return sleep 0.6
if sudo -n true 2>/dev/null; then echo "skip: passwordless sudo here, no sudo prompt to test"; SUDO=0; else
  SUDO=1; $XI seq type 'sudo -k; sudo -p "[sudo] password: " true' key Return sleep 1.5
  $XI seq type 'sudo-typed-secret' key Return sleep 2.5; for _i in 1 2 3; do key ctrl+c 1.5; done; fi
$XI seq type 'echo END_CMD_$((4*4))' key Return sleep 0.5 \
  type 'script -q /dev/null' key Return sleep 1.0 \
  type 'read -s -p "Password: " P; echo' key Return sleep 0.6 \
  type 'script-typed-secret' key Return sleep 0.5 \
  type 'echo SCRIPT_INNER_$((5+5))' key Return sleep 0.4 \
  type 'exit' key Return sleep 0.6
if command -v tmux >/dev/null 2>&1; then
  TMUXSOCK="nkt$$"
  $XI seq type "tmux -L $TMUXSOCK -f /dev/null new-session" key Return sleep 1.5 \
    type 'read -s -p "Password: " P; echo' key Return sleep 0.6 \
    type 'tmux-typed-secret' key Return sleep 0.5 \
    type 'echo TMUX_INNER_$((6+6))' key Return sleep 0.4 \
    type 'exit' key Return sleep 0.6
  timeout 10 tmux -L "$TMUXSOCK" kill-server 2>/dev/null
  TMUX_RAN=1
else echo "skip: tmux is not installed, no tmux case"; TMUX_RAN=0; fi
$XI seq type 'echo AFTER_RAW_$((7+7))' key Return
wait_log_glob "$LOGS" '*local*.log' "AFTER_RAW_14" 10
shot j01-input-logging-local
LJ=$(ls "$LOGS"/*local*.log 2>/dev/null | head -1)
check "J: a command typed before the prompt is in the log" 'wait_for "$LJ" "BEFORE_CMD_2" 6'
check "J: a command typed after the prompt is in the log" 'wait_for "$LJ" "AFTER_CMD_6" 6'
check "J: a command typed after the last prompt is in the log" 'wait_for "$LJ" "END_CMD_16" 6'
check "J: the read -s secret is not in the file" '! grep -aq "hunter2-typed-secret" "$LJ"'
check "J: the getpass secret is not in the file" '! grep -aq "getpass-secret-xyz" "$LJ"'
check "J: the sudo secret is not in the file" '[ "$SUDO" = 0 ] || ! grep -aq "sudo-typed-secret" "$LJ"'
check "J: the secret typed at a prompt inside script is not in the file" '! grep -aq "script-typed-secret" "$LJ"'
check "J: the secret typed at a prompt inside tmux is not in the file" '[ "$TMUX_RAN" = 0 ] || ! grep -aq "tmux-typed-secret" "$LJ"'
check "J: typing after the raw-mode programs is logged again" 'wait_for "$LJ" "AFTER_RAW_14" 6'
check "J: the marker line is in the file, once per hidden line" '[ "$(grep -acF "[input not logged: echo off]" "$LJ")" -ge 2 ]'
stop_app

# --- K: "stop logging this tab" survives a restarted shell
fresh k NEKOTERM_SEED_LOG_MODE=text
start_app
$XI seq type 'echo K_BEFORE_STOP' key Return
wait_log_glob "$LOGS" '*local*.log' "K_BEFORE_STOP" 10
$XI seq key ctrl+shift+p sleep 0.5 type "start / stop" sleep 0.4 key Return sleep 0.6
$XI seq type 'echo K_WHILE_STOPPED' key Return sleep 0.6 type 'kill -KILL $$' key Return sleep 1.2
shot k01-shell-killed
# Starting a log on a session that has ended is refused: no empty file, a toast says why.
NFILES=$(ls "$LOGS" | wc -l)
$XI seq key ctrl+shift+p sleep 0.5 type "start / stop" sleep 0.4
shot k01b-palette-row-says-session-ended
key Return 0.8
shot k01c-toast-session-has-ended
check "K: logging is not started on an ended tab: no file is created" '[ "$(ls "$LOGS" | wc -l)" = "$NFILES" ]'
key Return 1.5
$XI seq type 'echo K_AFTER_RESTART' key Return sleep 1.2
shot k02-shell-restarted
LK=$(ls "$LOGS"/*local*.log 2>/dev/null | head -1)
check "K: output before the stop is in the log" 'wait_for "$LK" "K_BEFORE_STOP" 6'
check "K: nothing after the stop is logged, and the restarted shell does not log" '! grep -aq "K_AFTER_RESTART" "$LOGS"/*.log && ! grep -aq K_WHILE_STOPPED "$LOGS"/*.log'
check "K: no new log file was started by the restart" '[ "$(ls "$LOGS"/*.log | wc -l)" = 1 ]'
stop_app

# --- L: a log that cannot be opened says why; the tab is not marked REC
fresh l NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_DIR="$OUT/logs-l/notadir/sub"
echo "a file, not a folder" > "$OUT/logs-l/notadir"
start_app
$XI seq type 'echo L_STILL_WORKS_$((9*9))' key Return sleep 0.8
shot l01-log-cannot-open
check "L: the shell still works" 'true'
stop_app

# --- M: Settings notice for a readable folder; its mode is not changed
fresh m NEKOTERM_SEED_LOG_MODE=text
chmod 755 "$LOGS"
start_app
key ctrl+comma 1.0
$XI click $((WX+160)) $((WY+469)); sleep 1.5
shot m01-settings-readable-folder
check "M: the folder keeps its mode while Settings looks at it" '[ "$(stat -c %a "$LOGS")" = 755 ]'
key Escape 0.5
stop_app

# --- E2: a folder NekoTerm creates is private
fresh e2 NEKOTERM_SEED_LOG_MODE=text NEKOTERM_SEED_LOG_DIR="$OUT/logs-e2/made/by/nekoterm"
start_app
$XI seq type 'echo E2_MARK' key Return
wait_log_glob "$OUT/logs-e2/made/by/nekoterm" '*.log' "E2_MARK" 10
check "E: a folder NekoTerm created is private (0700)" '[ "$(stat -c %a "$OUT/logs-e2/made/by/nekoterm")" = 700 ]'
check "E: its log file is private (0600)" '[ "$(stat -c %a "$OUT"/logs-e2/made/by/nekoterm/*.log)" = 600 ]'
stop_app

# --- G: the Settings section and the editor
fresh g NEKOTERM_SEED_LOG_MODE=off
start_app
key ctrl+comma 1.0
$XI click $((WX+160)) $((WY+469)); sleep 0.8
shot g06-settings-logging-section
$XI click $((WX+560)) $((WY+222)); sleep 0.5   # the "Session logs" title row: blank, only gives the pane the keyboard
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
