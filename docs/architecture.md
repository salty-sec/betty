# How Betty's code fits together

This page describes the code as it stands, for someone about to change it. `SPEC.md` describes where it is going.

## The packages

Betty is a Cargo workspace of ten packages: the five below, and the five milestone 4 added beside them
(`betty-checks`, `betty-memory`, `betty-web`, `betty-page`, `betty-vm`, described after them). The core never grows
a dependency on any of them.

**`betty-core`** holds the agent loop and everything the loop needs to know about: the conversation, model replies,
tools, approvals, events, the session log and the prompt. It talks to no network and starts no process. Everything
that does (the model client, the tools, the person approving changes, whoever is listening for events) is handed in
from outside through a small trait. That is what lets the same loop run in the tests, in the terminal, and later
behind Shannon v2, and it is why the whole loop can be tested without a GPU.

**`betty-models`** holds the model clients, which implement the core's `Model` trait over HTTP: one module per API
(`chat` for OpenAI chat completions, `messages` for Anthropic Messages, `responses` for OpenAI Responses), and the
parts they share. `docs/models.md` describes them from the user's side; the next section describes how they work.

**`betty-tools`** holds Betty's own tools and everything that decides when they may run: the file tools (with the
read-before-change guard), the record of what each call changed that lets a rewind put files back (`rewind`), search, commands (with
background jobs), the todo list, questions, plan mode and skills; the permission modes and rules (`permissions`,
which is an approver); the sandbox and its helper; git (`git` runs it safely, `git_tool` is the
model's tool, `worktrees` makes, merges and removes the ones sessions work in); hooks run as commands; and the settings files. `tools.md`,
`permissions-and-sandbox.md`, `git.md`, `settings.md` and `skills-and-hooks.md` describe them from the user's side.

**`betty-mcp`** holds the MCP client (each tool from an MCP server becomes a Betty tool), the MCP server (Betty's
tools for other programs) and `registry`, which looks servers up in an MCP registry and turns an entry into a command or
an address. What is added is written into the person's settings by `mcp_servers` in `betty-tools`. See `mcp.md`.

**`betty-checks`** is a set of hooks: the syntax checks after each edit and the finish check (`checks.md`).
**`betty-memory`** holds the notebook (a tool, and a hook that keeps it through compaction) and lasting memory
(`memory.md`). **`betty-web`** holds `web_search` and `web_get` (`web.md`). **`betty-page`** holds the page tools and
the headless browser behind them: a Chromium-family one, spoken to with the DevTools protocol over pipes, or Firefox,
with WebDriver BiDi over a WebSocket (`pages.md`). **`betty-vm`** holds the throwaway VMs: QEMU, a QMP client, SSH and
a writer for cloud-init's seed disc (`vms.md`). The python and serial tools are in `betty-tools` (they share its
sandbox), and server care is in `betty-models` (`server.rs`), because it holds requests the client is making.

