# Models and engines: profiles, and checking an engine works

Betty talks to model servers over open APIs, so any engine that speaks one of them should work with any model it
can run. This page explains how Betty is told about a model (a *profile*), how to write one for your own server, and
how to check that a server really behaves the way Betty needs (the *conformance checks*). The results of those checks
for each engine we have tried are kept in `compatibility.md`. If you only want to get an engine running, start with
`engines.md`, which has the commands for each one.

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

`betty profiles` lists every profile Betty can find and where it found it. `betty profiles --json` gives the same list
to another program, such as an app around Betty; its `server` says whether `betty server` can start and stop that
profile's model server (see [Looking after the server](#looking-after-the-server-server)).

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

**`send_thinking`** (default: false). Send the model's thinking back to the server with each request, as `reasoning_content` in chat completions. Models that think between tool calls do better when they can see
their earlier thinking, and local servers' chat templates use it, so the local profiles turn this on. Some cloud APIs
reject the field, so it is off unless a profile turns it on.

**`keep_thinking`** (default: true in chat completions when `send_thinking` is on, false in the other two APIs). Send
the thinking from earlier turns back as well, not only that of the turn being worked on. A server keeps what it has
read of a conversation and reads on from there, but only as far as the new request is the same as the last. Leaving
the thinking out when a new turn begins changes the conversation from the first reply of the turn before, so the
server would read that whole turn again, which takes a minute or more for a long turn on a modest computer. The
thinking takes room in the context, so Betty stops sending it once the conversation has to be shortened. What the model
sees of it is up to its chat template: many leave out the thinking from before the last request, and with those this
setting changes nothing. Set it to `false` for a model that does worse when it sees its old thinking.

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

## Looking after the server: `[server]`

Local model servers are long-running programs that someone has to start, that can take minutes to load a big model,
and that sometimes crash (running out of memory is the usual way). A profile can carry a `[server]` table that tells
Betty how to start the server, how to stop it and how to tell that it is ready. With one, Betty can:

- start the server for you (`betty server start -p PROFILE`, or `/server start` in a session) and wait until it
  answers, telling you how the wait goes;
- stop it again (`betty server stop -p PROFILE`, `/server stop`);
- start it afresh when it has stopped answering but is still there (`betty server restart -p PROFILE`,
  `/server restart`);
- say whether it is answering and who started it (`betty server status -p PROFILE`, `/server status`; with `--json`,
  for apps);
- restart it if it crashes during a session, and hold your request while it comes back instead of failing it;
- wait a while for a server it didn't start, if that server goes away (someone restarting it by hand, say);
- stop the server it started when the session ends, unless you ask it to leave the server running.

The quickest way to get there is to hand Betty the command you already type to start your model:

```sh
betty server setup -p my-model --start 'llama-server -m ~/models/model.gguf --port 8080'
betty server start -p my-model
```

`setup` writes the command into the profile and leaves the rest of the file as it was. For a built-in profile, such as
`llama-cpp`, it makes a copy of your own first. `--stop` adds a command that stops the server, which is only needed for
one that Betty can't end by itself (a system service, a container). What follows is what you can write in the table by
hand.

Here is a profile for Qwen 3 on llama.cpp's server, which Betty starts by itself at the start of a session:

```toml
api = "chat"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen3"
context = 32768

[server]
start = "exec llama-server -m ~/models/Qwen3-30B-A3B-Q4_K_M.gguf -c 32768 --jinja --port 8080"
health = "/health"
auto_start = true
```

And one for vLLM, which needs its own Python environment and takes a few minutes to load:

```toml
api = "chat"
base_url = "http://127.0.0.1:8000/v1"
model = "Qwen/Qwen3-32B"

[server]
dir = "~/vllm"
start = ". .venv/bin/activate && exec vllm serve Qwen/Qwen3-32B --port 8000"
start_timeout = 900
env = { CUDA_VISIBLE_DEVICES = "0,1" }
```

Ollama's installer usually sets it up as a system service that is always running, and then it needs no `[server]`
table at all (or one with only `hold`, so that requests wait while the service restarts). If you run Ollama yourself:

```toml
api = "chat"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen3:8b"

[server]
start = "exec ollama serve"
env = { OLLAMA_KEEP_ALIVE = "30m" }
```

A server that a service manager looks after is started by asking for it, and needs a `stop` command, since it isn't
Betty's own process:

```toml
[server]
start = "systemctl --user start my-model"     # or: docker start my-model
stop = "systemctl --user stop my-model"       # or: docker stop my-model
```

The settings, all optional:

| Setting | Default | What it does |
| --- | --- | --- |
| `start` | none | The command line that starts the server. It runs with `sh -c` in `dir`, so `~`, `$VARIABLES`, `&&` and `.` work. Without one, Betty can't start the server, and the table only says how to wait for it. |
| `stop` | none | A command line that stops the server. Without one, Betty stops a server it started by sending SIGTERM to the server's process group, then SIGKILL after `stop_grace`. A server Betty didn't start can only be stopped with a `stop` command. Betty then waits, for up to `stop_grace`, until nothing answers at its address any more. |
| `dir` | your home folder | The folder the commands run in. `~` stands for your home folder. |
| `health` | see below | How to tell that the server is ready: a path on the server (`/health`), a path under `base_url` (`models`), a full URL, or `tcp`, which only checks that something accepts a connection. Ready means an HTTP 2xx answer, unless it is JSON that says `"loading": true` or `"status": "loading"`. The profile's key goes with the check only when it is on the same server as `base_url`. |
| `start_timeout` | 300 | Seconds to wait for the server to become ready after starting it. If it isn't ready by then, Betty stops the server it started, because a server that never became ready is only holding memory. |
| `auto_start` | false | Start the server at the start of a session, or for the first request, when it isn't answering. Off by default: Betty starts a server only when you ask, unless the profile says otherwise. |
| `restart` | true | Restart a server Betty started if it stops by itself while a session is using it. It doesn't matter which run of Betty started it. |
| `hold` | 60 | Seconds to hold a request while a server Betty didn't start comes back, or finishes loading. 0 turns holding off. |
| `stop_grace` | 10 | Seconds between asking the server to stop and killing it. |
| `keep_running` | false | Leave a server Betty started running when the session ends, instead of stopping it. |
| `log` | `~/.local/state/betty/servers/<profile>.log` | Where the server's output goes (`$XDG_STATE_HOME/betty/servers/` if you set that variable). A relative path is taken from `dir`. A log larger than 10 MB is moved to `<log>.1` the next time the server starts. |
| `env` | none | Environment variables for the commands, on top of Betty's own, such as `{ CUDA_VISIBLE_DEVICES = "0" }`. |

