# The page tools

The page tools let the model see and use the pages it is building: an HTML file in the project, or a web app served
on this computer by a development server. They drive a headless browser, Firefox or one of the Chromium family
(Chromium, Google Chrome, Microsoft Edge, Brave, or Chrome's small "headless shell"), so the model sees what a person
would see, including the errors a page prints to its console. They live in the `betty-page` crate.

They are for the person's own work only. They open files inside the project and addresses on this computer
(`localhost`, `127.0.0.1` and the rest of `127.0.0.0/8`, `[::1]`, names ending in `.localhost`, and `0.0.0.0`, which
is opened as `127.0.0.1`), on any port. Anything on the internet is refused with a message pointing the model to the
web tools (`web.md`).

## Servers the model starts

The usual way to check a web app is to start its server and open it, and that works from inside the sandbox: the model
runs the server with `bash` in the background, then opens `http://localhost:8000/` with `look_at_page`.

Two places can be meant by `localhost` here. The session's sandboxed commands share a private one, where nothing is
but what they start (`permissions-and-sandbox.md`), and the computer has its own, where your own development server
runs. Betty finds out which one the page is in: it looks for the port in the private one first, then on the computer,
and gives a server that has only just been started three seconds to begin listening. The model doesn't have to know any
of this.

The browser is in one of the two places at a time. When a page in the other one is asked for, it starts again there,
which takes a second or two. Whatever the page before it held is gone then, as it is when any new page is opened.

## The tools

There is one browser per session with one tab, shared by all four tools: after `click`, `read_page` sees the page the
click led to. Every tool that loads a page waits for it to load and for its network to go quiet for a moment (at most
15 seconds for the load), and each report ends with what went wrong on the page since the last report: console
errors and warnings, uncaught exceptions, requests that failed or answered with an error status, requests refused
because they would have left the computer, and dialogs the page opened.

**`look_at_page`** takes a picture of a page. Arguments: `url` (a file in the project such as `index.html` or
`site/about.html`, or a local address such as `http://localhost:5173` or just `localhost:3000/app`; without it, the
page already open), `width` and `height` (the window in CSS pixels, 1280 by 800 unless the settings say otherwise),
`full_page` (the whole page, not just the window; at most 4,000 pixels tall) and `wait_ms` (an extra wait before the
picture, at most 10 seconds, for animations). The picture comes back as a PNG, or as a JPEG when the PNG would be over
about 3 MB, which happens with photographs and gradients. Along with it the model gets the page's address and title,
the picture's size, whether the page goes on below it, and the problems on the page. A model that can't see pictures
gets a short note in the picture's place (see `models.md`), and still gets the text, which is often enough to find
an error. Only looks.

**`read_page`** reads a page as text: headings (`# Title`), paragraphs, lists, table rows (`a | b`), the text of
pictures that have one, and every element that can be clicked or typed into, numbered:

```
# Sign in
[1] textbox "Email" (email) = "ada@example.com"
[2] textbox "Password" (password) (8 characters, hidden)
[3] checkbox "Remember me" not checked
[4] select "Language" = "English" options: English, Norsk
[5] link "Forgot your password?" -> /reset
[6] button "Sign in"
```

Argument: `url` (as for `look_at_page`; without it, the page already open). The numbers are what `click` and `type`
take. A password field's value is never shown, only its length. Hidden elements are left out; open shadow roots are
read; frames are listed but not read. Besides links, buttons and fields, elements that only look clickable (a pointer
cursor, a click handler written in the HTML, a `tabindex`) are numbered too, as `clickable`, because many apps build
their buttons from plain elements. The text is cut at 12,000 characters, with a note saying how many numbered
elements are below the cut; their numbers still work. Only looks.

**`click`** clicks an element. Arguments: `ref` (a number from `read_page`) or `selector` (a CSS selector; the first
match is used, and the report says when there were more), and `url` (open this page first, which only makes sense
with a selector). The click is a real mouse press at the middle of the element after scrolling it into view, so the
page's handlers run as they would for a person. If something else covers that point (a dialog, an overlay, a cookie
banner), the click isn't made and the model is told what covers it, rather than clicking the wrong thing. The report
says what changed: whether the page moved to a new address (and its title), whether its text changed, and any new
problems. Changes things.

