# MCP

MCP, the Model Context Protocol, is an open standard for offering tools to AI models. Betty speaks it in both
directions: it can use the tools of MCP servers, and it can offer its own tools to other programs as an MCP server.

## Finding and adding a server

There is a public list of MCP servers, the [official MCP registry](https://registry.modelcontextprotocol.io). Betty can
search it and add a server from it to your settings, so you don't have to look up how each one is started:

```sh
betty mcp search weather                    # servers with a word in their name; without a word, the whole list
betty mcp show io.github.someone/weather    # what it is, the exact command it runs, and what it needs from you
betty mcp add io.github.someone/weather     # asks for what it needs, shows the command, asks if you are sure, tries it
```

`betty mcp add` ends by starting the server, or connecting to it, and listing its tools. The first time, this can take a
few minutes, because its package is downloaded. New sessions have the tools from then on. A session that is already
running keeps the tools it started with.

These look after what is in your settings:

```sh
betty mcp list
betty mcp test weather      # start it, and say which tools it has
betty mcp off weather       # leave it out of new sessions, without forgetting it
betty mcp on weather
betty mcp remove weather    # take it out, and forget its keys
```

Shannon has the same as a screen, in its settings under **Tools**.

### Check before you add

**Anybody can publish in the registry, and nobody checks what a server does.** The registry vouches for one thing: that
the first part of a name, such as `io.github.someone`, belongs to whoever published it. So look at who that is, and at
the server's source, before you add it. A server that runs on your computer runs **as you, outside Betty's sandbox**,
with your files and your network within its reach. One that is a service somewhere else sees whatever the model sends
to it. Each server has a licence of its own, too.

Betty does what it can to keep surprises out. It shows you the whole command first, and picks the program that runs it
by the kind of package rather than taking the entry's word for it. It writes down the exact version that you looked at,
so a later one doesn't come in by itself: to change to it, remove the server and add it again. An entry that tries to
have one of your own variables or keys filled in is refused.

### Which servers it can use

| The entry has | Betty runs it with |
| --- | --- |
| a package from npm | `npx`, which comes with Node.js |
| a package from PyPI | `uvx`, which comes with uv |
| a container image | `docker`, or `podman` |
| a package from NuGet | `dnx`, which comes with the .NET SDK 10 |
| an address (streamable HTTP) | nothing: it connects to it |

Some entries can't be used yet, and `betty mcp show` says so and why: bundles made for other desktop apps (`.mcpb`),
services that only speak MCP's older SSE, and packages that start a web server of their own. A service that makes you
sign in through a browser (OAuth) can be added, but only works if it takes a key as well.

### Keys

A key that you give a server doesn't go into `settings.toml`, which people like to show each other. It goes into
`keys.toml` beside it, which only you can read, and the settings say `${key:NAME}` in its place. Each server can only be
given its own keys. The model can't read that file with its tools, and commands in the sandbox find it empty. In full
access, commands run without the sandbox, and nothing stops them there.

### Another registry

The registry's search looks only at names, so try a word that would be in one. Betty keeps the answers for an hour, to go
easy on it. It is still a preview, and its makers say that they would rather have apps use one of the registries built
on top of it, with the same interface. To use such a registry, or your company's own, give its address in your settings:

```toml
[mcp]
registry = "https://registry.example.com"
```

## Using MCP servers

Servers are listed in the settings (see `settings.md`), each under a name of your choosing. `betty mcp add` writes them
there, and you can write one yourself, for a server that isn't in any registry:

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
files. `${key:NAME}`, in a header, an argument, the environment or the address, is replaced by that key from the
server's own table in `keys.toml` (see "Keys" above). A server whose key isn't there is left out, with a note.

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

An app can offer the search and the list above as a screen of its own, as Shannon does: `search`, `show`, `add`, `list`
and `test` print JSON with `--json`, and `add --json` reads the answers from its standard input, as one object of names
and values, so that a key is never on a command line.

To try Betty as a server, a client's configuration needs only the command, for example:

```json
{"mcpServers": {"betty": {"command": "betty", "args": ["mcp"]}}}
```
