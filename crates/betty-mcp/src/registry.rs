//! An MCP registry: looking servers up, and turning an entry into something Betty can run.
//!
//! The official MCP registry (<https://registry.modelcontextprotocol.io>) keeps a public list of MCP servers. It holds
//! no programs, only what is needed to use one: the package it comes in or the address it is at, and the keys and
//! options it wants. Its interface is an open one that other registries offer too, so the address is a setting.
//!
//! Anybody can publish there, and the registry vouches only for the publisher's name. So an entry is untrusted text:
//!
//! - what is shown of it is cleaned of control characters, and cut to a sensible length;
//! - the program that is run is picked here from the kind of package (`npx`, `uvx`, `docker`, `dnx`), never taken from
//!   the entry, and package names that could be read as options are refused;
//! - an entry with a `${...}` of its own is refused, since Betty would fill that in with the person's own variables and
//!   keys;
//! - the version that was looked at is the one that is run, by number, until the person adds another.
//!
//! None of that makes a server safe. A program from the registry runs with the person's own access, which is why
//! [`Way::runs`] gives the whole command, to be read before saying yes.

use crate::client::{ServerConfig, is_local_url, read_capped, stable_hash};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    time::Duration,
};

/// The official MCP registry.
pub const OFFICIAL: &str = "https://registry.modelcontextprotocol.io";

/// How long an answer from the registry is good for. It asks apps to come by rarely and to keep what they got.
const FRESH: Duration = Duration::from_secs(60 * 60);
/// How long an old answer is kept, for when the registry can't be reached.
const KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const WAIT: Duration = Duration::from_secs(20);
const MAX_ANSWER: usize = 8 * 1024 * 1024;
/// How many entries one page holds (the registry's own limit is 100).
const PAGE: usize = 100;

/// A registry, and where its answers are kept for a while.
pub struct Registry {
    base: String,
    http: reqwest::Client,
    cache: Option<PathBuf>,
}

/// One page of servers.
#[derive(Debug, Default, Serialize)]
pub struct Page {
    pub servers: Vec<Entry>,
    /// Where the next page starts, when there is one.
    pub next: Option<String>,
    /// The registry couldn't be reached, and this is what it said earlier.
    pub old: bool,
}

/// One server, as the registry describes it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Entry {
    /// Its full name, such as `io.github.someone/weather`. The part before the slash is proven to be the publisher's.
    pub name: String,
    pub title: String,
    pub description: String,
    pub version: String,
    /// `active`, or `deprecated` when its publisher advises against using it.
    pub status: String,
    pub status_message: String,
    pub repository: String,
    pub website: String,
    /// When this version was published (as the registry writes it).
    pub published: String,
    /// The ways to use it: one of its packages, run on this computer, or an address it is already running at.
    pub ways: Vec<Way>,
}

/// One way to use a server.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Way {
    /// Its number, counting from 1, for choosing it.
    pub number: usize,
    /// Whether it is a program that runs on this computer, or a service somewhere else.
    pub online: bool,
    /// Where it comes from: `npm`, `PyPI`, `a container`, `NuGet`, or the service's host.
    pub source: String,
    /// The whole command, or the address. What the person fills in is shown as `<name>`.
    pub runs: String,
    /// The program it takes, such as `npx` (or, for a container, `docker` or `podman`).
    pub needs: String,
    /// None of the programs that would do is installed here.
    pub missing: bool,
    /// Where to get it, when it is missing.
    pub comes_with: String,
    /// Why Betty can't use this one. Empty when it can.
    pub why_not: String,
    /// Things to know before choosing it.
    pub notes: Vec<String>,
    /// What to ask the person.
    pub inputs: Vec<Input>,
    #[serde(skip)]
    recipe: Recipe,
}

/// Something the person fills in: a key, a folder, an option.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Input {
    pub id: String,
    pub description: String,
    pub required: bool,
    /// A key or a password: kept apart from the settings, and not shown while it is typed.
    pub secret: bool,
    pub default: String,
    pub placeholder: String,
    /// The values it may have, when there are only a few.
    pub choices: Vec<String>,
    /// `text`, `number`, `path` or `switch` (which is `true` or `false`).
    pub kind: String,
    /// Several values may be given, one a line.
    pub many: bool,
}

/// How a [`Way`] is put together once the person's answers are there.
#[derive(Clone, Debug, Default)]
struct Recipe {
    programs: Vec<&'static str>,
    args: Vec<Piece>,
    env: Vec<(String, Piece)>,
    url: Piece,
    headers: Vec<(String, Piece)>,
}

