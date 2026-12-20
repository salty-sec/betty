# Betty's events

Betty reports everything that happens in a turn as an event. With `--jsonl`, each event is written to standard output
as one JSON object on its own line, which is how an app such as Shannon v2 follows a session. Every object has a
`type` field naming the event; the other fields depend on the type.

This is version 1 of the event shapes (the `protocol` field of the `ready` event). Milestone 1 covers the output side
only: Betty reporting what it does. The input side (an app sending requests, approvals and answers to Betty over
standard input) and ACP for editors come in later milestones and will be described here.

## The events

**`ready`** comes once, before the first turn.

```json
{"type":"ready","protocol":1,"session":"20261220-035650","model":"script","cwd":"/home/you/project",
 "tools":["read_file","edit_file","run"],"opening_tokens":533}
```

`model` is a name for people; it is never shown to the model. `opening_tokens` is a rough count (about four
characters a token) of what the model reads before anything is said: the system prompt and the tool descriptions.

**`turn_start`**: a turn began. `turn` counts from 1; `text` is what the user asked.

**`text`** and **`thinking`**: pieces of the model's reply as they stream, in `delta`. Thinking appears only when the
server shows it.

**`tool_progress`**: a tool call's arguments are still arriving (a big file being written), with `name`, `chars` so
far and, once known, `path`.

**`tool_call`**: the model called a tool, with `id`, `name` and `args` (the parsed arguments, or a string holding the
raw text when they didn't parse).

**`approval_needed`**: a tool that changes things is waiting for a yes or no (`id`, `name`, `args`).

**`approval_given`**: the answer: `id`, `allowed`, and `reason` when one was given.

**`tool_result`**: a call finished: `id`, `name`, `ok`, the `output` the model is shown, and `ms` it took. A call that
was refused or couldn't run also ends with a `tool_result`, with `ok` false and the explanation in `output`.

**`step`**: one model call finished.

```json
{"type":"step","n":2,"usage":{"prompt_tokens":1240,"cached_tokens":1180,"completion_tokens":41,
 "first_token_s":0.1,"total_s":1.6},"stop":"tool_use","calls_from_text":false,"max_tokens":65536}
```

`usage` also carries `read_tps` and `write_tps` when the server reports its speeds. `stop` is `end`, `tool_use`,
`length` or `other`. `calls_from_text` is true when the tool calls were written inside the text and pulled out by the
client. `max_tokens` is the reply limit that was asked for.

**`turn_end`**: the turn is over: `turn`, the number of model calls (`steps`) and the `reason`: `done`, `length` (the
last reply hit the limit), `max_steps`, `cancelled` or `error`.

**`error`**: something the person should hear about, in `message`. A failed model call sends an `error` and then a
`turn_end` with reason `error`.

## Stability

Fields may be added to an event without changing the version, so readers should ignore fields they don't know. A
change that removes or renames a field, or changes what one means, raises the version.
