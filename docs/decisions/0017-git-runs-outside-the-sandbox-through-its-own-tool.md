# 0017: Git that writes goes through a tool of its own, and a session can have a worktree

Decided 2026-12-24. This replaces what [0012](0012-the-sandbox-keeps-commands-from-what-runs-later.md) says under "What
it costs" about git that writes: the rest of that record stands.

## What

- A **`git` tool** runs the git commands that change a repository. It runs them outside the sandbox, without a shell,
  from a list of subcommands, and refuses options that start a program. The permission policy asks the person first.
- **No hook runs outside the sandbox.** The repository's `pre-commit` check runs inside it, before a commit. Other hooks
  don't run, and the model is told so.
- `betty ask --worktree` works in a **git worktree** on a branch of its own. Worktrees are kept in Betty's data folder
  (`~/.local/share/betty/worktrees`), not in the project.
- `betty worktree` and `betty git` bring the work back and say how things stand, for people and for apps.

`docs/git.md` describes all of it.

## Why

A model that finishes a piece of work and can't commit it leaves the person with one large pile of changes, or in full
access, which is a high price for a commit. The `.git` folder can't simply be made writable in the sandbox: a command
runs there without asking, and a hook or a setting it left behind would run later, outside, with all the person's rights.

Several sessions on one project get in each other's way, and in the person's. A worktree is git's own answer to that. It
costs a checkout rather than a copy of the whole repository.

## What was weighed

- **Letting one command out of the sandbox after a question.** A shell line can do anything, so the person would have to
  read each one closely. A list of git's own words is easier to judge, and the question can say what is at stake.
- **Running all of the repository's hooks.** People expect a commit to be checked, so `pre-commit` runs. But hooks are
  often scripts in the project (husky, for one), which the model can edit. Run outside, they would be a way around the
  sandbox. `pre-push` and `commit-msg` could run inside as well later, if people miss them.
- **Worktrees inside the project** (`.betty/worktrees`). They would be found by every tool that searches the project,
  editors included, and need a line in `.gitignore`.
- **Working in a copy of the folder without git.** It would hold what isn't committed and what git ignores, but taking
  the work back would mean writing a merge of our own.
- **Carrying uncommitted changes into the worktree.** The session would then commit work that the person hadn't
  finished. Betty says how many files were left behind instead.

## What it costs

- **Git itself runs outside the sandbox.** A repository's own settings can name programs too (filters, a merge driver, a
  signing program). For a repository that was there when the session began these count as the person's, just as in their
  terminal, except where Betty only looks: then they are switched off. One that appeared during the session is only used
  when its settings name nothing of the kind, because a command in the sandbox can make a whole repository. If such a
  repository is still there when the *next* session begins, it counts as the person's. That is the same gap that 0012
  names under "What isn't there can't be protected".
- **A pre-commit check that needs the network, or that adds files to the commit itself, fails.** The person can commit
  in a terminal.
- **A new worktree lacks what git ignores**, so its first build is a full one. `.worktreeinclude` copies small things
  such as `.env`.
- **The opening prompt is about 110 tokens longer.** `[tools] disabled = ["git"]` takes them back.
