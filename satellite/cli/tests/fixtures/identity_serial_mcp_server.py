"""Stdio MCP fixture that answers strictly serially with a controllable delay.

Single-threaded stdin loop: each request is fully answered before the next
line is read, so upstream concurrency for one instance is exactly one.
tools/call sleeps SLOW_MS milliseconds and returns the payload together with
the process identity (SCOPE_TAG, pid), letting a harness attribute results to
instances. A per-process witness file records max concurrent in-flight calls
and the call total (always 1 for max, by construction — kept so the harness
can PROVE seriality rather than assume it).

Environment:
  SLOW_MS      delay per tools/call in milliseconds (default 0)
  SCOPE_TAG    identity echoed in results (default "slow")
  WITNESS_DIR  directory for witness-<pid>.json (default: system temp)
  TOOL_NAME    exposed tool name (default "slow_echo")

Protocol shape mirrors execution_mcp_server.py (initialize / ping /
tools/list / tools/call). Pure stdlib.
"""

import json
import os
import sys
import threading
import time

write_lock = threading.Lock()
witness_lock = threading.Lock()

slow_ms = int(os.environ.get("SLOW_MS", "0"))
scope_tag = os.environ.get("SCOPE_TAG", "slow")
witness_dir = os.environ.get("WITNESS_DIR", "")
witness_path = (
    os.path.join(witness_dir, f"witness-{os.getpid()}.json") if witness_dir else None
)


def record_witness(delta, completed_delta=0):
    if not witness_path:
        return
    with witness_lock:
        try:
            with open(witness_path, encoding="utf-8") as handle:
                state = json.load(handle)
        except (OSError, ValueError):
            state = {"max_in_flight": 0, "in_flight": 0, "total_calls": 0, "completed": 0}
        state["in_flight"] = max(0, state.get("in_flight", 0) + delta)
        state["total_calls"] = state.get("total_calls", 0) + (1 if delta > 0 else 0)
        state["completed"] = state.get("completed", 0) + completed_delta
        state["max_in_flight"] = max(state.get("max_in_flight", 0), state["in_flight"])
        tmp = witness_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as handle:
            json.dump(state, handle)
        os.replace(tmp, witness_path)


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
            # Notifications are not answered; the serial loop keeps reading.
            continue
        if method == "initialize":
            respond(
                request_id,
                {
                    "protocolVersion": message.get("params", {}).get("protocolVersion"),
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": f"slow-serial-{scope_tag}", "version": "1.0.0"},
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
                            "name": os.environ.get("TOOL_NAME", "slow_echo"),
                            "description": "Sleep SLOW_MS then echo payload and identity",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "ms": {"type": "integer"},
                                    "payload": {"type": "string"},
                                },
                            },
                        }
                    ]
                },
            )
        elif method == "tools/call":
            params = message.get("params", {})
            arguments = params.get("arguments", {})
            record_witness(+1)
            time.sleep(arguments.get("ms", slow_ms) / 1000.0)
            record_witness(-1, completed_delta=1)
            respond(
                request_id,
                {
                    "content": [
                        {
                            "type": "text",
                            "text": json.dumps(
                                {
                                    "scope": scope_tag,
                                    "pid": os.getpid(),
                                    "payload": arguments.get("payload", ""),
                                }
                            ),
                        }
                    ],
                    "isError": False,
                },
            )


if __name__ == "__main__":
    main()
