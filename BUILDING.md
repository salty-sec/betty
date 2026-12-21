# Building Betty from source

This guide walks through building Betty on your own machine, from a fresh system to a working `betty` command. It
explains what each step does and why it is needed, so that when something goes differently on your machine you have
enough to work out what to do. If a step fails, the last section lists the problems people are most likely to meet.

Betty is developed and tested on Linux. It should also build on a Mac, though nobody checks that regularly yet.
Windows is not a target.

## What you need

Betty is written in Rust, so the one thing you need is a Rust toolchain: the compiler (`rustc`) and Rust's build
tool and package manager (`cargo`). You also need `git` to fetch the code, and a C compiler and linker, which most
Linux systems already have (on Debian and Ubuntu they come with the `build-essential` package). The C compiler is
needed because one of Betty's dependencies, the cryptography library behind HTTPS (`ring`), has parts written in C
and assembly. Betty does not need OpenSSL or its development headers; `docs/decisions/0006-rustls-for-https.md`
explains why.

Betty needs Rust 1.88 or newer. CI checks that version and the newest stable release, so anything in between should
work too.

You do not need a GPU, a model, or a model server to build Betty or run its tests. The tests use a scripted model
that plays back replies written in advance, and a stand-in server on your own machine that answers in each API's
format with recorded replies.

The sandbox that Betty runs commands in uses features of the Linux kernel itself (Landlock, seccomp and namespaces),
so it needs no extra libraries or packages to build. To work, it needs a kernel with Landlock switched on, which is
Linux 5.13 or newer with `landlock` in its list of security modules; Ubuntu, Debian, Fedora and Arch kernels all have
it, and the ability to make unprivileged user namespaces, which Ubuntu 24.04 and later restrict (step 7 says what to
do). Step 7 below shows how to check. Some tests use Python (a tiny MCP server, a stand-in model server, the python
tool), and are skipped, with a note, on a machine without `python3`.

Milestone 4's tools use programs you may already have; none is needed to build Betty, and each tool is simply not
offered when its program is missing. The tests that need one skip, saying so, without it:

- the syntax checks use `python3`, `node`, TypeScript's `tsc`, `cc` or `gcc`, `rustfmt`, `javac` and `bash`, each
  only for its own language;
- the page tools need a Chromium-family browser (Chromium, Google Chrome, or Playwright's headless shell:
  `npx playwright install chromium-headless-shell`);
- the VMs need QEMU and SSH (`sudo apt install qemu-system-x86 qemu-utils openssh-client`; see `docs/vms.md` for
  Fedora and Arch, and for KVM);
- web search needs a SearXNG you run yourself (`docs/web.md` shows how).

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
conversation in a valid state, that tool calls are sent back exactly as the model wrote them, and so on. The model
clients' tests start a small stand-in server on your own machine (on a free local port) that answers in the wire
format of each API, and check both what Betty sends and how it reads the replies. The tools' tests work on real files
in a temporary folder, and run real commands. The last group runs the `betty` program itself: with the example
scripts, and with a stand-in model server that plays back tool calls, so that whole sessions (approvals, plan mode,
the sandbox, hooks, MCP, going back to an earlier request and carrying a session on) run from end to end. All of them
should pass on a fresh checkout. They need no network beyond your own machine and finish in a few seconds.

The sandbox test is skipped, with a note, on a machine where the sandbox can't start; every other test runs.

CI also checks formatting and lints. To run the same checks yourself before sending a change:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

The first reports any file that isn't formatted the standard way (run `cargo fmt` to fix them). The second runs
Rust's linter and treats every warning as an error, as CI does.

## Step 5: try it with a model server

If you have a model server running, Betty can talk to it. Betty finds out where the server is and what it speaks from
a model profile; it comes with profiles for llama.cpp's server, Strata, Basalt, vLLM, Ollama, and (if you choose)
Anthropic's and OpenAI's cloud APIs. For example, with llama.cpp's server started on its usual port:

```sh
# Start the server first, in another terminal (any GGUF model with a chat template will do):
#   llama-server -m your-model.gguf --jinja --ctx-size 32768 --port 8080

cargo run --release -- ask -p llama-cpp "What is the capital of Norway?"
```

The answer goes to standard output and everything else (the tools the model calls, their results, each model call's
costs) goes to standard error. Leave out the question to hold a conversation, one request per line, with commands
such as `/mode`, `/compact` and `/rewind` between requests (`/help` lists them).

`betty ask` works on the folder it is started in, with Betty's own tools: it can read and search the files there,
run commands, and edit files. In the default mode it asks before changing a file, and it runs commands in the
sandbox, where they can write only inside that folder and the temporary folder and have no network. `README.md`
explains the modes, and `docs/permissions-and-sandbox.md` explains exactly what asks first and why.

To see how well the server keeps to its API, run the conformance checks:

```sh
cargo run --release -- check -p llama-cpp
```

`docs/models.md` explains profiles, every field in them, and what each check does.

To run the same checks CI runs, against llama.cpp's server with a tiny test model that needs no download and no GPU,
run `scripts/conformance-llama-cpp.sh` from the top of the repository. It builds llama.cpp's server first, which
needs `cmake` and a C++ compiler (`sudo apt install cmake build-essential` on Debian and Ubuntu) and takes a few
minutes the first time, and it makes the test model with Python 3 (it needs the `python3-venv` package on Debian and
Ubuntu).

## Step 6: try it without a model server

Betty can also run its whole agent loop against a scripted model, so you can watch a turn happen with no server at
all. Try the example that reads a file, fixes a typo and runs the result:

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

