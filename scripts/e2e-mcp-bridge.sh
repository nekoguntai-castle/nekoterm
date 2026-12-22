#!/bin/bash
# Live MCP bridge end-to-end test, headless (Xvfb + lavapipe) with synthetic XTest input and a
# THROWAWAY data directory. Needs no Docker container or SSH fixture.
#
#   scripts/e2e-mcp-bridge.sh [output-dir]    (default: target/e2e-mcp-bridge)
#
# Scenarios:
#   1. Offline fallback (before GUI starts): `nekoterm --mcp` initializes cleanly, reports
#      `live_connected: false`, exposes only the 5 offline tools, and returns seeded bookmark
#      metadata with zero secrets.
#   2. Live Read + Resources + Act (`mode = "act"`, `resources = true`, `send_to_pane = true`,
#      `sftp_read = false`, `sftp_write = false`): `get_bridge_status`, dynamic `tools/list`,
#      `capability_disabled` on disabled `sftp_write_file`, `list_panes`, `resources/list`, and
#      `resources/read` (`nekoterm://bookmarks` and `nekoterm://panes/{id}/output`).
#   3. Interactive `send_to_pane` approval flow:
#      - First attempt: `Escape` -> MCP receives `user_declined`, marker file is NOT created.
#      - Second attempt: past Tab grace, `Tab` + `Tab` + `Return` (Allow once) -> MCP receives
#        `Ok`, marker file exists, and `read_pane_output` contains `MCP-E2E-OK`.
#   4. After `stop_app`: `nekoterm --mcp` falls back cleanly to offline (`live_connected: false`).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-mcp-bridge}
export PATH="$HOME/.cargo/bin:$PATH"
rm -rf "$OUT"; mkdir -p "$OUT"
E2E_WIN_RE=1000x640 E2E_WIN_TRIES=150 E2E_WIN_SLEEP=0.1 E2E_SETTLE=1.2
. "$ROOT/scripts/lib-e2e.sh"
export NEKOTERM_SSH_CONFIG="$OUT/none" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
# Never reach the real OS keychain; fall back to the throwaway vault.
export DBUS_SESSION_BUS_ADDRESS=unix:path="$OUT/no-session-bus"

MCP_BG=""
cleanup_extra() {
  if [ -n "${MCP_BG:-}" ]; then
    pkill -P "$MCP_BG" 2>/dev/null || true
    kill "$MCP_BG" 2>/dev/null || true
    wait "$MCP_BG" 2>/dev/null || true
  fi
}

modal_lines() { local n; n=$(grep -acF "E2E_EVENT modals" "$OUT/app.log" 2>/dev/null); echo "${n:-0}"; }
modal_open() { local n; n=$(grep -aF "E2E_EVENT modals n=" "$OUT/app.log" 2>/dev/null | tail -1 | sed -n 's/.*modals n=\([0-9]*\).*/\1/p'); echo "${n:-0}"; }
wait_modal_open() {
  local prev=$1
  for _ in $(seq 300); do
    [ "$(modal_lines)" -gt "$prev" ] && [ "$(modal_open)" -ge 1 ] && return 0
    sleep 0.05
  done
  return 1
}
wait_modal_closed() {
  local prev=$1
  for _ in $(seq 200); do
    [ "$(modal_lines)" -gt "$prev" ] && [ "$(modal_open)" = 0 ] && return 0
    sleep 0.05
  done
  return 1
}

# Seed a non-secret bookmark into the throwaway SQLite store via NekoTerm's own importer.
python3 - "$OUT/export.json" <<'PY'
import json, sys, time
doc = {
    "format": "nekoterm-export",
    "version": 2,
    "exported_at": int(time.time() * 1000),
    "app": "e2e",
    "groups": [],
    "bookmarks": [{
        "id": "bm-mcp-e2e",
        "title": "MCP Staging Host",
        "group_id": None,
        "session": {
            "type": "ssh",
            "host": "staging.example.invalid",
            "port": 22,
            "username": "ops"
        }
    }],
    "themes": [],
    "settings": {}
}
with open(sys.argv[1], "w") as f:
    json.dump(doc, f)
PY
( cd "$ROOT" && NEKOTERM_IMPORT_FILE="$OUT/export.json" NEKOTERM_DATA_DIR="$DATA" \
  cargo test -q --release -p nekoterm-seed seed_import_file -- --ignored >"$OUT/seed.log" 2>&1 ) \
  || { cat "$OUT/seed.log"; exit 1; }

# Reusable Python helper for speaking line-delimited JSON-RPC 2.0 with `nekoterm --mcp`.
cat > "$OUT/mcp_client.py" <<'PY'
import json
import os
import select
import signal
import subprocess
import sys
import time