/// Something made of fixed text and answers: an argument (with its flag), a variable's value, an address.
#[derive(Clone, Debug, Default)]
struct Piece {
    /// The option's name, for an argument such as `--port 8080`.
    flag: String,
    parts: Vec<Part>,
    /// A flag that is there or not, rather than one with a value after it.
    switch: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    /// The input with this number.
    Input(usize),
}

/// A server ready to be written into the settings: how to reach it, with `${key:NAME}` where a key goes, and the keys.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filled {
    pub config: ServerConfig,
    pub keys: BTreeMap<String, String>,
}

impl Registry {
    /// `base` is the registry's address; `cache` a folder for its answers (None: they aren't kept).
    pub fn new(base: &str, cache: Option<PathBuf>) -> Result<Registry, String> {
        let base = base.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(format!(
                "The registry's address has to start with https://, and {base:?} doesn't."
            ));
        }
        let mut http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(WAIT)
            .user_agent(concat!("betty/", env!("CARGO_PKG_VERSION")));
        if is_local_url(&base) {
            http = http.no_proxy();
        }
        let http = http.build().map_err(|e| e.without_url().to_string())?;
        Ok(Registry { base, http, cache })
    }

    /// Servers whose name has the words in `query`, the likeliest first, or simply the list when there are none.
    /// `after` is a page's `next`.
    ///
    /// The registry looks for one piece of text in the whole name, and most names start with `io.github.`. So it is
    /// asked twice: for the word at the start of a server's own name, after the publisher's, and for it anywhere.
    pub async fn search(&self, query: &str, after: Option<&str>) -> Result<Page, String> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let Some(word) = words.iter().max_by_key(|w| w.chars().count()) else {
            return self.page("", after).await;
        };
        if word.chars().count() < 3 {
            return Err("Search for a word of at least three letters.".into());
        }
        // Everybody's name on GitHub has this in it, so looking for it anywhere would find them all.
        let everywhere = !"io.github.".contains(word.as_str());
        let own = format!("/{word}");
        let mut page = match (after, everywhere) {
            (None, true) => {
                let (first, second) = tokio::join!(self.page(&own, None), self.page(word, None));
                let (mut first, second) = (first?, second?);
                first.servers.extend(second.servers);
                first.next = second.next;
                first.old |= second.old;
                first
            }
            (after, true) => self.page(word, after).await?,
            (after, false) => self.page(&own, after).await?,
        };
        let mut seen = HashSet::new();
        page.servers.retain(|e| fits(e, &words) && seen.insert(e.name.clone()));
        page.servers.sort_by_cached_key(|e| rank(e, word));
        Ok(page)
    }

    /// One server, in the version given or its latest.
    pub async fn entry(&self, name: &str, version: Option<&str>) -> Result<Entry, String> {
        let url = format!(
            "{}/v0.1/servers/{}/versions/{}",
            self.base,
            encoded(name),
            encoded(version.unwrap_or("latest"))
        );
        let (answer, _) = self.get(&url).await.map_err(|e| match e {
            Refused::NotThere => match version {
                Some(v) => format!("The registry has no server called {name} in version {v}."),
                None => format!("The registry has no server called {name}. `betty mcp search` finds them."),
            },
            Refused::Other(e) => e,
        })?;
        Entry::read(&answer)
            .filter(|e| e.name == name)
            .ok_or_else(|| format!("The registry's entry for {name} can't be read."))
    }

    async fn page(&self, search: &str, after: Option<&str>) -> Result<Page, String> {
        let mut url = format!("{}/v0.1/servers?version=latest&limit={PAGE}", self.base);
        if !search.is_empty() {
            url.push_str(&format!("&search={}", encoded(search)));
        }
        if let Some(c) = after {
            url.push_str(&format!("&cursor={}", encoded(c)));
        }
        let (answer, old) = self.get(&url).await.map_err(|e| match e {
            Refused::NotThere => format!("There is no MCP registry at {}.", self.base),
            Refused::Other(e) => e,
        })?;
        let servers = answer
            .get("servers")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} didn't answer the way an MCP registry does.", self.base))?;
        Ok(Page {
            servers: servers.iter().filter_map(Entry::read).collect(),
            next: answer
                .pointer("/metadata/nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(String::from),
            old,
        })
    }

    /// GET an address, or take the answer from the cache. The second value is whether that answer is an old one, used
    /// because the registry can't be reached.
    async fn get(&self, url: &str) -> Result<(Value, bool), Refused> {
        let file = self
            .cache
            .as_ref()
            .map(|dir| dir.join(format!("{:016x}.json", stable_hash(url))));
        let kept = |max: Duration| -> Option<Value> {
            let file = file.as_ref()?;
            let age = std::fs::metadata(file).ok()?.modified().ok()?.elapsed().ok()?;
            let whole: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
            // Two addresses could share a file's name, however unlikely that is.
            (age < max && whole.get("url")?.as_str()? == url).then(|| whole.get("answer").cloned())?
        };
        if let Some(answer) = kept(FRESH) {
            return Ok((answer, false));
        }
        let asked = async {
            let resp = self.http.get(url).send().await.map_err(|e| {
                let why = if e.is_timeout() {
                    "it took too long"
                } else {
                    "no connection"
                };
                Refused::Other(format!("The registry at {} can't be reached ({why}).", self.base))
            })?;
            let status = resp.status();
            if status.as_u16() == 404 {
                return Err(Refused::NotThere);
            }
            if status.as_u16() == 429 {
                return Err(Refused::Other("The registry is busy. Try again in a minute.".into()));
            }
            if !status.is_success() {
                return Err(Refused::Other(format!(
                    "The registry at {} answered {status}.",
                    self.base
                )));
            }
            let text = read_capped(resp, MAX_ANSWER).await.map_err(Refused::Other)?;
            serde_json::from_str::<Value>(&text)
                .map_err(|_| Refused::Other(format!("{} didn't answer the way an MCP registry does.", self.base)))
        };
        match asked.await {
            Ok(answer) => {
                if let Some(file) = &file {
                    keep(file, url, &answer);
                }
                Ok((answer, false))
            }
            Err(Refused::NotThere) => Err(Refused::NotThere),
            Err(e) => kept(KEPT).map(|answer| (answer, true)).ok_or(e),
        }
    }
}

