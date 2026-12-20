# Models and engines: profiles, and checking an engine works

Betty talks to model servers over open APIs, so any engine that speaks one of them should work with any model it
can run. This page explains how Betty is told about a model (a *profile*), how to write one for your own server, and
how to check that a server really behaves the way Betty needs (the *conformance checks*). The results of those checks
for each engine we have tried are kept in `compatibility.md`.

## The three APIs

Model servers speak one or more of three APIs. Betty has a client for each.

- **OpenAI chat completions** (`POST /v1/chat/completions`). Almost every engine serves this one: llama.cpp's server,
  vLLM, Ollama, Strata, Basalt, LM Studio, and most cloud providers. If you are unsure which to use, use this.
- **Anthropic Messages** (`POST /v1/messages`). Anthropic's cloud API, and also served by some local engines,
  including Strata and llama.cpp's server.
- **OpenAI Responses** (`POST /v1/responses`). OpenAI's newer API, served by OpenAI's cloud and by some local engines
  (llama.cpp's server, vLLM, Ollama, Strata).

Whichever API is used, Betty does the same things with the reply: it streams the model's words and thinking to you as
they arrive, picks out tool calls, reads the token counts and the server's speeds, and notices when a reply was cut
off by the reply limit. The rest of Betty doesn't know or care which API is underneath.

## Profiles

A profile is a small TOML file describing one model on one server. It says which API to speak, where the server is,
which model to ask for, and how big the model's context window is, plus a few settings for servers with quirks.
Because all of this lives in a file, a new model or a new engine needs a new profile, not a new build of Betty.

Betty comes with profiles for the common engines, in the `profiles/` folder of the repository (they are also built
into the `betty` program, so they work from anywhere):

| Profile | Engine | API | Address |
| --- | --- | --- | --- |
| `llama-cpp` | llama.cpp's server | chat completions | `http://127.0.0.1:8080/v1` |
| `llama-cpp-messages` | llama.cpp's server | Anthropic Messages | `http://127.0.0.1:8080/v1` |
| `strata` | Strata | chat completions | `http://127.0.0.1:8080/v1` |
| `basalt` | Basalt | chat completions | `http://127.0.0.1:8080/v1` |
| `vllm` | vLLM | chat completions | `http://127.0.0.1:8000/v1` |
| `ollama` | Ollama | chat completions | `http://127.0.0.1:11434/v1` |
| `anthropic` | Anthropic's cloud API | Anthropic Messages | `https://api.anthropic.com/v1` |
| `openai` | OpenAI's cloud API | Responses | `https://api.openai.com/v1` |

`betty profiles` lists every profile Betty can find and where it found it.

### Where Betty looks for a profile

When you pass `--profile NAME` (or `-p NAME`), Betty looks for it in this order and uses the first it finds:

1. `NAME` as a path to a file, when it is written as one: with a `/` in it or ending in `.toml`, such as
   `--profile ~/models/qwen.toml` or `--profile ./profiles/rig.toml`;
2. `NAME.toml` in your own profiles folder, `~/.config/betty/profiles/` (or `$XDG_CONFIG_HOME/betty/profiles/` if you
   set that variable);
3. the profiles built into Betty;
4. `NAME.toml` in a `profiles` folder in the current folder, but only when the project is one you've said you trust
   (it is listed under `trusted_projects` in your own `settings.toml`; see `settings.md`).

So to change a built-in profile, copy it into `~/.config/betty/profiles/` and edit your copy; yours wins.

A project's own `profiles/` folder comes last, and only with trust, because a profile decides where your requests
go and which environment variable's key is sent with them. Without that rule, a repository you cloned could ship a
`profiles/llama-cpp.toml` (the default) or a file named like your cloud profile, pointing at someone else's server
and naming a key such as `GITHUB_TOKEN`, and your code and key would go there the moment you ran Betty in it (see
`decisions/0009-project-settings-need-trust-to-loosen.md`). An untrusted project's profile can still be used by giving
its path. Whenever a profile comes from a file, Betty says which file on standard error, and `betty profiles` shows
where each one lives.

### Writing a profile

Most profiles need only a few lines. This one is for Qwen 3 on a vLLM server on another machine in the house:

```toml
name = "Qwen 3 on the rig"
api = "chat"
base_url = "http://192.168.1.50:8000/v1"
model = "Qwen/Qwen3-8B"
context = 32768
```

Save it as `~/.config/betty/profiles/rig.toml` and use it with `betty ask -p rig "hello"`.

Every field, what it does, and its default:

**`name`** (default: the file's name). What Betty calls this model in its output and session logs. It is shown to
people only and never put in the prompt: models told a name tend to start claiming to be it.

**`api`** (required). `"chat"`, `"messages"` or `"responses"`, for the three APIs above.

**`base_url`** (required). The server's address, up to and including the API version, usually ending in `/v1`. Betty
adds `/chat/completions`, `/messages` or `/responses` itself. Requests to this machine (`localhost`, `127.0.0.1`,
`::1`) never go through an HTTP proxy, even if one is set in your environment, because a proxy can't reach your own
machine's servers.

**`model`** (default: empty). The model to ask for. Servers that run one model at a time, such as llama.cpp's server
and Strata, ignore it. Servers that run several (Ollama, vLLM, cloud APIs) need the exact name they know it by. The
Anthropic Messages API always sends it, because that API requires one.

**`api_key_env`** (default: none). The name of an environment variable that holds an API key, for servers that want
one, such as `api_key_env = "ANTHROPIC_API_KEY"`. Keys never go in profiles themselves, so a profile can be shared
or committed without leaking one. If the variable isn't set, Betty says so and stops before sending anything.

**`context`** (default: 0, meaning unknown). The model's context window in tokens, as the server was started with it
(for llama.cpp's server, its `--ctx-size`). With it, Betty sizes every reply limit to the room left in the context,
so a long reply stops cleanly at a known point instead of running off the end. Set it whenever you know it.

**`max_reply`** (default: 32768). The longest reply Betty ever asks for, in tokens.

**`vision`** (default: false). Whether the model can read pictures. With it, pictures (attached to a request with
`@path`, read from a file by the `read` tool, or returned by an MCP tool) go to the server in the API's own form: as
`image_url` parts in chat completions, `image` blocks in Anthropic Messages and `input_image` parts in Responses. Chat
completions and Responses can't carry a picture inside a tool result, so the pictures from a run of tool results go
in one user message straight after them, saying which call each came from. Without `vision`, Betty never sends a
picture: each is replaced by a short note saying it was left out, because one picture makes every later request fail
on a server without vision.

**`stream`** (default: true). Stream replies as they are written. Turn it off only for a server that streams badly.

**`tool_calls`** (default: `"auto"`). What to do about tool calls a model writes into its text. With `"auto"`, Betty
uses the server's structured tool calls, and when a reply has none it looks for calls written into the text in the
common shapes (`<tool_call>` blocks, Qwen 3 Coder's `<function=...>` form, Mistral's `[TOOL_CALLS]`, Llama's
`<|python_tag|>`). That makes models work on servers that weren't started with their tool parser. So that ordinary
text never turns into a real call, a call's marker counts only at the start of a line and outside a ```` ``` ```` code
block, and only calls naming one of the offered tools are taken; anything else stays in the reply as text, and the
words a model writes before, between and after its calls are kept. With `"native"`, Betty uses only structured
calls and leaves the text exactly as the model wrote it; the cloud profiles use this.

**`tool_choice`** (default: true). Whether the server honours a request to make the model call a tool. Ollama, for
one, ignores it; its profile turns this off so Betty doesn't rely on it.

**`parallel_tool_calls`** (default: true). Allow several tool calls in one reply. Betty sends the setting either
way (`parallel_tool_calls: false` when it is off), because servers allow several calls unless told not to.

**`send_thinking`** (default: false). Send the model's thinking from the current turn back to the server with each
request, as `reasoning_content` in chat completions. Models that think between tool calls do better when they can see
their earlier thinking, and local servers' chat templates use it, so the local profiles turn this on. Some cloud APIs
reject the field, so it is off unless a profile turns it on. Thinking from earlier turns is never sent back: it was
for the model's own use at the time, and sending it again only costs reading time.

**`think_open_in_prompt`** (default: false). For models whose chat template opens a `<think>` block at the end of the
prompt itself, so the reply starts inside it and only the closing `</think>` appears. Betty then treats everything up
to `</think>` as thinking. (Thinking that starts with its own `<think>` tag is recognised without this.)

**`max_tokens_field`** (default: `"max_tokens"`). The request field that carries the reply limit in chat completions.
OpenAI's own API wants `max_completion_tokens` for its newer models.

**`cache_marks`** (default: false). Mark the system prompt, the tools and the newest message for the server's prompt
cache, Anthropic-style (`cache_control`). Anthropic's cloud API only caches what a request marks, so its profile turns
this on. Local servers cache by themselves and don't need it.

**`store`** (default: false) and **`encrypted_reasoning`** (default: false). Responses API only. Betty keeps the
conversation itself, so it asks the server not to store it. With `encrypted_reasoning`, the server hands the model's
reasoning over in encrypted form, which Betty sends back between tool calls in the same turn; OpenAI's cloud profile
turns this on.

**`retries`** (default: 2). How many more times to try when the server can't be reached or says it's busy (HTTP 429,
502, 503 or 504), waiting 1, 2, then 4 seconds (or as long as the server's `Retry-After` asks, up to 30 seconds). A
reply that breaks partway is never tried again, because it may already have done something you saw.

**`connect_timeout_s`** (default: 10) and **`idle_timeout_s`** (default: 600). How long to wait for a connection, and
for the next piece of a reply. Reading a long prompt on a slow machine can take minutes before the first token, hence
the generous idle limit.

**`[headers]`**. Extra HTTP headers to send with every request. `${NAME}` in a value is replaced by the environment
variable `NAME`, so a key that a server wants in a header of its own stays out of the profile. If the variable isn't
set, Betty says so and stops before sending anything.

```toml
[headers]
x-goog-api-key = "${GEMINI_API_KEY}"
```

**`[body]`**. Extra fields merged into every request body, written as TOML. This is where engine-specific settings
go: sampling settings, llama.cpp's `cache_prompt`, vLLM's `chat_template_kwargs`, and so on. For example:

```toml
[body]
temperature = 0.6
top_p = 0.95
chat_template_kwargs = { enable_thinking = true }
```

**`[effort.LEVEL]`** and **`effort_level`**. Effort levels in the engine's own words: each level names the fields it
adds to a request (a thinking budget, `reasoning_effort`, a template switch), and `effort_level` picks one. The
Anthropic profile, for instance, maps `low`, `medium` and `high` to thinking budgets. Anthropic's API wants a
thinking budget of at least 1,024 tokens and less than the reply limit, and Betty shrinks the reply limit to the room
left in the context, so a budget is lowered to fit, and a call with too little room for any thinking (or one that
makes the model call a tool, which the API refuses with thinking on) goes without it. `effort_level` is where a
session starts; `/effort LEVEL` in `betty ask` changes it for the calls that follow, and `/effort none` turns it off.

Betty refuses a profile with a misspelt field name rather than silently ignoring it, so a typo shows up straight away.

## Trying a model

`betty ask` sends a question through Betty's loop and prints the answer, with each model call's token counts and
timings on standard error:

```sh
betty ask -p llama-cpp "What is the capital of Norway?"
```

With no question, it holds a conversation, reading one message per line until you press Ctrl-D:

```sh
betty ask -p llama-cpp
```

You can also skip the profile and give an address, which uses default settings for everything else:

```sh
betty ask --url http://127.0.0.1:8080/v1 "hello"
betty ask --url http://127.0.0.1:11434/v1 --model qwen3:8b "hello"
betty ask --url http://127.0.0.1:8080/v1 --api messages "hello"
```

This works on the current folder with Betty's own tools (see `tools.md`), the permission modes and the sandbox (see
`permissions-and-sandbox.md`). `--no-tools` makes it a plain conversation with the model. `--jsonl` speaks JSON lines,
the way an app does (see `protocol.md`), and sessions are saved so they can be carried on (see `session-log.md`).

## Checking an engine: `betty check`

The conformance checks send a fixed set of requests to a live server through Betty's own client, and say for each one
whether the server did what its API says. They test the server's side (does it stream, report token counts, return
tool calls properly, accept tool results, say when a reply was cut off, reuse its cache), not how clever the model is.

```sh
betty check -p llama-cpp
betty check -p ollama --model qwen3:8b
betty check --url http://127.0.0.1:8080/v1 --api responses
```

The checks, in the order they run:

| Check | What it asks the server to do |
| --- | --- |
| `models` | List its models (`GET /v1/models`). |
| `plain` | Answer without streaming, with token counts. |
| `stream` | Stream an answer in pieces that add up to the finished reply, with token counts at the end. |
| `tool_call` | Return a structured call to one of two tools, with arguments that match the tool's schema. |
| `parallel_calls` | Return two tool calls in one reply. |
| `tool_result` | Accept a conversation holding a tool call and its result (an error, in this case), and answer it. |
| `cut_off` | Stop at a 16-token reply limit and *say* that it stopped because of the limit. |
| `long_prompt` | Read a long prompt (half the profile's context, up to 8,000 tokens) and count it correctly. |
| `cache_reuse` | After the model calls a tool, take the conversation with that call sent back and read it from cache. |
| `stop_midway` | Have a streamed reply stopped partway, then answer the next request normally. |
| `image` | Read a picture: a small red square, which a model that can see should call red. Skipped for a profile without `vision`, since Betty never sends such a model a picture. |

Each check ends one of four ways. **pass**: the server did what the API says. **FAIL**: the server broke the API or
answered with an error; the detail says what happened. **unproven**: the server accepted the request, but the model's
reply didn't show the feature (it answered in words instead of calling a tool, say); try a stronger model before
blaming the server. **skipped**: the check doesn't apply yet.

`--only tool_call,cache_reuse` runs just those checks, `--long-tokens N` sets the long prompt's size, and `--json`
prints the results as JSON for keeping. `betty check` exits with an error if any check failed, so it can run in
scripts and CI.

The `cache_reuse` check is the one that matters most for speed on local hardware. A local server keeps the
conversation it has already read in a cache and only reads what is new, but only while each request starts with
exactly what came before. If anything earlier in the conversation changes, even the spacing inside a tool call the
model wrote, the server reads everything from that point on again. Betty sends each tool call back byte for byte as
the model wrote it (see `decisions/0002-tool-calls-byte-for-byte.md`), and this check proves the server's cache
survives a real tool call.

### The check that runs in CI

`scripts/conformance-llama-cpp.sh` builds llama.cpp's server at a pinned commit, makes a tiny test model, and runs
the checks over all three APIs. CI runs it on every pull request, and you can run it yourself from the top of the
repository. The test model (made by `scripts/test-model/make_test_model.py`) is about 300 MB and knows nothing: it is
built so that it writes the start of a tool call over and over, which the server's tool-call parser turns into real
structured calls. That is enough to test how the server speaks its API, and it runs in seconds on any machine with no
GPU. It says nothing about how good any real model is.

### Adding an engine to the compatibility table

1. Start the engine with a model, with its tool-call support turned on (see the comments in the built-in profiles).
2. Write a profile for it, or use a built-in one with `--model` and `--context` as needed.
3. Run `betty check -p yourprofile`, and once with `--json > results.json` to keep the details.
4. Add a row to `compatibility.md`: the engine and its version, the model, the API, the date, and which checks
   passed, with a note on anything that failed or was unproven.

Run it with a real model where you can, and with more than one model family: the done bar for version one asks for
every target engine to pass with at least one model that isn't Qwen 4.

## What Betty works around

Some servers bend their API in small ways. Where the fix is safe, Betty handles it so the model and the loop never
notice, and the conformance checks still report what the server itself did.

- **A reply cut off by the limit, reported as finished.** Some servers say a reply ended normally when it ran into
  the reply limit (Ollama's Responses API, for one). Betty counts a reply exactly as long as the limit as cut off,
  because the loop needs to know: a cut-off tool call is answered with "you ran out of room, make the call again with
  less in it", which a model can act on.
- **A cut-off tool call answered with an error.** Ollama answers a reply that ran into the limit partway through a
  tool call with an HTTP 500 error ("invalid tool call arguments ... unexpected end of JSON input") instead of
  returning what was written. Betty turns that error into a cut-off reply with an unfinished call to the named tool,
  so the turn carries on with the same "you ran out of room" message instead of stopping.
- **Tool calls written as text.** See `tool_calls` above.
- **Thinking written inline.** A reply that starts with `<think>...</think>` has the thinking separated out and shown
  as thinking.
- **Missing or repeated call ids.** Every call gets its own id, because its result is matched to it.
- **A stream that just stops.** If the connection closes before the server says the reply is finished, Betty reports
  an error rather than passing off half a reply as a whole one. A server that accepts the connection and then says
  nothing is given up on after `idle_timeout_s`, like one that goes quiet partway, and a reply far larger than any
  model's answer (64 MB) is refused rather than read into memory.
- **Parallel calls keyed oddly.** Some servers leave out a streamed call's `index`, or send every call under index 0
  with its own id. Betty keeps calls apart by their ids, so two calls never run together into one.
