# Work checks

Betty checks the model's work while it works, rather than after it says it is done. There are two checks, and both
run by themselves: nobody approves them, and the model doesn't call them.

- **After each edit**, the file the model wrote or edited is read by its language's parser, and any syntax errors
  are added to the result of that `write` or `edit` call. The model sees them at once, while the change is still in
  front of it, instead of three steps later when a build fails. A web page is loaded in a browser, when the page
  tools are available, and its console errors, uncaught exceptions and failed loads are reported the same way.
- **When the model finishes** (it answers without calling a tool), if it changed the project's files since the
  project's own check (its tests: `cargo test`, `npm test` and so on) last ran and passed, it is sent back to run
  the check and fix what fails.

The code is in the `betty-checks` crate. Both checks are hooks (see `skills-and-hooks.md`), so they sit alongside
any hooks of your own.

## After each edit

After a successful `write` or `edit`, the file is checked by the program for its language. When it parses, the model
is told nothing. When it doesn't, the model reads a short note under the tool's result, such as:

```text
Syntax check (python): src/app.py:12:5: '(' was never closed. Fix it before going on.
```

With more than one error, each is listed on its own line as `file:line:column: message`, at most 20 of them. Paths
are relative to the project.

| Files | Checked with | How |
| --- | --- | --- |
| `.py`, `.pyi`, scripts with a `python` `#!` line | `python3` | The `ast` module parses the file. Nothing is imported or run, no bytecode is written, and Python starts isolated (`-I`), so nothing from the project is on its import path. |
| `.js`, `.mjs`, `.cjs`, scripts with a `node` `#!` line | `node` | `node --check`, which parses and stops. A `.js` file with `import` or `export` statements is read as an ES module, fed on standard input with `--input-type=module` (see below). A `.js` file holding JSX is read with the TypeScript parser. |
| `.ts`, `.mts`, `.cts`, `.tsx`, `.jsx` | the TypeScript compiler, run by `node` | The compiler's own parser (`ts.createSourceFile`) reads the file and its parse errors are reported. Type errors and imports that don't resolve are not syntax errors, and aren't reported. |
| `.c`, `.h` | `cc` (or `gcc`, `clang`) | `cc -fsyntax-only` with `-I` for the file's folder and the project's `include/`, `src/` and `inc/` folders. A header that still can't be found is looked for in the project. Errors in files outside the project are left out, since the compiler quotes what it complains about and those files aren't the model's to read. |
| `.cpp`, `.cc`, `.cxx`, `.hpp` and the like; a `.h` that is C++ | `c++` (or `g++`, `clang++`) | The same, as C++. A `.h` file is read as C++ when it uses C++ syntax, or when its folder has C++ sources and no C ones. |
| `.rs` | `rustfmt` | The file's text is fed to `rustfmt --edition <edition> --emit stdout` on standard input, so the file is read alone and its `mod` lines aren't followed. The edition comes from the nearest `Cargo.toml` (following `edition.workspace = true`), 2021 when none says. Only parse errors are reported; nothing is written. |
| `.java` | `javac` | Stopped after parsing (see below). Nothing is written next to the source. |
| `.sh`, `.bash`, scripts with a shell `#!` line, `.bashrc` and friends | the script's own shell | `bash -n` (or `sh -n`, `zsh -n`, `ksh -n`), which reads without running. A `#!/bin/sh` script is read by the system's `sh` (dash on Debian and Ubuntu), the shell that will run it. |
| `.json` | built in | Parsed in Betty itself. `tsconfig*.json`, `jsconfig*.json`, `.vscode/*.json`, dev container files and a few others allow comments and trailing commas by convention, so those are blanked out first. |
| `.html`, `.htm` | the page tools' browser | Loaded, and console errors, uncaught exceptions and failed loads are reported. Only when the page tools are available. A page that hasn't finished loading after 20 seconds is reported too, since a script on it may be stuck. |

Other files are left alone.

### Nothing the project contains is run

These checks run without anyone approving them, after every edit, so none of them may run the project's code on
the machine. Every check but one only parses. The exception is the HTML page check: loading a page in a browser runs
the page's own scripts, as opening it would. They run inside the page tools' browser, under its rules for what a
page may do (`pages.md`): the page may load only files inside the project, never an address on this computer
(whatever the settings say), and nothing on the internet unless the person has set `[pages] allow_external = true`;
if the page moves itself outside the project, that is reported as a problem and nothing from there is kept. The check
gives up after 20 seconds. The other checks:

