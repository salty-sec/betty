# 0002: Tool calls go back to the server exactly as the model wrote them

Decided 2026-12-20, milestone 1. Carries over a measured lesson from an earlier prototype.

## What

Each tool call keeps the raw text of its arguments (`ToolCall::raw`) as well as the parsed JSON. Model clients send
the raw text back unchanged on every later request. The parsed arguments keep the model's key order
(`serde_json`'s `preserve_order` feature), for clients that have to rebuild a call.

## Why

Local model servers keep a cache of the conversation they have already read, and it only helps while each new request
starts with exactly the same tokens as the last. A tool call that comes back with its keys sorted or its spacing
changed no longer matches, so the server reads everything from that point again. In that prototype's first run on Qwen 4 this
cost 21,000 tokens and about 35 seconds after one large file write. Shannon's proxy made the same fix for Claude Code.

## Cost

Every tool call is stored twice in memory and in the session log. Calls are small next to the conversation, so this
is cheap.
