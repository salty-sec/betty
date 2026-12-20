# How Betty's code fits together

This page describes the code as it stands, for someone about to change it. `SPEC.md` describes where it is going.

## The packages

Betty is a Cargo workspace. Today it has three packages, and each later milestone adds more beside them (tools, front
ends), so that the core never grows a dependency on any of them.

**`betty-core`** holds the agent loop and everything the loop needs to know about: the conversation, model replies,
tools, approvals, events, the session log and the prompt. It talks to no network and starts no process. Everything
that does (the model client, the tools, the person approving changes, whoever is listening for events) is handed in
from outside through a small trait. That is what lets the same loop run in the tests, in the terminal, and later
behind Shannon v2, and it is why the whole loop can be tested without a GPU.

**`betty-models`** holds the model clients, which implement the core's `Model` trait over HTTP: one module per API
(`chat` for OpenAI chat completions, `messages` for Anthropic Messages, `responses` for OpenAI Responses), and the
parts they share. `docs/models.md` describes them from the user's side; the next section describes how they work.

**`betty`** is the command. It talks to a model server through a profile (`betty ask`), runs the conformance checks
(`betty check`), lists profiles (`betty profiles`), runs the loop against a scripted model (`betty script`) and prints
the system prompt (`betty prompt`).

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

## What a turn does

`Agent::turn` is the loop. Given the user's words and a `Cancel` switch, it:

1. sends a `ready` event the first time (which model, which tools, how big the opening prompt is), then
   `turn_start`, and adds the user's words to the conversation;
2. works out how long a reply to ask for: up to the configured limit, or less when the context window is nearly
   full, so a long reply stops cleanly at a known point instead of running off the end of the context;
3. sends the conversation to the model, passing streamed text and thinking straight on as events, while watching the
   `Cancel` switch;
4. records what the call cost (a `step` event, also written to the session log);
5. if the reply called no tools, ends the turn (`done`, or `length` if the reply hit the limit);
6. otherwise runs each tool call in order. A call whose arguments didn't parse, or that names a tool that doesn't
   exist, gets an error result explaining what went wrong. A call to a tool that changes things waits for the
   approver. Each running tool is held to a time limit, and its output is cut in the middle if it is too long;
7. adds every result to the conversation and goes back to step 2, up to a set number of model calls.

However the turn ends (finished, stopped by the person, a failed model call, or the step limit), the conversation is
left valid: every tool call has exactly one result straight after the reply that made it. A server would refuse the
next request otherwise.

## The interfaces

- **`Model`**: `complete(request, on_delta) -> Reply`. The request holds the system prompt, the conversation, the
  tools, where the current turn began (thinking from earlier turns isn't sent back) and the reply limit. The clients
  in `betty-models` implement it for OpenAI chat completions, Anthropic Messages and OpenAI Responses, and the
  scripted model in `betty_core::script` implements it for tests.
- **`Tool`**: a spec (name, description, argument schema), whether it changes things, and `call(args, ctx)`.
  Milestone 3 brings the real tools.
- **`Approver`**: says yes or no, with a reason, to a call that changes things. Milestone 3 adds permission modes and
  saved rules on top.
- **`Sink`**: hears every event. The terminal prints them; `--jsonl` writes them as JSON lines; tests collect them.

## Lessons built in from the start

These come from the lab's measurements with Nyquist and Claude Code (see `SPEC.md`, "Lessons kept"):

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

Real tools, permission modes, compaction and trimming, resume and rewind commands, pictures, changing effort during a
session, holding requests while a server restarts, the JSON-lines input side of the protocol (taking requests and
approvals from an app), ACP, the sandbox, memory, subagents and the bench all belong to later milestones. The types were shaped with them in mind (for example, a user message is a list of
parts so pictures can join it), but none of them is started.