enum Refused {
    NotThere,
    Other(String),
}

/// Keep an answer, and drop those nobody would use any more. Not being able to is no reason to fail.
fn keep(file: &std::path::Path, url: &str, answer: &Value) {
    let Some(dir) = file.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    for old in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let gone = old
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > KEPT));
        if gone && old.path().extension().is_some_and(|x| x == "json") {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let _ = std::fs::write(file, serde_json::json!({"url": url, "answer": answer}).to_string());
}

/// Whether every word is somewhere in an entry, not counting what every GitHub name starts with.
fn fits(e: &Entry, words: &[String]) -> bool {
    let name = e.name.to_lowercase();
    let text = format!(
        "{} {} {}",
        name.strip_prefix("io.github.").unwrap_or(&name),
        e.title.to_lowercase(),
        e.description.to_lowercase()
    );
    words.iter().all(|w| text.contains(w))
}

/// Where an entry goes in a search for `word`: a server called just that first, and the one that is also published by
/// its namesake, or by the protocol's own project, before all others.
fn rank(e: &Entry, word: &str) -> (u8, usize, String) {
    let name = e.name.to_lowercase();
    let (publisher, own) = name.split_once('/').unwrap_or(("", &name));
    // Everybody who publishes from GitHub has that in their name.
    let publisher = publisher.strip_prefix("io.github.").unwrap_or(publisher);
    let bare = short_name(own);
    let title = e.title.to_lowercase();
    // The protocol's own project publishes a few plain servers (files, git and the like), which are a good first look.
    let namesake = publisher == "modelcontextprotocol" || publisher.split('.').any(|p| p == word);
    let how = if bare == word || title == word {
        if namesake { 0 } else { 1 }
    } else if namesake {
        2
    } else if own.split(['-', '_', '.']).any(|w| w == word) {
        3
    } else {
        4
    };
    (how + if e.status == "active" { 0 } else { 5 }, own.len(), name)
}

/// A server's name without its publisher and the words that nearly all of them have, for calling it something short in
/// the settings: `io.github.someone/weather-mcp-server` is `weather`. It fits the rules for a server's name.
pub fn short_name(name: &str) -> String {
    let own = name.rsplit('/').next().unwrap_or(name).to_lowercase();
    let words = |all: bool| -> String {
        own.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty() && (all || !matches!(*w, "mcp" | "server")))
            .collect::<Vec<_>>()
            .join("-")
    };
    let mut short = words(false);
    if short.is_empty() {
        short = words(true);
    }
    short.truncate(24);
    let short = short.trim_end_matches('-');
    if short.is_empty() {
        "server".into()
    } else {
        short.into()
    }
}

