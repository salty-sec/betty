# 0018: To undo commands, the project's folder is compared before and after each call

Decided 2026-12-24.

## What

- Before and after each call that may change files, Betty looks through the project's folder, and keeps a copy of every
  file in it by the hash of its content, in its data folder. The difference is what the call changed.
- Going back puts a file back only when it still is what the last call left, and nobody else changed it in between.
  Everything else is left alone and named.
- What each request changed is kept beside the session's log, so it is still known after a session is carried on.
- A rewind can be looked at first, and taken back afterwards.

`docs/rewind.md` describes it for people. This replaces the copies that the file tools kept in memory.

## Why

Models change files with commands all the time: `sed`, formatters, generators, `git mv`. A rewind that puts back only some
of the changes leaves a project in a state that never existed, which is worse than none. And the copies in memory were gone
once a session was carried on.

A rewind writes over files without asking about each, so the rule has to be that it can't lose anything of the person's.

## What was weighed

- **Git** (a hidden commit, or `git stash create`, before each request). It needs a repository, writes objects into the
  person's, and says nothing about who changed a file between two snapshots, so it can't tell the person's change from
  the model's.
- **Running commands on an overlay file system** and applying what they wrote. It would show exactly what a command
  changed, also outside the folder. But it needs rights that some systems refuse (the sandbox has the same trouble), and
  then there would be two ways for a command to run.
- **Watching the folder** (inotify, fanotify). Events get lost under load, and they come after the old content is gone.
- **One look per request** rather than per call. Half the cost, but a file that the person saved while the model was
  thinking would count as the model's.
- **Putting back the parts of a file** that the person didn't touch, as a merge does. It would save more, and sometimes be
  wrong without anybody noticing.

## What it costs

- Copies on disk: at most 500 MB for each session and 2 GB for each project, for 30 days.
- Time: about 50 ms around a call for 19,000 files, and half a second for the first look (measured on 2026-12-24).
- A change that the person makes while a command runs counts as the command's. `/redo` brings it back.
- Files that git ignores aren't followed, because installed packages and build output would make both of the above many
  times larger.
- Where a person's own hooks run after each call, the folder is looked through around those too.
