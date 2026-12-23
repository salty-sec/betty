# 0016: MCP servers are added from a registry, by Betty, with their keys kept apart

Decided 2026-12-23.

## What

- `betty mcp search`, `show`, `add`, `list`, `test`, `on`, `off` and `remove` find MCP servers in a registry and look
  after the ones in the person's settings. An app gets the same as JSON.
- The **official MCP registry** is the one that is asked, unless the settings name another (`[mcp] registry`).
- **Keys** go into `keys.toml`, beside the settings, and the settings refer to them with `${key:NAME}`.
- A server is written down with the **exact version** that was looked at.

## Why

Until now, adding a server meant finding out how it is started and writing that into the settings by hand. The registry
knows how for a great many of them. Doing this in Betty rather than in Shannon keeps the interface free of decisions about
agents, and works for every app, for the terminal, and on another computer over SSH.

Keys used to belong in environment variables. Those are hard to set for an app that is started from a menu, and people
who fill in a form expect it to be enough. Written into the settings, a key would end up in dotfiles, in screenshots and
in questions to other people.

## What was weighed

- **Asking the official registry directly.** Its data is public domain (CC0), and its terms allow this. Its
  documentation says that it is meant for other registries to build on, and that apps should ask one of those, through
  the same interface. No such registry is an obvious choice today: those we know of belong to companies, each with terms
  of its own. So Betty asks the official one, sparingly (a page for each search, kept for an hour, never the whole list), and
  the address is one line to change.
- **Keeping a copy of the whole list**, to search descriptions as well as names. That would be hundreds of pages for
  each person, fetched again and again. The registry's own search is good enough to start with.
- **Running servers in the sandbox.** A server is often there precisely to reach something that the sandbox keeps away:
  a browser, a service on the network, a folder elsewhere. Betty says plainly that a server runs outside of it.

## What it costs

- Whoever adds a server trusts its publisher. The command is shown and the version is fixed, but nothing judges the
  program itself.
- The registry is a preview, and its interface may change.
- Signing in through a browser (OAuth) isn't there yet, and many hosted services want it.
