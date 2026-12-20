# Betty

Betty is an agent harness: the program that sits between you and an AI model, gives the model tools to work with
(running commands, reading and editing files, searching, testing its own work), asks you before it does anything
that matters, and keeps a record of everything it did. It is written in Rust, it is open source under the MIT
licence, and it is built first for models that run on your own machines.

It is named after Betty Shannon, the Bell Labs mathematician who worked alongside Claude Shannon. Its companion
desktop app, Shannon v2, lives in its own repository.

## Where this project stands

Betty is at the very start. This repository holds the agreed design, in `docs/SPEC.md`, and nothing else yet. The
code arrives milestone by milestone, in the order the spec lists them, and this readme will grow to explain how to
build and run each part as it lands.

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
