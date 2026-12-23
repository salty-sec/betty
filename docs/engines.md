# Setting up your engine

Betty doesn't run models itself. It talks to a *model server*: a program, on this computer or another one, that has the
model loaded and answers over an open API. This page takes you from nothing to a working session for each of the common
ones. The commands were checked against each project's own instructions on 2026-12-23. If one has changed since, the
project's page is right and this one is wrong, and we'd like to hear about it.

- [Which engine?](#which-engine)
- [Which model, and how much context?](#which-model-and-how-much-context)
- [llama.cpp](#llamacpp) · [Ollama](#ollama) · [Strata](#strata) · [Basalt](#basalt) · [vLLM](#vllm) ·
  [LM Studio](#lm-studio) · [Cloud APIs](#cloud-apis) · [Anything else](#anything-else)
- [Save your setup as a profile](#save-your-setup-as-a-profile)
- [The model on another computer](#the-model-on-another-computer)
- [When something doesn't work](#when-something-doesnt-work)

## Which engine?

| If you | Try |
| --- | --- |
| want the shortest way to a first session | [Ollama](#ollama) |
| have an unusual computer, only a processor, or want full control | [llama.cpp](#llamacpp) |
| want a large mixture-of-experts model on an ordinary graphics card | [Strata](#strata) |
| have an NVIDIA RTX 50 card, and want the most speed from it | [Basalt](#basalt) |
| have one or more large graphics cards and several people to serve | [vLLM](#vllm) |
| already use LM Studio's app | [LM Studio](#lm-studio) |

Betty treats them all the same, so you can change your mind later by using another profile.

## Which model, and how much context?

**The model must be able to call tools.** Its page usually says "tool use", "function calling" or "agentic". A model that
can't will talk about doing the work instead of doing it.

**Give it at least 32K tokens of context, and 64K or more if it fits.** The context holds the whole conversation: every
file the model read and every command's output. Betty's opening takes about 3,000 tokens of it. When it fills up, Betty
summarises the conversation to make room, which works, but costs time and detail. More context takes more memory, so if
the model no longer fits on your graphics card, try 32K before you try a smaller model.

**Tell Betty the same number.** Betty sizes each reply to the room that is left. Pass it as `--context`, or write it in a
profile. If Betty thinks there is more room than there is, long sessions fail with an error from the server.

## llama.cpp

Runs GGUF models on nearly anything: NVIDIA, AMD, Intel and Apple graphics, or only a processor.

**Install it** with one of the ways on [its install page](https://github.com/ggml-org/llama.cpp/blob/master/docs/install.md),
such as Homebrew (`brew install llama.cpp`), conda-forge or Nix, or from its
[releases](https://github.com/ggml-org/llama.cpp/releases).

**Start it** with a model from your disk, or let it download one from Hugging Face with `-hf user/model`:

```sh
llama-server -m your-model.gguf --ctx-size 65536 --port 8080 --jinja
```

- `--port 8080` matters. Betty's profile expects 8080, and recent versions of llama.cpp listen on 9931 unless told.
- `--jinja` uses the model's own chat template, which tool calls need. Recent versions do that by themselves, and older
  ones need it.
- For a mixture-of-experts model that is larger than your graphics card, `--cpu-moe` keeps its experts in normal memory.

**Use it:**

```sh
betty check -p llama-cpp
betty ask -p llama-cpp --context 65536
```

*Tested with a real model. All three of its APIs are also checked on every change to Betty.*

## Ollama

Downloads and runs models with one command each.

**Install it** as [ollama.com](https://ollama.com/download) describes, then fetch a model that can call tools:

```sh
ollama pull qwen3:8b
```

**Raise the context.** With less than 24 GB of graphics memory Ollama uses 4K, which is hardly more than Betty's opening.
This is the most common reason for a disappointing first session. If you start Ollama yourself:

```sh
OLLAMA_CONTEXT_LENGTH=64000 ollama serve
```

On Linux the installer usually sets Ollama up as a service that is already running. Then run
`sudo systemctl edit ollama.service`, add these two lines, and restart it with `sudo systemctl restart ollama`:

```ini
[Service]
Environment="OLLAMA_CONTEXT_LENGTH=64000"
```

`ollama ps` shows the context that a loaded model really has.

**Use it.** Ollama can hold several models, so say which one:

```sh
betty check -p ollama --model qwen3:8b
betty ask -p ollama --model qwen3:8b --context 64000
```

*Tested with a tiny test model only. Its quirks, and how Betty handles them, are in
[compatibility.md](compatibility.md#ollama).*

## Strata

Runs large mixture-of-experts models on ordinary graphics cards, by keeping the parts that don't fit in normal memory or
on the SSD. It runs on NVIDIA, AMD and Intel graphics and on Apple Silicon.

**Install it** as an app or for the terminal, as [its page](https://github.com/Niko1221/Strata#install) describes. In the
terminal, this asks which model and context you want, downloads it and starts it:

```sh
strata launch
```

Choose a context of 64K or more. The page called **Connect** in its monitor shows the address, and the key if you set one.

**Use it.** If the address is `http://127.0.0.1:8080/v1`, the profile that comes with Betty fits:

```sh
betty check -p strata
betty ask -p strata --context 65536
```

For another port or a key, [write a profile](#save-your-setup-as-a-profile).

*Tested with a real model on an NVIDIA card and on a laptop's Intel graphics.*

## Basalt

Built for one thing: speed on NVIDIA's Blackwell cards, the RTX 50 series. It doesn't run on older ones.

**Install it** as [its guide](https://github.com/jesdga95/basalt/blob/main/docs/install.md) describes. `bin/basalt doctor`
then says whether anything is missing on your computer. Models come as `.basalt` files, which
[its page](https://github.com/jesdga95/basalt#models) links to.

**Raise the context** in `basalt_config.json`. The example in Basalt's own quick start has 8,192, which is too little for
this kind of work:

```json
{
  "version": 2,
  "models": [{ "model": "models/YOUR-MODEL.basalt", "alias": "my-model", "gpu": 0, "kv": "int8", "max-context": 65536 }],
  "server": { "port": 8080 }
}
```

**Start and use it:**

```sh
bin/basalt serve --config basalt_config.json
```

```sh
betty check -p basalt
betty ask -p basalt --context 65536
```

*Tested with a real model; every check passes.*

## vLLM

Made for servers with enough graphics memory to hold the whole model, and for many requests at once.

**Install it** as [its quickstart](https://docs.vllm.ai/en/latest/getting_started/quickstart.html) describes, in a Python
environment of its own.

**Start it with tool calls turned on.** Without the first two options the server refuses them:

```sh
vllm serve Qwen/Qwen3-8B --enable-auto-tool-choice --tool-call-parser hermes --max-model-len 32768
```

The parser depends on the model: `hermes` is for Qwen 3 and others that write calls the same way.
[vLLM's list](https://docs.vllm.ai/en/latest/features/tool_calling.html) names the right one for each family.

**Use it** with the model's name exactly as you gave it to vLLM:

```sh
betty check -p vllm --model Qwen/Qwen3-8B
betty ask -p vllm --model Qwen/Qwen3-8B --context 32768
```

*Not tried with Betty yet. If you do, [please send the result](../CONTRIBUTING.md#ways-to-help).*

## LM Studio

Load a model with a large context in the app and turn on the server in its **Developer** tab, or use its command line:

```sh
lms load YOUR-MODEL --context-length 65536
lms server start --port 1234
```

There is no built-in profile for it, so give Betty the address:

```sh
betty check --url http://127.0.0.1:1234/v1 --model YOUR-MODEL
betty ask --url http://127.0.0.1:1234/v1 --model YOUR-MODEL --context 65536
```

*Not tried with Betty yet.*

## Cloud APIs

Nothing in Betty needs the cloud. If you choose to use it, your requests, and the files the model reads, go to that
company, and each request costs money. Keys are read from the environment and never written in a file:

```sh
export ANTHROPIC_API_KEY=...
betty ask -p anthropic --model MODEL-NAME
```

`-p openai` works the same way with `OPENAI_API_KEY`. The provider's own page lists its current model names.

*Tested against recorded replies only, not yet with a real key.*

## Anything else

Any server that speaks OpenAI's chat completions, OpenAI's Responses or Anthropic's Messages should do:

```sh
betty check --url http://127.0.0.1:PORT/v1 --model NAME
```

Add `--api messages` or `--api responses` for the other two. The check says which parts work.
[models.md](models.md#checking-an-engine-betty-check) explains what each line means.

## Save your setup as a profile

A profile saves you from typing all that. It is a small text file; the name of the file is the name of the profile. Save
this as `~/.config/betty/profiles/mine.toml`:

```toml
name = "My model"
api = "chat"
base_url = "http://127.0.0.1:8080/v1"
model = ""                # needed when the server has several models
context = 65536           # the same number the server was started with
send_thinking = true      # let the model see its own earlier thinking within a turn
# vision = true           # if the model can read pictures
# api_key_env = "MY_KEY"  # the environment variable that holds the server's key, if it wants one
```

```sh
betty ask -p mine
```

Betty can also start the model for you. Give it the command you already use:

```sh
betty server setup -p mine --start 'llama-server -m ~/models/your-model.gguf --ctx-size 65536 --port 8080'
betty server start -p mine
```

From then on Betty watches that server, starts it again if it crashes, and holds your request until it is back.
[models.md](models.md) describes every setting.

## The model on another computer

Betty works where your files are, and the model can be somewhere else in the house. The safest way is a tunnel over SSH,
because then the server stays closed to everybody else:

```sh
ssh -N -L 8080:127.0.0.1:8080 you@the-other-computer
```

While that runs, the server over there answers at `http://127.0.0.1:8080/v1` here, and the ordinary profile works.

You can also let the server listen on your network (`--host 0.0.0.0` in llama.cpp and vLLM, `OLLAMA_HOST=0.0.0.0` for
Ollama) and put that computer's address in `base_url`. Anyone on the network can then use the model, so set a key, and
never open such a port to the internet.

## When something doesn't work

| What you see | What it usually is |
| --- | --- |
| "couldn't reach the model server" | The server isn't running, is still loading, or listens on another port. `curl http://127.0.0.1:8080/v1/models` should answer. |
| The model says what it would do, and does nothing | It can't call tools, or the server wasn't started with tool calls on. `betty check` shows it under `tool_call`. |
| It forgets what it just read, or the server says the prompt is too long | The context is too small, or Betty was told a larger one than the server has. |
| The first answer takes minutes | The model is reading the opening on a slow computer. Later ones are quicker, because the server remembers what it read. If they aren't, look at `cache_reuse` in `betty check`. |
| Replies end in the middle | The reply ran into its limit. Betty tells the model so and it carries on. If it happens often, the context is nearly full: use `/compact`, or start with a larger one. |
| Betty asks before every command | The sandbox can't start on this computer. `betty sandbox` says why, and [BUILDING.md](../BUILDING.md#step-7-check-the-sandbox) what to do. |

If it is none of these, [open an issue](https://github.com/salty-sec/betty/issues) with the output of `betty check`.
