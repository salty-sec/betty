"""A tiny MCP server over stdio, for Betty's tests.

It lists two tools: echo (only reads) and shout. Some more can be called without being listed, to test how the client
copes with a server that misbehaves or asks things of it:

- ask_back: asks the client for a ping and its roots, and returns what came back.
- die: says something on standard error and exits without answering.
- bad_bytes: writes bytes that aren't UTF-8 to standard output and a lot of them to standard error, then answers.
- hang: never answers (the request is kept, so a cancellation can be checked).
- cancelled: returns the ids of the requests the client cancelled so far.

Started with --dupes, it lists tools whose names clash instead.
"""
import json
import sys

TOOLS = [
    {"name": "echo", "description": "Say it back.", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
    {"name": "shout", "description": "Say it louder, with a picture.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
]
if "--dupes" in sys.argv:
    TOOLS = [{"name": n, "inputSchema": {"type": "object"}} for n in ["a.b", "a_b", "a.b", "c"]]

cancelled = []


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def read_message():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)


def ask_back():
    """Ask the client two things and wait for both answers, noting anything else that arrives meanwhile."""
    send({"jsonrpc": "2.0", "id": "p1", "method": "ping"})
    send({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"})
    answers = {}
    while len(answers) < 2:
        msg = read_message()
        if msg.get("id") in ("p1", "r1") and "method" not in msg:
            answers[msg["id"]] = msg
    roots = [r["uri"] for r in answers["r1"].get("result", {}).get("roots", [])]
    return {"ping": answers["p1"].get("result") == {}, "roots": roots}


while True:
    msg = read_message()
    if "id" not in msg:
        if msg.get("method") == "notifications/cancelled":
            cancelled.append(msg["params"]["requestId"])
        continue
    if "method" not in msg:
        continue
    method, params = msg.get("method"), msg.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        # Two pages, to check that the client follows the cursor.
        if params.get("cursor") == "page2":
            result = {"tools": TOOLS[1:]}
        else:
            result = {"tools": TOOLS[:1], "nextCursor": "page2"}
    elif method == "tools/call":
        name, args = params["name"], params.get("arguments", {})
        text = args.get("text", "")
        if name == "echo":
            result = {"content": [{"type": "text", "text": text}]}
        elif name == "shout":
            result = {"content": [{"type": "text", "text": text.upper()},
                                  {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}],
                      "isError": False}
        elif name == "ask_back":
            result = {"content": [{"type": "text", "text": json.dumps(ask_back())}]}
        elif name == "die":
            sys.stderr.write("dying now\n")
            sys.stderr.flush()
            sys.exit(3)
        elif name == "bad_bytes":
            # More than a pipe holds, so a client that stopped reading standard error would leave this stuck.
            sys.stderr.buffer.write(b"\xff\xfe not text\n" * 20000)
            sys.stderr.buffer.flush()
            sys.stdout.buffer.write(b"\xff\xfe{not json either\n")
            sys.stdout.buffer.flush()
            result = {"content": [{"type": "text", "text": "survived"}]}
        elif name == "hang":
            continue
        elif name == "cancelled":
            result = {"content": [{"type": "text", "text": json.dumps(cancelled)}]}
        else:
            result = {"content": [{"type": "text", "text": "no such tool"}], "isError": True}
    else:
        send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "unknown"}})
        continue
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
