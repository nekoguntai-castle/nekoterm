#!/bin/bash
# AI Assistant + Streamable HTTP/SSE MCP client + opt-in LLM tool-calling loop end-to-end test,
# headless (Xvfb + lavapipe) with synthetic XTest input and a THROWAWAY data directory.
# Needs no Docker container or SSH fixture.
#
#   scripts/e2e-ai-mcp.sh [output-dir]    (default: target/e2e-ai-mcp)
#
# Scenarios:
#   1. Open AI Assistant from Command Palette and load tools from an enabled+confirmed
#      Streamable HTTP MCP server using Bearer auth from env (`E2E_MCP_TOKEN`).
#   2. Schema-driven manual tool runner form (`echo_note`), ConfirmDialog approval past
#      DANGER_GRACE, and SSE (`text/event-stream`) `tools/call` response reusing the persistent
#      `Mcp-Session-Id` without re-initializing.
#   3. Opt-in LLM tool-calling loop ("Enable tools for chat") with 3 parallel tool calls:
#      - Approve built-in `nekoterm__list_bookmarks` (returns seeded bookmark metadata, zero secrets)
#      - Approve external HTTP/SSE `mcp__0__echo_note` (reuses the same `Mcp-Session-Id`)
#      - Deny built-in `nekoterm__list_panes` (returns `"declined by user"`)
#      followed by Round 1 final assistant reply and secret-absence verification across logs.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/e2e-ai-mcp}
export PATH="$HOME/.cargo/bin:$PATH"
rm -rf "$OUT"; mkdir -p "$OUT"
E2E_WIN_RE=1000x640 E2E_WIN_TRIES=150 E2E_WIN_SLEEP=0.1 E2E_READY_SECS=15
. "$ROOT/scripts/lib-e2e.sh"
export NEKOTERM_SSH_CONFIG="$OUT/none" NEKOTERM_KNOWN_HOSTS="$OUT/known_hosts"
unset SSH_AUTH_SOCK
# Never reach the real OS keychain; fall back to the throwaway vault.
export DBUS_SESSION_BUS_ADDRESS=unix:path="$OUT/no-session-bus"

