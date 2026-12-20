# Building Betty from source

This guide walks through building Betty on your own machine, from a fresh system to a working `betty` command. It
explains what each step does and why it is needed, so that when something goes differently on your machine you have
enough to work out what to do. If a step fails, the last section lists the problems people are most likely to meet.

Betty is developed and tested on Linux. It should also build on a Mac, though nobody checks that regularly yet.
Windows is not a target.

## What you need

Betty is written in Rust, so the one thing you need is a Rust toolchain: the compiler (`rustc`) and Rust's build
tool and package manager (`cargo`). You also need `git` to fetch the code, and a C linker, which almost every Linux
system already has (on Debian and Ubuntu it comes with the `build-essential` package).

Betty needs Rust 1.88 or newer. CI checks that version and the newest stable release, so anything in between should
work too.

You do not need a GPU, a model, or a model server to build Betty or run its tests. The tests use a scripted model
that plays back replies written in advance.

## Step 1: install Rust

The usual way to install Rust is `rustup`, the official installer. It puts the toolchain in your home folder, so it
needs no administrator rights, and it makes updating later a single command. Run this and accept the defaults:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

When it finishes, open a new terminal (or run `source "$HOME/.cargo/env"`) so that `cargo` is on your path, then
check it worked:

```sh
cargo --version
```

If your system's package manager offers Rust, that works as well, as long as the version is 1.88 or newer. The
repository includes a `rust-toolchain.toml` file, which tells `rustup` to use the current stable Rust together with
`rustfmt` (the formatter) and `clippy` (the linter); if you installed with `rustup`, the first build fetches those by
itself.

## Step 2: get the code

```sh
git clone https://github.com/salty-sec/betty.git
cd betty
```

While the repository is private, cloning needs a GitHub account that has been given access, signed in through `git`
(for example with the GitHub command line tool, `gh auth login`).

## Step 3: build

```sh
cargo build
```

The first build downloads Betty's dependencies from crates.io, Rust's package registry, and compiles them, which
takes a minute or two. The exact versions are pinned in `Cargo.lock`, so everyone builds the same thing. Later builds
only recompile what changed and take seconds.

This makes a debug build, which compiles quickly and is what you want while working on Betty. The program ends up at
`target/debug/betty`.

For a build to use day to day, ask for a release build:

```sh
cargo build --release
```

This takes longer, because it optimises the whole program at once, and produces a smaller, faster program at
`target/release/betty`. You can copy that one file anywhere on your path; it needs nothing else to run.

## Step 4: run the tests

```sh
cargo test
```

This runs every test in the workspace. Most of them drive the agent loop against the scripted model and check what
it did: that tool results go back to the model, that changes wait for approval, that stopping a turn leaves the
conversation in a valid state, that tool calls are sent back exactly as the model wrote them, and so on. The rest run
the `betty` program itself with the example scripts. All of them should pass on a fresh checkout. They need no
network and finish in a second or two.

CI also checks formatting and lints. To run the same checks yourself before sending a change:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

The first reports any file that isn't formatted the standard way (run `cargo fmt` to fix them). The second runs
Rust's linter and treats every warning as an error, as CI does.

## Step 5: try it

Betty can't talk to a real model yet; the model clients arrive in milestone 2. What it can do already is run its
whole agent loop against a scripted model, so you can watch a turn happen. Try the example that reads a file, fixes a
typo and runs the result:

```sh
cargo run -- script examples/scripts/read-and-fix.json
```

The scripted model "decides" to edit a file. Because that tool changes things, Betty stops and asks you first. Type
`y` and press Enter to allow it, or just press Enter to refuse and see how the refusal is passed back to the model.
Nothing on your machine is touched either way: the tools in a script are scripted too, and only hand back text
written in the script.

A few variations worth trying:

```sh
# Say yes to everything without being asked.
cargo run -- script examples/scripts/read-and-fix.json --yes

# Print every event as a line of JSON, the way an app such as Shannon v2 will read them.
cargo run -- script examples/scripts/read-and-fix.json --yes --jsonl

# Keep a session log of the turn in a folder.
cargo run -- script examples/scripts/read-and-fix.json --yes --log-dir sessions

# Show the system prompt Betty would send from this folder, and its rough size in tokens.
cargo run -- prompt
```

`docs/scripts.md` explains how to write your own scripts.

## The layout of the code

The repository is a Cargo workspace: one repository holding several Rust packages that are built together.

- `crates/betty-core` is the heart of Betty: the agent loop and the types around it (messages, events, tools,
  approvals, the session log, the prompt). It deliberately contains no networking and starts no processes, so the
  whole loop can be tested against a scripted model.
- `crates/betty` is the `betty` command, which wires the core to your terminal.
- `prompts/` holds the system prompt Betty ships with, as plain text.
- `examples/scripts/` holds example scripts for the scripted model.
- `docs/` holds the design: `SPEC.md` (the agreed plan), `architecture.md` (how the code fits together),
  `protocol.md` (the events an app reads), `session-log.md`, `scripts.md`, and `decisions/` (why the big choices were
  made).

## When something goes wrong

**`cargo: command not found`.** The shell can't see Rust yet. Open a new terminal after installing, or run
`source "$HOME/.cargo/env"`.

**`error: linker 'cc' not found`.** Rust needs a C linker to produce the final program. On Debian or Ubuntu, install
it with `sudo apt install build-essential`; on Fedora, `sudo dnf install gcc`.

**An error saying a package requires a newer `rustc`.** Your Rust is older than 1.88. With `rustup`, run
`rustup update`; with a system package, install a newer one or switch to `rustup`.

**Downloads from crates.io fail.** The first build needs internet access to fetch dependencies. Behind a company proxy
or firewall, set the usual `HTTPS_PROXY` variable, and if the proxy uses its own certificate, point Cargo at it with
`CARGO_HTTP_CAINFO=/path/to/certificate.pem`.

**`git clone` asks for a password or says the repository doesn't exist.** While the repository is private, GitHub
answers "not found" to anyone without access. Make sure your account has been given access and that `git` is signed
in to it.

**A test fails on a fresh checkout.** That shouldn't happen, and it's worth reporting. Run `cargo test -- --nocapture`
to see the full output, and include it with your system and `cargo --version`.