## Step 7: check the sandbox

```sh
cargo run --release -- sandbox
```

This checks that the sandbox can start on your machine and says what it allows. On most Linux systems it answers
that it works, using Betty's own sandbox (Landlock for files, an empty network namespace and a seccomp filter for the
network). You can watch it refuse something:

```sh
cargo run --release -- sandbox -- touch ~/outside-the-project.txt
```

If it says it can't start, or only partly works, it says why. The usual reasons are a kernel without Landlock switched
on, and, on Ubuntu 24.04 and later, AppArmor's restriction on unprivileged user namespaces: the sandbox needs a mount
namespace of its own to make `.git`, `.betty` and `.claude` read-only and hide your session's sockets, so without one
it counts as only partly working, and every command asks before it runs. Betty then tries bubblewrap (`bwrap`), if it
is installed. Allowing user namespaces is a system setting, and your choice: an AppArmor profile for the betty program
that allows `userns`, or `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0` (CI does the latter, so the
sandbox tests run there).

## The layout of the code

The repository is a Cargo workspace: one repository holding several Rust packages that are built together.

- `crates/betty-core` is the heart of Betty: the agent loop and the types around it (messages, events, tools,
  approvals, the session log, the prompt). It deliberately contains no networking and starts no processes, so the
  whole loop can be tested against a scripted model.
- `crates/betty-models` holds the model clients, one for each of the three APIs, together with model profiles and
  the conformance checks.
- `crates/betty-tools` holds Betty's own tools (commands, files, search, the todo list, questions, skills, plan
  mode), the permission modes and rules, the sandbox, hooks and the settings files.
- `crates/betty-mcp` holds the MCP client, which brings in tools from MCP servers, and the MCP server, which offers
  Betty's tools to other programs.
- `crates/betty-checks` holds the checks after each edit and before finishing; `crates/betty-memory` the notebook and
  lasting memory; `crates/betty-web` the web tools; `crates/betty-page` the page tools; `crates/betty-vm` the VMs.
- `crates/betty` is the `betty` command, which wires all of these to your terminal, or to an app over JSON lines.
- `profiles/` holds the model profiles that come with Betty (they are also built into the program).
- `prompts/` holds the system prompt Betty ships with, as plain text.
- `examples/scripts/` holds example scripts for the scripted model.
- `scripts/` holds the conformance run against llama.cpp's server and the tool that makes its test model.
- `docs/` holds the design: `SPEC.md` (the agreed plan), `architecture.md` (how the code fits together),
  `tools.md` (Betty's tools), `permissions-and-sandbox.md`, `settings.md`, `skills-and-hooks.md`, `mcp.md`,
  `models.md` (profiles, the checks and server care), `compatibility.md` (engines tried), `checks.md`, `memory.md`,
  `python-and-serial.md`, `web.md`, `pages.md`, `vms.md`, `protocol.md` (what an app reads and
  sends), `session-log.md`, `scripts.md`, and `decisions/` (why the big choices were made).

## When something goes wrong

**`cargo: command not found`.** The shell can't see Rust yet. Open a new terminal after installing, or run
`source "$HOME/.cargo/env"`.

**`error: linker 'cc' not found`, or `ring` fails to build.** Rust needs a C linker to produce the final program, and
the `ring` library needs a C compiler. On Debian or Ubuntu, install both with `sudo apt install build-essential`; on
Fedora, `sudo dnf install gcc`.

**`betty ask` or `betty check` says it couldn't reach the model server.** Check that the server is running and that
the profile's `base_url` has the right port (`curl http://127.0.0.1:8080/v1/models` should answer). Requests to your
own machine never go through a proxy, but a server on another machine is reached through `HTTPS_PROXY` or
`HTTP_PROXY` if one is set; set `NO_PROXY` to that machine's address if it shouldn't be.

**The profile "needs an API key in the environment variable ...".** Cloud profiles read their key from an
environment variable, never from the file. Set it (for example `export ANTHROPIC_API_KEY=...`) in the terminal you run
Betty from.

**An error saying a package requires a newer `rustc`.** Your Rust is older than 1.88. With `rustup`, run
`rustup update`; with a system package, install a newer one or switch to `rustup`.

**Downloads from crates.io fail.** The first build needs internet access to fetch dependencies. Behind a company proxy
or firewall, set the usual `HTTPS_PROXY` variable, and if the proxy uses its own certificate, point Cargo at it with
`CARGO_HTTP_CAINFO=/path/to/certificate.pem`.

**`git clone` asks for a password or says the repository doesn't exist.** While the repository is private, GitHub
answers "not found" to anyone without access. Make sure your account has been given access and that `git` is signed
in to it.

**`betty sandbox` says the sandbox can't start.** It says why. "This kernel doesn't have Landlock switched on" means
the kernel is older than 5.13, or was built or booted without Landlock in its list of security modules (check with
`cat /sys/kernel/security/lsm`). Installing bubblewrap (`sudo apt install bubblewrap`) gives Betty a second way to
build the sandbox. "It only partly works" means the kernel's Landlock is too old (before Linux 6.2) or user namespaces
aren't allowed; on Ubuntu 24.04 and later, AppArmor restricts them unless a profile allows it (step 7). Changing any
of this is a system setting, and your choice: Betty works without a full sandbox, asking before every command.

**A test fails on a fresh checkout.** That shouldn't happen, and it's worth reporting. Run `cargo test -- --nocapture`
to see the full output, and include it with your system and `cargo --version`.
