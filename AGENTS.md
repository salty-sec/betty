# Notes for anyone picking this work up

Read `docs/SPEC.md` first. It holds the design decisions, the done bar for version one, and the milestones in order.
The decisions belong to the maintainers: propose a change in an issue or a pull request rather than making it quietly.

Then read `docs/architecture.md`, which describes the code as it stands, and `BUILDING.md`.

Write documentation for people to read: full sentences that explain what each step does and why. Avoid terse,
agent-style instruction lists.

Betty grew out of earlier experiments with coding agents on local hardware. The lessons that carried over, and the
evidence for each, are listed in `docs/SPEC.md` under "Lessons kept".

## Where the work stands

- **Milestone 1 (skeleton and core loop): built.** `betty-core` (loop, messages, events, tool and approver traits,
  cancelling, time limits, output clipping, reply sizing, session log, prompt from files, scripted model and tools),
  the `betty` command (`betty script`, `betty prompt`), CI, `BUILDING.md` and the docs below. The loop has only been
  run against the scripted model: there is no model client yet.
- **Milestone 2 (talks to any engine): built.** `betty-models` has the three clients (OpenAI chat completions,
  Anthropic Messages, OpenAI Responses) in one crate (`docs/decisions/0003`), model profiles as TOML files (`profiles/`,
  also built in), tool calls written as text, and the conformance checks (`betty check`). Clients send `ToolCall::raw`
  back byte for byte (`docs/decisions/0002`); replies keep what a server asks back in `server_state`
  (`docs/decisions/0004`). CI runs the checks against llama.cpp's server with a tiny test model
  (`scripts/conformance-llama-cpp.sh`). Tested by hand against llama.cpp's server and Ollama (`docs/compatibility.md`);
  not yet against Strata, Basalt, vLLM, a real model, or the cloud APIs.
- **Milestone 3 (Claude Code's features): built.** `betty-tools` has the tools (`bash` with background jobs, `read`,
  `write`, `edit`, `glob`, `grep`, `todo`, `ask_user`, `exit_plan_mode`, `skill`), the permission modes and rules
  (`permissions::Policy`, an approver), the sandbox (Betty's own helper, `betty sandbox-exec`: Landlock, seccomp, an
  empty network namespace; bubblewrap as the fallback; `docs/decisions/0008`), hooks as commands, skills and the
  settings files (a project's settings only loosen anything when trusted, `docs/decisions/0009`). `betty-mcp` has the
  MCP client (stdio and streamable HTTP) and server (`betty mcp`). The core gained pictures, tool kinds, questions,
  hooks, trimming and compaction, rewind (log format 2) and effort during a session. `betty ask` puts it all
  together, with slash commands, saved sessions and `--resume` (`docs/decisions/0010`), and JSON lines both ways.
  Tested with scripted models, a stand-in server playing back tool calls (`crates/betty/tests/session.rs`), and
  llama.cpp's server with the tiny test model over all three APIs; not yet with a real model.
- **Milestone 4 (Shannon's tools and ours): built.** `betty-checks` (syntax checks after each edit for eight
  languages, page errors, the finish check), `betty-memory` (notebook, lasting memory), `betty-web` (`web_search`,
  `web_get`), `betty-page` (page tools, a headless Firefox or Chromium), `betty-vm` (QEMU VMs), `python` and `serial`
  in `betty-tools`, server care in `betty-models` (`server.rs`), goals and loop guarding (`/goal`,
  `Agent::ask_aside`, `Limits::repeat_*`), wired in `crates/betty/src/abilities.rs`. Each tool is offered only where
  it can work (`docs/tools.md`). It came with a review of the whole codebase; the sandbox now makes `.git`, `.betty`
  and `.claude` read-only, hides the person's sockets and gives each command its own process namespace
  (`docs/decisions/0012`), so git commands that write fail inside it. VMs were tried for real under QEMU (software
  emulation); the page tools' real-browser tests run wherever a Firefox or Chromium is installed, and on CI; nothing has been tried with a real
  model yet beyond milestone 3's checks.
- **Milestone 5 (Shannon v2 on Tauri): next.**

## Working rules

- Keep `betty-core` free of networking and processes (`docs/decisions/0001`). New abilities go in new crates.
- Keep the tool list's order fixed for a session, and tool descriptions short: every word of them is read before the
  model can answer.
- Text a tool returns to the model never names Betty, a model or a vendor, the same as the prompt.
- Nothing a project ships may loosen what Betty does without the person trusting the project (`docs/decisions/0009`).
- Never put a model's, vendor's or the harness's name in the prompt.
- Every change keeps `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` passing,
  on stable and on Rust 1.88 (the version in `Cargo.toml`). CI checks all of these.
- New event fields are fine; removing or renaming one raises `PROTOCOL_VERSION` (`docs/protocol.md`).
- Record significant building choices in `docs/decisions/`.
- Work on a branch and open a pull request to `main`; a maintainer reviews and merges it.