_ACTIVE_CLIENTS = []


def _cleanup_on_signal(signum, _frame):
    for client in list(_ACTIVE_CLIENTS):
        try:
            client.close()
        except Exception:
            pass
    sys.exit(128 + signum)


signal.signal(signal.SIGTERM, _cleanup_on_signal)
signal.signal(signal.SIGINT, _cleanup_on_signal)


class McpClient:
    def __init__(self, bin_path, data_dir, stderr_path):
        env = os.environ.copy()
        env["NEKOTERM_DATA_DIR"] = data_dir
        self._stderr = open(stderr_path, "ab")
        self.proc = subprocess.Popen(
            [bin_path, "--mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._stderr,
            env=env,
        )
        self._next_id = 1
        self.notifications = []
        _ACTIVE_CLIENTS.append(self)

    def rpc(self, method, params=None, timeout=20.0):
        req_id = self._next_id
        self._next_id += 1
        msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        line = (json.dumps(msg) + "\n").encode("utf-8")
        self.proc.stdin.write(line)
        self.proc.stdin.flush()

        deadline = time.monotonic() + timeout
        fd = self.proc.stdout.fileno()
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError(f"timed out waiting for MCP response to {method}")
            ready, _, _ = select.select([fd], [], [], min(rem, 0.25))
            if not ready:
                if self.proc.poll() is not None:
                    raise RuntimeError(f"nekoterm --mcp exited early with {self.proc.returncode}")
                continue
            raw = self.proc.stdout.readline()
            if not raw:
                raise RuntimeError("EOF from nekoterm --mcp")
            obj = json.loads(raw.decode("utf-8"))
            if "id" not in obj:
                self.notifications.append(obj)
                continue
            if obj.get("id") == req_id:
                return obj

    def initialize(self):
        return self.rpc(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "e2e-mcp-bridge", "version": "1.0"},
            },
        )

    def tool_call(self, name, arguments=None, timeout=30.0):
        return self.rpc(
            "tools/call",
            {"name": name, "arguments": arguments or {}},
            timeout=timeout,
        )

    def close(self):
        if self in _ACTIVE_CLIENTS:
            _ACTIVE_CLIENTS.remove(self)
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except Exception:
            pass
        try:
            self.proc.wait(timeout=5)
        except Exception:
            try:
                self.proc.terminate()
                self.proc.wait(timeout=2)
            except Exception:
                self.proc.kill()
                self.proc.wait(timeout=5)
        try:
            self._stderr.close()
        except Exception:
            pass
PY

# --- 1. Offline fallback before GUI starts
python3 - "$BIN" "$DATA" "$OUT" <<'PY' >"$OUT/phase1.json"
import json, sys
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient

c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
try:
    init = c.initialize()
    tools_resp = c.rpc("tools/list")
    status_resp = c.tool_call("get_bridge_status")
    bm_resp = c.tool_call("list_bookmarks")
    out = {
        "protocol_version": init["result"]["protocolVersion"],
        "tools": [t["name"] for t in tools_resp["result"]["tools"]],
        "status": json.loads(status_resp["result"]["content"][0]["text"]),
        "bookmarks_raw": bm_resp["result"]["content"][0]["text"],
        "bookmarks": json.loads(bm_resp["result"]["content"][0]["text"]),
    }
    print(json.dumps(out))
finally:
    c.close()
PY

check "offline initialize returns 2024-11-05" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase1.json\")); assert d[\"protocol_version\"] == \"2024-11-05\""'
check "offline get_bridge_status reports live_connected=false" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase1.json\")); assert d[\"status\"][\"live_connected\"] is False and d[\"status\"][\"mode\"] == \"off\""'
check "offline tools/list exposes only the 5 offline tools (no live tools)" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase1.json\")); ts=set(d[\"tools\"]); assert ts == {\"list_bookmarks\",\"search_bookmarks\",\"list_profiles\",\"list_quick_commands\",\"get_bridge_status\"}, ts"'
check "offline list_bookmarks returns seeded bookmark with zero secrets" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase1.json\")); assert any(b[\"id\"] == \"bm-mcp-e2e\" for b in d[\"bookmarks\"]); raw=d[\"bookmarks_raw\"].lower(); assert \"password\" not in raw and \"passphrase\" not in raw and \"private_key\" not in raw"'