**`type`** replaces what a field holds. Arguments: `ref` or `selector`, as for `click`; `text`; and `submit` (press
Enter afterwards, which sends a form from a text field). Text goes in through the browser's own text input, so the
page sees the same events as for typing. For a drop-down list (`select`), `text` picks the option with that text (or
value, or the first whose text contains it). Date, time, colour and range fields are set directly, in the field's own
format (`2026-12-31` for a date). Checkboxes, radio buttons and buttons are refused with a pointer to `click`. The
report gives what the field holds afterwards (a password only by its length) and, after `submit`, where the page went.
Changes things.

### Element numbers

`read_page` keeps the elements it numbered in a list on the page. When a new page loads, that list is gone with the
old page, so a number from before can never point at an element of a different page: the model is told to call
`read_page` again. The same happens when the element has been removed (an app that redraws itself). `click` and
`type` say in their report when the page has loaded anew and the old numbers no longer apply.

### Why `click` and `type` ask first

`look_at_page` and `read_page` only look, so they run without asking, like `read`, and plan mode allows them. `click`
and `type` act on a page, and what a page does when clicked is up to the page: a button may delete a record in the
local database or post a form to the development server. So they count as changing things (tool kind `other`): in
the default mode they ask first, and plan mode stops them. A permission rule can let them through for one site; the
rule is matched against the address given in `url`, or else the address of the page already open, as the model sees
it (a project file as its path, such as `index.html`):

```toml
[permissions]
allow = ["click(http://localhost:5173/*)", "type(http://localhost:5173/*)", "click(index.html)"]
```

## What a page may do

A page opened by these tools runs its own scripts, as it would for a person, and `look_at_page`, `read_page` and the
check after an edit open pages without asking. So what a page may reach is limited twice over: it may not leave the
computer, and on the computer it is kept to its own place.

**Nothing leaves the computer.** A page may only load what is local: files inside the project, addresses on this
computer, and the browser's own `data:` and `blob:` addresses. Everything else is refused before it leaves the
browser, so a page can't pull in a script or font from a CDN, send data to a server elsewhere, or navigate to the
internet; each refusal is listed in the report as `blocked (not local)`. This holds for links the model clicks, too.

**A page keeps to its own place.** This computer runs other services on local ports, such as a model server, a
notebook server or another project's development server, and many of them trust whatever reaches them from the
computer itself. A page mustn't be able to post to them just because the model looked at it. So:

- a page opened as a file may load only files inside the project, and nothing on any local port (not even with
  `allow_external`, which is about the internet);
- a page opened from a local server (`http://localhost:5173/`) may reach only the server on that same port, by any of
  the computer's own names (`localhost`, `127.0.0.1`, `[::1]`), including its WebSocket for live reloading; another
  port is refused unless `allow_external` is set;
- `click` and `type` act on the page that is open, so the same rules hold for whatever they set off.

Each such refusal is listed as `blocked (not this page's own files or server)`.

These are enforced in layers, each catching what the one before might miss:

1. Every request the tab makes stops for a check (the browser's own request interception) and is let through or
   refused by the rules above. This is on whatever the settings say, since files outside the project and other local
   ports are refused either way. Firefox stops for requests to servers only, not for files.
2. After every load and every action, and before anything from the page is reported, the address the tab shows is
   checked against the same rules. A page can move itself (by script, or a link) in ways the request check may not
   see: the browser loads files without always asking it, for one. If the page is somewhere it may not be (a file
   outside the project, say, which a page in the project could otherwise open and have its text read back), the tab
   is sent to an empty page, the tool reports an error naming where the page went, and nothing from it is returned.
3. When outside requests aren't allowed, the browser is told to send anything not local to a proxy on
   `127.0.0.1:9`, where nothing listens, which catches requests the interception doesn't see (WebSockets, workers).
4. Names other than `localhost` don't resolve, so not even a DNS lookup leaves the computer.
5. **The browser itself is contained**, where Betty's sandbox can do that. The Linux kernel lets it read the system's
   own folders, the project and your fonts, and write only its own profile. A page that shows a file from your home
   folder shows an error instead, whichever way it asked. In the private `localhost` the browser also has no way out:
   there is no network there, and no port but those the session opened.

When a page needs something from outside (a CDN script during development, say), the person can allow it with
`[pages] allow_external = true`. Then pages load what they ask for from the internet, as in a normal browser, and a
served page may reach other local ports too; a page opened as a file still reaches no local port, and no page may
show a file outside the project.

The browser is contained whenever it is in the private `localhost`, which is where it starts when the sandbox works.
In the computer's own `localhost`, Firefox is contained too, because it loads files without stopping for the check
above; a Chromium-family browser stops for it, and runs as it is. If a browser doesn't start contained on your
computer, Betty starts it without: pages opened from files and from your own servers work as before, but a server the
model started in the sandbox can't be reached, and the report says so. With Firefox, a page that puts a file from
outside the project in a frame is then not shown at all.

Where the system doesn't let Betty make a private `localhost` (Ubuntu as installed, for one:
`permissions-and-sandbox.md` says what changes that), each command has an empty network and no server the model starts
can be opened. The tools say so rather than asking for the server to be started, and pages opened from files still work.

