# 0014: Firefox works for the page tools, and each session has a private localhost

Decided 2026-12-23. It changes one part of [0013](0013-tools-are-offered-where-they-can-work.md): "page tools talk to
the browser over pipes" now holds for the Chromium family only.

## What

- The page tools drive **Firefox** as well as the Chromium family. Where both are installed, a Chromium-family browser
  is still taken first.
- The sandboxed commands of one session share a **private `localhost`**: a network namespace with nothing in it but the
  loopback interface. The page tools' browser runs in it too, unless the page is on the computer's own `localhost`.
- The browser is **contained** by the same helper that runs the commands: Landlock lets it read the system's folders,
  the project and the person's fonts, and write its own profile only.
- A model that starts a browser with a command, and fails, is **told about the page tools**, or that there is no browser
  here.

## Why

An agent was asked for a web page and to check it before handing it over. The page was finished early on. It then spent
most of the session trying to look at it, and never delivered it: there was a Firefox on that computer but no Chromium,
so the page tools weren't offered and nothing said so; a server it started couldn't be reached by its next command,
because each command had an empty network of its own; and every browser it started from a command failed in the
sandbox, each with another error about something else.

Each of these was Betty's to solve, not the model's. Firefox is what most Linux desktops come with, so "install
Chromium" is a poor answer. And a sandbox in which a server can't be tested makes people switch the sandbox off.

## How the risks are kept small

- **Firefox can only be driven over a port**, and 0013 chose pipes because any local program can connect to a port. In
  the private `localhost`, only the session's own commands could. Firefox also takes one session at a time, and Betty
  opens it as soon as Firefox says it is ready, so a second program is refused. If one was faster, Betty is the one
  refused, and it stops that browser. What such a program would get is a browser with an empty profile that can read
  nothing it couldn't read itself.
- **Firefox doesn't ask before it loads a file**, as a Chromium-family browser does, so the check of each request can't
  keep a page from showing one. The kernel does it instead, and does it for pictures, frames and whatever else a page
  may try. Where the browser can't be contained, a page with a frame that leaves the project isn't reported at all.
- **A shared `localhost` lets one command talk to another's server.** They are the same model's commands, with the same
  rights to the same files, so nothing is gained by it that wasn't there before. The person's own services stay out of
  reach, which matters more: many of them trust whatever comes from the computer itself.

## What else was considered

- *Letting commands use the computer's `localhost`.* The simplest. But then any command can reach every service on the
  computer without asking: model servers, databases, notebooks.
- *A browser inside the command's sandbox*, for the model to start as it likes. Browsers need rights that commands are
  refused for good reasons, and each model would have to find the right switches again.
- *Installing a Chromium for the person.* A large download that nobody asked for, when a browser is there already.
- *Marionette*, Firefox's older protocol. It can't stop a request for a check.

## Cost

Two protocols instead of one, in `chrome.rs` and `firefox.rs`, behind the same functions. The browser starts again when
the model goes from its own server's page to one on the computer. A browser in the private `localhost` can't load
anything from the internet even with `allow_external`, so pages opened as files run on the computer's network when that
is set.
