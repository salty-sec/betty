# 0010: `betty ask` saves every session by default

Decided 2026-12-20, milestone 3.

## What

`betty ask` writes its session log to `~/.local/share/betty/sessions/` (or `$XDG_DATA_HOME/betty/sessions/`) unless
told `--no-log` or given another folder with `--log-dir`. `--resume last` carries on the newest session started in
the current folder.

## Why

The spec asks for saved sessions that can be carried on, and for measurement of every session. Both need the log to
exist before the person knows they will want it: nobody decides to resume a session before it goes wrong. Claude Code
saves sessions the same way. The XDG data folder is where Linux programs keep data of this kind.

## Cost

Logs hold everything said in a session, including file contents the tools read, and they pile up. They are plain
files in one folder, so the person can read, search and delete them; `--no-log` keeps a session out. Cleaning up old
logs by age is left for later.
