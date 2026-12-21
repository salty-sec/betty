# Throwaway VMs

Some work is best not done on your own machine at all: installing a package to see whether it builds, trying a
system change, running a script you don't trust yet. For that, Betty gives the model throwaway Ubuntu virtual
machines. A VM is cut off from your files and, until the model turns its internet on, from every network; when the
work is done it can be reverted to a snapshot or deleted. The safety rule in `SPEC.md` is that installs and system
changes go to a throwaway VM, with no network unless asked; these tools are how that is done.

The VMs are run with QEMU directly (no libvirt and no root needed). Each one is Ubuntu 24.04 LTS, made from Ubuntu's
official cloud image, which is downloaded once (about 600 MB) and checked against the checksum Ubuntu publishes.

## The tools

There are four. Their descriptions are kept short, because the model reads them before every answer.

**`vm`** does everything to a VM except run commands in it and copy files out of it. Arguments: `action` (one of the actions below), `name`
(lower-case letters, digits and hyphens, at most 32 characters, like `build-1`), and what the action needs:
`snapshot`, `path` (a file in the project) and `vm_path` (a path in the VM; relative paths start in the VM user's home
folder) for `put`, `memory` (megabytes) and `cpus`.

| Action | What it does |
|---|---|
| `new` | Makes a VM and starts it, and waits until it answers SSH and its first-boot setup (cloud-init) has finished. The very first `new` downloads the base image. `memory` and `cpus` override the settings. |
| `start` | Starts a stopped VM, or waits for one that is still booting, until it answers SSH. |
| `stop` | Shuts the VM down (as if its power button were pressed), and switches it off if it hasn't stopped after two minutes. Its disk and snapshots are kept. |
| `delete` | Switches the VM off and removes it, with its disk and snapshots. |
| `list` | Lists the VMs, whether each is running, whether its internet is on, its memory, processors and snapshots. With `name`, only that VM. |
| `snapshot` | Saves a snapshot under the name given. Of a running VM, the snapshot holds everything, memory included, so reverting brings back running programs too. Of a stopped VM, it holds the disk. A snapshot of the same name is replaced. |
| `revert` | Goes back to a snapshot. A running VM reverted to a full snapshot carries on from that moment. A running VM reverted to a disk-only snapshot is switched off, reverted and started again. A stopped VM's disk is reverted, and it boots afresh when started. |
| `screen` | Returns a picture (PNG) of the VM's screen, for a model that can see. Useful when a VM doesn't answer SSH: the console usually says why. |
| `put` | Copies a file from the project into the VM (`path` to `vm_path`), making the folders it needs, and checks that every byte arrived. |

**`vm_get`** copies a file out of a running VM into the project. Arguments: `name`, `vm_path` (the file in the VM) and
`path` (the new file in the project). It only ever makes a new file: it refuses to replace one that exists, and the
copy is written to a new temporary file beside the destination and then linked into place in a way that fails,
rather than replace anything, if something appeared there meanwhile. Neither step follows a symbolic link, so a link
planted at either name can't redirect the write. It also never writes into a folder that holds settings or code that
runs later: anything under a `.git`, `.betty` or `.claude` folder, or in the project's `profiles/` folder (where model
profiles are read from in a trusted project, and a profile's `[server]` table names a command to run). A file made
inside the VM must not be able to plant a git hook, a setting or a server command.

