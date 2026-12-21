# 0005: A reply that reached the limit counts as cut off, whatever the server says

Decided 2026-12-20, milestone 2. Builds on the lesson from an earlier prototype's first run that a cut-off reply must be named as one.

## What

- When a server says a reply finished normally but the model wrote exactly as many tokens as the reply limit, the
  client reports the reply as cut off (`Stop::Length`).
- When Ollama answers a reply that ran into the limit inside a tool call with its HTTP 500 error ("invalid tool call
  arguments for ...: unexpected end of JSON input"), the client turns the error into a cut-off reply holding an
  unfinished call to the tool the error names.

The conformance checks ask the client to take the server's word instead (`CallOptions::trust_server_stop`), so they
still report what the server itself did.

## Why

The loop answers a tool call cut off by the reply limit with "you ran out of room; make the call again with less in
it", which a model can act on. In that prototype's first run, a cut-off call that looked like broken JSON sent the model in
circles. That only works when the loop knows the reply was cut off. Testing against Ollama 0.40.25 found two ways that
knowledge gets lost: its Responses API reports a cut-off reply as completed, and its chat, Messages and Responses APIs
all turn a tool call cut off partway into an HTTP 500 error, which would end the turn with a server error instead.

## Cost

A reply that finishes naturally on exactly the last allowed token is treated as cut off. That is rare, and the cost is
one short extra message to the model. The Ollama error is matched by its wording, so a future Ollama that words it
differently falls back to ending the turn with the error, as before, and `betty check` against Ollama will show it.