Dialogs are answered so the page doesn't stop: `alert` and "leave this page?" are accepted; `confirm` and `prompt`
are dismissed (the cautious answer). Each is listed in the report. Links and `window.open` that would open a new tab
open in the same tab, since the tools look at one tab only.

What the model reads from a page is data, like a file's contents: text on a page never counts as an instruction.

## Checks after an edit

`Pages::page_errors` loads a project file in a tab of its own and lists what went wrong on it (console errors,
uncaught exceptions, failed and refused requests). The checks after an edit (`checks.md`) use it for HTML files, so
the model hears about a broken script straight after saving the page. It uses its own tab, so the page the model has
open is left as it was.

This check runs the page's own scripts in the browser: that is how it finds them failing. It is the one check after
an edit that runs project code, and it runs it only inside the browser, under the rules above: the page may load
files from the project and nothing else on the computer (no local port, whatever `allow_external` says), and if it
moves itself outside the project, that is reported as a problem and nothing from there is kept.

## Settings

All in the `[pages]` table:

| Key | Default | What it does |
| --- | --- | --- |
| `browser` | found | The browser to use: a path, or a program name on `PATH`. A name with `firefox` in it (or LibreWolf, Waterfox or Floorp) is driven as Firefox, any other as Chromium. |
| `allow_external` | `false` | Let pages load things from other computers. |
| `sandbox` | on, except as root | Run the browser in its own sandbox. |
| `width`, `height` | `1280`, `800` | The window size when a call doesn't give one. |

The `BETTY_BROWSER` environment variable names a browser too; the setting wins when both are given.

## Installing a browser

When no browser is given, Betty looks for one in this order: `BETTY_BROWSER`, then these names on `PATH`:
`chromium`, `chromium-browser`, `google-chrome`, `google-chrome-stable`, `microsoft-edge`, `microsoft-edge-stable`,
`brave-browser`, `headless_shell`, `chrome-headless-shell`, `chrome`, `firefox`, `firefox-esr`,
`firefox-developer-edition`, `librewolf`; then the usual application folders on a Mac; and last the browsers Playwright
downloads (in `PLAYWRIGHT_BROWSERS_PATH`, `~/.cache/ms-playwright` or `~/Library/Caches/ms-playwright`), preferring the
newest headless shell, which starts fastest and is all these tools need.

Most Linux desktops come with Firefox, and then there is nothing to install. Your own Firefox isn't touched: Betty
starts another one, out of sight, with an empty profile that is deleted afterwards, so your windows, logins and history
stay out of it.

- **Firefox:** the package your system offers. It has to be a fairly recent one: the tools were made with version 162,
  and an older one that lacks something they need says so.

- **Any Linux, without root:** `npx playwright install chromium-headless-shell` downloads Chrome's headless shell into
  `~/.cache/ms-playwright`, where Betty finds it. On a minimal system it may need libraries the system lacks;
  `sudo npx playwright install-deps chromium` installs them on Ubuntu and Debian.
- **Ubuntu:** Google Chrome's `.deb` from google.com (`sudo apt install ./google-chrome-stable_current_amd64.deb`).
  Ubuntu's `chromium` package installs the snap, which works, but the snap can't read hidden folders in your home
  folder, and its own sandbox rules can get in the way.