# --- 2. Seed live bridge settings and launch GUI
python3 - "$DATA/nekoterm.db" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1])
now = int(time.time() * 1000)
rows = [
    ("ui.mcp_bridge_mode", '"act"', now),
    ("ui.mcp_bridge_resources", "true", now),
    ("ui.mcp_bridge_send_to_pane", "true", now),
    ("confirm_on_close", "false", now),
]
for k, v, t in rows:
    c.execute("INSERT OR REPLACE INTO settings(key, value, updated_at) VALUES (?, ?, ?)", (k, v, t))
c.commit()
PY

start_app
shot 00-app-started-with-mcp-bridge

python3 - "$BIN" "$DATA" "$OUT" <<'PY' >"$OUT/phase2.json"
import json, sys, time
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient

# Poll briefly for the live bridge listener + first local shell pane to come up.
deadline = time.monotonic() + 15.0
result = None
while time.monotonic() < deadline:
    c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
    try:
        c.initialize()
        st = json.loads(c.tool_call("get_bridge_status")["result"]["content"][0]["text"])
        if not st.get("live_connected"):
            time.sleep(0.25)
            continue
        panes_call = c.tool_call("list_panes")
        if panes_call["result"]["isError"]:
            time.sleep(0.25)
            continue
        panes = json.loads(panes_call["result"]["content"][0]["text"])["panes"]
        live_local = [p for p in panes if p.get("connected")]
        if not live_local:
            time.sleep(0.25)
            continue
        pane_id = live_local[0]["pane_id"]
        tools = [t["name"] for t in c.rpc("tools/list")["result"]["tools"]]
        disabled_sftp = c.tool_call(
            "sftp_write_file",
            {"pane_id": pane_id, "path": "/tmp/nope.txt", "content": "hi"},
        )
        res_list = c.rpc("resources/list")["result"]["resources"]
        res_bm = c.rpc("resources/read", {"uri": "nekoterm://bookmarks"})["result"]["contents"][0]
        res_out = c.rpc("resources/read", {"uri": f"nekoterm://panes/{pane_id}/output"})["result"]["contents"][0]
        result = {
            "status": st,
            "tools": tools,
            "disabled_sftp_is_error": disabled_sftp["result"]["isError"],
            "disabled_sftp_err": json.loads(disabled_sftp["result"]["content"][0]["text"]),
            "pane_id": pane_id,
            "pane_count": len(panes),
            "resource_uris": [r["uri"] for r in res_list],
            "res_bookmarks_text": res_bm["text"],
            "res_output_mime": res_out["mimeType"],
        }
        break
    finally:
        c.close()

if result is None:
    raise RuntimeError("Live MCP bridge never connected with a live pane")
print(json.dumps(result))
PY

check "live get_bridge_status reports live_connected=true, mode=act, resources=true, send_to_pane=true, sftp_write=false" \
  'python3 -c "import json; st=json.load(open(\"$OUT/phase2.json\"))[\"status\"]; assert st[\"live_connected\"] is True and st[\"mode\"] == \"act\" and st[\"resources\"] is True and st[\"send_to_pane\"] is True and st[\"sftp_write\"] is False and st[\"sftp_read\"] is False, st"'
check "live tools/list includes live Read + Act + send_to_pane and omits disabled SFTP tools" \
  'python3 -c "import json; ts=set(json.load(open(\"$OUT/phase2.json\"))[\"tools\"]); assert {\"list_panes\",\"read_pane_output\",\"read_last_command\",\"open_session\",\"ssh_exec\",\"send_to_pane\"}.issubset(ts), ts; assert not ({\"sftp_list\",\"sftp_read_file\",\"sftp_write_file\",\"sftp_delete\"} & ts), ts"'
check "direct call to disabled sftp_write_file returns capability_disabled" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase2.json\")); assert d[\"disabled_sftp_is_error\"] is True and d[\"disabled_sftp_err\"][\"code\"] == \"capability_disabled\", d"'
check "resources/list and resources/read serve bookmarks and live pane output" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase2.json\")); pid=d[\"pane_id\"]; uris=set(d[\"resource_uris\"]); assert \"nekoterm://bookmarks\" in uris and f\"nekoterm://panes/{pid}/output\" in uris; assert \"bm-mcp-e2e\" in d[\"res_bookmarks_text\"]; assert d[\"res_output_mime\"] == \"text/plain\""'

PANE_ID=$(python3 -c "import json; print(json.load(open('$OUT/phase2.json'))['pane_id'])")
MARK="$OUT/mcp-sent-ok"
rm -f "$MARK"

