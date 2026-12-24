<p align="center">
  <img src="docs/media/betty.svg" width="100%" alt="Betty: the open agent harness for models you run yourself. The name is bent from copper wire that runs into a maze, where a mechanical mouse learns the way.">
</p>

<p align="center">
  <a href="https://github.com/salty-sec/betty/actions/workflows/ci.yml"><img src="https://github.com/salty-sec/betty/actions/workflows/ci.yml/badge.svg?branch=main" alt="Tests on main"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-Apache%202.0-dd8449" alt="Apache 2.0 licence"></a>
  <a href="BUILDING.md"><img src="https://img.shields.io/badge/Rust-1.88%2B-dd8449" alt="Rust 1.88 or newer"></a>
  <img src="https://img.shields.io/badge/runs%20on-Linux-5b6b79" alt="Runs on Linux">
</p>

<p align="center">
  <a href="#quick-start"><b>Quick start</b></a> ·
  <a href="docs/engines.md"><b>Set up your engine</b></a> ·
  <a href="#what-it-can-do">What it can do</a> ·
  <a href="#safe-by-default">Safety</a> ·
  <a href="#guides">Guides</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

**Betty turns a model on your own computer into one that gets work done.** It gives the model tools to run commands,
read and edit files, search, open web pages and test its own work. It asks you before anything that matters, and it
keeps a record of everything it did. No account and no cloud are needed: your code stays on your machines.

It works with llama.cpp, Ollama, vLLM, Strata, Basalt, and any other server that speaks an open API.

<p align="center">
  <img src="docs/media/session.svg" width="100%" alt="A terminal session: a model writes a small Python module and its tests, Betty asks before the first file is written, the tests fail, the model finds a bug of its own, fixes it, and all 12 tests pass.">
  <br>
  <sub>A real session, shortened, sped up and coloured in: Qwen 4 35B-A3B on a laptop's integrated graphics. Its tests
  caught a bug of its own, and it fixed it. The whole request took 2 minutes 43 seconds.</sub>
</p>

## Quick start

