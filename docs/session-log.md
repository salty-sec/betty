# The session log

`betty ask` keeps a log of every session, in `~/.local/share/betty/sessions/` (or `$XDG_DATA_HOME/betty/sessions/`),
unless it is told otherwise: `--log-dir DIR` puts the logs somewhere else and `--no-log` keeps none. `betty script`
writes one only when given `--log-dir DIR`. Betty writes the log as the session goes: one JSON object per line, in a
file named after the session, such as `20261220-035650.jsonl`. The name is the time the session started, in UTC. When
several sessions start in the same second, the first to claim the name gets it and the others become
`20261220-035650-2`, `20261220-035650-3` and so on, so every session has a file of its own
(`decisions/0021-every-session-has-a-log-of-its-own.md`). The log is how a session can be read back,
carried on later and measured afterwards. Each record is written in one go, so a crash loses at most the line
being written, and a log carried on after such a torn line starts its new records on a fresh line rather than running
on from the torn one.

Each line is one record with a `t` field (seconds since the log was opened) and one of these:

- **`session`**, written first, and again each time the log is opened to carry a session on: the log `format`
  (currently 2), the session `id`, the working folder (`cwd`), the `model` name and when it `started`, as `YYYYMMDD-HHMMSS` in UTC.
  A session in a worktree of its own also has `worktree`, as in the `ready` event (`protocol.md`); carrying it on opens
  that worktree again.
- **`message`**: one entry of the conversation, exactly as Betty keeps it (a user message, a model reply with its tool
  calls, or a tool result). Read in order, the messages are the whole conversation. A model reply can carry a
  `server_state` field: whatever the server asked to have sent back with that reply (Anthropic's signed thinking, or
  the Responses API's encrypted reasoning), kept exactly as it came. Betty never reads it; see
  `decisions/0004-what-the-server-asks-back.md`.
- **`event`**: a `step` event (one model call's costs) or a `turn_end` event. Streaming events aren't logged, because
  the messages already hold the text. A `step` with `n` 0 is a model call outside the turn's own steps: writing the
  summary when the conversation is compacted, or a question asked to the side (`Agent::ask_aside`), which adds nothing
  else to the log.
- **`rewind`** (format 2): the conversation was cut back to its first `keep` messages, when the person went back to an
  earlier request (`/rewind`, `/undo`).
- **`reset`** (format 2): the conversation was replaced by exactly the `messages` given, with `why` it happened:
  `compacted` (replaced by a summary), `redone` (a rewind was taken back, so what it cut off is there again), `trimmed` (old tool output shortened to make room, so a carried-on session sees
  the same shortened output) or `repaired` (see below).

A user message can carry an `origin` field when it isn't one of the person's requests: `hook` for a message a hook sent
the model back to work with, `while_working` for something an app sent while the model was at work, `summary` for the
summary that replaced a compacted conversation. Betty keeps the difference so that a rewind goes back to the person's
own requests. Servers see these as ordinary user messages, except that what came while the model worked is sent at the
end of the tool result it follows (`decisions/0020-messages-while-the-model-works.md`).

An example, shortened:

```json
{"t":0,"session":{"format":2,"id":"20261220-035650","cwd":"/home/you/project","model":"script","started":"20261220-035650"}}
{"t":0.001,"message":{"role":"user","content":[{"type":"text","text":"Fix the typo in hello.py."}]}}
{"t":0.002,"event":{"type":"step","n":1,"usage":{"prompt_tokens":1180,"cached_tokens":0,"completion_tokens":22,"first_token_s":0.4,"total_s":1.1},"stop":"tool_use","calls_from_text":false,"max_tokens":65536}}
{"t":0.002,"message":{"role":"assistant","thinking":"I should look first.","calls":[{"id":"script_0","name":"read_file","args":{"path":"hello.py"},"raw":"{\"path\": \"hello.py\"}"}]}}
{"t":0.003,"message":{"role":"tool","call_id":"script_0","name":"read_file","output":"print(\"Helo, world\")\n"}}
{"t":0.005,"event":{"type":"turn_end","turn":1,"steps":4,"reason":"done"}}
```

`betty_core::session::load` reads a log back into its messages and events, applying `rewind` and `reset` records as
it goes, and skipping (and counting) any line it can't read, such as one cut short by a crash.
`betty ask --resume last` carries on the newest session started in the current folder (`--resume ID` or
`--resume path/to/log.jsonl` picks another), adding to the same log.

A session that stopped while a tool call ran (Betty closed or killed partway through a turn) leaves a call with no
result, which every model server refuses. When such a conversation is carried on (`Agent::restore`), each call
without a result is given one that says `[the session ended before this finished]`, a result that answers no call is
left out, a `notice` says how many calls were affected, and a `reset` with `why` `repaired` is written to the log, so
the log and the conversation stay the same length and a later rewind cuts in the right place.

What each request changed in the files, which lets `/rewind` put them back, is written beside the log, in
`SESSION.changes`, and the copies of the files are in `~/.local/share/betty/rewind` (`rewind.md`).
