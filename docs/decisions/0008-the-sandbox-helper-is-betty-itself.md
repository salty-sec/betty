# 0008: The sandbox is built by Betty itself, with bubblewrap as the fallback

Decided 2026-12-20, milestone 3.

## What

On Linux, every sandboxed command runs through Betty's own helper, `betty sandbox-exec`: the same program, started
again with a hidden subcommand. Before starting the command, the helper restricts itself with Landlock (files, and
TCP on newer kernels), a seccomp filter (network sockets and a few dangerous system calls) and, where the system
allows it, an empty network namespace. Bubblewrap is used only when the helper can't run. Before the first command,
Betty checks that one of them really works; if neither does, it says so and asks before every command.

## Why

- **It works for ordinary users on stock systems.** Landlock and seccomp need no special rights and no setuid
  program. Bubblewrap needs user namespaces, which Ubuntu 24.04 and later restrict for programs without an AppArmor
  profile, so a sandbox built only on bubblewrap would fail on the most common desktop Linux.
- **Nothing extra to install.** The helper is the program the person already has.
- **One process, one thread.** Making a namespace only works in a process with a single thread, and the main Betty
  process runs many. Starting the helper as a fresh process, before its async runtime starts, gives it that.
- **No unsafe code.** The workspace forbids `unsafe`. Restricting a child process between fork and exec would need
  it; restricting the helper's own process and then replacing it with the command doesn't.

## Cost

Each command starts one extra short-lived process (a few milliseconds). Reading stays open: commands can read
anything the person can. The seccomp list is a judgement of what a project's commands never need (tracing other
processes, mounting, kernel modules, keyrings, io_uring); a tool that needs one of these, such as a debugger, has to
run with the sandbox off.
