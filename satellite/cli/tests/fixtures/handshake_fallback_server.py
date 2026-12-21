"""Stdio MCP fixture for handshake-fallback identity tests.

Every real process spawned for one connect appends its pid to
MCPSTORE_FIXTURE_PID_LOG (one line per process), so a test can tell the first
(discover-failing) process from its fallback successor and prove which one is
alive.

MCPSTORE_FIXTURE_DISCOVER: "error" — answer `server/discover` with a JSON-RPC
error and exit naturally (the failed first attempt of a fallback pair);
"error-stay" — answer `server/discover` with a JSON-RPC error and KEEP
reading stdin (a same-transport fallback gets its initialize rejected by
this same process); anything else answers discovery properly (the fallback
successor mode).
MCPSTORE_FIXTURE_INITIALIZE: "error" — answer `initialize` with -32601 and
park (the fallback-incompatible successor; the connect error path kills it).
"""

import json
import os
import sys
import threading

write_lock = threading.Lock()
PROTOCOL_VERSION = "2026-07-28"

pid_log = os.environ.get("MCPSTORE_FIXTURE_PID_LOG")
discover_mode = os.environ.get("MCPSTORE_FIXTURE_DISCOVER", "ok")
initialize_mode = os.environ.get("MCPSTORE_FIXTURE_INITIALIZE", "ok")


def send(message):
    encoded = json.dumps(message, separators=(",", ":"))
    with write_lock:
        sys.stdout.write(encoded + "\n")
        sys.stdout.flush()


def error_reply(request_id, code, message):
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


if pid_log:
    with open(pid_log, "a", encoding="utf-8") as log:
        log.write(str(os.getpid()) + "\n")
        log.flush()


def handle(message):
    method = message.get("method")
    request_id = message.get("id")
    params = message.get("params") or {}
    if method is None or request_id is None:
        return

    if method == "server/discover" and discover_mode == "error-stay":
        # Same-transport double reject: answer the discover probe with a
        # JSON-RPC error and KEEP the connection open, so a client whose
        # fallback reuses the transport gets its `initialize` rejected by
        # this same process.
        error_reply(request_id, -32601, "fixture rejects discovery")
        return
    if method == "initialize":
        if initialize_mode == "error":
            error_reply(request_id, -32601, "fixture rejects initialize")
            return
        respond = {
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "protocolVersion": params.get("protocolVersion"),
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": "fallback-cli-fixture", "version": "1.0.0"},
            },
        }
        send(respond)
    elif method == "server/discover" and discover_mode != "error-stay":
        if discover_mode == "error":
            error_reply(request_id, -32601, "fixture rejects discovery")
            sys.stdout.flush()
            os._exit(0)
        result = {
            "supportedVersions": [PROTOCOL_VERSION],
            "capabilities": {"tools": {"listChanged": False}},
            "ttlMs": 0,
            "cacheScope": "private",
        }
        # "malformed": omit the REQUIRED resultType field — rmcp must reject
        # the reply as response-shaped (the process spoke the protocol), which
        # the error path must never report as a startup crash.
        if os.environ.get("MCPSTORE_FIXTURE_DISCOVER_RESULT_TYPE", "ok") != "malformed":
            result["resultType"] = "complete"
        send({"jsonrpc": "2.0", "id": request_id, "result": result})
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": request_id, "result": {}})
    elif method == "tools/list":
        send(
            {
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {
                    "tools": [
                        {
                            "name": "noop",
                            "description": "Return immediately",
                            "inputSchema": {"type": "object"},
                        }
                    ]
                },
            }
        )


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    handle(json.loads(line))
