# Skills and hooks

## Skills

A skill is a folder of instructions for one kind of task, which the model loads when it needs them. Betty reads
skills in the open Agent Skills format, the same format Claude Code uses, so skills written for one work with the
other.

A skill is a folder holding a `SKILL.md`, which starts with a short header:

```markdown
---
name: release-notes
description: Write release notes from the git log, in this project's style. Use when asked for release notes.
---

# Writing release notes

1. Run `git log --oneline` since the last tag.
2. Group the changes as in template.md, in this folder.
...
```

The `description` matters most: it is what the model reads when deciding whether a skill fits the task, so it should
say what the skill does and when to use it. A skill with no description is left out, and Betty says so. Other files
in the folder (templates, examples, scripts) can be referred to by name; when a skill is loaded, the model is told
the folder's path and the files in it.

Betty looks for skills in these folders, and a skill found earlier in the list wins over one of the same name later
(names are compared without regard to case):

1. `~/.config/betty/skills/` (or `$XDG_CONFIG_HOME/betty/skills/`, when that is an absolute path; a relative one is
   ignored);
2. `~/.claude/skills/`;
3. `.betty/skills/` in the project;
4. `.claude/skills/` in the project.

Your own skills come first on purpose. A skill is instructions the model follows, so a repository you clone mustn't be
able to replace a skill you rely on with its own under the same name. When a project's skill is left out this way,
Betty tells you which one and why.

Only each skill's name and description go into the opening prompt, inside the description of the `skill` tool. The
model loads a skill's instructions by calling that tool. The lab found that skills only work this way: instructions
that wait in the prompt to be remembered get forgotten, while a tool in the list gets used (2026-11-06). It also
keeps the opening prompt short. With no skills, the `skill` tool isn't offered at all. `/skills` lists the skills
found.

## Hooks

A hook is a command of your own that Betty runs at a set point in a turn: to check a command before it runs, to
format a file after it is edited, to make sure the tests ran before the model says it is done. Hooks are set up in
the settings (see `settings.md`):

```toml
# Block any command that deletes with rm -rf.
[[hooks]]
event = "before_tool"
tools = "bash"
command = "grep -q 'rm -rf' && { echo 'rm -rf is not allowed here; delete files one by one' >&2; exit 2; } || exit 0"

# Format Rust files after every change.
[[hooks]]
event = "after_tool"
tools = "edit|write"
command = "cargo fmt --quiet"

# Don't let the model finish while the tests fail.
[[hooks]]
event = "finish"
command = "cargo test --quiet >/dev/null 2>&1 || { echo 'The tests fail; fix them before finishing.' >&2; exit 2; }"
timeout = 300
```

The events are:

| Event | When it runs | Exit code 2 means |
| --- | --- | --- |
| `before_tool` | after a call's arguments are checked, before anyone is asked to approve it | don't run the call; the model is told why |
| `after_tool` | after a call has run | (what the hook printed on standard error is added to the result) |
| `finish` | when the model answers without calling a tool | send the model back to work, with what the hook printed |
| `compact` | after the conversation is replaced by a summary | (nothing) |

`tools` limits `before_tool` and `after_tool` to some tools, by name: several names can be joined with `|`, and `*`
matches any run of characters (`mcp__*`). Without `tools`, a hook runs for every tool.

Each hook runs with `sh -c` in the project folder, and gets the details as one JSON object on its standard input:

```json
{"event": "after_tool", "tool": "edit", "args": {"path": "src/main.rs", "old_text": "...", "new_text": "..."},
 "output": "Changed src/main.rs at line 12. ...", "is_error": false,
 "cwd": "/home/me/project", "session": "20261220-162149"}
```

`before_tool` gets `tool` and `args`; `after_tool` adds `output` and `is_error`; `finish` gets `final_text`, the
model's last words; `compact` gets `summary`. The environment variable `BETTY_HOOK_EVENT` also names the event.

What the exit code means follows Claude Code, so hooks written for one work with the other:

- **0**: carry on. For `after_tool`, anything the hook printed on standard output is added to what the model sees.
- **2**: for `before_tool`, block the call; for `finish`, send the model back to work. Either way, the model is told
  what the hook printed on standard error (or standard output, if it printed nothing on standard error).
- **anything else**: the hook went wrong. You are told; the turn carries on as if the hook weren't there.

A hook has 60 seconds unless `timeout` (in seconds) says otherwise. The time covers everything: handing over the input,
reading what the hook prints, and waiting for it to end, so a hook that never reads its input or prints a lot first
can't hold the turn up past it. A hook still running at the limit is killed with everything it started (each hook runs
in a process group of its own). Only the first 64 KB of what a hook prints on each of standard output and standard
error is kept; the rest is read and dropped. Something a hook leaves running in the background after it has finished
is left alone, but Betty doesn't wait more than a second for it to let go of the hook's output. Hooks can send the
model back to work at most three times in one turn, so two hooks that disagree can't keep a turn going forever.

Hooks run outside the sandbox, with your own access, because they are your programs. For the same reason, a
project's own hooks only run when you trust the project (see `settings.md`).