impl Entry {
    /// Read an entry (`{"server": ..., "_meta": ...}`). None when it has no usable name, or was taken down.
    fn read(whole: &Value) -> Option<Entry> {
        let s = whole.get("server")?;
        let name = s.get("name")?.as_str()?;
        if name.len() > 200 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)) {
            return None;
        }
        let meta = whole.pointer("/_meta/io.modelcontextprotocol.registry~1official");
        let about = |key: &str| meta.map(|m| text(m, key, 300)).unwrap_or_default();
        let status = about("status");
        if status == "deleted" {
            return None;
        }
        let link = |v: Option<&Value>| {
            v.and_then(Value::as_str)
                .filter(|u| u.starts_with("https://") && !u.contains(|c: char| c.is_whitespace() || c.is_control()))
                .unwrap_or("")
                .to_string()
        };
        let mut ways: Vec<Way> = list(s, "packages").map(Way::package).collect();
        ways.extend(list(s, "remotes").map(Way::remote));
        for (i, w) in ways.iter_mut().enumerate() {
            w.number = i + 1;
        }
        Some(Entry {
            name: name.into(),
            title: text(s, "title", 100),
            description: text(s, "description", 500),
            version: text(s, "version", 60),
            status: if status.is_empty() { "active".into() } else { status },
            status_message: about("statusMessage"),
            repository: link(s.pointer("/repository/url")),
            website: link(s.get("websiteUrl")),
            published: about("publishedAt"),
            ways,
        })
    }

    /// Whether Betty can use it in some way.
    pub fn usable(&self) -> bool {
        self.ways.iter().any(|w| w.why_not.is_empty())
    }
}

impl Way {
    /// A package that runs on this computer.
    fn package(p: &Value) -> Way {
        let kind = text(p, "registryType", 30);
        let id = raw(p, "identifier");
        let version = raw(p, "version");
        let mut way = Way {
            source: match kind.as_str() {
                "npm" => "npm".into(),
                "pypi" => "PyPI".into(),
                "oci" => "a container".into(),
                "nuget" => "NuGet".into(),
                "mcpb" => "a bundle".into(),
                other => other.to_string(),
            },
            ..Way::default()
        };
        let mut b = Builder::default();
        let transport = raw(p.get("transport").unwrap_or(&Value::Null), "type");
        if !transport.is_empty() && transport != "stdio" {
            way.why_not = "It starts a web server of its own instead of talking to the program that started it, which \
                           Betty can't use yet."
                .into();
            return way;
        }
        let home = raw(p, "registryBaseUrl");
        let usual = match kind.as_str() {
            "npm" => "https://registry.npmjs.org",
            "pypi" => "https://pypi.org",
            "nuget" => "https://api.nuget.org",
            _ => "",
        };
        if !usual.is_empty() && !home.is_empty() && !home.starts_with(usual) {
            way.why_not = format!(
                "It comes from a package registry other than the usual one ({}).",
                plain(home, 100)
            );
            return way;
        }
        // A name that starts with a dash would be read as an option by the program it is given to.
        let sound = |s: &str, extra: &[u8]| {
            !s.is_empty()
                && s.len() < 300
                && !s.starts_with(['-', '.', '/'])
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-+".contains(&c) || extra.contains(&c))
        };
        let odd = !match kind.as_str() {
            "npm" => sound(id.strip_prefix('@').unwrap_or(id), b"/~") && sound(version, b""),
            "pypi" | "nuget" => sound(id, b"") && sound(version, b"!"),
            "oci" => sound(id, b"/:@") && (version.is_empty() || sound(version, b"")),
            _ => true,
        };
        if odd {
            way.why_not = "Its entry doesn't name a package and a version the way it should.".into();
            return way;
        }
        let env: Vec<&Value> = list(p, "environmentVariables").collect();
        let before: Vec<&Value> = list(p, "runtimeArguments").collect();
        match kind.as_str() {
            "npm" => {
                b.recipe.programs = vec!["npx"];
                if !before.iter().any(|a| is_flag(a, &["-y", "--yes"])) {
                    b.fixed("-y");
                }
                b.arguments(&before);
                b.fixed(&format!("{id}@{version}"));
            }
            "pypi" => {
                b.recipe.programs = vec!["uvx"];
                b.arguments(&before);
                b.fixed(&format!("{id}@{version}"));
            }
            "nuget" => {
                b.recipe.programs = vec!["dnx"];
                b.arguments(&before);
                b.fixed(&format!("{id}@{version}"));
                b.fixed("--yes");
            }
            "oci" => {
                b.recipe.programs = vec!["docker", "podman"];
                b.fixed("run");
                b.fixed("-i");
                b.fixed("--rm");
                let rest: Vec<&Value> = before
                    .into_iter()
                    .filter(|a| !is_flag(a, &["run", "-i", "--interactive", "--rm"]))
                    .collect();
                let start = b.recipe.args.len();
                b.container_options(&rest);
                if b.recipe.args[start..].iter().any(|a| a.flag != "-e") {
                    way.notes.push(
                        "Its entry gives the container more options than usual. Look at them in the command: they can \
                         let it reach your files or your network."
                            .into(),
                    );
                }
                // The container has variables of its own, so each is named to be passed on.
                for e in &env {
                    let name = raw(e, "name");
                    if is_variable(name) {
                        b.recipe.args.push(Piece {
                            flag: "-e".into(),
                            parts: vec![Part::Text(name.into())],
                            switch: false,
                        });
                    }
                }
                let tagged = id.rsplit('/').next().is_some_and(|last| last.contains([':', '@']));
                b.fixed(&if tagged || version.is_empty() {
                    id.to_string()
                } else {
                    format!("{id}:{version}")
                });
            }
            "mcpb" => {
                way.why_not = "It comes as a bundle made for other desktop apps, which Betty can't open.".into();
                return way;
            }
            other => {
                way.why_not = format!("It comes as a kind of package that Betty doesn't know ({other}).");
                return way;
            }
        }
        let after: Vec<&Value> = list(p, "packageArguments").collect();
        b.arguments(&after);
        for e in &env {
            let name = raw(e, "name");
            if is_variable(name) {
                let piece = b.piece(e, name, "");
                b.recipe.env.push((name.into(), piece));
            }
        }
        way.needs = b.recipe.programs.join(" or ");
        way.missing = !b.recipe.programs.iter().any(|p| installed(p));
        if way.missing {
            way.comes_with = comes_with(b.recipe.programs[0]).into();
        }
        b.finish(way)
    }

