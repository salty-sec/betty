# Going back to an earlier request

`/rewind` takes the conversation back to just before one of your requests, and puts the files back as they were then. That
includes what commands changed, and it still works after you closed the session and carried it on. This page says how to
use it, and what it can't undo.

## Using it

| Command | What it does |
| --- | --- |
| `/undo` | Take back your last request, and what was done for it. |
| `/rewind` | List your requests. |
| `/rewind 3` | Go back to just before request 3. `/rewind -1` is the last one, `/rewind -2` the one before it. |
| `/rewind 3 --look` | Only say what that would do. |
| `/rewind 3 --keep-files` | Take back the conversation, and leave the files alone. |
| `/redo` | Take the last `/undo` or `/rewind` back. That works until you ask for something else. |

The request that was taken back is shown again, so that you can change it and send it once more.

## Your own changes are safe

A file is only put back when nobody but Betty's tools touched it. Betty leaves a file as it is, and says which and why, when

- you changed it after the model did, or between two of its changes;
- it is too large to keep a copy of (more than 20 MB);
- a folder on the way to it has become a link to somewhere else.

Files that the model never changed aren't touched at all. What a rewind writes over is kept too, which is how `/redo` can
bring it back.

One thing Betty can't tell: if you save a file **while a command is running**, it looks as if the command had changed it.
Look at the list that `--look` gives. If your change was put back with the rest, `/redo` returns it.

## What it can't undo

- **Git.** Commits, branches and pushes stay. The files are put back, so git then shows them as changed. To take a commit
  back, use `git revert` or `git reset`.
- **Anything outside the project's folder** that a command changed, and anything a command did elsewhere, such as filling
  a database. Files that the model wrote with its own file tools are put back wherever they are.
- **Files that git ignores**, such as installed packages, build output and an ignored `.env`. In a folder without git,
  `node_modules`, `target`, `.venv` and a few more like them are left out.
- **What other tools did**: MCP servers, web pages, VMs.
- **What commands changed in your home folder itself**, or in a folder with more than 20,000 files (not counting those
  above). That is too much to keep copies of. What the model wrote with its own file tools is still put back.
- **What a background command does after its call returned.** Betty takes that for somebody else's change.

When any of these may matter for what you are taking back, Betty says so.

## How it works

Betty can't see inside a command. So it looks through the project's folder before and after each call that may change
something, and compares. The first time, it copies every file. After that, only files whose size, times or inode have
changed are read again: for 19,000 files that took half a second the first time, and a twentieth of a second from then on.

The copies are in `~/.local/share/betty/rewind`, in a folder that only you can open, each stored once however many sessions
use it. A session copies at most 500 MB. Copies that nothing has used for 30 days are deleted, and so are the oldest ones
once a project has more than 2 GB. What each request changed is written down beside the session's log, in
`SESSION.changes`. With `--no-log`, the copies are deleted when the session ends.

To keep no copies at all, put this in your own settings. `/rewind` then takes back only the conversation.

```toml
[rewind]
files = false
```

## For apps

Send the commands above as `command` messages (see `protocol.md`). `--look` is answered with a `rewind_plan` event, a rewind
with `rewound` and `files_put_back`, and `/redo` with `redone`. Count requests from the end (`-1`, `-2`), because a
conversation that was compacted no longer holds the oldest ones, and Betty's numbers then differ from yours.
