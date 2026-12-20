# Betty

Betty is an agent harness: the program that sits between you and an AI model, gives the model tools to work with
(running commands, reading and editing files, searching, testing its own work), asks you before it does anything
that matters, and keeps a record of everything it did. It is written in Rust, it is open source under the MIT
licence, and it is built first for models that run on your own machines.

It is named after Betty Shannon, the Bell Labs mathematician who worked alongside Claude Shannon. Its companion
desktop app, Shannon v2, lives in its own repository.

## Where this project stands

Betty is being built milestone by milestone, in the order `docs/SPEC.md` lists them.

Milestone 1, the skeleton, is in place: the agent loop at the heart of Betty, with its messages, events, approvals,
time limits, clean stopping, session log and prompt assembly, all covered by tests that run against a scripted model.

Milestone 2 connects Betty to real model servers. It has a client for each of the three open APIs that servers speak
(OpenAI chat completions, Anthropic Messages and OpenAI Responses), model profiles kept in plain files, and a set of
conformance checks that prove a server speaks its API the way Betty needs. CI runs those checks against llama.cpp's
server on every change. What Betty can't do yet is use tools of its own; running commands, editing files and the rest
arrive in milestone 3.

With a model server running (llama.cpp's server on its usual port, for example), you can talk to the model through
Betty, and check how well the server keeps to its API:

```sh
cargo run --release -- ask -p llama-cpp "What is the capital of Norway?"
cargo run --release -- check -p llama-cpp
```

`docs/models.md` explains profiles, the checks and how to add your own engine, and `docs/compatibility.md` lists the
engines tried so far. You can also watch the loop work with no server at all: this runs a whole turn against a
scripted model that reads a file, fixes a typo and checks its work, asking you before each change:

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

The short version: everything Claude Code does for a coding session, everything the original Shannon app added on top
of it (page tools, web search, throwaway virtual machines, a Python session that keeps its state, serial ports, checks
of the model's work, long-running goals), lasting memory across sessions, and a sandbox that is on by default. It
talks to any model server that speaks an open API, such as llama.cpp's server, vLLM, Ollama or Strata, and it can
also talk to cloud APIs if you choose. Read `docs/SPEC.md` for the full list and the reasons behind each choice.

## Systems

Betty is developed on Linux, and Linux is where it is tested first. Mac support is planned for later. Windows is not
a target.

## Licence

MIT. See `LICENSE`.
