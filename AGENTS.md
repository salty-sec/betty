# Notes for anyone picking this work up

Read `docs/SPEC.md` first. It holds the design decisions, the done bar for version one, and the milestones in order.
The decisions belong to the maintainers: propose a change in an issue or a pull request rather than making it quietly.

Then read `docs/architecture.md`, which describes the code as it stands, and `BUILDING.md`.

Write documentation for people to read: full sentences that explain what each step does and why. Avoid terse,
agent-style instruction lists.

Betty grew out of earlier experiments with coding agents on local hardware. The lessons that carried over, and the
evidence for each, are listed in `docs/SPEC.md` under "Lessons kept".

## Where the work stands

The milestones are described in `docs/SPEC.md`. The first four are built: the core loop, the clients for any engine,
the features of a coding agent (tools, permissions, sandbox, hooks, skills, MCP, saved sessions), and Betty's own
tools (checks, goals, memory, Python, serial ports, the web, page tools, VMs, looking after servers). What each one
can do is in its page in `docs/`, and what it has been tested with, real models included, in `docs/compatibility.md`.

The fifth, a desktop app, lives in a repository of its own and drives Betty over `docs/protocol.md`. The sixth is
next: subagents across machines, and `betty bench`.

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
- `CONTRIBUTING.md` holds for everybody, coding agents included. A pull request says which AI tools were used and what
  they did; fill in that part of the form truthfully, and never leave it out.
- No personal details in code, docs, tests, commit messages or pull requests: no real names, addresses, machine names
  or home folders. Use invented ones.
