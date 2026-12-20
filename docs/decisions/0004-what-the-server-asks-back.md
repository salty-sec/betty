# 0004: Replies keep what the server asks to have sent back

Decided 2026-12-20, milestone 2.

## What

A model reply (`Reply`) and an assistant message in the conversation (`Message::Assistant`) gained an optional field,
`server_state`, holding a JSON value that Betty never reads. A client puts in it whatever its API wants sent back
with that reply on later requests, and only that client uses it. Today that is:

- the signed thinking blocks of Anthropic's Messages API (`thinking` with its `signature`, and `redacted_thinking`);
- the encrypted reasoning items of OpenAI's Responses API, when the profile asks for them.

The field is saved in the session log with the message, so a session read back can carry on with it.

## Why

When a model thinks and then calls a tool, Anthropic's API wants that thinking sent back, with its signature,
exactly as it came, on the next request of the same turn; it refuses the request otherwise. The Responses API works
the same way for reasoning when the server stores nothing. Betty's conversation had no place for either. A field that
holds an opaque value keeps the core free of any one API's details (decision 0001) while letting each client send
back what its server needs.

## Cost

One more optional field on a message. Messages from other APIs leave it empty, and an empty field isn't written to
the session log, so older logs read back unchanged. A conversation that switches APIs midway loses the kept thinking,
which only costs the model its earlier reasoning.