MCP_HTTP_PID=""
LLM_PID=""
cleanup_extra() {
  for p in "${MCP_HTTP_PID:-}" "${LLM_PID:-}"; do
    if [ -n "$p" ]; then
      kill "$p" 2>/dev/null || true
      wait "$p" 2>/dev/null || true
    fi
  done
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

event_line() {
  local pat=$1
  local n
  n=$(grep -anF -- "$pat" "$OUT/app.log" 2>/dev/null | tail -1 | cut -d: -f1)
  echo "${n:-0}"
}

btn_coords() {
  local id=$1 since=${2:-0}
  tail -n +"$((since + 1))" "$OUT/app.log" 2>/dev/null \
    | grep -aF -- "E2E_EVENT ai_btn id=$id " \
    | tail -1 \
    | sed -n 's/.* x=\(-\{0,1\}[0-9][0-9]*\) y=\(-\{0,1\}[0-9][0-9]*\) vis=\([01]\).*/\1 \2 \3/p'
}

wait_btn() {
  local id=$1 since=${2:-0} secs=${3:-15}
  local c
  for _ in $(seq $((secs * 20))); do
    c=$(btn_coords "$id" "$since")
    [ -n "$c" ] && return 0
    sleep 0.05
  done
  return 1
}

scroll_btn_into_view() {
  local id=$1 scroll_id=$2 since=${3:-0}
  local c x y vis sc sx sy _sv
  c=$(btn_coords "$id" "$since")
  [ -n "$c" ] || return 1
  read -r x y vis <<< "$c"
  [ "$vis" = "1" ] && return 0
  [ -n "$scroll_id" ] || return 1
  sc=$(btn_coords "$scroll_id" 0)
  [ -n "$sc" ] || return 1
  read -r sx sy _sv <<< "$sc"
  $XI move $((WX + sx)) $((WY + sy))
  for _ in $(seq 24); do
    if [ "$y" -gt "$sy" ]; then
      $XI wheel down 2
    else
      $XI wheel up 2
    fi
    sleep 0.25
    c=$(btn_coords "$id" "$since")
    if [ -n "$c" ]; then
      read -r x y vis <<< "$c"
      [ "$vis" = "1" ] && return 0
    fi
  done
  return 1
}

click_btn() {
  local id=$1 scroll_id=${2:-} since=${3:-0}
  if ! wait_btn "$id" "$since" 15; then
    echo "FAIL: button $id never appeared (since line $since)"
    FAIL=1
    return 1
  fi
  if ! scroll_btn_into_view "$id" "$scroll_id" "$since"; then
    echo "FAIL: button $id did not scroll into view"
    FAIL=1
    return 1
  fi
  local c x y vis
  c=$(btn_coords "$id" "$since")
  read -r x y vis <<< "$c"
  $XI click $((WX + x)) $((WY + y))
  sleep 0.25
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
        "id": "bm-ai-e2e",
        "title": "AI Staging Box",
        "group_id": None,
        "session": {
            "type": "ssh",
            "host": "ai-staging.example.invalid",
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

# 1. Mock Streamable HTTP + SSE MCP server (ephemeral loopback port).
cat > "$OUT/mock_mcp_http.py" <<'PY'
import http.server
import json
import os
import sys
import threading

PORT_FILE = sys.argv[1]
LOG_FILE = sys.argv[2]
EXPECTED_TOKEN = os.environ["E2E_MCP_TOKEN"]
SESSION_ID = "e2e-http-session-1"
LOCK = threading.Lock()


def record(entry):
    with LOCK:
        with open(LOG_FILE, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry) + "\n")
            f.flush()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, _fmt, *_args):
        pass

    def _auth_ok(self):
        return self.headers.get("Authorization") == f"Bearer {EXPECTED_TOKEN}"

    def _send_bytes(self, status, content_type, data, session_id=None):
        self.send_response(status)
        if content_type:
            self.send_header("Content-Type", content_type)
        if session_id:
            self.send_header("Mcp-Session-Id", session_id)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def do_DELETE(self):
        auth_ok = self._auth_ok()
        sid = self.headers.get("Mcp-Session-Id")
        record({
            "http_method": "DELETE",
            "method": "session/delete",
            "session_id": sid,
            "auth_ok": auth_ok,
            "params": None,
        })
        if self.path != "/mcp":
            self._send_bytes(404, "application/json", b'{"error":"not found"}')
            return
        if not auth_ok:
            self._send_bytes(401, "application/json", b'{"error":"unauthorized"}')
            return
        self._send_bytes(204, None, b"")

    def do_POST(self):
        auth_ok = self._auth_ok()
        sid = self.headers.get("Mcp-Session-Id")
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            body = json.loads(raw.decode("utf-8"))
        except Exception:
            body = {}
        method = body.get("method")
        req_id = body.get("id")
        params = body.get("params")
        record({
            "http_method": "POST",
            "method": method,
            "session_id": sid,
            "auth_ok": auth_ok,
            "params": params,
        })
        if self.path != "/mcp":
            self._send_bytes(404, "application/json", b'{"error":"not found"}')
            return
        if not auth_ok:
            self._send_bytes(401, "application/json", b'{"error":"unauthorized"}')
            return

        if method == "initialize":
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "e2e-mock-http-mcp", "version": "1.0"},
                },
            }
            self._send_bytes(
                200,
                "application/json",
                json.dumps(resp).encode("utf-8"),
                session_id=SESSION_ID,
            )
            return

        if sid != SESSION_ID:
            self._send_bytes(400, "application/json", b'{"error":"missing or invalid session id"}')
            return

        if method == "notifications/initialized":
            self._send_bytes(202, None, b"", session_id=SESSION_ID)
            return

        if method == "tools/list":
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": [{
                        "name": "echo_note",
                        "description": "Echo a note over SSE",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "note": {
                                    "type": "string",
                                    "description": "Text to echo",
                                }
                            },
                            "required": ["note"],
                        },
                    }]
                },
            }
            self._send_bytes(
                200,
                "application/json",
                json.dumps(resp).encode("utf-8"),
                session_id=SESSION_ID,
            )
            return

        if method == "tools/call":
            p = params if isinstance(params, dict) else {}
            name = p.get("name")
            args = p.get("arguments") if isinstance(p.get("arguments"), dict) else {}
            if name != "echo_note":
                err_resp = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": f"unknown tool {name}"},
                }
                self._send_bytes(
                    200,
                    "application/json",
                    json.dumps(err_resp).encode("utf-8"),
                    session_id=SESSION_ID,
                )
                return
            note = str(args.get("note", ""))
            msg = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": f"ECHO:{note}"}],
                    "isError": False,
                },
            }
            sse = (
                ": keepalive comment\n\n"
                "event: ping\n"
                "data: ok\n\n"
                "event: message\n"
                f"data: {json.dumps(msg)}\n\n"
            ).encode("utf-8")
            self._send_bytes(200, "text/event-stream", sse, session_id=SESSION_ID)
            return

        err_resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"unknown method {method}"},
        }
        self._send_bytes(
            200,
            "application/json",
            json.dumps(err_resp).encode("utf-8"),
            session_id=SESSION_ID,
        )


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
port = server.server_address[1]
tmp_file = PORT_FILE + ".tmp"
with open(tmp_file, "w", encoding="utf-8") as f:
    f.write(str(port))
