"""Stdio MCP fixture that refuses to start until RECOVERY_FLAG_PATH exists.

Models an upstream that is down and comes back: the first spawn exits 1 (the
service is down), later spawns serve a minimal MCP stdio session (the upstream
recovered). Pure stdlib; mirrors the execution_mcp_server protocol shape
(initialize / ping / tools/list / tools/call).
"""

import json
import os
import sys
import threading

write_lock = threading.Lock()
flag_path = os.environ.get("RECOVERY_FLAG_PATH")

if not flag_path or not os.path.exists(flag_path):
    sys.exit(1)

spawn_log = os.environ.get("RECOVERY_SPAWN_LOG")
if spawn_log:
    with open(spawn_log, "a", encoding="utf-8") as handle:
        handle.write(f"spawn:{os.getpid()}\n")


def send(message):
    encoded = json.dumps(message, separators=(",", ":"))
    with write_lock:
        sys.stdout.write(encoded + "\n")
        sys.stdout.flush()


def respond(request_id, result):
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        method = message.get("method")
        request_id = message.get("id")
        if request_id is None:
            continue
        if method == "initialize":
            respond(
                request_id,
                {
                    "protocolVersion": message.get("params", {}).get("protocolVersion"),
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": "recovery-stdio-fixture", "version": "1.0.0"},
                },
            )
        elif method == "ping":
            respond(request_id, {})
        elif method == "tools/list":
            respond(
                request_id,
                {
                    "tools": [
                        {
                            "name": "noop",
                            "description": "Return immediately",
                            "inputSchema": {"type": "object"},
                        }
                    ]
                },
            )
        elif method == "tools/call":
            respond(
                request_id,
                {
                    "content": [{"type": "text", "text": "recovery-fixture-noop"}],
                    "isError": False,
                },
            )


if __name__ == "__main__":
    main()
