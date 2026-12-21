import json
import os
import sys
import threading
import time

write_lock = threading.Lock()
cancelled = threading.Event()
marker_path = os.environ.get("MCP_EXECUTION_MARKER")
elicitation_lock = threading.Lock()
pending_elicitations = {}
next_elicitation_id = 1
PROTOCOL_VERSION = "2026-07-28"


def refuse_subscriptions():
    """Advertise tools.listChanged so the client subscribes, then refuse the
    subscription request itself. Off by default: a normal fixture connection
    never mentions subscriptions."""
    return os.getenv("MCPSTORE_FIXTURE_REFUSE_SUBSCRIPTIONS") == "1"


def mark(message):
    if not marker_path:
        return
    with open(marker_path, "a", encoding="utf-8") as marker:
        marker.write(message + "\n")
        marker.flush()


def send(message):
    encoded = json.dumps(message, separators=(",", ":"))
    with write_lock:
        sys.stdout.write(encoded + "\n")
        sys.stdout.flush()


# Presence of this file at process start makes the server exit before the
# initialize handshake: first connect succeeds while the file is absent, and
# every later respawn (call-triggered reconnect) fails fast — a stable
# "temporarily unavailable" upstream for call-failure probes.
_die_file = os.environ.get("MCP_EXECUTION_DIE_FILE")
if _die_file and os.path.exists(_die_file):
    sys.exit(9)

# Optional allow-list for tools/list, so several instances of this fixture
# can advertise disjoint tool sets and keep mount names collision-free.
_advertised = os.environ.get("MCP_EXECUTION_TOOLS")


def respond(request_id, result):
    result.setdefault("resultType", "complete")
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def progress_token(params):
    metadata = params.get("_meta") or {}
    return metadata.get("progressToken", metadata.get("progress_token"))


def run_tool(request_id, params):
    name = params.get("name")
    token = progress_token(params)
    mark("call_started:" + str(name))
    if name == "noop":
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-noop"}],
                "isError": False,
            },
        )
        return

    if name == "slow":
        time.sleep(float(os.environ.get("MCP_EXECUTION_SLOW_SECS", "50")))
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-slow-done"}],
                "isError": False,
            },
        )
        return

    if name == "fixture_ping":
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-ping"}],
                "isError": False,
            },
        )
        return

    if name == "fixture_agent":
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-agent"}],
                "isError": False,
            },
        )
        return

    if name == "progress":
        for step in (1, 2):
            time.sleep(0.05)
            send(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {
                        "progressToken": token,
                        "progress": step,
                        "total": 2,
                        "message": "fixture-progress",
                    },
                }
            )
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-complete"}],
                "isError": False,
            },
        )
        return

    if name == "tool_error":
        respond(
            request_id,
            {
                "content": [{"type": "text", "text": "fixture-tool-error"}],
                "isError": True,
            },
        )
        return

    if name in {
        "elicit_form",
        "elicit_url",
        "elicit_url_unsafe_scheme",
        "elicit_url_credentials",
        "elicit_task_form",
    }:
        result = request_elicitation(name)
        if result is None:
            cancelled.wait(5)
            return
        action = result.get("action")
        if action == "decline":
            respond(
                request_id,
                {
                    "content": [{"type": "text", "text": "elicitation-declined"}],
                    "isError": False,
                },
            )
            return
        if action != "accept":
            cancelled.wait(5)
            return
        if name == "elicit_task_form":
            respond(
                request_id,
                {
                    "resultType": "task",
                    "taskId": "fixture-elicitation-task",
                    "status": "working",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "lastUpdatedAt": "2026-01-01T00:00:00Z",
                    "ttlMs": None,
                },
            )
        else:
            respond(
                request_id,
                {
                    "content": [{"type": "text", "text": "elicitation-accepted"}],
                    "isError": False,
                },
            )
        return

    if name == "keep_progress":
        step = 0
        while not cancelled.wait(0.1):
            step += 1
            send(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {
                        "progressToken": token,
                        "progress": step,
                        "message": "fixture-still-working",
                    },
                }
            )
        return

    while not cancelled.wait(0.05):
        pass


def request_elicitation(name):
    global next_elicitation_id
    with elicitation_lock:
        request_id = "fixture-elicit-" + str(next_elicitation_id)
        next_elicitation_id += 1
        completed = threading.Event()
        pending_elicitations[request_id] = {
            "event": completed,
            "result": None,
            "name": name,
        }

    if name in {"elicit_form", "elicit_task_form"}:
        params = {
            "mode": "form",
            "message": "Provide the requested account data",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "secret": {"type": "string", "minLength": 1},
                    "count": {"type": "integer", "minimum": 1},
                },
                "required": ["secret", "count"],
            },
        }
    else:
        url = "https://example.com/continue"
        if name == "elicit_url_unsafe_scheme":
            url = "file:///tmp/secret"
        elif name == "elicit_url_credentials":
            url = "https://user:secret@example.com/continue"
        params = {
            "mode": "url",
            "message": "Continue externally",
            "url": url,
            "elicitationId": "fixture-handoff-1",
        }

    send({"jsonrpc": "2.0", "id": request_id, "method": "elicitation/create", "params": params})
    completed.wait(10)
    with elicitation_lock:
        entry = pending_elicitations.pop(request_id, None)
    return entry.get("result") if entry else None