Files are copied one at a time, up to 2 GB each; a folder can be packed with `tar` first. Copies only go to and from
inside the project folder (symbolic links are followed, dangling ones included, so a link pointing out of the
project, or into one of the folders above, doesn't count as inside).

**`vm_run`** runs a bash command in a running VM and returns its output (standard output and standard error together,
in the order they were written) and its exit code. Arguments: `name`, `command`, and `timeout` in seconds (300 by
default, and never more than the session's limit for a tool call). The command runs as the VM's user, who may use
`sudo` without a password, so it can install anything. Each call starts fresh in the user's home folder. When a
command runs past its limit, it is stopped inside the VM too (with the VM's `timeout` program, which stops everything
the command started), and the output so far is returned. Output beyond the session's output limit is cut in the
middle, keeping the start and the end.

**`vm_internet`** plugs a running VM's internet card in or out. Arguments: `name` and `on` (true or false). Every VM
starts with its internet off, including after a restart, so it is only ever on when the model has just asked for it.

### Whether they ask first

`vm` and `vm_run` are of the *isolated* kind: what they do happens inside a machine that can't reach your system or
your network, so they run without asking in every permission mode, plan mode included, the same way a command inside
the sandbox does. The one way they touch the project is `put`, which only reads a project file and sends it into the
VM, as `read` reads one. It can't see your permission rules, so a deny rule on `read` (such as `read(.env)`) doesn't
stop `put`; deny `vm(put*)` as well to keep a file out of VMs.

`vm_get` writes to the project, so it is of the *edit* kind, with the destination as its subject: it is judged
exactly as `write` to that path would be. It asks first in the default mode, goes ahead in the accept-edits mode for
a path inside the project, is refused in plan mode, and rules name it by path (`vm_get(out/*)`). Besides that, it
refuses the folders listed above whatever the mode.

`vm_internet` is of the *network* kind, so turning a VM's internet on asks first in the default mode, like any other
tool that reaches out. Permission rules can name the tools as usual: the rule subject of `vm_run` is the command, of
`vm` the action and the VM's name (and the path for `put`), of `vm_get` the project path, and of `vm_internet` the
name and `on` or `off`, so `vm_internet(*on)` matches turning any VM's internet on.

## How a VM is cut off

- **Its own disk.** A VM's disk is a thin copy-on-write layer over the base image, which is kept read-only and never
  written. Nothing of yours is shared with the VM: no folders are mounted, and files only cross with `put` and `vm_get`.
- **SSH only, and only from this machine.** The VM has two network cards, both using QEMU's user-mode networking
  (which needs no root and changes nothing in your network setup). The first is in QEMU's restricted mode: the VM
  can't reach anything through it, and its one use is a single port on your machine's loopback address
  (`127.0.0.1`), forwarded to the VM's SSH server. Nothing outside your machine can reach the VM.
- **The internet switch.** The second card is the way out, and its cable starts unplugged at every start. QEMU is
  started paused, the cable is unplugged, and only then does the VM run its first instruction. `vm_internet` plugs it
  in and out through QEMU's control socket. The VM's network setup takes no route and no DNS server from the first
  card, so the second is the only way out there is.
- **SSH that trusts nothing it hasn't made.** Every connection ignores your own SSH configuration (so no proxy,
  shared connection or agent set up for your real servers comes into play), forwards nothing back into your machine
  (no agent, no X11, no ports), logs in only with the key made for VMs, and checks the VM's host key strictly. That
  host key is made on your machine before the VM's first boot and given to the VM in its seed, so even the first
  connection knows it is talking to the right VM.
- **A user with no password.** The VM's user (named `user`) can only log in with the key, and the VM accepts no
  password logins at all.

## Where VMs are kept, and how long they run

Everything is under `$XDG_DATA_HOME/betty/vms` (usually `~/.local/share/betty/vms`), a folder only you can open. Its
path is written as `<VM folder>` in what the tools tell the model, since the model has no use for it and text the
tools return never names Betty:

```text
vms/
  key, key.pub        the key pair used to log in to every VM, made once with ssh-keygen
  images/             the base image, downloaded once, read-only
  <name>/
    vm.json           the VM's settings and state
    disk.qcow2        its disk (a layer over the base image), which also holds its snapshots
    seed.iso          the cloud-init seed it boots with (written by Betty itself, no genisoimage needed)
    host_key(.pub)    its SSH host key
    known_hosts       that key, the only one SSH accepts for this VM
    serial.log        everything written to its serial console: the boot log, useful when something goes wrong
    qmp.sock          QEMU's control socket, while it runs
    qemu.pid          QEMU's process id, while it runs
```

A VM keeps running between tool calls. QEMU runs detached from Betty, so a VM also survives Betty stopping
unexpectedly, and the next session finds it running (through `qemu.pid`, which is checked against the process's
command line before it is trusted, so a reused process number is never mistaken for a VM). When a session ends
normally, it shuts down the VMs it started (including ones it found already running and was asked to start), giving
them half a minute before switching them off, so no forgotten VM keeps holding memory. To leave them running instead, set `keep_running = true`. A stopped VM's disk is
kept until it is deleted.

Deleting the base image in `images/` breaks every VM made from it (their disks are layers over it); such a VM says so
when started, and has to be deleted and made again.

## Settings

In your settings file (`settings.md`), under `[vms]`. All are optional.

```toml
[vms]
# Where VMs are kept. Default: $XDG_DATA_HOME/betty/vms, or ~/.local/share/betty/vms.
dir = "~/vms"
# The base image: a file on this machine, or an https URL. Default: Ubuntu 24.04's cloud image for this processor,
# from https://cloud-images.ubuntu.com/noble/current/.
image = "https://example.com/images/my-image.qcow2"
# The SHA-256 checksum a downloaded image must have. Without it, the SHA256SUMS file in the same folder as the image
# is used; a download that matches neither is thrown away.
image_sha256 = "8b30889c4dd7210ebb9a875fb57ea0a678064afcbeea2c73fc921352dacf8757"
# Each new VM's memory in megabytes, processors, and disk size in gigabytes (the disk takes room only as it fills).
memory_mb = 2048
cpus = 2
disk_gb = 20
# Leave the VMs a session started running when it ends.
keep_running = false
```

A different image must be a cloud image that runs cloud-init (the NoCloud source) and has `bash`, `sudo`, `timeout`
and an SSH server, as Ubuntu's and Debian's cloud images do. A local file is used as it is, since it is your own.

## What it needs

QEMU, `qemu-img`, and the OpenSSH client (`ssh` and `ssh-keygen`):

| | Intel and AMD machines | ARM machines |
|---|---|---|
| Ubuntu and Debian | `sudo apt install qemu-system-x86 qemu-utils openssh-client` | `sudo apt install qemu-system-arm qemu-utils qemu-efi-aarch64 openssh-client` |
| Fedora | `sudo dnf install qemu-system-x86 qemu-img openssh-clients` | `sudo dnf install qemu-system-aarch64 qemu-img edk2-aarch64 openssh-clients` |
| Arch | `sudo pacman -S qemu-system-x86 qemu-img openssh` | `sudo pacman -S qemu-system-aarch64 qemu-img edk2-aarch64 openssh` |

VMs run the host's own kind of processor, so they can use KVM, the kernel's hardware virtualisation. Without it QEMU
falls back to emulating the processor in software, which works but is many times slower: a first boot that takes
about half a minute with KVM can take several minutes without it, and the tools say so when it happens. To check:

```sh
ls -l /dev/kvm          # it must exist; if not, turn on virtualisation (VT-x or AMD-V) in the firmware settings
groups | grep -w kvm    # you must be in the kvm group to use it
sudo usermod -aG kvm "$USER"   # if not; then log out and back in
```

Inside another VM, KVM works only when the outer VM allows nested virtualisation.

The base image is downloaded through the proxy in `HTTPS_PROXY`, if one is set, and a company proxy's certificate in
`SSL_CERT_FILE` is trusted, the same as for model servers.

## Limits

- **Linux only for now.** The code is written to work on a Mac later, but QEMU there needs another accelerator (HVF)
  and has not been tried. ARM Linux machines are supported in the code but have not been tried either.
- **The first boot is the slow part.** Making a VM waits for cloud-init's first-boot setup, which takes well under a
  minute with KVM and several minutes without it. If the tool call's time limit runs out first, the VM keeps booting
  and `start` waits for it.
- **Memory snapshots are taken while the VM is paused**, which takes as long as writing its memory to disk (seconds
  with a fast disk, longer for a large VM).
- **Commands don't keep state between calls**: each `vm_run` is a new shell. Something long-running (a server, a
  big build) can be started in the background and checked on later, but its output must go to a file
  (`nohup ./server > server.log 2>&1 &`): the call returns as soon as the command itself has finished, and the
  connection is closed then, so output a background job writes to the connection is lost, and a job that keeps
  writing to it is stopped.
- **Stopping the person's turn** stops waiting for a command, and the SSH connection is closed; the command itself
  carries on in the VM until its own time limit.
- **With the internet on, the VM can reach services on this computer, not only the internet.** QEMU's user-mode
  network passes the VM's connections to its gateway address (`10.0.3.2`) to this computer's own loopback address,
  so a VM with its internet on can reach every program listening on `127.0.0.1`: a model server, a notebook server,
  a development server, Docker's TCP socket if it is switched on. QEMU has no option to turn that off on its own
  (`restrict=on` cuts off the internet too), and a rule inside the VM wouldn't hold, since the VM's user can change
  it. It also shares your machine's network the way any program on it would, so it can reach your local network.
  `vm_internet` tells the model this when it turns the internet on. So: approve turning it on only for a download or
  an install, turn it off again straight after, and don't leave a local service that runs code (a notebook server
  without a token, say) listening while it is on.
- **No pictures without a screen**: `screen` shows the VM's text console, which is the login prompt unless something
  is wrong; Ubuntu's cloud image has no desktop.
