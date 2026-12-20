# 0009: A project's settings can tighten what Betty does, but only loosen it when the person trusts the project

Decided 2026-12-20, milestone 3.

## What

`.betty/settings.toml` in a project is read in every session. Its ask and deny rules, plan mode and
`sandboxed_commands = "ask"` always apply. Its allow rules, hooks, MCP servers, sandbox changes (off, network on,
more writable folders) and a start in the accept-edits mode or full access apply only when the project's folder is
listed under `trusted_projects` in the person's own settings. Anything left out is named when the session starts.

## Why

A project's settings travel with its code, and people open code they didn't write. Without this, cloning a
repository and running Betty in it could run the repository's hooks (any program), start its MCP servers (any
program), allow every command, or open the network, before the person had read a line of it. The same concern led
Claude Code to ask before trusting a folder. Rules that only make Betty more careful can't do harm, so they need no
trust.

## Cost

A person working in their own projects has to list them once in their own settings to use the projects' hooks and
servers. The notice says exactly how.
