# Scripts for the scripted model

A script stands in for a model and its tools. It lists, in advance, what the model replies to each call and what each
tool hands back. `betty script FILE` runs Betty's real agent loop against it (approvals, events, limits and the
session log all behave as they will with a real model), which makes scripts useful for trying Betty without a model
server, for demonstrating a feature, and for tests.

Nothing a script does touches your machine. Its tools are scripted too: they only hand back the text written for them.

## The format

A script is a JSON object with three fields.

- **`prompt`** (optional): what the user asks. You can also give it on the command line, after the file name, which
  takes precedence.
- **`tools`** (optional): the tools offered to the model.
- **`replies`**: the model's replies, one per model call, in order. If the loop asks for more replies than the script
  has, the call fails with "the script has no more replies".

Each **tool** has:

- `name`, and optionally `description` and `parameters` (a JSON schema), which are what the model would see;
- `changes_things` (default false): when true, the call waits for approval, as a real tool that edits files or runs
  commands would;
- `outputs`: what each call hands back, in order. An output is either a string, or an object with `text`, `error`
  (true marks the result as failed) and `delay_ms` (wait before answering, to stand in for a slow tool). Past the end
  of the list the last output is repeated; with no outputs, the tool replies with what it was called with.

Each **reply** has any of:

- `text`: what the model says, streamed in small pieces as a server would;
- `thinking`: the model's thinking, when the server would show it;
- `calls`: tool calls, each with a `name` and either `args` (a JSON object) or `raw` (the exact text the model wrote,
  which may be broken JSON, to see how Betty handles that), and optionally an `id`;
- `stop`: why the reply ended: `end`, `tool_use`, `length` or `other`. Left out, it is `tool_use` when there are calls
  and `end` when there aren't. Use `length` to act out a reply cut off at the reply limit;
- `usage`: the costs to report (`prompt_tokens`, `cached_tokens`, `completion_tokens`, `read_tps`, `write_tps`,
  `first_token_s`, `total_s`);
- `error`: fail this model call with this message, as a server error would;
- `delay_ms`: wait before replying, to stand in for a slow server (handy for trying Ctrl-C).

Unknown fields are refused, so a typo is caught rather than quietly ignored.

## An example

```json
{
  "prompt": "What's in notes.txt?",
  "tools": [
    { "name": "read_file", "description": "Read a text file.", "outputs": ["Buy milk.\n"] }
  ],
  "replies": [
    { "calls": [{ "name": "read_file", "raw": "{\"path\": \"notes.txt\"}" }] },
    { "text": "It says: buy milk." }
  ]
}
```

More complete examples are in `examples/scripts/`.
