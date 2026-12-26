# Betty's events

Betty reports everything that happens in a session as an event. With `betty ask --jsonl`, each event is written to
standard output as one JSON object on its own line, which is how an app such as Shannon v2 follows a session. Every
object has a `type` field naming the event; the other fields depend on the type.

The app talks back the same way: one JSON object per line on Betty's standard input, for requests, approvals,
answers to questions, plan go-aheads and stops. That half is described after the events, under "What an app sends".

This is version 1 of the event shapes (the `protocol` field of the `ready` event). Milestone 3 added events and the
input side without removing or changing anything, so the version stays 1. ACP, for editors, comes in a later
milestone.

## The events

**`ready`** comes once, before the first turn. Only `server` events may come earlier, while the model's server starts.

```json
{"type":"ready","protocol":1,"session":"20261220-035650","model":"script","cwd":"/home/you/project",
 "tools":["read_file","edit_file","run"],"opening_tokens":533}
```

`model` is a name for people; it is never shown to the model. `opening_tokens` is a rough count (about four
characters a token) of what the model reads before anything is said: the system prompt and the tool descriptions.
When the profile gives them, `context` is the server's context window in tokens (so an app can show how full it is),
`efforts` lists the model's effort levels in the order to show them, and `effort` is the one in use. `takes_messages`
is true when the session takes a `message` while the model works (see below); a Betty from before there were such
messages leaves it out, and an app should then keep what it has to say until the turn ends.

A session that works in a worktree of its own (`betty ask --worktree`, see `git.md`) says so in `worktree`: its `name`,
its `branch`, the person's folder it was made from (`of`), and the branch that folder was on (`from`, when it was on
one). `cwd` is then a folder in the worktree. `git.md` lists the commands that tell an app what changed there and bring
it in.

**`turn_start`**: a turn began. `turn` counts from 1; `text` is what the user asked.

**`text`** and **`thinking`**: pieces of the model's reply as they stream, in `delta`. Thinking appears only when the
server shows it.

**`tool_progress`**: a tool call's arguments are still arriving (a big file being written), with `name`, `chars` so
far and, once known, `path`.

**`tool_call`**: the model called a tool, with `id`, `name` and `args` (the parsed arguments, or a string holding the
raw text when they didn't parse).

**`approval_needed`**: a tool that changes things is going to the permission policy (`id`, `name`, `args`). This comes
for every such call, including the ones the rules then allow by themselves. When a person really has to be asked,
an `approval_request` follows.

**`approval_request`**: a person is being asked to approve a call, because the permission mode and rules didn't settle
it. The app shows a card and answers with an `approval` message (below).

```json
{"type":"approval_request","id":"call_2_0","name":"edit","summary":"edit src/main.rs",
 "detail":"- let x = 1;\n+ let x = 2;","why":"it changes a file",
 "session":"allow changes to files in the project for the rest of this session (the accept-edits mode)"}
```

`summary` says what will happen, in a line. `detail`, when there is one, is something to look at first: the lines an
edit removes (`-`) and adds (`+`), or the start of a file being written. `why` says why Betty is asking rather than
going ahead. `session` says what answering "allow for the session" would allow.

**`message_read`**: the model has been given a `message` the app sent: its `id`, when it had one, the `text`, and
`while_working`, which is true when it came in between two steps of the turn that is running. When it is false, the
message is (part of) what starts the next turn, and `turn_start` follows.

**`approval_given`**: the answer: `id`, `allowed`, and `reason` when one was given. When the person stops the turn
while the approval waits, it comes with `allowed` false and `reason` `stopped`, so every `approval_needed` is closed.

**`tool_result`**: a call finished: `id`, `name`, `ok`, the `output` the model is shown, the `ms` the tool itself
ran, `wait_ms` (the time around it spent on hooks and waiting for an approval, when there was any), and `images` (how
many pictures came back with it, when there were any). A call that was refused or couldn't run also ends with a
`tool_result`, with `ok` false and the explanation in `output`. When the model makes the same call (same tool, same
arguments, word for word) a third time in one request with no change to a file in between, its `output` ends with a
note suggesting another approach; from the fifth time on, a call that could show nothing new isn't run, and the
`output` says so (`Limits::repeat_note` and `repeat_skip`). The arguments in these events have the names the tool gives
them, whatever the model called them.

**`question`**: the model asked the person a question (the `ask_user` tool): `id`, `question`, and the `options` on
offer, with `multiple` true when more than one may be picked. The app answers with an `answer` message.

**`plan_ready`**: in plan mode, the model has finished its plan (the `exit_plan_mode` tool) and it waits for a
go-ahead: `id` and `plan` (Markdown). The app answers with a `plan` message.

**`mode_changed`**: the permission mode changed, to `mode`: `default`, `accept_edits`, `plan` or `full_access`.

**`effort_changed`**: the effort level changed, to `level` (empty for none).

**`trimmed`**: old tool output was shortened in one sweep to make room: how many `results`, and roughly how many
characters that saved (`chars_saved`).

**`compacted`**: the conversation was replaced by a summary of it: `before_tokens`, an estimate of `after_tokens`,
and the `summary` itself. When the model wrote no summary, `summary` lists the requests and tool calls of the part that
was left out, and a `notice` says so.

**`rewound`**: the conversation was cut back to just before one of the person's requests: `request` (counting from 1,
among those the conversation still held), how many went, counted from the end (`requests_removed`), and
`messages_removed`. An app that shows requests from before a compaction has to go by `requests_removed`.

