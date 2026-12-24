# Git and worktrees

Betty can commit, branch, merge and push for you, and it can work in a copy of your project on a branch of its own, so
that your folder stays as you left it until you want the work. This page explains both.

You need `git` on the computer that Betty runs on, version 2.36 or newer. Without it, or in a folder that isn't in a
repository, everything else works as it always did.

## The model's git tool

Commands run in the sandbox, where the `.git` folder is read-only: a file planted there, such as a hook, would run
later with all your rights. So `git commit` in a command fails, and the model has a tool of its own for the git
commands that change the repository. It is called `git`, and it takes what you would type after `git` in a terminal:

```
add -A && git commit -m "Fix the parser"
```

There is no shell behind it. Betty reads the words itself and starts git with them, and several commands may follow
each other with `&&`.

| It runs | It doesn't run |
| --- | --- |
| `add`, `branch`, `checkout`, `cherry-pick`, `commit`, `fetch`, `init`, `merge`, `mv`, `pull`, `push`, `rebase`, `remote`, `reset`, `restore`, `revert`, `rm`, `stash`, `switch`, `tag`, and the commands that only look | `config`, `submodule`, `worktree`, `filter-branch`, `clone`, `bisect` and the rest; and options that start a program or write anywhere, such as `--exec` and `--template` |

The commands that only look (`git status`, `git diff`, `git log`) still work in `bash` too, without asking.

### What asks first

A git command that changes the repository **asks you first**, in every mode except full access. The question says what
is at stake when something is: "it can throw away changes that aren't committed" for `reset --hard`, or "it sends
commits to another computer, where others may see them" for `push`.

- "Yes, for the rest of the session" to `git commit` covers later commits, but not `git commit --amend`. For a command
  that can lose something or that leaves this computer, it covers only that very command.
- In a **worktree of the session's own** (below), adding and committing go ahead without asking in the accept-edits
  mode, because the branch is Betty's and nothing of yours changes. Everything else still asks.
- **Plan mode** refuses every command that changes something.
- Your rules hold. `git(push*)` and `git(git push*)` mean the same, and deny and ask rules written for commands, such
  as `bash(git push*)`, hold for this tool too.

```toml
[permissions]
allow = ["git(add*)", "git(commit*)"]
deny = ["git(push*)"]
```

`[tools] disabled = ["git"]` in the settings leaves the tool out altogether.

### What runs along with it

Git can start programs of its own, and those would run outside the sandbox. So Betty decides which do:

- **The `pre-commit` hook runs, inside the sandbox**, before each commit. When it fails, nothing is committed, and the
  model sees why. A hook that needs the network, or that writes outside the project, fails there: turn the network on
  in the settings, or commit yourself.
- **Other hooks don't run** (`commit-msg`, `pre-push`, `post-checkout` and so on). When the repository has one that
  would have run, the result says so.
- **Your name, your keys and your signing** come from your own git settings, as in a terminal. Nobody is asked for a
  password: where git would ask, the command fails, and the model is told that you have to sign in.
- **A repository that was made while the session ran** is looked at first. If its settings name a program, the model is
  told that you have to run the command yourself.

Pushing into a folder on the same computer isn't possible, because that would run the other folder's hooks.

## A worktree of its own

```sh
cd ~/code/my-project
betty ask --worktree "Move the settings page to the new form components."
```

A worktree is a second folder of the same repository, on another branch. With `--worktree`, Betty makes one from the
commit you are on, and the whole session happens there: your folder doesn't change, your editor doesn't jump, and
several sessions can work on one project at the same time without getting in each other's way.

- The folder is `~/.local/share/betty/worktrees/PROJECT-NUMBER/NAME`, and its branch is `agent/NAME`. `--worktree=NAME`
  chooses the name. When there is a worktree with that name already, the session goes on in it.
- **What you haven't committed isn't in it.** Betty says how many files that is as the session starts.
- **What git ignores isn't in it either**: installed packages, build output, `.env` files. List those the work needs in
  a file called `.worktreeinclude` at the top of the project, written like a `.gitignore`, and they are copied along.
- **Settings, rules, trust, skills and notes** are those of your folder.
- `--resume` carries a session on in its own worktree, wherever you start it from.

### Taking the work

When the session ends, Betty says where the work is. From your folder:

```sh
betty worktree list                 # each worktree, and what was done in it
betty worktree bring NAME           # merge its branch into the branch you are on
betty worktree discard NAME         # delete the folder and its branch
```

**`bring`** first commits what isn't committed in the worktree yet (`-m` gives that commit its message), and then merges.
It tries the merge without touching anything first. If both sides changed the same lines, nothing happens to your
folder, and it lists the files. Then ask the model to merge your branch into its own and settle them there, and bring
it again. It also stops when you have changes of your own that the merge would write over.

**`discard`** asks before it deletes work that you haven't brought in, unless you add `--yes`.

A worktree in which nothing was done, or from which everything was brought in, is removed when its session ends.

## For apps

An app that drives Betty (see `protocol.md`) learns of the worktree from the `ready` event, and gets the rest from
commands that print one JSON object with `--json`:

| Command | What it prints |
| --- | --- |
| `betty git state [--patch]` | `{"repository":true,"state":{...}}`, or `{"repository":false}`. `state` has `top`, `branch`, `head`, `uncommitted`, `files`, `commits` and `unfinished` (`"merge"` or the like when one stopped partway). In a worktree of a session's own there are also `worktree` and `into`, the branch that `bring` would merge into, and `files` covers everything since it left your branch. |
| `betty git commit -m TEXT` | `{"commit":{"id":...,"subject":...,"at":...}}`. It commits everything that changed. |
| `betty worktree list` | `{"worktrees":[...]}` |
| `betty worktree bring [NAME] [-m TEXT]` | `{"brought":{"into":"main","commits":2}}` |
| `betty worktree discard [NAME]` | `{"discarded":"NAME"}`. With `--json` it doesn't ask, so the app has to. |

Each file has a `path`, `how` it changed (`added`, `changed`, `deleted`, `renamed` or `conflict`), the lines `added` and
`removed`, whether all of it is `committed`, and with `--patch` the change itself. When something goes wrong, the
command prints `{"error":{"why":"...","conflicts":[...],"into":"main"}}` and ends with exit code 1.

Looking never runs a program that the repository names, and leaves the repository's index alone.

## What it doesn't do

- Betty doesn't open pull requests. The model can push a branch when you say yes, and you open the request.
- It doesn't work with submodules, and a worktree doesn't have their files.
- `/rewind` puts files back, but doesn't take commits back. `git revert` and `git reset` do, and the model can run them when you agree.
