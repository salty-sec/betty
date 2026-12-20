# The session log

When asked (`betty ask ... --log-dir DIR` or `betty script ... --log-dir DIR`), Betty writes a log of the session as it goes: one JSON object per
line, in a file named after the session, such as `20261220-035650.jsonl`. The log is how a session can be read back,
carried on later and measured afterwards, and because it is written line by line, a crash loses at most the line
being written.

Each line is one record with a `t` field (seconds since the log was opened) and one of these:

- **`session`**, written first, and again each time the log is opened to carry a session on: the log `format`
  (currently 1), the session `id`, the working folder (`cwd`), the `model` name and when it `started`, as `YYYYMMDD-HHMMSS` in UTC.
- **`message`**: one entry of the conversation, exactly as Betty keeps it (a user message, a model reply with its tool
  calls, or a tool result). Read in order, the messages are the whole conversation. A model reply can carry a
  `server_state` field: whatever the server asked to have sent back with that reply (Anthropic's signed thinking, or
  the Responses API's encrypted reasoning), kept exactly as it came. Betty never reads it; see
  `decisions/0004-what-the-server-asks-back.md`.
- **`event`**: a `step` event (one model call's costs) or a `turn_end` event. Streaming events aren't logged, because
  the messages already hold the text.

An example, shortened:

```json
{"t":0,"session":{"format":1,"id":"20261220-035650","cwd":"/home/you/project","model":"script","started":"20261220-035650"}}
{"t":0.001,"message":{"role":"user","content":[{"type":"text","text":"Fix the typo in hello.py."}]}}
{"t":0.002,"event":{"type":"step","n":1,"usage":{"prompt_tokens":1180,"cached_tokens":0,"completion_tokens":22,"first_token_s":0.4,"total_s":1.1},"stop":"tool_use","calls_from_text":false,"max_tokens":65536}}
{"t":0.002,"message":{"role":"assistant","thinking":"I should look first.","calls":[{"id":"script_0","name":"read_file","args":{"path":"hello.py"},"raw":"{\"path\": \"hello.py\"}"}]}}
{"t":0.003,"message":{"role":"tool","call_id":"script_0","name":"read_file","output":"print(\"Helo, world\")\n"}}
{"t":0.005,"event":{"type":"turn_end","turn":1,"steps":4,"reason":"done"}}
```

`betty_core::session::load` reads a log back into its messages and events, skipping (and counting) any line it can't
read, such as one cut short by a crash. Commands to resume and rewind sessions arrive in milestone 3.
