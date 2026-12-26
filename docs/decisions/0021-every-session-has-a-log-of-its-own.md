# 0021: Every session has a log of its own, also when several start at once

Decided 2026-12-24.

## What

A session's id is still the time it started, to the second, and its log is still `<id>.jsonl`. What changed is how the
name is taken. The log file is now created only if no file has that name (`create_new`, which looks and creates in one
step). When the name is taken, the session tries the same time with `-2`, then `-3`, and so on, and the name it gets is
its id everywhere: in the `ready` event, in the log's first record, for hooks and for `--resume`.

The file is made before the tools are, because the notebook (`<id>.notebook.md`) and the record of what each request
changed (`<id>.changes`) are kept beside the log and take their name from it.

## Why

An app can start several sessions on one computer at the same moment. They used to work out the same id, open the same
file and add to it, so one log held several conversations mixed together. Carrying one on would have read the others'
messages, and the notebook and the record of changes were shared in the same way, so a `/rewind` after that could have
changed files that another session had written.

Other ways to tell sessions apart were a finer time, the process's number or something random in every name. Each would
have made all names longer and harder to type after `--resume`, for something that rarely happens, and only taking the
name in one step rules a clash out. With a suffix, names stay as they were for nearly everyone, and logs from before
need no change.

`--resume last` goes by when a log was last written to, not by its name, so the suffix doesn't matter to it.

## Cost

The id is no longer always a plain time, so a program that reads the start time should take it from `started` in the
log's first record, not from the name. A session that is stopped while it is still starting (while it connects to MCP
servers, for example) can leave an empty log behind; `--resume last` passes over it. Logs that were already mixed
together stay that way, because their records don't say which session wrote them.
