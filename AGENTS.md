# Notes for anyone picking this work up

Read `docs/SPEC.md` first. It holds every decision Dillon made in the design interview on 2026-12-20, the done bar
for version one, and the milestones in order. Decisions there are his; change them only on his word.

Then read `docs/architecture.md`, which describes the code as it stands, and `BUILDING.md`.

Write documentation for people to read: full sentences that explain what each step does and why. Avoid terse,
agent-style instruction lists.

The old repositories (Nyquist, the first Shannon, llmnet, the lab wiki) hold the measured lessons this project is
built on. Read them for facts; don't copy their design wholesale. The old Shannon is its own project: don't change it
from here.

## Where the work stands

- **Milestone 1 (skeleton and core loop): built.** `betty-core` (loop, messages, events, tool and approver traits,
  cancelling, time limits, output clipping, reply sizing, session log, prompt from files, scripted model and tools),
  the `betty` command (`betty script`, `betty prompt`), CI, `BUILDING.md` and the docs below. The loop has only been
  run against the scripted model: there is no model client yet.
- **Milestone 2 (talks to any engine): next.** Three model clients (OpenAI chat completions, Anthropic Messages,
  OpenAI Responses), each in its own crate implementing `betty_core::Model`; model profiles as data files; the
  conformance suite. Clients must send `ToolCall::raw` back byte for byte (see `docs/decisions/0002`).

## Working rules

- Keep `betty-core` free of networking and processes (`docs/decisions/0001`). New abilities go in new crates.
- Never put a model's, vendor's or the harness's name in the prompt.
- Every change keeps `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` passing,
  on stable and on Rust 1.88 (the version in `Cargo.toml`). CI checks all of these.
- New event fields are fine; removing or renaming one raises `PROTOCOL_VERSION` (`docs/protocol.md`).
- Record significant building choices in `docs/decisions/`.
- Work on a branch and open a pull request to `main`; Dillon merges.