**1. Install Betty.** You need Linux, [Rust](https://rustup.rs) 1.88 or newer, `git` and a C compiler
(`sudo apt install build-essential` on Debian and Ubuntu).

```sh
git clone https://github.com/salty-sec/betty.git
cd betty
cargo install --path crates/betty --locked
```

This builds one program, `betty`, and puts it in `~/.cargo/bin`. It takes a few minutes the first time.
[BUILDING.md](BUILDING.md) explains every step, and what to do when one fails.

**2. Start your model.** With llama.cpp, for example:

```sh
llama-server -m your-model.gguf --ctx-size 65536 --port 8080
```

Using something else? [docs/engines.md](docs/engines.md) has the exact commands for each engine, how to choose a
model, and what to check when something doesn't work.

**3. Put it to work** in a project's folder:

```sh
cd ~/code/my-project
betty ask -p llama-cpp --context 65536 "Why do the tests fail? Fix it."
```

Leave out the question to have a conversation instead. Two more commands are worth running once:

```sh
betty check -p llama-cpp     # does this server do everything Betty needs?
betty sandbox                # can commands be boxed in on this computer?
```

On Ubuntu 24.04 and later, `betty sandbox` will probably say that it only partly works. Betty then asks before every
command. [BUILDING.md](BUILDING.md#step-7-check-the-sandbox) says which system setting changes that.

No model at hand? `cargo run -- script examples/scripts/read-and-fix.json` plays a whole turn with a scripted one.

## Engines

| Engine | Good for | Profile | How far it is tested |
| --- | --- | --- | --- |
| [llama.cpp](docs/engines.md#llamacpp) | Almost any computer and any GGUF model | `llama-cpp` | Every check passes with a real model, and CI repeats them on every change |
| [Strata](docs/engines.md#strata) | Large mixture-of-experts models on ordinary graphics cards | `strata` | Every check passes with a real model, on NVIDIA and Intel graphics |
| [Basalt](docs/engines.md#basalt) | The most speed from an NVIDIA RTX 50 card | `basalt` | Every check passes with a real model |
| [Ollama](docs/engines.md#ollama) | The easiest start | `ollama` | Works around its quirks; tried with a tiny test model only |
| [vLLM](docs/engines.md#vllm) | Servers with large graphics cards | `vllm` | Not tried yet |
| [LM Studio](docs/engines.md#lm-studio) | A desktop app that also serves | `--url` | Not tried yet |
| [Anthropic, OpenAI](docs/engines.md#cloud-apis) | When you choose to use the cloud | `anthropic`, `openai` | Tested against recorded replies only |

[docs/compatibility.md](docs/compatibility.md) lists every run with versions and dates. If you try one that isn't
there yet, [your result is one of the most useful things you can send](CONTRIBUTING.md#ways-to-help).

## What it can do

- **Work on code.** Run commands, in the foreground or the background; read, write and edit files; search by name and
  by content; keep a to-do list; ask you a question when it needs one.
- **Check itself.** Each edit gets a syntax check, in eight languages. When the model says that it is done, but the
  project's own check, such as `cargo test`, hasn't passed since its last edit, Betty sends it back to run it.
- **Keep your folder yours.** `betty ask --worktree` works in a copy of the project on a branch of its own, and
  `betty worktree bring` merges it when you're happy. The model can commit, branch and push, and asks you first.
- **Plan first.** In plan mode it only looks, then shows you a plan to accept.
- **Keep going.** `/goal` works on, turn after turn, until the goal is judged met. It stops when the work goes in
  circles.
- **Remember.** Sessions are saved, and can be resumed. Lasting notes about you and your project are plain Markdown
  files that you can read and edit.
- **Undo.** Go back to before any request, and the files go back too, also what commands changed. What you changed
  yourself is left alone.
- **See its own web pages.** It opens the project's pages in a Firefox or Chromium of its own, takes pictures, reads
  the errors, clicks and types.
- **Search the web**, through a SearXNG that you run.
- **Try risky things elsewhere**, in a throwaway Ubuntu VM that has no network until you allow it.
- **Look after the model server.** Betty can start it, restart it when it crashes, and hold requests while it loads.
- **Fit in.** It uses tools from MCP servers, which `betty mcp search` finds in the public registry, and offers its own
  over MCP. It reads skills in the open Agent Skills
  format, and runs your hooks.

Each tool is offered only where it can work, so the model isn't told about things your computer can't do.

## Safe by default

- **Commands run in a sandbox.** They can write only in your project and the temporary folder, and have no network,
  only a private `localhost` for trying the servers they start. They can still read the files that you can read. Betty
  builds the sandbox from features of the Linux kernel, and tells you plainly when it can't.
- **You decide what happens.** By default Betty asks before it changes a file, and shows you the change. You choose
  how much it may do without asking, from "look only" to "everything", with rules for what is always or never allowed.
- **A project can't talk its way in.** Settings that come with a project can't loosen anything until you say that you
  trust it.

[docs/permissions-and-sandbox.md](docs/permissions-and-sandbox.md) explains exactly what is protected and how. No
sandbox is perfect: read what you approve, and use a VM for code you don't trust.

## Made for local models

A local model has to read the whole opening prompt before it can say a word, so every part of Betty is kept small.

| | |
| --- | --- |
| Opening prompt | about 3,300 tokens, with all 25 tools on offer |
| Memory | about 11 MB while it waits for you |
| Program | one file of about 10 MB, with nothing else to install |

<sub>Measured on 2026-12-23 with a release build on x86-64 Linux. Betty counts the opening prompt by estimate, and prints it
at the start of every session.</sub>

The model's words go back to the server byte for byte, so its cache of the conversation holds and only what is new has
to be read. In the session above, more than 90% of what the model was sent came from that cache on most calls. Tool
calls that a server fails to recognise, replies that are cut off and broken streams are handled, so that a small quirk
in an engine doesn't end your session.

## During a conversation

| Command | What it does |
| --- | --- |
| `/mode [name]` | Show how much Betty may do without asking, or change it: `default`, `accept_edits`, `plan`, `full_access`. |
| `/plan` | Look and plan first. |
| `/goal [text\|off]` | Work until the goal is met, judged after each turn (at most 10 turns). |
| `/undo`, `/rewind [n]` | Go back to before your last request, or before request `n`, and put the files back, also what commands changed. `/redo` takes that back. |
| `/compact [focus]` | Replace the conversation so far with a summary, to make room. |
| `/effort [level]` | How hard the model should think, for models with levels. |
| `/server [start\|stop\|status]` | Look after the model server. |
| `/help` | All the commands. |

Put `@path/to/picture.png` in a request to show the model a picture. Ctrl-C stops a turn; a second one ends the
session. `betty ask --resume last` carries on where you left off.

## Guides

| To | Read |
| --- | --- |
| Set up an engine and choose a model | [engines.md](docs/engines.md) |
| Write a profile for your model, and have Betty start its server | [models.md](docs/models.md) |
| Set rules, folders and defaults | [settings.md](docs/settings.md) |
| Know what is protected | [permissions-and-sandbox.md](docs/permissions-and-sandbox.md) |
| Work with git, and in worktrees | [git.md](docs/git.md) |
| Undo what the model did | [rewind.md](docs/rewind.md) |
| See every tool | [tools.md](docs/tools.md), [checks.md](docs/checks.md), [pages.md](docs/pages.md), [web.md](docs/web.md), [vms.md](docs/vms.md), [python-and-serial.md](docs/python-and-serial.md), [memory.md](docs/memory.md) |
| Add skills, hooks and MCP servers | [skills-and-hooks.md](docs/skills-and-hooks.md), [mcp.md](docs/mcp.md) |
| Build an app on Betty | [protocol.md](docs/protocol.md): one JSON object per line, both ways |
| Understand or change the code | [architecture.md](docs/architecture.md), [SPEC.md](docs/SPEC.md), [decisions](docs/decisions/README.md) |

## Where it stands

Betty is young: the first line was written in December 2026, this is version 0.1.0, and details still change. What to
know before you rely on it:

- **Linux only for now.** It may build on a Mac, but nobody has checked, and the sandbox needs Linux. Windows isn't
  planned.
- **You build it yourself.** There are no ready-made downloads yet.
- **The terminal view is plain.** It prints line by line, without colours or panels.
- **Next up** are helpers that work on other computers at the same time, and `betty bench` for comparing models.

## Contributing

Bug reports, engine results, better documentation and code are all welcome. **You may use AI tools, as long as you say
so.** [CONTRIBUTING.md](CONTRIBUTING.md) has the few rules there are. If you find a way around the sandbox or the
approvals, please report it privately, as [SECURITY.md](SECURITY.md) describes.

## The name

Betty is named after Betty Shannon, a mathematician at Bell Labs who worked alongside Claude Shannon. In 1950 they
built Theseus, a mechanical mouse that found its way through a maze by trying, remembered what worked, and then went
straight there. [It was Betty who did the
wiring.](https://www.scientificamerican.com/blog/voices/betty-shannon-unsung-mathematical-genius/)

## Licence

Betty is under the [Apache License 2.0](LICENSE). Use it for anything, commercial products included. In return, the
credit stays with the code: if you pass on Betty, or something made from its code, include the licence and what the
[NOTICE](NOTICE) file says about where it came from, and mark the files that you changed.

If you build something on Betty, a visible credit with a link to this page is appreciated too.
