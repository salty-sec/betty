# 0003: One crate holds all three model clients

Decided 2026-12-20, milestone 2. Changes the plan written in `AGENTS.md` at the end of milestone 1, which had one
crate per API.

## What

The clients for OpenAI chat completions, Anthropic Messages and OpenAI Responses live in one crate, `betty-models`,
one module each (`chat`, `messages`, `responses`), beside the parts they share: model profiles, the HTTP client and
its retries, server-sent events, tool calls written as text, progress on long tool calls, and the conformance checks.

## Why

The three APIs differ in their wire formats and in little else. Everything around the wire format is the same: how a
profile is read, how a request is sent and retried, how streamed events are cut out of the bytes, how text, thinking
and tool calls are put together into a reply, how a cut-off reply is recognised, how calls written as text are picked
out. Three crates would either repeat that or need a fourth crate of shared parts, and the conformance checks, which
run against any of the three, would need to depend on all of them anyway. One crate with a module per API keeps each
wire format in one readable file and the shared behaviour in one place, so a fix to (say) cut-off handling applies to
every API at once.

`betty-core` still knows nothing about HTTP: the clients implement its `Model` trait from outside, as decision 0001
requires.

## Cost

Anyone who wants only one API builds all three. They are a few thousand lines together and share every dependency, so
this costs seconds of build time.