- **Debian:** `sudo apt install chromium`.
- **Fedora:** `sudo dnf install chromium`.
- **Arch:** `sudo pacman -S chromium`.
- **Mac:** Google Chrome, Chromium, Edge or Brave in `/Applications` is found as it is.

When no browser is found, Betty says so when the session starts, with these instructions, and doesn't offer the page
tools; the rest works as usual. A model that then tries to start a browser with a command is told that there is none, so
that it finishes its work and says what it couldn't check, rather than trying one program after the other.

## How the browser runs

The browser starts the first time a page tool needs it (so a session that never looks at a page never starts one)
and runs until the session ends. It runs headless, with a fresh profile in a private temporary folder that is removed
when it stops, without extensions, sync, background updates or first-run screens, and with its cache off, so a page
being edited is never shown from an old copy.

A Chromium-family browser talks to Betty over two pipes (`--remote-debugging-pipe`) rather than a debugging port. A
port on `localhost` is open to every program on the computer, and to every user of a shared one, and whoever connects to
it controls the browser; a pipe is open only to Betty.

Firefox has only a port, for WebDriver BiDi, the standard protocol browsers are automated with. In the private
`localhost`, only the session's own commands could reach that port. It also takes commands from one session at a time,
and Betty opens that one as soon as the browser is up; if another program got in first, Betty stops the browser and says
so. `docs/decisions/0014-firefox-and-a-private-localhost.md` has the reasoning.

A Firefox that is driven normally loosens some of its own rules, such as letting a page opened from a file read other
files. Betty switches that off, so the model sees the page fail where it would fail for you.

It runs in a process group of its own. When the session ends (or `Pages::shutdown` is called), the browser is asked
to close, given a moment, and then the whole group is killed, so none of its helper processes are left behind. If the
browser dies during a session (it crashed, or someone killed it), the next page tool starts a new one and says so,
since the page it had open is gone.

### The browser's sandbox and root

Chromium normally runs each page in a sandbox of its own, which needs either unprivileged user namespaces or a setuid
helper. It refuses to start as root with its sandbox on, and root is how most containers run, so as root the sandbox
is turned off (`--no-sandbox`) unless `[pages] sandbox = true` says otherwise. That is acceptable here because the
pages it shows are the person's own files and local servers, and with outside requests refused a page can't fetch
anything hostile. As any other user the sandbox stays on. Some systems (Ubuntu 24.04 among them) restrict user
namespaces, so a downloaded browser can't start its sandbox; the error says so, and either a packaged browser
(Google Chrome's `.deb` brings a helper that works) or `[pages] sandbox = false` fixes it.

## Limits

- **Pages opened as files can't use modules or `fetch()`.** Browsers refuse `<script type="module">` and `fetch()` in
  a page opened from a file, for you as for the model. When a page fails that way, the report says to serve the folder instead (for example
  `python3 -m http.server 8000` in the background, then `http://localhost:8000/`).
- **A picture can show another file, when the browser isn't contained.** The page itself may never be a file outside
  the project, but a picture in a project page that points at one is refused only if the browser lets the request check
  see that load, which isn't certain for files. If it isn't refused, a picture of the page could show it. Its scripts
  can't read it, and nothing can be sent off the computer. A contained browser can't open the file at all.
- **Workers and WebSockets aren't kept to the page's own port** on the computer's own `localhost`. The request check
  doesn't always see what a worker or a WebSocket asks for, and the proxy only catches addresses off the computer, so
  these two could still reach another local port. In the private `localhost` there is no such port to reach.
- **One browser isn't the other.** A page is checked in the browser found on the computer. What only another one does
  differently isn't noticed.
- One tab: pop-ups and new tabs open in the same tab, and frames are listed but not read by `read_page`. Closed
  shadow roots can't be read.
- `click` presses the middle of an element; hover menus, dragging, right clicks and keyboard shortcuts other than
  Enter aren't offered.
- `confirm()` and `prompt()` are always dismissed, so a flow behind "Are you sure?" can't be completed.
- File uploads aren't supported.
- Linux and macOS only.
