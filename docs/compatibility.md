# Compatibility: engines and models tried

Each row is one run of `betty check` (see `models.md`) against one engine, one model and one API: the engine's
version, the date, and how the checks came out. A run with a real model says how the engine and that model behave
together; a run with the tiny test model says only how the engine speaks its API, because that model knows nothing.

The done bar for version one asks for every target engine (Strata, Basalt, llama.cpp's server, vLLM, Ollama) to pass
with at least one real model that isn't Qwen 4. That needs runs on real hardware, so this table is far from finished.

## Results

| Engine | Version | Model | API | Date | Passed | Failed | Unproven | Skipped |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| llama.cpp server | commit 18e1bd7 (build b1) | tiny test model | chat completions | 2026-12-20 | 10 | 0 | 0 | 1 |
| llama.cpp server | commit 18e1bd7 (build b1) | tiny test model | Anthropic Messages | 2026-12-20 | 10 | 0 | 0 | 1 |
| llama.cpp server | commit 18e1bd7 (build b1) | tiny test model | Responses | 2026-12-20 | 10 | 0 | 0 | 1 |
| Ollama | 0.40.25 | tiny test model | chat completions | 2026-12-20 | 8 | 0 | 2 | 1 |
| Ollama | 0.40.25 | tiny test model | Anthropic Messages | 2026-12-20 | 8 | 0 | 2 | 1 |
| Ollama | 0.40.25 | tiny test model | Responses | 2026-12-20 | 7 | 1 | 2 | 1 |
| Strata server | commit 3c18849, scripted engine | (scripted replies) | chat completions | 2026-12-20 | 9 | 0 | 1 | 1 |
| Strata server | commit 3c18849, scripted engine | (scripted replies) | Anthropic Messages | 2026-12-20 | 9 | 0 | 1 | 1 |
| Strata server | commit 3c18849, scripted engine | (scripted replies) | Responses | 2026-12-20 | 9 | 0 | 1 | 1 |

The skipped check in every row is `image`: these runs were made before pictures arrived in milestone 3, and the tiny
test model can't read pictures anyway (its profile has no `vision`, so the check is skipped now too). All of these
ran on a 4-core Linux machine with no GPU. CI repeats the three llama.cpp rows on every pull request.

## Betty's tools against llama.cpp's server (milestone 3)

On 2026-12-20, `betty ask` ran with all twelve of its tools against llama.cpp's server (commit 18e1bd7) and the tiny
test model, over each of the three APIs, for about 50 model calls each, with a 4,096-token context and a 160-token
reply limit so that nearly every call was cut off. The server accepted the tools' definitions on all three APIs, and
the loop held together through cut-off calls, broken arguments, refused and unanswered questions, and a compaction
the model couldn't do (it writes nonsense, so it wrote no summary). One problem was found and fixed: after a cut-off
call, llama.cpp refused every later request, because it parses every earlier call's arguments for its chat template
(see `decisions/0011-cut-off-tool-calls-go-back-as-empty-objects.md`).

These runs show that the engine takes Betty's requests and that the loop survives a model that writes nonsense. They
say nothing about how well a real model uses the tools: that needs a real model, which this machine couldn't
download.

## Not tried yet

- **Strata's engine, and Basalt.** Strata's own server code was run here with its scripted engine (see below), but
  not its real engine: that needs a graphics card, or a CPU-only build with a model pack of 11.5 GB or more, and the
  packs come from Hugging Face. Basalt needs an NVIDIA Blackwell graphics card.
- **vLLM.** Not tried: it needs a GPU (or a long CPU build) and a model download.
- **Any real model.** The machine these runs used could not download models: its network settings refuse
  `huggingface.co` (and `ollama.com`), where the models are. Every run so far used the tiny test model or scripted
  replies. The first real-model runs should be Qwen 4 on Strata (the daily setup) and one other family, such as Gemma or
  Mistral, on llama.cpp's server.
- **Anthropic's and OpenAI's cloud APIs.** Not tried: they need keys. The clients are tested against recorded replies
  in each API's format (`crates/betty-models/tests/clients.rs`).

## Notes on each engine

### llama.cpp server

Started with `llama-server -m MODEL --jinja --ctx-size 16384`. All three APIs pass every check. It reports its own
reading and writing speeds and how much of the prompt came from cache (`timings`) on chat completions, which Betty
records with every call; its Messages and Responses APIs report token counts but not speeds.

Two things worth knowing, found along the way:

- **`parallel_tool_calls: false` is not enforced.** The server still returned several calls in one reply. Betty runs
  every call it gets, so this does no harm.
- **`tool_choice: "required"` still allows words before the call.** The server's grammar lets the model write text
  first and only requires that a call follows, so a model can use the whole reply limit on words. Real models rarely
  do; the tiny test model did until it was rebuilt to start each reply with a call.

### Ollama

Version 0.40.25, with the tiny test model imported from its GGUF file (`FROM ./model.gguf` in a Modelfile). Ollama
serves all three APIs under `/v1`. Two quirks, both handled by Betty (see `decisions/0005-telling-the-model-it-ran-out-of-room.md`):

- **A tool call cut off by the reply limit becomes an HTTP 500 error** on all three APIs ("llama-server returned
  invalid tool call arguments for "get_time": unexpected end of JSON input"), and what the model wrote is lost. Betty
  turns that error into a cut-off reply with an unfinished call, so the model is told it ran out of room instead of the
  turn ending with a server error. The test model writes calls until it reaches the limit, which is why `tool_call`
  and `cache_reuse` are unproven on every Ollama row: the replies were cut off before a call finished. A real model
  that finishes its calls should pass both.
- **Its Responses API reports a reply cut off by the limit as completed**, which is why `cut_off` fails on that row.
  Betty counts a reply exactly as long as the limit as cut off whatever the server says, so the loop still knows.

Ollama ignores `tool_choice`, so its profile doesn't rely on it.

### Strata

Commit 3c18849 of salty-sec/Strata (the same as upstream's main on 2026-12-08), running Strata's real server
(`python -m serve.server --engine mock`) with its scripted engine instead of a model. The server is the part Betty
talks to: its three APIs, its chat template (Qwen 3.8 Flash Next's), its tool-call parser and its reasoning fields
are all Strata's own code; only the tokens come from a script, set to think, say a sentence and make two tool calls in
the model's `<tool_call><function=...>` form. That run tests how Strata speaks each API, not the engine's speed or a
model's quality.

Every check passes on all three APIs except `cache_reuse`, which is unproven because the scripted engine keeps no
cache and reports none; the real engine does both. Two things seen along the way:

- **`tool_choice: "required"` makes Strata start the reply with `<tool_call>` itself,** so a real model has to write a
  call. With a scripted reply that starts with thinking instead, that gives a broken call, which is why these runs used
  a profile with `tool_choice = false`. With a real model this is the behaviour Betty wants.
- **Strata counts tokens with the model's own tokenizer,** so the long-prompt check's prompt of about 8,000 tokens (by
  the usual estimate of four characters a token) counted as 32,392 with the scripted engine's tokenizer. The check
  passed; it only fails when the server counts far fewer tokens than were sent.
