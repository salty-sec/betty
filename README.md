# Betty

Betty is an agent harness: the program that sits between you and an AI model, gives the model tools to work with
(running commands, reading and editing files, searching, testing its own work), asks you before it does anything
that matters, and keeps a record of everything it did. It is written in Rust, it is open source under the MIT
licence, and it is built first for models that run on your own machines.

It is named after Betty Shannon, the Bell Labs mathematician who worked alongside Claude Shannon. Its companion
desktop app, Shannon v2, lives in its own repository.

## Where this project stands

Betty is being built milestone by milestone, in the order `docs/SPEC.md` lists them.

Milestone 1, the skeleton, put the agent loop in place: messages, events, approvals, time limits, clean stopping, the
session log and the prompt, all tested against a scripted model. Milestone 2 connected Betty to real model servers,
with a client for each of the three open APIs (OpenAI chat completions, Anthropic Messages and OpenAI Responses),
model profiles kept in plain files, and conformance checks that CI runs against llama.cpp's server.

Milestone 3 gives Betty Claude Code's features, written as our own code:

- **Tools**: run commands (in the foreground with a time limit, or in the background), read, write and edit files
  (an edit needs a read first, and is refused if the file changed on disk since), find files by name and by content,
  a todo list, questions for you, and skills. `docs/tools.md` describes each one.
- **Permission modes**: default (asks before changing files), accept edits, plan (look and plan only, until you
  approve the plan) and full access, with allow, ask and deny rules in your settings, and "yes for this session".
- **A sandbox, on by default**: commands can write only inside the project and the temporary folder, and have no
  network. Betty builds it with the Linux kernel's own features (Landlock, seccomp, namespaces), checks it works
  before the first command, and tells you plainly if it can't start. `docs/permissions-and-sandbox.md` explains it.
- **Hooks** before and after tool calls, when the model finishes, and after compaction; **skills** in the open Agent
  Skills format; **MCP**, both using MCP servers' tools and offering Betty's own (`betty mcp`). See
  `docs/skills-and-hooks.md` and `docs/mcp.md`.
- **Compaction and trimming** when the context fills up, **pictures** for models that can see (and notes in their
  place for models that can't), **effort levels** you can change during a session, and **sessions that are saved**,
  carried on with `--resume`, and **rewound** to an earlier request, with the files put back.
- **JSON lines both ways**, so an app such as Shannon v2 can drive a session: requests, approvals, answers, plan
  go-aheads and stops in, events out. See `docs/protocol.md`.

What isn't here yet is milestone 4's list (Shannon's tools: checks after each edit for eight languages, goals, the
notebook, lasting memory, page tools, web search, VMs, a Python session, serial ports, server care) and what comes
after it.

## Using it

With a model server running (llama.cpp's server on its usual port, for example), start Betty in a project's folder:

```sh
cd ~/code/my-project
betty ask -p llama-cpp                       # a conversation, one request per line
betty ask -p llama-cpp "Why do the tests fail?"
betty ask -p llama-cpp --mode plan           # look and plan first
betty ask -p llama-cpp --resume last         # carry on the last session in this folder
```

Between requests you can type commands:

| Command | What it does |
| --- | --- |
| `/mode [name]` | Show the permission mode, or change it: `default`, `accept_edits`, `plan`, `full_access`. |
| `/plan` | Switch to plan mode. |
| `/compact [focus]` | Replace the conversation with a summary now, optionally saying what it must keep. |
| `/rewind [n]` | List your requests, or go back to just before request `n`, putting back the files Betty's tools changed (`--keep-files` leaves them). |
| `/undo` | Go back to just before your last request, putting files back. |
| `/effort [level]` | Show the model's effort levels, or change the level. |
| `/todos`, `/tools`, `/skills`, `/jobs` | Show the todo list, the tools, the skills found, the background commands. |
| `/context`, `/sandbox`, `/session` | How full the context is, what the sandbox allows, where the session is saved. |
| `/quit` | End the session. |

Put `@path/to/picture.png` in a request to attach a picture. Press Ctrl-C to stop a turn; press it again while it is
stopping to quit.

To check how well a server keeps to its API, and whether the sandbox works on your machine:

```sh
betty check -p llama-cpp
betty sandbox
```

`docs/models.md` explains profiles, the checks and how to add your own engine, `docs/settings.md` explains the
settings files, and `docs/compatibility.md` lists the engines tried so far. You can also watch the loop work with no
server at all: this runs a whole turn against a scripted model that reads a file, fixes a typo and checks its work,
asking you before each change:

```sh
cargo run -- script examples/scripts/read-and-fix.json
```

## Building it

`BUILDING.md` walks through building Betty from source, step by step, including what to do when a step fails. In
short, with Rust 1.88 or newer installed:

```sh
cargo build --release
cargo test
```

The program ends up at `target/release/betty`. `docs/architecture.md` explains how the code fits together.

## Why it exists

The lab that builds Betty has spent months running coding agents on local models, mostly through Claude Code. Claude
Code works well, but it is proprietary, so it can't be shipped with an open app or changed to fit small models. Its
opening prompt is also written for a large cloud model: about 17,000 tokens that a local model has to read before it
can say a word. Betty is our own harness, built from what those months of experiments taught us, with the same
abilities and a much lighter footprint.

## What it will do

The short version: everything Claude Code does for a coding session (milestone 3 brings most of that), everything the
original Shannon app added on top of it (page tools, web search, throwaway virtual machines, a Python session that keeps its state, serial ports, checks
of the model's work, long-running goals), lasting memory across sessions, and a sandbox that is on by default. It
talks to any model server that speaks an open API, such as llama.cpp's server, vLLM, Ollama or Strata, and it can
also talk to cloud APIs if you choose. Read `docs/SPEC.md` for the full list and the reasons behind each choice.

## Systems

Betty is developed on Linux, and Linux is where it is tested first. Mac support is planned for later. Windows is not
a target.

## Licence

MIT. See `LICENSE`.
