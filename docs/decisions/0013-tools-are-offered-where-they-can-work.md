# 0013: Milestone 4's tools are offered only where they can work

Decided 2026-12-21, milestone 4.

## What

The tools milestone 4 added are put in the model's tool list only when the machine can run them: the page tools when
a Chromium-family browser is found, the VM tools when QEMU, `qemu-img` and `ssh` are installed, `python` when the
Python program is found, `serial` when a serial port exists (or `[serial] always = true`), and `web_search` when a
SearXNG address is set. `[tools] disabled` leaves out any tool by name. The person is told at the start what was left
out and why.

Three related choices:

- **VMs are their own kind of tool.** `vm` and `vm_run` work only inside a throwaway machine with no network, so the
  permission policy lets them through without asking, as it does sandboxed commands, and plan mode allows them. The
  steps that reach the person's own things don't: copying a file out of a VM into the project (`vm_get`) is judged
  like a file write, and switching a VM's internet on asks.
- **Goals are judged on the side.** After each turn while a goal is set, the model is asked whether the goal is met
  with `Agent::ask_aside`: the same conversation and tool list (so the server's cache still matches) plus one
  question, without changing the conversation. Work stops when the goal is met, after ten turns, when a turn doesn't
  finish, or when the judge gives the same reason twice running.
- **Page tools talk to the browser over pipes**, not a debugging port on localhost that any local program could use.

## Why

Every tool's description is read before the model can answer, and on local hardware that is time: a tool that can't
work here only makes every turn slower, and a model offered a tool that fails tends to keep trying it. The spec's
lesson list says the same ("a short opening is speed on local hardware"). On a machine with QEMU and Python but no browser, the
opening measured 2,196 tokens with every tool offered there (Claude Code's: 17,244).

Judging a goal with the same model, out of band, follows Shannon's design and needs no second model. Asking on the
side keeps the judge's question out of the conversation, so it neither steers the work nor fills the context.

## Cost

A tool appears or disappears with what is installed, so the same project can see a different tool list on two
machines; the notices at the start say which. A model that judges its own work can be too generous; the judge is told
to go by what was done and checked, and the person can always look and clear the goal.
