# Betty's tools

These are the tools Betty gives the model in `betty ask`, in the order the model sees them. The order never changes
during a session, so that a local server's cache of what it has already read keeps matching. Each description the
model reads is kept short on purpose: on local hardware, every word of the opening prompt is time spent before the
model can answer (the thirteen tools below come to about 1,500 tokens together with the system prompt).

Tools from MCP servers come after these, named `mcp__<server>__<tool>` (see `mcp.md`).

Whether a tool runs at once or asks first is decided by the permission mode and the person's rules, not by the tool;
`permissions-and-sandbox.md` explains how. Below, "changes things" means the tool goes to the permission policy
before it runs, and "only looks" means it never needs approval.

## Running commands

**`bash`** runs a shell command in the working folder and returns its output (standard output and standard error
together, in the order they arrived) and, when it fails, its exit code. Arguments: `command`, `timeout` (seconds,
120 by default, at most 600) and `background`. Changes things.

- Each call starts fresh in the working folder: a `cd` in one call doesn't carry over to the next.
- Commands run in the sandbox unless the person has switched it off (see `permissions-and-sandbox.md`). When a
  command fails in a way the sandbox causes ("permission denied" while writing outside the project, or no network),
  the result says so, so the model can ask for what it needs instead of trying the same thing again.
- Each command gets a process group of its own. When it times out or the person stops the turn, the whole group is
  asked to stop (SIGTERM) and, half a second later, killed (SIGKILL). When the shell finishes, anything it left
  running in the background is killed straight away. A group is never signalled once its first process has been
  waited for and everything in it has gone, because the system may have given its number to someone else; the
  comment on `Group` in `shell.rs` explains the reasoning.
- Tools that page or colour their output are told not to (`PAGER=cat`, `NO_COLOR=1`, `TERM=dumb`).
- With `background`, the command starts and the call returns at once with an id such as `job1`. This is for servers
  and other things that keep running.

**`bash_output`** returns what a background command has printed since the model last asked, and whether it is still
running. Without an `id`, it lists the background commands. Only looks.

**`bash_stop`** stops a background command and everything it started, the same way: SIGTERM, then SIGKILL after half a
second if it is still running. A command that has already finished is left alone. When the session ends, every
background command still running is stopped (`Jobs::stop_all`, which is safe to call more than once, and
`Jobs::stop_all_and_wait` before the program exits). Doesn't ask, since it only stops what the model itself started.

## Files

**`read`** reads a file. Text comes back with line numbers (`offset` and `limit` read part of a long file; 2,000 lines
at most by default, and lines longer than 2,000 characters are cut). A picture (PNG, JPEG, GIF or WebP, recognised by
its first bytes rather than its name) comes back as a picture, for a model that can see; a model that can't gets a
short note in its place, and a picture over 5 MB is refused. A folder lists its entries. A binary file is refused, with
its size, and so is a text file over 20 MB (the model is pointed to `grep` or `bash` for part of it). Only regular files
are read: a device such as `/dev/zero`, a pipe or a socket is refused rather than read for ever. Only looks.

**`write`** writes a whole file, creating it and its folders, or replacing it. Changes things.

**`edit`** changes part of a file by replacing exact text: `old_text` must appear in the file exactly once, unless
`replace_all` is set. The result shows the lines around the change, so the model can see what it did without reading
the file again. When `old_text` isn't found, the error says the likeliest reason: the text is there with different
spacing, or its first line is there but the lines after it differ (with the line number to look at). Line ends are
kept as the file has them: `old_text` is looked for exactly as given first, and then with every `\r\n` read as `\n`,
so a model writing `\n` still matches a file written on Windows or one that mixes the two; the replacement takes the
line ends of the text it replaces. Changes things.

`write` and `edit` change the file a path really leads to: symbolic links are followed, including one whose target
doesn't exist yet, and that real path is what the permission rules judge. So `notes -> ~/.ssh/authorized_keys` in the
project counts as a change outside the project, and a link into `.git/` or Betty's settings asks like any change
there. The file is then opened without following a link at the end of the path, so a link that appears after the
check (a command running in the background can make one) is refused rather than written through. Devices, pipes and
sockets are refused too.

`write` and `edit` share two guards and a record:

- **Read before you change.** An existing file can only be changed after it has been read in this session. A model
  that changes a file it hasn't seen tends to write over what was there.
- **Nothing changed behind your back.** If the file changed on disk after the model read it (the person saved it in
  their editor, or a command rewrote it), the change is refused and the model is asked to read it again, rather than
  writing over someone else's work. A change is noticed by the file's length, its inode, the time it last changed and a
  hash of its content, so it is caught even where the file system keeps times only to the second.
