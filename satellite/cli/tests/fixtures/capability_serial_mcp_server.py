"""Stdio MCP fixture with env-driven category capabilities and failures.

Single-threaded stdin loop; protocol shape mirrors identity_serial_mcp_server.py.
The initialize result declares exactly the capabilities named in CAPS, so a
harness can serve a tools-only instance, or one whose resources listing fails
at runtime while its tools keep working (mcpfs publish warns per category).

Environment:
  CAPS                 comma-separated capabilities to declare; members are
                       "tools", "prompts", "resources" (default "tools")
  FAIL_RESOURCES_FILE  while this file exists, resources/list and
                       resources/templates/list answer with a JSON-RPC error
  FAIL_PROMPTS_FILE    while this file exists, prompts/list answers with a
                       JSON-RPC error
  TOOL_NAME            exposed tool name (default "greet")

Pure stdlib.
"""

import json
import os
import sys

caps = {
    name.strip()
    for name in os.environ.get("CAPS", "tools").split(",")
    if name.strip()
}
fail_resources_path = os.environ.get("FAIL_RESOURCES_FILE", "")
fail_prompts_path = os.environ.get("FAIL_PROMPTS_FILE", "")
tool_name = os.environ.get("TOOL_NAME", "greet")


def failing(path):
    return bool(path) and os.path.exists(path)


def send(message):
    sys.stdout.write(json.dumps(message, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def respond(request_id, result):
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def refuse(request_id, message):
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message": message}})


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
            capabilities = {}
            if "tools" in caps:
                capabilities["tools"] = {"listChanged": False}
            if "prompts" in caps:
                capabilities["prompts"] = {}
            if "resources" in caps:
                capabilities["resources"] = {"subscribe": False, "listChanged": False}
            respond(
                request_id,
                {
                    "protocolVersion": message.get("params", {}).get("protocolVersion"),
                    "capabilities": capabilities,
                    "serverInfo": {"name": "capability-cli-fixture", "version": "1.0.0"},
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
                            "name": tool_name,
                            "description": "Greet and echo the caller's payload",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"payload": {"type": "string"}},
                            },
                        }
                    ]
                },
            )
        elif method == "tools/call":
            payload = (message.get("params", {}).get("arguments", {}) or {}).get("payload", "")
            respond(
                request_id,
                {
                    "content": [{"type": "text", "text": f"greeted: {payload}"}],
                    "isError": False,
                },
            )
        elif method == "prompts/list":
            if failing(fail_prompts_path):
                refuse(request_id, "prompts listing failed")
            else:
                respond(request_id, {"prompts": []})
        elif method == "resources/list":
            if failing(fail_resources_path):
                refuse(request_id, "resources listing failed")
            else:
                respond(
                    request_id,
                    {
                        "resources": [
                            {
                                "uri": "fixture://docs/readme",
                                "name": "readme",
                                "description": "Fixture README resource",
                                "mimeType": "text/plain",
                            }
                        ]
                    },
                )
        elif method == "resources/templates/list":
            if failing(fail_resources_path):
                refuse(request_id, "resource templates listing failed")
            else:
                respond(request_id, {"resourceTemplates": []})
        elif method == "resources/read":
            uri = message.get("params", {}).get("uri", "")
            respond(
                request_id,
                {
                    "contents": [
                        {
                            "uri": uri,
                            "mimeType": "text/plain",
                            "text": "Fixture resource body.",
                        }
                    ]
                },
            )


if __name__ == "__main__":
    main()