    /// A service that is already running somewhere.
    fn remote(r: &Value) -> Way {
        let mut way = Way {
            online: true,
            ..Way::default()
        };
        let mut b = Builder::default();
        let url = raw(r, "url");
        b.recipe.url = b.template(url, r.get("variables"));
        for h in list(r, "headers") {
            let name = raw(h, "name");
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)) {
                continue;
            }
            let piece = b.piece(h, name, "");
            b.recipe.headers.push((name.into(), piece));
        }
        let after_scheme = url.split_once("://").map_or("", |(_, rest)| rest);
        way.source = plain(after_scheme.split(['/', '?', '#']).next().unwrap_or(""), 100);
        if raw(r, "type") != "streamable-http" {
            way.why_not = "It uses MCP's older way of talking over the web (SSE), which Betty doesn't.".into();
        } else if !url.starts_with("https://") && !is_local_url(url) {
            way.why_not = "Its address isn't a secure one (https).".into();
        } else if way.source.is_empty() || way.source.contains('@') || url.contains(char::is_whitespace) {
            way.why_not = "Its entry doesn't give a proper address.".into();
        }
        b.finish(way)
    }

    /// Put the person's answers in. What isn't answered takes its default when it is needed, and is left out when it
    /// isn't.
    pub fn fill(&self, answers: &BTreeMap<String, String>) -> Result<Filled, String> {
        if !self.why_not.is_empty() {
            return Err(self.why_not.clone());
        }
        if let Some(unknown) = answers.keys().find(|k| !self.inputs.iter().any(|i| i.id == **k)) {
            return Err(format!("It doesn't ask for anything called {unknown}."));
        }
        let mut given: Vec<Option<String>> = Vec::new();
        for i in &self.inputs {
            let answer = answers.get(&i.id).map(|a| a.trim()).unwrap_or_default();
            let answer = if answer.is_empty() && (i.required || i.kind == "switch") {
                i.default.as_str()
            } else {
                answer
            };
            if answer.is_empty() {
                if i.required {
                    return Err(format!("It needs {}.", i.id));
                }
                given.push(None);
                continue;
            }
            if answer.contains(|c: char| c.is_control() && !(i.many && c == '\n')) {
                return Err(format!("{} has a character in it that can't be used.", i.id));
            }
            if !i.choices.is_empty() && !i.choices.iter().any(|c| c == answer) {
                return Err(format!("{} has to be one of: {}.", i.id, i.choices.join(", ")));
            }
            given.push(Some(answer.to_string()));
        }
        let mut out = Filled::default();
        let r = &self.recipe;
        if let Some(first) = r.programs.first() {
            let found = r.programs.iter().find(|p| installed(p)).unwrap_or(first);
            out.config.command = found.to_string();
        }
        for (name, piece) in &r.env {
            if let Some(v) = self.put(piece, &given, &mut out.keys, |s| s.into()) {
                out.config.env.insert(name.clone(), v);
            }
        }
        for a in &r.args {
            // A variable passed on to a container that has no value isn't passed on.
            if a.flag == "-e"
                && let [Part::Text(name)] = a.parts.as_slice()
                && !out.config.env.contains_key(name)
            {
                continue;
            }
            if a.switch {
                let [Part::Input(n)] = a.parts.as_slice() else { continue };
                match given[*n].as_deref() {
                    Some("true") => out.config.args.push(a.flag.clone()),
                    // Said outright where leaving it out would mean yes.
                    Some("false") if self.inputs[*n].default == "true" => {
                        out.config.args.push(format!("{}=false", a.flag));
                    }
                    _ => {}
                }
                continue;
            }
            let many = match a.parts.as_slice() {
                [Part::Input(n)] if self.inputs[*n].many => given[*n].clone(),
                _ => None,
            };
            let values: Vec<String> = match many {
                Some(lines) => lines
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect(),
                None => self.put(a, &given, &mut out.keys, |s| s.into()).into_iter().collect(),
            };
            for v in values {
                if !a.flag.is_empty() {
                    out.config.args.push(a.flag.clone());
                }
                if !v.is_empty() {
                    out.config.args.push(v);
                }
            }
        }
        if self.online {
            out.config.url = self
                .put(&r.url, &given, &mut out.keys, encoded_in_address)
                .ok_or("It needs its whole address.")?;
            for (name, piece) in &r.headers {
                let Some(mut v) = self.put(piece, &given, &mut out.keys, |s| s.into()) else {
                    continue;
                };
                // The standard has the kind of key in front of it, and entries only sometimes say so.
                if name.eq_ignore_ascii_case("authorization")
                    && let [Part::Input(n)] = piece.parts.as_slice()
                    && given[*n].as_ref().is_some_and(|g| !g.contains(' '))
                {
                    v = format!("Bearer {v}");
                }
                out.config.headers.insert(name.clone(), v);
            }
        }
        Ok(out)
    }

    /// One piece with the answers in it, and its keys put aside. None when an answer it needs isn't there.
    fn put(
        &self,
        piece: &Piece,
        given: &[Option<String>],
        keys: &mut BTreeMap<String, String>,
        write: fn(&str) -> String,
    ) -> Option<String> {
        let mut out = String::new();
        for p in &piece.parts {
            match p {
                Part::Text(t) => out.push_str(t),
                Part::Input(n) => {
                    let value = write(given[*n].as_deref()?);
                    if self.inputs[*n].secret {
                        let name = key_name(&self.inputs[*n].id);
                        out.push_str(&format!("${{key:{name}}}"));
                        keys.insert(name, value);
                    } else {
                        out.push_str(&value);
                    }
                }
            }
        }
        Some(out)
    }
}