**`files_put_back`** follows it, unless the files were to be left alone: `files`, each with its `path` and `how` (`put_back`
to what it held, `removed` because it was new, or `brought_back` because it had been deleted), `left`, each file that was
left as it is with its `path` and `why`, and `cannot`, sentences about what can't be undone. See `rewind.md`.

**`rewind_plan`** answers `/rewind N --look` with the same three lists for what would happen, `request` and
`requests_removed`, and the request's `text`. When it can't be done, `error` says why.

**`redone`** answers `/redo`: the last rewind was taken back. `requests` says how many requests are in the conversation
again, and `files` and `left` are as above.

**`notice`**: something the person should know that isn't an error, in `message`: the sandbox's state when the
session starts, an MCP server that couldn't be reached, a hook that failed, parts of a project's settings that were
left out, two tools with the same name (only the first is offered), a carried-on session whose unfinished tool calls
were marked as such, a summary that was cut short, a compaction that was stopped or that can't make enough room, or
the answer to a command such as `/sandbox`.

**`server`**: news of the model's server, when Betty looks after it (the profile's `[server]` table, or
`--start-server`; see `docs/models.md`). A request waits for a server that is starting or has gone away, rather than
failing, and these events say how that goes, so an app can show it.

```json
{"type":"server","state":"starting","message":"The model server stopped (its process has gone); restarting it."}
{"type":"server","state":"waiting","message":"Still waiting for the model server (15 seconds so far, up to 5 minutes)."}
{"type":"server","state":"ready","message":"The model server is ready (after 41 seconds)."}
```

When the server went away partway through a reply, the reply begins again from its first word once the server is ready:
drop the `text` and `thinking` that came since the last `step`.

`state` is `starting` (Betty is starting it, or starting it again), `waiting` (it is loading, or went away and may come
back; repeated every 15 seconds or so while the wait goes on), `ready` (it answers again) or `failed` (it couldn't be
started when the session began; `message` says why, with the end of its log). After `failed` the session goes on, and
each request tries again. When a request gives up waiting, that is an `error` with `unreachable`, below.

**`step`**: one model call finished.

```json
{"type":"step","n":2,"usage":{"prompt_tokens":1240,"cached_tokens":1180,"completion_tokens":41,
 "first_token_s":0.1,"total_s":1.6},"stop":"tool_use","calls_from_text":false,"max_tokens":65536}
```

