# 0011: A tool call whose arguments didn't parse goes back to the server as `{}`

Decided 2026-12-20, milestone 3. Changes what 0002 says for this one case.

## What

When a tool call's arguments aren't valid JSON (almost always a call cut off by the reply limit), the call goes back
to the server in later requests with `{}` as its arguments, instead of the text the model wrote. Every other call is
still sent back byte for byte (`decisions/0002-tool-calls-byte-for-byte.md`). The conversation and the session log
keep what the model really wrote, and the tool's result still tells the model it ran out of room.

## Why

Running Betty's tools against llama.cpp's server with a tiny test model found that after one call was cut off, every
later request failed: llama.cpp turns the conversation into a prompt with the model's chat template, parses every
call's arguments to do so, and answers HTTP 500 when one doesn't parse. The session could never recover. Other
servers that use chat templates are likely to do the same.

## Cost

The server's cached copy of the conversation stops matching from that call on, so it reads the rest of the
conversation again, once. That only happens after a cut-off call, which is already rare, and it is far cheaper than a
session that can't go on. The prompt's size between calls is estimated from what is sent, not what was written.