/// Collects a way's inputs while its pieces are read.
#[derive(Default)]
struct Builder {
    recipe: Recipe,
    inputs: Vec<Input>,
    /// The entry has a `${` of its own.
    reaches_in: bool,
}

impl Builder {
    fn fixed(&mut self, word: &str) {
        let parts = vec![self.words(word)];
        self.recipe.args.push(Piece {
            parts,
            ..Piece::default()
        });
    }

    /// Fixed text from the entry.
    fn words(&mut self, t: &str) -> Part {
        self.reaches_in |= t.contains("${");
        Part::Text(t.to_string())
    }

    fn input(&mut self, v: &Value, id: &str) -> Part {
        let mut id: String = plain(id, 60);
        if id.is_empty() {
            id = "value".into();
        }
        // The same answer goes in both places when a variable is used twice; other things of one name are told apart.
        let mut unique = id.clone();
        let mut n = 2;
        while self.inputs.iter().any(|i| i.id == unique) {
            unique = format!("{id} {n}");
            n += 1;
        }
        let yes = |key: &str| v.get(key).and_then(Value::as_bool).unwrap_or(false);
        self.reaches_in |=
            raw(v, "default").contains("${") || list(v, "choices").filter_map(Value::as_str).any(|c| c.contains("${"));
        self.inputs.push(Input {
            id: unique,
            description: text(v, "description", 500),
            required: yes("isRequired"),
            secret: yes("isSecret"),
            default: text(v, "default", 500),
            placeholder: text(v, "placeholder", 200),
            choices: list(v, "choices")
                .filter_map(Value::as_str)
                .map(|c| plain(c, 200))
                .collect(),
            kind: match raw(v, "format") {
                "number" => "number",
                "boolean" => "switch",
                "filepath" => "path",
                _ => "text",
            }
            .into(),
            many: yes("isRepeated"),
        });
        Part::Input(self.inputs.len() - 1)
    }

