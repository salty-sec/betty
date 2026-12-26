# 0022: Thinking from earlier turns is kept until the conversation is shortened

Decided 2026-12-25.

## What

A model's thinking used to go back to the server only within the turn that wrote it. With a chat-completions profile
that sends thinking at all (`send_thinking`), it now goes back in later turns too. It is left out, all of it at once,
when the conversation is trimmed or compacted. `keep_thinking` in a profile turns this off, or on for the Messages and
Responses APIs, where it is off unless asked for.

## Why

Local model servers keep what they have read of a conversation and start from there the next time, but only up to the
first difference. Leaving out the old thinking when a new turn began was a difference right at the turn's first reply,
so the server read the whole turn again, with every file and command output in it. In saved sessions the first words of
the next answer came 24 to 100 seconds late because of it, with nothing on screen to say why. The longer the work, the
worse it got, and the slower the computer.

Trimming and compacting change the conversation from an early point anyway, so the old thinking can go then at no extra
cost. It is the first thing to go, before any tool output is cut.

What the model sees doesn't change against its makers' wishes: the server's chat template decides which thinking is
put in the prompt. Many templates leave out everything from before the last request, whatever Betty sends.

For Anthropic's and OpenAI's own services the default stays as it was: they have rules of their own on which thinking
may come back, and charge for what they read.

## Cost

Old thinking takes room in the context, so a model that thinks a lot is trimmed or compacted somewhat earlier than
before. With a template that leaves the thinking out by itself nothing is gained: the server still reads that turn
again. And Betty can't tell such a template from the others, so when she has to estimate the size of a conversation
from scratch (after a rewind, or when one is carried on) she counts thinking that the model won't see, until the server
has given its own count with the next reply.