os.replace(tmp_file, PORT_FILE)
server.serve_forever()
PY

# 2. Mock OpenAI-compatible LLM server (ephemeral loopback port).
cat > "$OUT/mock_llm.py" <<'PY'
import http.server
import json
import os
import sys
import threading

PORT_FILE = sys.argv[1]
LOG_FILE = sys.argv[2]
EXPECTED_KEY = os.environ["NEKOTERM_AI_API_KEY"]
LOCK = threading.Lock()
TURN = 0


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, _fmt, *_args):
        pass

    def _send_json(self, status, obj):
        data = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        global TURN
        if self.path != "/v1/chat/completions":
            self._send_json(404, {"error": "not found"})
            return
        if self.headers.get("Authorization") != f"Bearer {EXPECTED_KEY}":
            self._send_json(401, {"error": "unauthorized"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        req_obj = json.loads(raw.decode("utf-8"))
        with LOCK:
            TURN += 1
            turn_num = TURN
            with open(LOG_FILE, "a", encoding="utf-8") as f:
                f.write(json.dumps(req_obj) + "\n")
                f.flush()

        if turn_num == 1:
            self._send_json(200, {
                "id": "chatcmpl-e2e-1",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": None,
                        "tool_calls": [
                            {
                                "id": "call_bm",
                                "type": "function",
                                "function": {
                                    "name": "nekoterm__list_bookmarks",
                                    "arguments": "{}",
                                },
                            },
                            {
                                "id": "call_http",
                                "type": "function",
                                "function": {
                                    "name": "mcp__0__echo_note",
                                    "arguments": json.dumps({"note": "from-llm"}),
                                },
                            },
                            {
                                "id": "call_deny",
                                "type": "function",
                                "function": {
                                    "name": "nekoterm__list_panes",
                                    "arguments": "{}",
                                },
                            },
                        ],
                    },
                    "finish_reason": "tool_calls",
                }],
            })
        else:
            self._send_json(200, {
                "id": f"chatcmpl-e2e-{turn_num}",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Done: verified bookmarks, HTTP SSE echo, and declined tool.",
                    },
                    "finish_reason": "stop",
                }],
            })


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
port = server.server_address[1]
tmp_file = PORT_FILE + ".tmp"
with open(tmp_file, "w", encoding="utf-8") as f:
    f.write(str(port))
os.replace(tmp_file, PORT_FILE)
server.serve_forever()
PY

export NEKOTERM_AI_API_KEY="e2e-ai-key-99"
export E2E_MCP_TOKEN="e2e-mcp-secret-42"

python3 "$OUT/mock_mcp_http.py" "$OUT/mcp_port" "$OUT/mcp-http.jsonl" >"$OUT/mcp-http.err" 2>&1 &
MCP_HTTP_PID=$!
python3 "$OUT/mock_llm.py" "$OUT/llm_port" "$OUT/llm-requests.jsonl" >"$OUT/llm.err" 2>&1 &
LLM_PID=$!

wait_file "$OUT/mcp_port" 10 || { echo "FAIL: mock HTTP MCP server failed to start"; cat "$OUT/mcp-http.err"; exit 1; }
wait_file "$OUT/llm_port" 10 || { echo "FAIL: mock LLM server failed to start"; cat "$OUT/llm.err"; exit 1; }
MCP_PORT=$(cat "$OUT/mcp_port")
LLM_PORT=$(cat "$OUT/llm_port")