`n` counts the turn's model calls from 1. It is 0 for a model call outside the turn's own steps: writing the summary
when the conversation is compacted, or a question asked to the side (`Agent::ask_aside`). `usage` also carries
`read_tps` and `write_tps` when the server reports its speeds. `stop` is `end`, `tool_use`,
`length` or `other`. `calls_from_text` is true when the tool calls were written inside the text and pulled out by the
client. `max_tokens` is the reply limit that was asked for.

**`turn_end`**: the turn is over: `turn`, the number of model calls (`steps`) and the `reason`: `done`, `length` (the
last reply hit the limit), `max_steps`, `cancelled` or `error`.

**`error`**: something the person should hear about, in `message`. A failed model call sends an `error` and then a
`turn_end` with reason `error`. `unreachable` is true when the model's server couldn't be reached or wasn't ready, so
nothing gets done until it runs again; the same request can be made then.

## What an app sends

With `--jsonl`, Betty reads standard input one line at a time for the whole session. Each line is one JSON object
with a `type`. A line that isn't a JSON object is taken as a request in plain words. When standard input ends, Betty
finishes the turn that is running and ends the session. When nobody reads her standard output any more, because the
app has ended or the connection it came over was lost, she stops that turn and ends the session within a few seconds:
nobody would see what she does. The conversation is in the session's log and can be carried on.

**`request`**: something for the model to do.

```json
{"type":"request","text":"Why does the build fail?","files":["screenshot.png"]}
```

`text` is the request. Pictures can come with it as `files` (paths, relative to the working folder) or as `images`, a
list of `{"media_type": "image/png", "data": "<base64>"}` objects. Requests sent while a turn is running wait their
turn.

**`command`**: one of the commands a person types between requests, such as
`{"type":"command","text":"/compact keep the port numbers"}` or `{"type":"command","text":"/mode plan"}`. The slash
may be left off. `README.md` lists the commands. What a command says back arrives as a `notice`.

**`approval`**: the answer to an `approval_request`.

```json
{"type":"approval","id":"call_2_0","answer":"once"}
{"type":"approval","id":"call_3_0","answer":"no","reason":"use the test database instead"}
```

`answer` is `once` (allow this call), `session` (allow it and calls like it for the rest of the session) or `no`. A
`reason` given with a no is passed on to the model, so it can change course.

**`answer`**: the answer to a `question`: `{"type":"answer","id":"call_4_0","text":"Postgres"}`. `text` can be the
person's own words, or a list of the options they picked. Leaving `text` out means the person didn't answer, and the
model is told so.

**`plan`**: the answer to a `plan_ready`: `{"type":"plan","id":"plan_1","answer":"accept_edits"}`. `answer` is `go`
(leave plan mode and ask before changes, as in the default mode), `accept_edits` (leave plan mode and let changes to
files in the project go ahead), or `keep_planning`, with `feedback` saying what to change.

**`message`**: something to tell the model as soon as it can hear it, without stopping what it is doing.

```json
{"type":"message","id":"8","text":"Stop checking and hand over what you have.","files":["sketch.png"]}
```

While a turn runs, the model reads the message with its next step, once the reply it is writing and the tools it called
have finished. Nothing is cut short, and the server doesn't read anything again. When no turn is running, or the one
that was running ends first, the message starts a turn, as a `request` would; several that wait start one turn
together. After a turn that ended with an error they wait for the next thing the app sends, and go to the model with it.
Pictures can come along, as with a request. `id` is the app's own name for the message and may be left out: each message
is answered with a `message_read` once the model has been given it. Send one only when `ready` had `takes_messages`.

**`cancel`**: stop the turn that is running, at once: `{"type":"cancel"}`. Every tool call the model made still gets
a result, so the conversation stays valid and the next request works.

Answers are matched to what they answer by `id`. An answer for something that isn't being asked about is reported
with an `error` event and dropped.

## Stability

Fields may be added to an event without changing the version, so readers should ignore fields they don't know. A
change that removes or renames a field, or changes what one means, raises the version.
