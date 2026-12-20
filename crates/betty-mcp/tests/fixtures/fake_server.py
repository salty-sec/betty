"""A tiny MCP server over stdio, for Betty's tests. It offers two tools: echo (only reads) and shout."""
import json
import sys

TOOLS = [
    {"name": "echo", "description": "Say it back.", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
    {"name": "shout", "description": "Say it louder, with a picture.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
]

for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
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
        text = params["arguments"].get("text", "")
        if params["name"] == "echo":
            result = {"content": [{"type": "text", "text": text}]}
        elif params["name"] == "shout":
            result = {"content": [{"type": "text", "text": text.upper()},
                                  {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}],
                      "isError": False}
        else:
            result = {"content": [{"type": "text", "text": "no such tool"}], "isError": True}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"],
                          "error": {"code": -32601, "message": "unknown"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
