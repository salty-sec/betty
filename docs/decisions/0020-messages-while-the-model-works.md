# 0020: What is said to the model while it works reaches it with its next step

Decided 2026-12-24. Adds to 0007.

## What

An app can send a `message` while a turn runs. Between two steps the loop takes in what has come (`Mail` in
`betty-core`), so the model reads it with its next call. A reply or a tool that is running isn't cut short. If the turn
ends first, the message starts the next one. The app hears when each has been read.

- The message goes to the server at the end of the tool result it follows, between marks that say it comes from whoever
  gave the model its work. The same marks in a tool's own output are made harmless.
- A summary carries what came during the turn along with the request, word for word and in order, and says that the
  latest counts. The newest 12,000 characters are kept.
- The turn gets its full number of steps again from there.
- It isn't one of the person's requests: `/rewind` doesn't count it, and the turn, with the thinking in it, goes on.

## Why

Requests waited for the turn to end. On local hardware a turn can take hours, so "stop checking and hand it over" came
after the checking was done, or never. In a team of agents it was worse. A message that had been overtaken two hours
earlier was delivered as the newest request, and when the context filled up soon after, the summary repeated it as the
thing to carry on with. The newer message that corrected it was waiting behind it.

Stopping the turn is no replacement: it throws away the step that is running, and the model starts its next turn with
nobody having told it to go on.

A message of its own, straight after a tool result, would be the obvious form, and chat templates can't be relied on for
it. Some refuse it. Others take it for a new request and drop the thinking of the turn so far, so the server reads
everything after that point again, which takes minutes on a laptop. At the end of the tool result, everything the
server has read stays the same. Anthropic Messages has a place for it beside the result, and it goes there.

## What it costs

- The marks take about 60 tokens a message, and they are words the model has to understand. Models that were trained on
  something else for this may do better with that; none of the servers Betty talks to has a common form for it.
- A page or a file that holds the marks is shown to the model with them changed. A model asked to edit such a file
  sees the changed form and can't match it word for word.
- A message can't interrupt a tool that runs for an hour. `cancel` does that.