**`betty`** is the command. It works with a model on the current folder (`betty ask`, in `session.rs`, with the
person's side in `front.rs`), serves Betty's tools over MCP (`betty mcp`), checks the sandbox (`betty sandbox`), runs
the conformance checks (`betty check`), lists profiles (`betty profiles`), runs the loop against a scripted model
(`betty script`) and prints the system prompt (`betty prompt`). It is also the sandbox's helper: started as
`betty sandbox-exec`, before anything else and before any threads, it restricts itself and becomes the command.

## How a model call works

A `Client` is made from a `Profile` (a TOML file: which API, where the server is, the model, its context size and the
server's quirks). Each call:

1. builds the request body in the profile's API's own form (`chat::body`, `messages::body`, `responses::body`), from
   the system prompt, the conversation, the tools and the reply limit. Tool calls go back with their raw text where
   the API carries text (chat completions and Responses), and with the model's key order kept where it carries an
   object (Messages). The profile's extra `[body]` fields and effort level are merged in last;
2. sends it, trying again a couple of times if the server can't be reached or says it's busy, but never once any of
   the reply has arrived;
3. reads the streamed reply. `sse::SseParser` cuts the bytes into server-sent events, the API's stream reader
   (`ChatStream`, `MessagesStream`, `ResponsesStream`) reads each event, and hands text, thinking and tool-call pieces
   to a `Collector`, which passes deltas on to the loop as they arrive and keeps time;
4. finishes the reply in the `Collector`: thinking written inline between `<think>` tags is separated out, tool calls
   written into the text are picked out when the server returned none (`text_calls`), a reply exactly as long as the
   limit counts as cut off, and anything the API wants sent back with the reply (Anthropic's signed thinking, the
   Responses API's encrypted reasoning) is kept in `server_state`.

A stream that ends before the server says the reply is finished is an error, not a short reply. The conformance
checks (`conformance`) run fixed requests through the same client against a live server.

## How a session is put together

`betty ask` builds a session in this order:

1. It works out which log is being carried on, if one is, and goes to the session's worktree if it has one (`place`).
   Then it reads the settings (the user's, then the project's, taking only the stricter parts of a project the user hasn't
   said they trust).
2. It starts the reader of standard input and picks the person's side: the terminal, JSON lines for an app, or nobody
   (run from a script, where approvals are refused and questions go unanswered). Then it makes a new session's log
   file, which settles the session's id: the notebook and the record of changes are kept beside the log under the same
   name (`decisions/0021-every-session-has-a-log-of-its-own.md`).
3. It builds the toolbox (`betty_tools::toolbox`): the sandbox, the mode, the background jobs, the
   todo list and the tools that share them, in a fixed order. Then milestone 4's tools and hooks
   (`crates/betty/src/abilities.rs`), each only where it can work here, and the lasting notes' indexes at the end of
   the system prompt. Then it connects to the MCP servers and adds their tools after Betty's own.
4. It builds the permission policy from the mode, the rules and the whole tool list, and checks that the sandbox
   works, so the first notice can say how commands will run.
5. It wraps the tools, the hooks and the sink, so that what each request changes is noted (`rewind`), and builds the
   agent with them, the policy as its approver, the limits (with trimming and
   compaction from the settings) and the session log (a new one, or the one being carried on).
6. It runs turns, and the commands between them (`/mode`, `/compact`, `/rewind` and the rest), until input ends.

Everything the person sees arrives through the sink as events: the core's own, and the ones the front end and the
tools add (`notice`, `mode_changed`, `approval_request`, `question`, `plan_ready`).

## What a turn does

`Agent::turn` is the loop. Given the user's words and a `Cancel` switch, it:

1. sends a `ready` event the first time (which model, which tools, how big the opening prompt is), then
   `turn_start`, and adds the user's words (and any pictures) to the conversation;
2. takes in what was sent to the model since the last step (the `Mail` trait), then makes room if the conversation has grown past the limits: first it trims old tool output, oldest first, in one
   sweep down to well under the trimming level, so the server's cache breaks once and the next sweep waits until the
   conversation has grown again; then, if that isn't enough, it compacts, asking the model for a summary at the end of
   the conversation the server has already read (with the same turn start as the last request, so the server reads
   only the request for the summary), and replacing the conversation with that summary, the request being worked on and
   what was sent to the model since, word for word and with their pictures. A quarter of the context (between 1,024 and 6,144 tokens) is set aside for
   the summary, since a model that thinks spends its thinking from the same room: a small context is compacted earlier
   for it, and when the conversation leaves less, a copy with its older results and steps cut is sent instead. A model
   that spends it all on thinking is asked once more with twice the room. If there is still no summary, the older part
   of the conversation is left out without one: the requests in it and a list of the calls made stand in for it, and
   the latest steps stay. Compaction stops being tried when a summary can't bring the prompt under the limit, or after
   two close together. As a last resort, when the prompt leaves no room for a reply or compaction can't help, the
   latest results are trimmed too. Every trim and compaction is written to the session log;
3. works out how long a reply to ask for: up to the configured limit, or less when the context window is nearly
   full, so a long reply stops cleanly at a known point instead of running off the end of the context;
4. sends the conversation to the model, passing streamed text and thinking straight on as events, while watching the
   `Cancel` switch. If the server refuses the prompt as bigger than its context (the size is an estimate until the
   server has counted it, and dense text counts for more), room is made and the request is sent again, twice at most;
5. records what the call cost (a `step` event, also written to the session log);
6. if the reply called no tools, asks the hooks whether the model is really finished (a `finish` hook can send it back
   to work, a few times at most), and otherwise ends the turn (`done`, or `length` if the reply hit the limit);
7. otherwise runs each tool call in order. A call whose arguments didn't parse, or that names a tool that doesn't
   exist, gets an error result explaining what went wrong. The same call made a third time in one request, with no
   change to a file in between, gets a note suggesting another approach, and a fifth time isn't run if it could show
   nothing new. Next the `before_tool` hooks can block it. A call to
   a tool that changes things then waits for the approver (in `betty ask`, the permission policy, which may ask the
   person); for a change to a file, the real path is worked out once, judged, and handed to the tool. Each running tool
   is told the turn and the call's id, held to a time limit (unless it waits for the person), and has its output cut in the
   middle if it is too long, or longer than half the room left in the context; the `after_tool` hooks can add a short
   note to it;
8. adds every result (with any pictures) to the conversation and goes back to step 2, up to a set number of model
   calls.

However the turn ends (finished, stopped by the person, a failed model call, or the step limit), the conversation is
left valid: every tool call has exactly one result straight after the reply that made it. A server would refuse the
next request otherwise. That needs the turn to be stopped through its `Cancel` switch: a turn whose future is dropped
stops wherever it was. A conversation carried on from a log that stopped partway through a turn (Betty killed while a
tool ran) is repaired when it is restored: each call without a result gets one saying the session ended first.

`Agent::ask_aside` makes one model call to the side of the conversation: the conversation as it stands, a question
marked as Betty's own, and the same tools (so the server's cached prefix matches), returning the answer's text. It
changes neither the conversation nor the log, apart from a `step` event with `n` 0 for its cost. A front end can use
it to ask, for example, whether a goal has been met.

## The interfaces

- **`Model`**: `complete(request, on_delta) -> Reply`, and the effort levels it offers, which can change between calls. The request holds the system prompt, the conversation, the
  tools, where the current turn began (thinking from earlier turns isn't sent back) and the reply limit. The clients
  in `betty-models` implement it for OpenAI chat completions, Anthropic Messages and OpenAI Responses, and the
  scripted model in `betty_core::script` implements it for tests.
- **`Tool`**: a spec (name, description, argument schema), whether it changes things, what kind of thing it does
  (reads, edits files, runs commands, reaches the network, talks to the person, other), the subject a permission rule
  matches (a command, a path), the file a change would land in, and `call(args, ctx)`. The real tools are in `betty-tools` and `betty-mcp`.
- **`Approver`**: says yes or no, with a reason, to a call that changes things. `betty_tools::permissions::Policy`
  is one, built from the mode and the rules, which passes what they don't settle to a `Prompter` (the person).
- **`Questioner`**: answers the model's questions (the terminal, or an app over JSON lines).
- **`Mail`**: where the loop looks, between steps, for what was sent to the model while it works. In `betty ask --jsonl`
  that is the `message` lines an app writes.
- **`Hooks`**: before and after tool calls, on finishing, and after compaction. `betty_tools::hooks::CommandHooks`
  runs the person's commands at those points.
- **`Sink`**: hears every event. The terminal prints them; `--jsonl` writes them as JSON lines; tests collect them.

## Lessons built in from the start

These come from measurements with an earlier prototype and with Claude Code (see `SPEC.md`, "Lessons kept"):

- **Tool calls go back byte for byte.** `ToolCall::raw` keeps the arguments exactly as the model wrote them, and
  `serde_json`'s `preserve_order` keeps the parsed keys in the model's order. Re-serialised calls break the server's
  prefix cache. See `decisions/0002-tool-calls-byte-for-byte.md`.
- **Replies are sized to the room left, and a cut-off call is explained as one.** A call cut off at the reply limit is
  answered with "you ran out of room", which a model can act on, not "invalid JSON", which sent one in circles.
- **No names in the prompt.** The model's name is shown to people (in the `ready` event and the log) but never put in
  the system prompt.
- **The prompt lives in files.** `prompts/` and the project's `AGENTS.md` (or `CLAUDE.md`), so it can be changed and
  measured without a rebuild.
- **Every call is measured.** Tokens read, cached and written, time to first token and speeds go into a `step` event
  and the session log.

## What is deliberately not here yet

Shannon v2 is milestone 5. Subagents on other machines, finding machines on the network and `betty bench` are
milestone 6. ACP for editors isn't started. The record of file contents that lets a rewind put files back is kept in
memory, so it doesn't outlast the process.
