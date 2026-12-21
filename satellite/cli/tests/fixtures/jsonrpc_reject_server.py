"""Test fixture: answers every JSON-RPC request with a -32601 error echoing
the request id, and stays alive reading stdin. A connect against this peer
fails with a genuine protocol rejection — the peer demonstrably speaks the
protocol, so the failure must be framed as a handshake rejection, never as
a server-side startup crash."""
import json
import sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        request = json.loads(line)
    except ValueError:
        continue
    response = {
        "jsonrpc": "2.0",
        "id": request.get("id"),
        "error": {"code": -32601, "message": "method not found"},
    }
    print(json.dumps(response), flush=True)