The default health check is `GET {base_url}/models` for the OpenAI APIs, which every engine above serves and which
llama.cpp's server answers only once its model is loaded. For the Anthropic Messages API it is a connection to the
server's port, because not every engine that speaks it lists its models. llama.cpp's server and vLLM also serve
`/health`, which is the most exact check for them.

**Write `start` so the server stays in the foreground.** Betty watches the process it started: when it exits, the
server has stopped. Use `exec` in front of the server's command (so the server takes the shell's place and gets
Betty's signals directly), and don't end the line with `&` or use a "daemon" option, because when the command exits
Betty sweeps up anything it left in its process group. A command that hands the server to something else and exits
with status 0, such as `systemctl start` or `docker start`, is understood: Betty keeps waiting for the server to
answer, and runs the command again if the server goes away. Since it isn't Betty's process, it is only stopped with a
`stop` command.

### What happens when the server goes away

A request waits for the server when it couldn't reach it, when the server answered "503, not ready" (what llama.cpp's
server says while it loads), or when the server went away partway through its reply. The request is then sent again, and
the reply begins afresh: the piece you saw before the crash isn't part of the conversation.

- **Betty started the server and it exited** (a crash, or the kernel ending it for want of memory). Betty says so,
  starts it again, waits up to `start_timeout` for it to answer, and sends the request again. This holds whichever run
  of Betty started it: this session, another one, or `betty server start` last week. When several sessions use the same
  server, the first to notice starts it, and the others wait for that one. With `restart = false`
  the request fails instead, saying how the server ended. If the server goes away three times while one request is being
  sent, Betty stops trying, because the request itself may be what stops it (one too large for its memory).
- **Betty started the server and it is running but not answering.** It may still be loading, or be busy; Betty
  waits up to `start_timeout`.
- **Betty didn't start the server** and it had been answering. Betty waits up to `hold` seconds for it to come back,
  checking every quarter of a second, then fails the request with a note saying what to do. If someone starts it with
  Betty in the meantime (`betty server start`, or an app's Start button), Betty waits for as long as that takes. With
  `auto_start` and a `start` command, it starts the server itself once `hold` runs out.
- **The server is up but still loading** (it answers 503). Betty waits up to `hold` seconds for it to be ready.
- **Nobody has started the server.** Without `auto_start`, Betty doesn't wait: the request fails (after the profile's
  usual `retries`) with a note saying how to start it.
- **You stopped the server** with `/server stop` or `betty server stop`, here or in another terminal. Betty doesn't
  wait for it or start it again by itself, and the request fails saying that it was stopped. This is why stopping it
  that way is better than ending its process: a process that is simply gone looks like a crash.

Pressing Esc while a request waits stops the wait, but not a server that is starting: Betty still looks after it, and
the next request waits for that same server rather than starting another.

### Servers that outlive a session

`betty ask --start-server` starts the server if it isn't running, whatever the profile says about `auto_start`, and
leaves it running at the end. It is what an app such as Shannon v2 uses for its agents: several of them may share one
server, and the next one shouldn't have to load the model again. For a model on this computer whose profile has no
`[server]` table, it still watches the server, waits while it loads, and says at once when it has to be started by hand.

`betty server start` starts the server and leaves it running when the command exits. Betty keeps a record of it next
to its log (`<log>.pid`, holding the process id and the moment the process started, or that you stopped it), so a
later `betty server stop` or a session's `/server stop` can still stop it, and a session that finds it still loading waits for it rather than
starting a second one. The record is checked against the running process before anything is signalled, so a stale
record never stops someone else's program. The same goes for a server a session started with `keep_running = true`.
This needs Linux; elsewhere, give the profile a `stop` command for such servers.

### Who may run a `[server]` table

A `[server]` table holds commands that Betty runs on your computer, so Betty acts on it only when the profile comes
from a place you control:

- your own profiles folder (`~/.config/betty/profiles/`);
- a project you trust (its `profiles/` folder, or a profile file inside it given by its path);
- a file outside the current project, given by its path (`--profile ~/models/qwen.toml`). "Inside the project" means
  inside the current folder or inside the git repository that holds it.

A profile file inside a project you haven't said you trust can still be used by giving its path (it can say where
requests go, because you chose the file), but its `[server]` table is ignored: Betty talks to the server but never
starts, stops or restarts it, and says so when the session starts. Otherwise a repository you cloned could ship a
profile whose `start` runs anything at all the moment you used it. To let such a table run, move the profile into
your own profiles folder, or add the project to `trusted_projects` in your own `settings.toml`. The profiles built
into Betty have no `[server]` table. Which profile is used is only ever decided by you (`--profile`), never by a
project's settings.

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
