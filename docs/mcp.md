# MCP

MCP, the Model Context Protocol, is an open standard for offering tools to AI models. Betty speaks it in both
directions: it can use the tools of MCP servers, and it can offer its own tools to other programs as an MCP server.

## Using MCP servers

List servers in the settings (see `settings.md`), each under a name of your choosing:

```toml
# A server Betty starts, and talks to over its standard input and output.
[mcp.servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/notes"]
env = { LOG_LEVEL = "warn" }

# A server Betty reaches over HTTP (the "streamable HTTP" transport).
[mcp.servers.tracker]
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${TRACKER_TOKEN}" }

# Kept, but not used for now.
[mcp.servers.old]
command = "old-server"
disabled = true
```

`${NAME}` in a header's value is replaced by the environment variable of that name, so keys stay out of settings
files.

When `betty ask` starts, it connects to every server at the same time, asks each for its tools, and adds them to the
model's list after Betty's own, named `mcp__<server>__<tool>` (for example `mcp__files__read_file`). The list is
fixed for the session, so a local server's cache keeps matching. A server that can't be reached is named, with why,
and left out; the session goes on without it. `/tools` shows which tools came from MCP servers.

Tool names may hold only letters, digits, `_` and `-`, and at most 64 characters, so anything else becomes `_`, and a
longer name is cut and ends in `_` and eight hex digits made from the full name (the same every time). The APIs refuse
two tools of one name, so when two names come out the same (`a.b` and `a_b`, say), the second gets such a tag too, and
a tool a server lists twice is used once; each change is named when the session starts. A server's own name can't be
empty, start or end with `_`, or hold `__`, since that would make its tools' names ambiguous; such a server is left out
with a note to rename it.

Every MCP tool asks before it runs in the default mode, unless the server marks it as one that only reads
(`readOnlyHint`), and deny rules can refuse a server's tools by name (`mcp__tracker__delete_*`). What a server
returns is information for the model to work with, like a web page, never instructions.

A tool's result can hold text, pictures (sent on to a model that can see), and resources (their text, or their
address). Pictures must be PNG, JPEG, GIF or WebP with valid base64 data, as the model APIs require; anything else is
replaced by a short note saying why. Results are cut in the middle when they are too long, like any tool's.

A call that runs too long, or that the person stops, is cancelled at the server (`notifications/cancelled`), so it
can stop the work. If a server program stops, the calls waiting on it, and every later one, fail at once with the
last lines it wrote on its standard error. A message from a server longer than 16 MB is dropped rather than read.

A server may ask things of Betty too. `ping` is answered. `roots/list` is answered, for a server program Betty
started, with the project folder as a `file://` address, so a server that keeps to its client's roots (such as the
filesystem server) works in the project; a server reached over HTTP isn't offered roots, since it doesn't run on this
computer, and is answered with none if it asks.

Over HTTP, a server on this computer (`localhost`, `127.x.x.x`, `[::1]`) is reached directly, never through a proxy.
When the server has forgotten the session (it answers 404, after a restart say), Betty sets up a new one and sends the
request once more; a tool call is never sent twice otherwise, only when the first try never reached the server.
Messages about a server show only its scheme, host and port, since some services carry a secret key in the address.

Betty speaks MCP version 2025-06-18, and goes on in 2025-03-26 or 2024-11-05 when a server asks for one: the parts it
uses (listing and calling tools, pings, roots and cancellation) are the same. A server that answers in a version
Betty doesn't know is named when the session starts, and Betty goes on as best it can.

## Offering Betty's tools

`betty mcp` serves Betty's own tools over standard input and output, so any MCP client (an editor, another agent,
Shannon) can use them. Started in a project folder, it offers `bash` (with background jobs), `read`, `write`, `edit`,
`glob`, `grep` and `todo`. Questions and plan mode are left out, since they belong to a conversation with a person,
and an MCP client has its own.

The client decides what to allow, as it would with any MCP server; each tool says whether it only reads, so a client
can let those through without asking. Commands still run in Betty's sandbox, unless `betty mcp --no-sandbox` is used.

Each call runs on its own, so a long command doesn't hold up a ping or another call, and a client can stop one with
`notifications/cancelled` (a stopped call gets no answer, as the specification asks). A client that asks for a
protocol version Betty doesn't know is answered with 2025-06-18.

To try it, a client's configuration needs only the command, for example:

```json
{"mcpServers": {"betty": {"command": "betty", "args": ["mcp"]}}}
```