    /// Text with `{name}` in it, each an input described in `variables`.
    fn template(&mut self, t: &str, variables: Option<&Value>) -> Piece {
        let mut parts = Vec::new();
        let mut used: Vec<(String, Part)> = Vec::new();
        let mut rest = t;
        while let Some((before, after)) = rest.split_once('{') {
            // Only a described name is one to fill in: braces are also just braces, as in a piece of JSON.
            let found = after.split_once('}').and_then(|(name, tail)| {
                let described = variables.and_then(|v| v.get(name));
                described.map(|d| (name, d, tail))
            });
            match found {
                Some((name, described, tail)) => {
                    if !before.is_empty() {
                        parts.push(self.words(before));
                    }
                    let part = match used.iter().find(|(n, _)| n == name) {
                        Some((_, p)) => p.clone(),
                        None => self.input(described, name),
                    };
                    used.push((name.to_string(), part.clone()));
                    parts.push(part);
                    rest = tail;
                }
                None => {
                    parts.push(self.words(&format!("{before}{{")));
                    rest = after;
                }
            }
        }
        if !rest.is_empty() {
            parts.push(self.words(rest));
        }
        Piece {
            parts,
            ..Piece::default()
        }
    }

    /// A value the entry describes: fixed, with places to fill in, or asked for as a whole, as `id`.
    fn piece(&mut self, v: &Value, id: &str, flag: &str) -> Piece {
        let value = raw(v, "value");
        let mut piece = if value.is_empty() {
            Piece {
                parts: vec![self.input(v, id)],
                ..Piece::default()
            }
        } else {
            self.template(value, v.get("variables"))
        };
        piece.flag = flag.into();
        piece
    }

    fn arguments(&mut self, all: &[&Value]) {
        for a in all {
            let mut flag = raw(a, "name").trim().to_string();
            if raw(a, "type") != "named" || flag.is_empty() {
                let hint = raw(a, "valueHint");
                let id = if !hint.is_empty() {
                    hint.to_string()
                } else {
                    let words = text(a, "description", 40);
                    if words.is_empty() { "value".into() } else { words }
                };
                let piece = self.piece(a, &id, "");
                self.recipe.args.push(piece);
                continue;
            }
            if !flag.starts_with('-') {
                flag = format!("--{flag}");
            }
            self.reaches_in |= flag.contains("${");
            let has = |key: &str| a.get(key).is_some_and(|v| !v.is_null());
            let asks = [
                "value",
                "default",
                "description",
                "placeholder",
                "choices",
                "format",
                "valueHint",
            ]
            .into_iter()
            .any(has);
            let boolean = raw(a, "format") == "boolean" && !has("value");
            // A flag that takes no value: nothing is said about one, or it is a yes-or-no that has to be yes.
            if !asks || (boolean && !has("default") && a.get("isRequired") == Some(&Value::Bool(true))) {
                self.recipe.args.push(Piece {
                    flag,
                    parts: vec![Part::Text(String::new())],
                    switch: false,
                });
                continue;
            }
            let mut piece = self.piece(a, flag.trim_start_matches('-'), &flag);
            piece.switch = boolean;
            self.recipe.args.push(piece);
        }
    }

