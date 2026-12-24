# Settings

Betty reads two settings files, both written in TOML:

- **Your own**, at `~/.config/betty/settings.toml` (or `$XDG_CONFIG_HOME/betty/settings.toml`), for every project.
- **The project's**, at `.betty/settings.toml` in the folder `betty ask` is started in.

Neither has to exist. When both do, they are joined: lists (rules, hooks, writable folders, MCP servers) add
together, and a project's single values win over yours, with one exception, described next.

A file that can't be read is reported when the session starts, and none of it is used; a rule that can't be read is
reported and left out. Betty carries on either way.

An app can give one session settings of its own with `betty ask --settings FILE` (it may be repeated). Such a file
counts as yours, since whoever starts Betty chose it: its MCP servers, hooks, permission rules, left-out tools and
mode join the ones already loaded. Shannon v2 uses it to give each agent in a swarm the board's MCP server without
changing anyone's own settings. In the same way, `betty ask --append-prompt TEXT` adds an app's own lines to the end
of the system prompt, such as an agent's role in a team.

## Projects you trust

A project's settings come with the project, and the project may be someone else's code. So the parts that would
loosen what Betty may do are only taken from a project you have said you trust:

- allow rules, and `sandboxed_commands = "allow"`;
- hooks and MCP servers, because both run programs;
- switching the sandbox off, turning its network on, or adding writable folders;
- a mode looser than your own, in the order plan, default, accept_edits, full_access (or a mode Betty doesn't
  recognise);
- the programs, images and addresses milestone 4's tools use: a check command, the SearXNG address, the browser and
  its sandbox, letting pages load from other computers, the VM image and folder, keeping VMs running, the Python
  program and the serial settings;
- its `profiles/` folder of model profiles (a profile names the server Betty talks to, the key it sends, and maybe a
  command that starts the server; see `models.md`).

The parts that make Betty stricter (ask and deny rules, a mode no looser than your own, `sandboxed_commands = "ask"`,
leaving tools out, switching checks off) are always taken, and so are sizes (VM memory, processors and disk, the page
window), within bounds when the project isn't trusted.
Whatever is left out is named when the session starts, with how to trust the project: list its folder in your own
settings.

```toml
# ~/.config/betty/settings.toml
trusted_projects = ["~/code/betty", "~/code/work/*"]
```

`*` matches any run of characters, so the second entry trusts every project under `~/code/work`.

## Everything a settings file can hold

```toml
# The permission mode to start in: default, accept_edits, plan or full_access.
mode = "default"

# Projects whose own settings may loosen what Betty may do (your own settings only).
trusted_projects = ["~/code/betty"]

[permissions]
# Rules: see permissions-and-sandbox.md for how they are written and matched.
allow = ["bash(cargo test*)", "bash(cargo clippy*)", "edit(src/**)"]
ask = ["bash(git push*)"]
deny = ["bash(rm -rf *)"]
# "allow" (the default): commands that run inside the sandbox don't ask. "ask": every command asks, even one that
# only looks.
sandboxed_commands = "allow"

[sandbox]
# Run commands in the sandbox (on unless set to false).
enabled = true
# Let sandboxed commands use the network.
network = false
# Give them a localhost of their own, to try the servers they start (on unless set to false). Nothing else is on it.
localhost = true
# More folders sandboxed commands may write in, besides the project and the temporary folder.
writable = ["~/.cargo/registry", "~/.cache/pip"]

[tools]
# Tools to leave out of the list the model sees (a shorter opening prompt). Milestone 4's tools are also left out by
# themselves where they can't work: no browser, no QEMU, no Python, no serial port.
disabled = ["serial"]

[checks]
# Check each file's syntax after a change (see checks.md).
syntax = true
# Before finishing: "auto" (found from Cargo.toml, package.json and the like), "off", or a command.
finish = "auto"

[web]
# The SearXNG instance web_search uses; web_search is offered only with one (see web.md).
searxng = "http://localhost:8888"
# The most characters web_get returns in one call.
max_chars = 20000

[pages]
# The browser for the page tools; found by itself when not set (see pages.md).
browser = "/usr/bin/firefox"
# Let pages load from other computers.
allow_external = false
width = 1280
height = 800

[rewind]
# Keep copies of the project's files, so that /rewind can put them back (on unless set to false; only in your own
# settings, see rewind.md).
files = true

[vms]
# See vms.md. All optional.
memory_mb = 2048
cpus = 2
disk_gb = 20
keep_running = false
# image = "~/images/my.img"      # a path or an https address; Ubuntu 24.04's cloud image when not set
# image_sha256 = "..."           # for an address with no SHA256SUMS beside it
# dir = "~/vms"                  # where VMs are kept

[python]
# The Python to run, such as a project's virtual environment.
program = "python3"

[serial]
# Offer the serial tool even when no port is found at the start.
always = false
# log_dir = "~/serial-logs"      # where every byte is logged

[context]
# Shorten old tool output, all at once, when the prompt fills this share of the model's context (0 turns it off).
trim_at = 0.65
# Replace the conversation with a summary when the prompt fills this share of the context (0 turns it off). Contexts
# under about 36,000 tokens are compacted earlier than 0.8, to leave room to write the summary in.
compact_at = 0.8

# Hooks: see skills-and-hooks.md.
[[hooks]]
event = "after_tool"
tools = "edit|write"
command = "cargo fmt --quiet"

# MCP servers: see mcp.md. `betty mcp add` writes them here for you.
[mcp]
# The registry it finds them in (your own settings only). The official one when not set.
registry = "https://registry.modelcontextprotocol.io"

[mcp.servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/notes"]

[mcp.servers.tracker]
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${TRACKER_TOKEN}" }
```

Trimming and compaction need to know the model's context size, which comes from its profile (`context = ...`, see
`models.md`). Without it, neither happens by itself; `/compact` still works.