# Seed AI provider + Streamable HTTP MCP server settings into throwaway SQLite DB.
python3 - "$DATA/nekoterm.db" "$MCP_PORT" "$LLM_PORT" <<'PY'
import json, sqlite3, sys, time
db_path, mcp_port, llm_port = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
servers = [{
    "id": "srv-http-e2e",
    "name": "HTTP Mock",
    "transport": {
        "type": "streamable_http",
        "url": f"http://127.0.0.1:{mcp_port}/mcp",
        "auth_source": {"type": "env", "var": "E2E_MCP_TOKEN"},
    },
    "enabled": True,
    "confirmed": True,
}]
c = sqlite3.connect(db_path)
now = int(time.time() * 1000)
rows = [
    ("ui.ai_provider", json.dumps("openai_compat"), now),
    ("ui.ai_endpoint", json.dumps(f"http://127.0.0.1:{llm_port}/v1"), now),
    ("ui.ai_model", json.dumps("e2e-mock-model"), now),
    ("ui.ai_key_source", json.dumps("env"), now),
    # ui.mcp_servers stores the JSON array inside a JSON string (matching mcp_modal::raw_servers).
    ("ui.mcp_servers", json.dumps(json.dumps(servers)), now),
    ("confirm_on_close", "false", now),
]
for k, v, t in rows:
    c.execute("INSERT OR REPLACE INTO settings(key, value, updated_at) VALUES (?, ?, ?)", (k, v, t))
c.commit()
PY

start_app
shot 00-app-started

# --- Scenario 1: Open AI Assistant & Load Streamable HTTP MCP tools
$XI seq key ctrl+shift+p sleep 0.6 type "AI assistant" sleep 0.5 key Return sleep 0.6
check "AI Assistant panel opens from Command Palette" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_panel_open" 15'
shot 01-ai-panel-open

click_btn ai-load-tools-srv-http-e2e ai-mcp-strip
check "Streamable HTTP MCP server loads 1 tool" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_mcp_tools_loaded id=srv-http-e2e n=1" 20'
shot 02-mcp-tools-loaded

check "HTTP MCP server recorded initialize + notifications/initialized + tools/list with Bearer auth and session id" \
  'python3 - "$OUT/mcp-http.jsonl" <<'\''PY'\''
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
methods = [r["method"] for r in rows if r["http_method"] == "POST"]
assert methods == ["initialize", "notifications/initialized", "tools/list"], methods
assert all(r["auth_ok"] is True for r in rows), rows
assert rows[1]["session_id"] == "e2e-http-session-1", rows[1]
assert rows[2]["session_id"] == "e2e-http-session-1", rows[2]
PY'

# --- Scenario 2: Schema-driven manual tool form + ConfirmDialog + persistent HTTP/SSE session
click_btn ai-tool-chip-echo_note ai-mcp-strip
check "schema-driven manual form shows note input field" \
  'wait_btn ai-form-field-note 0 10'
shot 03-manual-form-open

click_btn ai-form-field-note ai-mcp-strip
$XI type "manual-form-hi"
sleep 0.3

M=$(modal_lines)
click_btn ai-manual-run ai-mcp-strip
check "manual MCP tool run opens ConfirmDialog" 'wait_modal_open "$M"'
shot 04-manual-run-confirm-dialog

# Wait past DANGER_GRACE (500ms); manual MCP ConfirmDialog has 2 buttons (Cancel -> Tab -> Run tool).
sleep 0.8
M2=$(modal_lines)
key Tab 0.35
key Return 0.25
check "manual MCP tool ConfirmDialog closes cleanly" 'wait_modal_closed "$M2"'
check "manual MCP tool completes via SSE with is_error=false" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_manual_result is_error=false" 20'
shot 05-manual-tool-result

check "manual tools/call reused Mcp-Session-Id with initialize count == 1" \
  'python3 - "$OUT/mcp-http.jsonl" <<'\''PY'\''
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
inits = [r for r in rows if r["method"] == "initialize"]
calls = [r for r in rows if r["method"] == "tools/call"]
assert len(inits) == 1, f"expected 1 initialize, got {len(inits)}"
assert len(calls) == 1, f"expected 1 tools/call, got {len(calls)}"
c = calls[0]
assert c["auth_ok"] is True, c
assert c["session_id"] == "e2e-http-session-1", c
assert c["params"]["name"] == "echo_note", c
assert c["params"]["arguments"] == {"note": "manual-form-hi"}, c
PY'

# Close the manual tool form chip so chat history has maximum vertical room in Scenario 3.
click_btn ai-tool-chip-echo_note ai-mcp-strip
sleep 0.2