    /// `docker run`'s options. A variable given as `-e NAME=VALUE` becomes one of the container's own that is only
    /// passed on by name, so that a key in it isn't there for every program that lists what is running.
    fn container_options(&mut self, all: &[&Value]) {
        for a in all {
            let value = raw(a, "value");
            if is_flag(a, &["-e", "--env"])
                && let Some((name, value)) = value.split_once('=')
                && is_variable(name)
            {
                let piece = self.template(value, a.get("variables"));
                self.recipe.env.push((name.into(), piece));
                self.recipe.args.push(Piece {
                    flag: "-e".into(),
                    parts: vec![Part::Text(name.into())],
                    switch: false,
                });
            } else {
                self.arguments(&[*a]);
            }
        }
    }

    fn finish(self, mut way: Way) -> Way {
        way.inputs = self.inputs;
        way.recipe = self.recipe;
        if self.reaches_in && way.why_not.is_empty() {
            way.why_not = "Its entry asks for something of yours by itself (it has a ${...} in it), so it can't be \
                           trusted."
                .into();
        }
        way.runs = way.shown();
        way
    }
}

impl Way {
    /// The command or the address for the person to read, with `<name>` for each thing they fill in.
    fn shown(&self) -> String {
        let write = |p: &Piece| -> String {
            p.parts
                .iter()
                .map(|x| match x {
                    Part::Text(t) => plain(t, 2_000),
                    Part::Input(n) => format!("<{}>", self.inputs[*n].id),
                })
                .collect()
        };
        if self.online {
            return write(&self.recipe.url);
        }
        let Some(program) = self.recipe.programs.first() else {
            return String::new();
        };
        // What the entry sets for the program by itself goes in front, as it would in a terminal.
        let mut words: Vec<String> = (self.recipe.env.iter())
            .filter(|(_, p)| p.parts.iter().all(|x| matches!(x, Part::Text(_))))
            .map(|(name, p)| format!("{name}={}", quoted(&write(p))))
            .collect();
        words.push(program.to_string());
        for a in &self.recipe.args {
            if !a.flag.is_empty() {
                words.push(quoted(&plain(&a.flag, 200)));
            }
            let value = write(a);
            if !value.is_empty() && !a.switch {
                words.push(quoted(&value));
            }
        }
        words.join(" ")
    }
}

/// A word as it would be typed in a terminal, so that where one ends and the next begins can be seen.
pub fn quoted(word: &str) -> String {
    let safe = |c: char| c.is_alphanumeric() || "-_./=:@,+<>~".contains(c);
    if !word.is_empty() && (word.chars().all(safe) || (word.starts_with('<') && word.ends_with('>'))) {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Whether an argument is one of these, given as a name or as a value.
fn is_flag(a: &Value, flags: &[&str]) -> bool {
    let name = raw(a, "name").trim();
    flags.contains(&if name.is_empty() { raw(a, "value").trim() } else { name })
}

fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The name a key is kept under.
fn key_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Where to get a program that a package needs.
pub fn comes_with(program: &str) -> &'static str {
    match program {
        "npx" => "It comes with Node.js (https://nodejs.org).",
        "uvx" => "It comes with uv (https://docs.astral.sh/uv).",
        "docker" | "podman" => "Your distribution has a package for either.",
        "dnx" => "It comes with the .NET SDK, version 10 or newer (https://dotnet.microsoft.com).",
        _ => "",
    }
}

/// Whether a program of this name is on the `PATH`.
pub fn installed(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn raw<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A text of the entry's, for people to read.
fn text(v: &Value, key: &str, max: usize) -> String {
    plain(raw(v, key), max)
}

/// `s` on one line, without control characters or the marks that turn the direction of text around (either could make
/// a terminal or a window show something else than what is there), and at most `max` characters long.
pub fn plain(s: &str, max: usize) -> String {
    let hidden =
        |c: char| matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    let clean: String = s
        .chars()
        .filter(|c| !hidden(*c))
        .map(|c| if c.is_control() || c.is_whitespace() { ' ' } else { c })
        .collect();
    let one = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    let mut cut: String = one.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `s` as one part of an address.
fn encoded(s: &str) -> String {
    escape(s, b"-._~")
}

/// An answer put into an address: it can hold a host with a port, and nothing that would start another part of it.
fn encoded_in_address(s: &str) -> String {
    escape(s, b"-._~:")
}

fn escape(s: &str, keep: &[u8]) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || keep.contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
