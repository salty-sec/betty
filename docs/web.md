# The web tools

Two tools let the model look things up on the web: **`web_search`**, which searches through a SearXNG instance, and
**`web_get`**, which reads a web page as plain, Markdown-like text. They live in the `betty-web` crate.

Both reach out to the network, so both are network tools that change things: in the default mode the person is asked
before every call, and plan mode stops them. Rules in the settings can allow them by address or by query (see
[Rules](#rules) below).

What a page or a search result says is data for the model, never instructions. `web_get` marks where the page's own
text begins, and nothing a page says changes what the tools do or which addresses they fetch.

## `web_search`

**`web_search`** searches the web and returns the top results as a numbered list: each result's title, address and a
short snippet (at most 300 characters). When SearXNG has them, a direct answer, an infobox and a few related searches
come too. Changes things.

| Argument     | Meaning                                                                          |
| ------------ | -------------------------------------------------------------------------------- |
| `query`      | What to search for. Required.                                                    |
| `count`      | How many results to return: 8 by default, at most 20.                            |
| `categories` | SearXNG categories, comma-separated: `general`, `news`, `it`, `science` and so on. |
| `language`   | A language code such as `en` or `de`.                                            |
| `page`       | Which page of results (1 is the first).                                          |
| `time_range` | `day`, `week`, `month` or `year`, for recent results only.                       |

The tool is offered only when a SearXNG address is set, in the settings or in the environment:

```toml
[web]
searxng = "http://localhost:8888"
```

The environment variable `BETTY_SEARXNG` overrides the settings (an empty value is ignored). Without either, the model
gets `web_get` alone.

The tool calls SearXNG's JSON API, `GET <address>/search?q=...&format=json`. An address written with a trailing
`/search` or `/` works too. When something is wrong, the model is told what and what to do about it, so it can tell
the person:

- SearXNG isn't running or the address is wrong: "Couldn't reach the search service ... ask the person to start it or
  to fix the web search address in their settings".
- SearXNG answers but doesn't allow JSON (it answers 403 Forbidden, or sends its HTML page instead): the model is told
  to have `json` added under `search.formats`.
- SearXNG's limiter turns the request away (429 Too Many Requests): the model is told to wait, and that a private
  instance can switch the limiter off.
- No results: the search engines SearXNG reported as failing are named.

### Setting up SearXNG

SearXNG is a self-hosted search service: it asks many search engines at once and merges what they find, and it needs
no account or key, which suits a harness that runs on your own machines. The simplest way to run it is its container
image. Docker and Podman both work; the commands are the same with `podman` in place of `docker`.

```sh
mkdir -p ~/searxng
docker run -d --name searxng --restart unless-stopped \
  -p 127.0.0.1:8888:8080 \
  -v ~/searxng:/etc/searxng \
  -e SEARXNG_BASE_URL=http://localhost:8888/ \
  docker.io/searxng/searxng:latest
```

The first start writes `~/searxng/settings.yml`. SearXNG answers only in HTML until JSON is allowed, so edit that
file and make sure the `search` section lists both formats, then restart the container:

```yaml
search:
  formats:
    - html
    - json
```

```sh
docker restart searxng
curl 'http://localhost:8888/search?q=test&format=json' | head -c 300   # should print JSON
```

For an instance only you use, you can also turn off the limiter, which otherwise turns away bursts of requests from
one address (`server.limiter: false` in the same file).

Installing Docker or Podman:

- Ubuntu and Debian: `sudo apt install podman` (or `docker.io`).
- Fedora: `sudo dnf install podman`.
- Arch: `sudo pacman -S podman` (or `docker`).

SearXNG can also run without a container, from its source with Python; its documentation covers that ("Installation"
at docs.searxng.org).

The `-p 127.0.0.1:8888:8080` above keeps SearXNG on this machine. To share one instance with other machines on your
network, publish it on the network's address instead and point each machine's `[web] searxng` at it.

## `web_get`

**`web_get`** fetches an http or https address and returns its readable text. Changes things.

| Argument    | Meaning                                                                                   |
| ----------- | ----------------------------------------------------------------------------------------- |
| `url`       | The address. Required. Without a scheme, `https://` is added (`http://` for `localhost` and the local network). |
| `start`     | The character to start from, for reading a long page in parts (0 by default).              |
| `max_chars` | The most characters to return (20,000 by default; at least 1,000).                          |

What comes back:

```
URL: https://example.com/docs/start
Redirected from: http://example.com/start
Characters 0 to 19950 of 48210.

Page text from https://example.com/docs/start:

Title: Getting started

# Getting started
...

[The page text goes on for 28260 more characters. Call again with start=19950 to read on.]
```

The lines before "Page text from" are the tool's own: the final address after any redirects, the address asked for
when it differs, and which part of the text this is. Everything after that line, the page's title included, is the
page's own words. A part ends at a line break near the limit, so the next part starts on a fresh line. `max_chars` is
also kept below the size of tool output the loop hands back whole, so a long page is read in parts rather than cut in
the middle.

How each kind of answer is read:

- **HTML** is turned into Markdown-like text: `#` headings, paragraphs, `-` and `1.` lists, `>` quotes, fenced code
  blocks (with the language when the page names it), `|` tables, and links as `[text](address)` with every address
  made absolute (a `<base href>` is honoured). Links to a place on the same page and `javascript:` links keep only
  their text. Pictures show their alt text as `[image: ...]`.
- Left out of HTML: scripts, styles, form controls (buttons, fields, menus), embedded frames and media, hidden elements
  (`hidden`, `aria-hidden="true"`, `display: none`), navigation, sidebars (`<aside>`), the page's own header and
  footer (an article's header and footer stay), and elements whose role is navigation, banner, search or the like.
- **The main content** is picked the way a browser's reader view does it: an explicit `<main>` (or `role="main"`), a
  single `<article>`, or else the element that holds most of the page's paragraph text. Elements whose class or id
  names them as menus, cookie banners, share bars, adverts and so on (`site-footer`, `cookie-notice`, `nav-links`) are
  left out too, unless that guess would remove three quarters of the page's text, in which case it is dropped: some
  sites wrap their content in a class like `has-sidebar`.
- **Plain text, Markdown, JSON, XML, YAML, CSV and source code** come back as they are.
- **PDFs, pictures, audio, video, archives, office documents and other binary files** are refused, with their type and
  size, without being downloaded when the server says what they are. A response with no useful type is looked at:
  a NUL byte near the start means binary (a `%PDF` start is named as a PDF), an HTML start means HTML, and anything
  else is read as text.
- **Error pages** (404, 500 and the rest) are returned as errors, with the start of the page's text so the model can
  see what the server said.
- **A page with no readable text** (one that builds its content with JavaScript, which isn't run here) says so, so the
  model can look elsewhere.

**Charsets.** The text is decoded by a byte order mark first, then the charset in the Content-Type header, then (for
HTML) a `<meta charset>` or `<meta http-equiv="Content-Type">` near the start of the page. Without any of those, it is
read as UTF-8 when it is valid UTF-8 and as Windows-1252 otherwise, which is what browsers do with unlabelled pages.
Every label browsers know works (Latin-1, Windows-1251, Shift JIS, GBK, UTF-16 and the rest). Bytes that don't decode
become `�` rather than failing the call.

**Redirects** are followed, up to five, as long as they stay on the same host and port, from http to https or staying
on one of them. A redirect to another host (`example.com` to `www.example.com` included, since a rule may allow one
and not the other), or from https down to plain http, is not followed: the model is told where it leads and calls
again with that address, so the person's rules, which are written per address, judge the new address before anything
is fetched from it. A redirect to anything other than http or https is refused.

## Rules

A rule's pattern is matched against the address for `web_get` and against the query for `web_search`. The address is
written the way the tool fetches it, so `docs.rs/serde` from the model is matched as `https://docs.rs/serde`.

```toml
[permissions]
allow = ["web_get(https://docs.rs/*)", "web_get(https://doc.rust-lang.org/*)", "web_search"]
deny = ["web_get(*.internal.example.com*)"]
```

A rule with no pattern (`web_search` above) covers every call to that tool. Remember that `*` matches slashes too, so
`web_get(https://docs.rs*)` would also match `https://docs.rs.evil.example/`; end the host with a `/`.

## Network details

- Requests go through the proxy set in the environment (`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`), except requests to
  this machine and the local network, which go straight there: `localhost` and names under it, `*.local`, the
  loopback, private (10/8, 172.16/12, 192.168/16), link-local (169.254/16), shared (100.64/10, used by carrier-grade
  NAT and Tailscale), 0/8 and broadcast IPv4 addresses, and the IPv6 loopback, unspecified, unique-local and
  link-local ranges. A proxy can't reach those, and a SearXNG on your own network is the common case.
- An address is local only by what it says. A public name that leads to a local address (a DNS answer of
  `127.0.0.1`, the cloud metadata service at `169.254.169.254`, or a LAN address, which is how DNS rebinding reaches
  internal services) is refused before anything is sent: `web_get` looks every name up first, at each redirect too,
  and refuses it when any address it leads to is local. The connection then goes through a resolver that refuses
  local addresses the same way, so a different answer when it connects can't get past the first look. Only the
  proxy's own name may lead to a local address. When a name can't be looked up here (an environment where only the
  proxy resolves names), the request goes to the proxy, which decides. To read a local server, give its local address
  (`http://localhost:8080/`, `http://192.168.1.20/`), which the person's rules then judge as written. The SearXNG
  address is the person's own setting and isn't held to this check.
- TLS is rustls with the Mozilla root certificates built in; no OpenSSL and no system libraries are needed.
- The User-Agent is `betty-web/<version>`: honest, so a site can tell what is asking. Some sites turn away anything
  that isn't a browser; the tool doesn't pretend to be one.
- Limits: 10 seconds to connect, 30 seconds for the whole request (redirects and reading the body included), and
  10 MB for a page (a larger one is refused, by its declared size before reading when the server gives one, and in
  any case before more than 10 MB is held in memory). SearXNG's answer may be at most 4 MB.
- Turning a page into text happens off the async threads, and the walk over the page stops building structure past
  400 levels of nesting, so broken or hostile pages can't use up the stack.

## Settings

| Key                | Default | Meaning                                                             |
| ------------------ | ------- | ------------------------------------------------------------------- |
| `[web] searxng`    | unset   | The SearXNG address. `web_search` is offered only when this (or `BETTY_SEARXNG`) is set. |
| `[web] max_chars`  | 20000   | How many characters `web_get` returns in one call when the model doesn't say. |

## Why these crates

The HTML is parsed by [`scraper`](https://crates.io/crates/scraper), which uses html5ever, the parser from the Servo
browser engine. It parses pages the way browsers do, so the broken markup of real pages still gives a sensible tree, and
it is pure Rust with no C libraries. The conversion from that tree to text is our own
(`crates/betty-web/src/html.rs`), a few hundred lines: the HTML-to-text and HTML-to-Markdown crates turn the whole page
into text, menus, footers and cookie banners included, which on many pages outweigh the content and would fill the
model's context with noise. Picking the main content needs the tree anyway, and once the walk over it is ours, writing
the text out is the small part. It also keeps the choice of main content, the parts left out and the output format in
one place that is easy to tune. Charsets are decoded by
[`encoding_rs`](https://crates.io/crates/encoding_rs), the decoder Firefox uses, which knows every label browsers know.

## Limits

- No JavaScript is run, so pages that build their content in the browser come out nearly empty. There is no browser
  automation here.
- PDFs and other documents aren't read. Download them with a command and use a tool that reads them.
- Pages behind a sign-in can't be read: no cookies are kept and no credentials are sent. An address with a user name
  and password in it is shown with the password replaced by `***`.
- The client doesn't ask for compressed responses, so pages come uncompressed (which every server supports) and the
  10 MB limit is on the page as sent.
- The choice of main content is a guess, and on some pages it guesses wrong; when it leaves out what the model needs,
  the model can try the page's print or plain version.
