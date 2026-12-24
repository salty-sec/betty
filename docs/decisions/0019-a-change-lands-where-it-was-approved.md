# 0019: A change lands only on the file that was approved

Decided 2026-12-24. Adds to 0007 and 0012.

## What

When a call would change a file, the loop asks the tool where the change would land (`Tool::target`): the path with
every symbolic link followed. It does this once. The approver judges that file (`Approver::decide_on`), and the tool is
handed the same one (`ToolCtx::target`) and changes no other.

On Linux, the tool then goes to the file one folder at a time from the root, with a flag that refuses links, and makes,
replaces or removes it in the last folder it opened (`place.rs` in `betty-tools`). If any part of the path has become
a link since, the change is refused and the model is told why. Putting files back with a rewind goes the same way.

A file is replaced by a new one that takes its name, not emptied and written again.

## Why

Commands in the sandbox run without asking and may write in the project, and one can keep running in the background.
Before this, the path was followed once for the question and once more for the change. Betty's own tools work outside the
sandbox, so whatever the path led to the second time was what they wrote to, and the time in between is as long as the
person takes to answer. Checking again just before writing would only make that time shorter. Following the path once, and
then refusing links altogether, leaves nothing to race.

Emptying a file before writing it loses the old content when the disk is full, which is when it is hardest to get back.

## What it costs

- A project whose folders are turned into links while a change waits for its answer gets a refusal, and the model has to
  make the call again. The new call is judged by where the link leads.
- A replaced file is a new file on disk, so a program that holds the old one open doesn't see the change, as with most
  editors. Files with a second name are written over in place, so that both names keep the same content.
- Outside Linux only a link at the end of the path is refused. There is no sandbox there, so every command that could put
  a link in the way has itself been approved.
