# Reporting a security problem

Betty runs commands that a model wrote, on your own computer. Its sandbox and its approvals are what make that
reasonable, so a hole in either of them is serious, and we want to know.

**Please report it privately.** On this repository's page on GitHub, open the **Security** tab and choose **Report a
vulnerability**. Only the maintainers can see what you write there. Please don't open a public issue before there is a
fix.

Tell us what you did, what happened, your system and kernel version, and what `betty sandbox` prints. A small script
for the scripted model ([docs/scripts.md](docs/scripts.md)) that shows the problem is ideal, because it needs no real
model. If an AI tool helped you to find it or to write the report, say so, and please check that the problem is real
first.

Betty is looked after in its maintainers' spare time. You will get an answer as soon as somebody has read it, and
credit for the find if you'd like it.

## What counts

- A command in the sandbox that writes where it shouldn't, reaches the network, or gets at your session's sockets.
- A change or a command that runs without the question that the permission mode or your rules call for.
- A project that loosens Betty's settings, or runs something, without having been trusted.
- A key or password that ends up in a log, a note or a request where it doesn't belong.
- A web page or a file that makes one of Betty's own tools do any of these.

## What doesn't

- Anything done in `full_access` mode, with `--no-sandbox`, or by a call that you allowed. Those switch the protection
  off, and say so.
- A model that follows bad advice it read somewhere, as long as the sandbox and the approvals held. That can happen
  with every model, and is the reason why both exist.
- Commands in the sandbox reading files. They may read what you can read, as
  [permissions-and-sandbox.md](docs/permissions-and-sandbox.md) explains. Getting what they read out of the sandbox
  and onto the network does count.

Betty has no numbered releases yet. Fixes go to `main`, so please check that the problem is still there.