- no imports (Python's `ast`, not `import`; Node's `--check`, not running the file);
- no annotation processors (`javac -proc:none`) and no compiler plugins (no flags are taken from the project's build
  files, since some, such as `-fplugin`, would load the project's code);
- no build scripts (`rustfmt` reads the one file, not `cargo`); `rustfmt` even runs outside the project folder,
  because `rustup` would otherwise pick a toolchain from the project's `rust-toolchain.toml`, which can name one to
  download or a program to run;
- no programs found inside the project, unless you trust the project (see `settings.md`). That means the TypeScript
  compiler in the project's `node_modules`: loading it is running a script that came with the project. In a
  trusted project, the nearest `node_modules/typescript` is used first, since it matches the syntax the project uses.
  Otherwise, the copy that `tsc` on your `PATH` belongs to is used (links are followed, so a global npm install is
  found), then a global `node_modules` next to `node`;
- `BASH_ENV` and `ENV` are cleared for shell checks, so a shell reads nothing but the script.

Each checker runs in a process group of its own with its standard input closed (or fed the file's text), with 20
seconds to finish. One that runs longer is killed along with everything it started, and the file is left unchecked.
Output is capped at 256 KB per stream.

### Only syntax errors

The checks report mistakes in the text itself, not mistakes that only a full build can judge. A full build knows
things the check doesn't: the class path, the macros the build defines, generated headers, the libraries it links.
Reporting what looks wrong without them would send the model off to "fix" code that is fine. So:

- **Java.** With nothing on the class path, a normal file is full of "cannot find symbol" and "package does not
  exist". `javac` has hidden options that stop it after parsing: `-XDshould-stop.ifError=PARSE` and
  `-XDshould-stop.ifNoError=PARSE` (JDK 9 and newer; the JDK 8 names, `-XDshouldStopPolicyIfError` and
  `-XDshouldStopPolicyIfNoError`, are passed too, and javac ignores `-XD` options it doesn't know). With them, javac
  21 reports `illegal start of expression` for `int x = ;` but nothing for a file full of unknown classes, unknown
  methods and type errors, which is exactly what is wanted. As a safety net for a javac that ignores them, errors
  from looking names up ("cannot find symbol", "does not exist", "incompatible types", "should be declared in a file
  named" and the like) are dropped. `-implicit:none` stops javac compiling other files it finds, `-d` sends anything
  it writes to a private temporary folder that is removed afterwards, and `-Xmaxerrs 20` keeps the list short.
- **C and C++.** `-fsyntax-only` does check names and types as well as the text. Errors about names and types
  ("undeclared", "unknown type name", "implicit declaration", "was not declared in this scope", "no member named",
  "too few arguments" and the like) and `#error` lines are dropped, for the reasons above. A header that can't be
  found anywhere in the project means the file couldn't be fully checked; that isn't reported to the model as a
  syntax error, and you are told once.
- **TypeScript.** Only the parser's errors (`parseDiagnostics`) are used. No type checking is done.
- **Rust.** `rustfmt` parses but doesn't resolve names or check types.

### A JavaScript detail

Node 22 and newer guess that a `.js` file with `import` or `export` in it is an ES module when `package.json` has no
`"type"`. With `--check`, that guess makes Node report success without reading the file as a module at all, so a
broken module passed. Such a file is therefore fed to `node --input-type=module --check` on standard input instead,
which reads it properly. The test is a static `import` or `export` statement (or `import.meta`) at the start of a
line; `import(...)` and CommonJS's `exports.x = ...` don't count.

### When a checker isn't installed

The check for that language is skipped. The model is told once a session, in one line, that files in that language
go unchecked, so it doesn't take silence for a clean result. You are told once as well (the app shows it as a
notice), with what is missing. The same goes for pages when the page tools can't load one. A file that couldn't be
fully checked for another reason (larger than 5 MB, a header not found, a checker that gave up) is mentioned to you,
not to the model.

## When the model finishes

The project's check is a command, such as `cargo test`. If the model has changed a file in the project since that
command last ran and passed, then when it tries to finish it is sent back with a message such as:

```text
The project's check (`cargo test`) hasn't run since your last change. Run it and fix what fails before you finish.
```

If the last run failed, the message says so instead. If the check was run with its output piped into something else
(`cargo test 2>&1 | tail`), its exit code was lost; its output is read for the usual signs of passing or failing
(`test result: ok.`, `12 passed`, `FAILED`, a traceback, `make: ***`), and if neither shows, the model is asked to run
it again without the pipe.

### Finding the check

With `finish = "auto"` (the default), the check is worked out from the files at the project's root, and looked for
again each time, so a project created during the session is found. The first that applies wins:

| The project has | The check is |
| --- | --- |
| `Cargo.toml` | `cargo test` |
| `package.json` with a `test` script that isn't npm's placeholder | `npm test` (`pnpm test`, `yarn test` or `bun run test` when that tool's lock file is there) |
| pytest set up in `pyproject.toml`, `setup.cfg`, `tox.ini` or `pytest.ini`, or a `conftest.py` | `pytest` |
| `go.mod` | `go test ./...` |
| a `Makefile` with a `check` target, or else a `test` target | `make check` or `make test` |

When nothing applies, there is no finish check. You can name the command yourself instead (below).

### What counts

- **A change** is a successful `write` or `edit` to a file inside the project. A call that failed, a file outside the
  project, and prose don't count: running a long test suite after fixing a typo in the readme would waste your time.
  Prose is a `.md`, `.markdown`, `.rst`, `.adoc` or `.org` file, or a file named exactly `README`, `LICENSE`,
  `LICENCE`, `COPYING`, `AUTHORS`, `CONTRIBUTORS`, `CONTRIBUTING`, `CHANGELOG`, `CHANGES`, `NEWS`, `NOTES` or `TODO`
  (or `LICENSE-MIT` and the like) with no extension or `.txt`. The whole name is compared, so `todo.rs`, `notes.py`
  and `readme_gen.py` are code and do count; so does any file with an extension other than those. (A project whose
  tests read its prose, such as Rust doctests pulled in from the readme, is the rare exception.)
  Changes made by commands can't be seen, so they don't count either.
- **A run** is a `bash` call whose command runs the check: it contains the check as whole words (`cargo test -p
  core` and `cd app && npm test` both run it; so do `npm run test` and `npm t` for `npm test`, and `bash -c 'cargo
  test'`). Merely mentioning the check doesn't count: inside quotes (`git commit -m "run cargo test"`), after a
  program that only shows or searches text (`echo`, `grep`, `cat`, `git` and the like), after a `#`, or with an option
  that tests nothing (`--no-run`, `--help`, `--collect-only`, `--list`). A run passes when the `bash` call succeeds
  and nothing after the check in the command could hide its exit code (a pipe without `set -o pipefail`, `;`, `||`,
  `&`, a new line); otherwise the output is read, as above. A run started with `background` doesn't count, since how it
  ends isn't known when it starts; the model is expected to run the check in the foreground.

The model is sent back at most twice for the same state of things. After that it is left to explain itself: some
failures can't be fixed from inside the session (a test that needs the network, one that was failing before the
session began), and sending it back again and again would help no one. A new change or a new run starts the count
again. A session in which nothing was changed is never sent back.

## Settings

```toml
[checks]
# Check each file's syntax after a write or an edit (and load web pages, when the page tools are available).
syntax = true
# The finish check: "auto" (find the project's check, the default), "off", or a command of your own.
finish = "auto"
# finish = "make ci"
```

A project's own settings may set these too, like any other setting.

## Installing the checkers

Every checker is optional. Install the ones for the languages you work in.

| Checker | Ubuntu and Debian | Fedora | Arch |
| --- | --- | --- | --- |
| Python | `sudo apt install python3` | `sudo dnf install python3` | `sudo pacman -S python` |
| JavaScript | `sudo apt install nodejs` | `sudo dnf install nodejs` | `sudo pacman -S nodejs` |
| TypeScript (also needs Node) | `sudo npm install -g typescript` | `sudo npm install -g typescript` | `sudo pacman -S typescript` |
| C | `sudo apt install gcc` | `sudo dnf install gcc` | `sudo pacman -S gcc` |
| C++ | `sudo apt install g++` | `sudo dnf install gcc-c++` | `sudo pacman -S gcc` |
| Rust | `rustup component add rustfmt` (or `sudo apt install rustfmt`) | `rustup component add rustfmt` (or `sudo dnf install rustfmt`) | `rustup component add rustfmt` (or `sudo pacman -S rust`) |
| Java | `sudo apt install default-jdk-headless` | `sudo dnf install java-21-openjdk-devel` | `sudo pacman -S jdk-openjdk` |
| Shell | bash and dash are already there | bash is already there | bash is already there |

zsh and ksh scripts need `zsh` or `ksh` installed. On a Mac, `xcode-select --install` provides `cc`, `c++` and
Python, `javac` comes with any JDK, and Node, TypeScript and rustfmt install the same way as on Linux.

## Limits

- Python is parsed by the `python3` on your `PATH`: syntax newer than that Python (generic functions from 3.12 on an
  older one, say) is reported as an error.
- Python and Node report only the first syntax error in a file.
- The C and C++ check uses no flags from the project's build, so code that only parses with a particular `-std=` or
  `-D` can be misread; such errors are usually about names and are dropped, but not always.
- A `.h` file's language is a guess.
- Files larger than 5 MB aren't checked.
- Pages are checked only when the page tools are available, and only for errors the browser reports while loading.
- The finish check can't see changes made by commands (a code generator, `sed -i`), and it trusts the check command:
  `cargo test -p one_crate` counts as a run of `cargo test`.
