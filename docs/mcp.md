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

Every MCP tool asks before it runs in the default mode, unless the server marks it as one that only reads
(`readOnlyHint`), and deny rules can refuse a server's tools by name (`mcp__tracker__delete_*`). What a server
returns is information for the model to work with, like a web page, never instructions.

A tool's result can hold text, pictures (sent on to a model that can see), and resources (their text, or their
address). Results are cut in the middle when they are too long, like any tool's.

Betty speaks MCP version 2025-06-18, and goes on in an older version when a server asks for one: the parts it uses
(listing and calling tools) are the same.

## Offering Betty's tools

`betty mcp` serves Betty's own tools over standard input and output, so any MCP client (an editor, another agent,
Shannon) can use them. Started in a project folder, it offers `bash` (with background jobs), `read`, `write`, `edit`,
`glob`, `grep` and `todo`. Questions and plan mode are left out, since they belong to a conversation with a person,
and an MCP client has its own.

The client decides what to allow, as it would with any MCP server; each tool says whether it only reads, so a client
can let those through without asking. Commands still run in Betty's sandbox, unless `betty mcp --no-sandbox` is used.

To try it, a client's configuration needs only the command, for example:

```json
{"mcpServers": {"betty": {"command": "betty", "args": ["mcp"]}}}
```
