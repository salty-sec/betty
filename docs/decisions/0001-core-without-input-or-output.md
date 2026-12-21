# 0001: The core does no networking and starts no processes

Decided 2026-12-20, milestone 1.

## What

`betty-core` holds the agent loop and its types and nothing that talks to the network or starts a process. The model
client, the tools, the approver and the event sink are all traits, implemented outside the core and handed in. The
only files the core touches are the session log and the prompt folder, both when asked.

## Why

The loop is where most of Betty's behaviour lives, and it has to be right under conditions that are hard to arrange
with a real model: a reply cut off mid-call, a tool that hangs, a person stopping the turn halfway through three tool
calls, a server that repeats call ids. With everything outside the loop behind a trait, each of those is a few lines
of script, and the tests run in a second with no GPU. It also means any front end (the terminal, Shannon v2, an
editor over ACP) drives exactly the same loop. An earlier prototype was built the same way, and it worked.

## Cost

Traits with async methods need boxed futures (`BoxFuture`), which is a little more ceremony than plain async
functions. The core does depend on tokio, but only on the parts that do no input or output: waiting on a signal (for
cancelling) and time limits (for tools that run too long). A runtime-free core would have needed a second, homemade
way to do both.