- **Undo.** Before a tool first changes a file in a turn, the file's old content is kept in memory. Going back to an
  earlier request with `/rewind` or `/undo` puts the files back as they were. Changes made by commands (`git` included) can't be
  put back this way, because Betty can't see inside a command; the rewind says so.

## Searching

**`glob`** finds files by name with a pattern such as `**/*.rs` or `src/**/test_*.py`, newest first. `*` and `?` stay
within one folder and `**` crosses folders, so `src/*.rs` finds `src/main.rs` but not `src/a/b.rs`. A pattern with no
folder in it (`*.rs`) matches at any depth. Only looks.

**`grep`** searches file contents with a regular expression (Rust's regex syntax). By default it shows each matching
line with its file and line number; `context` adds lines before and after, `output: "files"` lists only the files,
`output: "count"` counts matches per file, `glob` limits the files searched (a pattern read the same way as `glob`'s,
against the path below the folder searched), `ignore_case` does what it says, and
`limit` caps the results (200 by default). Only looks.

Both walk the project the way git sees it: files that `.gitignore` leaves out (build output, `node_modules`,
downloaded dependencies) are skipped, as is the `.git` folder. Binary files and files over 4 MB aren't searched.

## Working with the person

**`todo`** keeps the model's own list of steps for work with several of them. The model sends the whole list each
time, each item `pending`, `in_progress` or `done`, so the list always says where things stand. The person sees it in
the tool's result, and with `/todos`. Only talks.

**`ask_user`** asks the person a question, with the likely answers as `options` (and `multiple` when more than one may
be picked). The person can always answer in their own words. When nobody is there to ask (Betty was run from a
script), the model is told the question went unanswered. Only talks, so plan mode allows it.

**`exit_plan_mode`** hands a finished plan to the person in plan mode. They can let the work start, either asking
before each change (the default mode) or letting changes to files in the project go ahead (the accept-edits mode), or
send the model back to keep planning, with what to change. Outside plan mode it says there is nothing to leave.

## The repository

**`git`** runs the git commands that change the repository (`add`, `commit`, `switch`, `merge`, `push` and the like),
which a command in the sandbox can't, because `.git` is read-only there. Its one argument, `command`, is what comes
after `git` in a terminal; several commands can follow each other with `&&`. There is no shell behind it, only a list of
subcommands is let through, and options that start a program are refused. Changes things, and asks first except in a
worktree of the session's own. It is offered when git is installed. `git.md` explains it, and the worktrees.

## Skills

**`skill`** loads a skill's instructions. It is only offered when skills are found, and its description lists each
skill's name and what it is for. See `skills-and-hooks.md`.

## Milestone 4's tools

These come after the tools above, in this order, each only where it can work on this machine (`[tools] disabled` in
the settings leaves any of them out, for a shorter opening):

| Tool | What it does | Asks first? | Page |
| --- | --- | --- | --- |
| `notebook` | The model's working notes for this session, kept through compaction | No | `memory.md` |
| `memory` | Lasting notes for the user and the project, read at the start of each session | No | `memory.md` |
| `python` | One Python interpreter per session that keeps its state, in the sandbox (offered when Python is installed) | Like `bash` | `python-and-serial.md` |
| `web_search` | Search through your SearXNG (offered when one is set) | Yes | `web.md` |
| `web_get` | Read a web page as text | Yes | `web.md` |
| `look_at_page`, `read_page` | A picture of a project page or local server's page, or its text with numbered elements (offered when a browser is found) | No | `pages.md` |
| `click`, `type` | Act on that page | Yes | `pages.md` |
| `vm`, `vm_run` | Throwaway Ubuntu VMs, and commands in them (offered when QEMU is installed) | No: nothing of yours changes | `vms.md` |
| `vm_get` | Copy a file out of a VM into the project | Like `write` | `vms.md` |
| `vm_internet` | Switch a VM's internet on or off | Yes | `vms.md` |
| `serial` | Serial ports, every byte logged (offered when a port is found, or `[serial] always = true`) | Yes | `python-and-serial.md` |

The checks after each edit add no tool: they add a note to the result of `write` and `edit` when the file has a
syntax error, and send the model back to work when it tries to finish without running the project's check. See
`checks.md`.

The loop also notices a model repeating itself: the same call, with the same arguments, made a third time in one
request runs with a note asking for another approach, and a fifth time doesn't run.