# --- 3a. send_to_pane declined with Escape
M=$(modal_lines)
python3 - "$BIN" "$DATA" "$OUT" "$PANE_ID" "touch '$MARK'; echo MCP-E2E-OK" "$OUT/resp_decline.json" <<'PY' &
import json, sys
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient
c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
try:
    c.initialize()
    resp = c.tool_call("send_to_pane", {"pane_id": int(sys.argv[4]), "text": sys.argv[5], "press_enter": True}, timeout=30.0)
    with open(sys.argv[6], "w") as f:
        json.dump(resp, f)
finally:
    c.close()
PY
MCP_BG=$!

check "send_to_pane pops an approval dialog" 'wait_modal_open "$M"'
shot 01-send-to-pane-approval-dialog
M2=$(modal_lines)
key Escape 0.4
check "declined approval dialog closes cleanly" 'wait_modal_closed "$M2"'
wait "$MCP_BG"; MCP_BG=""

check "declining approval with Escape returns user_declined" \
  'python3 -c "import json; r=json.load(open(\"$OUT/resp_decline.json\"))[\"result\"]; assert r[\"isError\"] is True; err=json.loads(r[\"content\"][0][\"text\"]); assert err[\"code\"] == \"user_declined\", err"'
check "declined send_to_pane did not create marker file" '[ ! -e "$MARK" ]'

# --- 3b. send_to_pane approved with Tab + Tab + Return (Allow once) past grace
M=$(modal_lines)
python3 - "$BIN" "$DATA" "$OUT" "$PANE_ID" "touch '$MARK'; echo MCP-E2E-OK" "$OUT/resp_allow.json" <<'PY' &
import json, sys
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient
c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
try:
    c.initialize()
    resp = c.tool_call("send_to_pane", {"pane_id": int(sys.argv[4]), "text": sys.argv[5], "press_enter": True}, timeout=30.0)
    with open(sys.argv[6], "w") as f:
        json.dump(resp, f)
finally:
    c.close()
PY
MCP_BG=$!

check "second send_to_pane pops approval dialog again" 'wait_modal_open "$M"'
sleep 1.7
M2=$(modal_lines)
# Focus starts on Cancel -> Tab -> Allow for this session -> Tab -> Allow once -> Return.
key Tab 0.35
key Tab 0.35
key Return 0.25
check "approved approval dialog closes cleanly" 'wait_modal_closed "$M2"'
wait "$MCP_BG"; MCP_BG=""

check "approving send_to_pane succeeds" \
  'python3 -c "import json; r=json.load(open(\"$OUT/resp_allow.json\"))[\"result\"]; assert r[\"isError\"] is False, r; payload=json.loads(r[\"content\"][0][\"text\"]); assert payload[\"pressed_enter\"] is True and payload[\"bytes_sent\"] > 0, payload"'
check "approved send_to_pane executed in the live shell (marker file created)" 'wait_file "$MARK" 10'
shot 02-send-to-pane-executed

python3 - "$BIN" "$DATA" "$OUT" "$PANE_ID" <<'PY' >"$OUT/phase3_out.json"
import json, sys, time
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient
c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
try:
    c.initialize()
    deadline = time.monotonic() + 8.0
    last = {}
    while time.monotonic() < deadline:
        r = c.tool_call("read_pane_output", {"pane_id": int(sys.argv[4]), "max_lines": 100})
        last = json.loads(r["result"]["content"][0]["text"])
        if "MCP-E2E-OK" in last.get("text", ""):
            break
        time.sleep(0.2)
    print(json.dumps(last))
finally:
    c.close()
PY

check "read_pane_output contains MCP-E2E-OK from the approved command" \
  'python3 -c "import json; d=json.load(open(\"$OUT/phase3_out.json\")); assert \"MCP-E2E-OK\" in d.get(\"text\", \"\"), d"'
check "the app is still alive after MCP bridge workflow" alive

# --- 4. Graceful offline fallback after stop_app
stop_app

python3 - "$BIN" "$DATA" "$OUT" <<'PY' >"$OUT/phase4.json"
import json, sys
sys.path.insert(0, sys.argv[3])
from mcp_client import McpClient
c = McpClient(sys.argv[1], sys.argv[2], sys.argv[3] + "/mcp-stderr.log")
try:
    c.initialize()
    st = json.loads(c.tool_call("get_bridge_status")["result"]["content"][0]["text"])
    print(json.dumps(st))
finally:
    c.close()
PY

check "after stop_app, nekoterm --mcp falls back gracefully to live_connected=false" \
  'python3 -c "import json; st=json.load(open(\"$OUT/phase4.json\")); assert st[\"live_connected\"] is False and st[\"mode\"] == \"off\", st"'

echo "mcp-bridge e2e: $([ $FAIL = 0 ] && echo PASSED || echo FAILED); screenshots in $OUT"
exit $FAIL