def handle(message):
    method = message.get("method")
    request_id = message.get("id")
    params = message.get("params") or {}

    if method is None and request_id is not None:
        with elicitation_lock:
            entry = pending_elicitations.get(str(request_id))
            if entry is not None:
                result = message.get("result") or {}
                entry["result"] = result
                mark(
                    "elicitation_response:"
                    + entry["name"]
                    + ":"
                    + str(result.get("action", ""))
                )
                entry["event"].set()
                return

    if method == "initialize":
        respond(
            request_id,
            {
                "protocolVersion": params.get("protocolVersion"),
                "capabilities": {
                    "tools": {"listChanged": refuse_subscriptions()},
                    "extensions": {"io.modelcontextprotocol/tasks": {}},
                },
                "serverInfo": {"name": "execution-cli-fixture", "version": "1.0.0"},
            },
        )
    elif method == "server/discover":
        metadata = params.get("_meta") or {}
        if metadata.get("io.modelcontextprotocol/protocolVersion") != PROTOCOL_VERSION:
            raise ValueError("unsupported MCP protocol version")
        respond(
            request_id,
            {
                "supportedVersions": [PROTOCOL_VERSION],
                "capabilities": {
                    "tools": {"listChanged": refuse_subscriptions()},
                    "extensions": {"io.modelcontextprotocol/tasks": {}},
                },
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "execution-cli-fixture",
                        "version": "1.0.0",
                    }
                },
            },
        )
    elif method == "subscriptions/listen":
        # Opt-in refusal (MCPSTORE_FIXTURE_REFUSE_SUBSCRIPTIONS=1, which also
        # advertises tools.listChanged so the client actually subscribes):
        # a subscription refresh that fails right after a successful
        # handshake — the half-connected-generation scenario.
        send(
            {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32601, "message": "fixture subscription refused"},
            }
        )
    elif method == "ping":
        respond(request_id, {})
    elif method == "tools/list":
        # Optional stall AFTER the handshake, so a connect-hard-timeout test
        # can cancel the connecting span inside the Tools phase specifically.
        tools_delay = float(os.getenv("MCPSTORE_FIXTURE_TOOLS_LIST_DELAY", "0"))
        if tools_delay > 0:
            time.sleep(tools_delay)
        advertised = [
            {
                "name": "progress",
                "description": "Emit progress and complete",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "noop",
                "description": "Return immediately",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "slow",
                "description": "Sleep MCP_EXECUTION_SLOW_SECS then complete",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "fixture_ping",
                "description": "Answer fixture-ping immediately",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "fixture_agent",
                "description": "Answer fixture-agent immediately",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "hang",
                "description": "Wait until cancelled",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "tool_error",
                "description": "Return an MCP tool error result",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "keep_progress",
                "description": "Emit progress until cancelled",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "elicit_form",
                "description": "Request form elicitation",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "elicit_url",
                "description": "Request URL elicitation",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "elicit_url_unsafe_scheme",
                "description": "Request an unsafe URL elicitation",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "elicit_url_credentials",
                "description": "Request a credential-bearing URL elicitation",
                "inputSchema": {"type": "object"},
            },
            {
                "name": "elicit_task_form",
                "description": "Request form elicitation in a task call",
                "inputSchema": {"type": "object"},
            },
        ]
        if _advertised is not None:
            allowed = {name.strip() for name in _advertised.split(",") if name.strip()}
            advertised = [tool for tool in advertised if tool["name"] in allowed]
        respond(request_id, {"tools": advertised})

        # Optional natural death shortly after the client reaches ready, so
        # barrier tests can observe a committed connection whose transport
        # has exited on its own.
        exit_after_ready = float(os.getenv("MCPSTORE_FIXTURE_EXIT_AFTER_READY_MS", "0"))
        if exit_after_ready > 0:
            time.sleep(exit_after_ready / 1000.0)
            sys.exit(0)
    elif method == "tools/call":
        threading.Thread(target=run_tool, args=(request_id, params), daemon=True).start()
    elif method == "notifications/cancelled":
        reason = params.get("reason")
        mark("cancelled:" + (reason or ""))
        cancelled.set()


if pid_file := os.getenv("MCPSTORE_FIXTURE_PID_FILE"):
    with open(pid_file, "w", encoding="utf-8") as pid_out:
        pid_out.write(str(os.getpid()))

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    handle(json.loads(line))