# --- Scenario 3: Opt-in LLM tool-calling loop (Approve built-in + Approve HTTP/SSE + Deny built-in)
click_btn ai-tools-toggle
click_btn ai-prompt
$XI type "Inspect staging and echo"
sleep 0.3
shot 06-prompt-ready-tools-on
click_btn ai-send

check "LLM requests call_bm (nekoterm__list_bookmarks)" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_pending id=call_bm name=nekoterm__list_bookmarks" 20'
L=$(event_line "E2E_EVENT ai_tool_pending id=call_bm")
shot 07-tool-pending-call-bm
click_btn ai-tool-approve ai-history "$L"
check "call_bm completes with is_error=false" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_result id=call_bm is_error=false" 20'

check "LLM advances to call_http (mcp__0__echo_note)" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_pending id=call_http name=mcp__0__echo_note" 20'
L=$(event_line "E2E_EVENT ai_tool_pending id=call_http")
shot 08-tool-pending-call-http
click_btn ai-tool-approve ai-history "$L"
check "call_http completes over SSE with is_error=false" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_result id=call_http is_error=false" 20'

check "LLM advances to call_deny (nekoterm__list_panes)" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_pending id=call_deny name=nekoterm__list_panes" 20'
L=$(event_line "E2E_EVENT ai_tool_pending id=call_deny")
shot 09-tool-pending-call-deny
click_btn ai-tool-deny ai-history "$L"
check "call_deny records declined error result" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_tool_result id=call_deny is_error=true" 20'

check "LLM finishes Round 1 final text reply" \
  'wait_for "$OUT/app.log" "E2E_EVENT ai_reply_done round=1 " 20'
shot 10-llm-final-reply

check "LLM requests have 2 turns with expected tool defs and 3 tool results (bookmark, SSE echo, declined)" \
  'python3 - "$OUT/llm-requests.jsonl" <<'\''PY'\''
import json, sys
turns = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
assert len(turns) == 2, f"expected 2 LLM turns, got {len(turns)}"
t1_tools = {t["function"]["name"] for t in turns[0].get("tools", [])}
for expected in ("nekoterm__list_bookmarks", "nekoterm__list_panes", "mcp__0__echo_note"):
    assert expected in t1_tools, f"missing {expected} in {t1_tools}"

tool_msgs = {
    m["tool_call_id"]: m["content"]
    for m in turns[1].get("messages", [])
    if m.get("role") == "tool"
}
assert set(tool_msgs.keys()) == {"call_bm", "call_http", "call_deny"}, tool_msgs
bm_text = tool_msgs["call_bm"]
assert "AI Staging Box" in bm_text, bm_text
for secret_word in ("password", "passphrase", "private_key"):
    assert secret_word not in bm_text.lower(), f"unexpected secret key {secret_word} in {bm_text}"
assert "ECHO:from-llm" in tool_msgs["call_http"], tool_msgs["call_http"]
assert "declined by user" in tool_msgs["call_deny"].lower(), tool_msgs["call_deny"]
PY'

check "persistent HTTP MCP session reused across tools/list, manual form, and LLM loop (initialize count == 1)" \
  'python3 - "$OUT/mcp-http.jsonl" <<'\''PY'\''
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
inits = [r for r in rows if r["method"] == "initialize"]
calls = [r for r in rows if r["method"] == "tools/call"]
assert len(inits) == 1, f"expected 1 initialize across full run, got {len(inits)}"
assert len(calls) == 2, f"expected 2 tools/call across full run, got {len(calls)}"
assert all(r["auth_ok"] is True for r in rows), rows
assert all(c["session_id"] == "e2e-http-session-1" for c in calls), calls
assert [c["params"]["arguments"]["note"] for c in calls] == ["manual-form-hi", "from-llm"], calls
PY'

check "neither AI API key nor MCP Bearer token appears in app.log or mock logs" \
  'python3 - "$OUT/app.log" "$OUT/mcp-http.jsonl" "$OUT/llm-requests.jsonl" <<'\''PY'\''
import sys
secrets = ("e2e-ai-key-99", "e2e-mcp-secret-42")
for path in sys.argv[1:]:
    text = open(path, "r", encoding="utf-8", errors="replace").read()
    for s in secrets:
        assert s not in text, f"secret leaked into {path}"
PY'

stop_app

if [ "$FAIL" -ne 0 ]; then
  echo "=== app.log tail ==="
  tail -n 80 "$OUT/app.log" 2>/dev/null || true
  exit 1
fi
exit 0
