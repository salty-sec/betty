# 0012: The sandbox keeps commands away from what runs later outside it, and counts only when all of it works

Decided 2026-12-21, milestone 4. Adds to 0007 and 0008.

## What

Betty's own sandbox helper (`decisions/0008-the-sandbox-helper-is-betty-itself.md`) now also makes a mount namespace
and a process namespace, inside the user namespace it already made for the network:

- In its own view of the mounts, the `.git`, `.betty` and `.claude` folders inside the writable folders are
  read-only (git's hooks and configuration, Betty's and Claude Code's settings and skills), and the sockets of the
  person's session and of local services are covered (the runtime folder `/run/user/UID`, the system bus, Docker,
  Podman, libvirt, LXD, snapd, X11, ssh-agent, gpg-agent). The variables that name those sockets are taken out of the
  command's environment.
- The helper starts a second copy of itself as the first process of the new process namespace. That copy leaves
  Betty's terminal (a session of its own), restricts itself with Landlock and seccomp, starts the command and waits
  for it. When the command ends, everything it started ends; when Betty stops the command or ends itself, the
  helper and everything under it end (the helper asks the kernel to kill it when its parent ends).
- The seccomp filter also refuses typing into a terminal (`TIOCSTI`), new user namespaces, the newer mount calls,
  reading other processes' memory, BPF and `userfaultfd`, and on x86-64 the x32 numbers of system calls, which the
  compiled filter didn't look at. Landlock also keeps commands from abstract sockets and from signalling processes
  outside (Linux 6.12 on).
- Bubblewrap, the fallback, gets the same read-only folders, covered sockets and cleared variables, its own process
  and IPC namespaces, and the helper's seccomp filter, run inside it.

The sandbox counts as **working**, and commands in it run without asking
(`decisions/0007-sandboxed-commands-run-without-asking.md`), only when the mount and process namespaces were made and
Landlock is version 3 or later (Linux 6.2). When the helper runs without them, the sandbox **partly works**: commands
ask first, as without a sandbox, and still run inside the parts that work. The sandbox is also checked when a session
starts in full access, so leaving full access finds it checked.

## Why

A sandboxed command runs without asking, so anything it can leave behind that later runs **outside** the sandbox is
a way out of it:

- **Git.** A hook in `.git/hooks/`, or `core.fsmonitor`, `core.hooksPath` or a filter in `.git/config`, runs on the
  person's next `git status` or `git commit`, with all their access. Git also reads a `commondir` file that a command
  could add to `.git`, pointing at a folder of its own with its own configuration, so protecting only the hooks and
  the configuration file isn't enough: the whole folder has to be read-only. Landlock can only add folders to what
  may be written, never take a folder out of one, so this needs a mount.
- **Betty's settings.** A trusted project's `.betty/settings.toml` can add hooks, which run outside the sandbox.
- **Local services.** A network namespace doesn't hide Unix sockets that are files, and Landlock (up to version 5)
  doesn't stop connecting to them. Through the session bus, `systemd-run --user` starts any program outside the
  sandbox, with the network; through Docker's socket, a command is as good as root.
- **The terminal.** A command that kept Betty's terminal could type into it, and the keys would reach Betty's own
  prompts, approvals included.
- **Leftovers.** Something that leaves its session and its process group outlived the command and Betty.

The helper makes these namespaces itself, in the user namespace it already made, so it still needs no special rights
and no setuid program. A namespace's first process can't be made without `fork`, which needs `unsafe` in Rust; the
helper starts a fresh copy of itself instead, which needs none.

A sandbox missing any of this would still run commands without asking while being a door, not a wall. Asking is the
honest answer there, and running inside what works is still safer than running outside. Landlock before version 3
can't stop a command emptying a file it may only read, which is the same kind of gap.

## Cost

- **Ubuntu 24.04 and later, as installed, ask before commands.** Their AppArmor stops ordinary programs from making
  namespaces, so the sandbox only partly works there until the person allows it: an AppArmor profile for the `betty`
  program that allows `userns`, or `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`. Betty says this
  when the session starts. Shipping such a profile with Betty's packages would remove the question; that is for
  packaging, later.
- **Git that writes fails inside the sandbox** (`add`, `commit`, `checkout`, `fetch`): the person runs it, or uses
  full access for it. A way for a single command to ask to run outside the sandbox would help, and isn't built yet.
- **What isn't there can't be protected.** A command can create `.git`, `.betty` or `.claude` where there was none.
  A trusted project without a `.betty` folder could be given settings that way; the person's own settings and
  untrusted projects are unaffected.
- **Only known sockets are covered.** A service's socket in a place nobody listed is still reachable.
- **Two more short-lived processes per command,** and a search of up to 2,000 folders for nested `.git`, `.betty`
  and `.claude` folders; a few milliseconds on an ordinary project.
- **A command ended by a signal reports 128 plus the signal's number** (143 for `SIGTERM`), as a shell does.
