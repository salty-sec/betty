//! `betty mcp search`, `show`, `add`, `list`, `remove`, `on`, `off` and `test`: finding MCP servers in a registry and
//! looking after the ones in the person's settings. `betty mcp` alone serves Betty's own tools (see `session.rs`).
//!
//! Each prints for people, or as JSON with `--json`, which is how an app offers the same as a screen. An app gives the
//! answers to `add` on standard input, so that a key is never on a command line, where other programs can see it.

use crate::current_dir;
use betty_core::tool::clip_middle;
use betty_mcp::{
    McpClient, ServerConfig,
    client::name_fits,
    registry::{Entry, Input, OFFICIAL, Registry, Way, comes_with, installed, plain, quoted, short_name},
};
use betty_tools::{
    mcp_servers::Servers,
    paths,
    settings::{McpServerDef, Settings},
};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{IsTerminal, Read, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

/// How long a server may take the first time: its package is downloaded then.
const FIRST_START: Duration = Duration::from_secs(5 * 60);

/// Said wherever a server is about to be added.
const CARE: &str = "Anybody can publish in the registry, and nobody checks what a server does. Look at who made it and at \
                    its source first.";

#[derive(Subcommand)]
pub enum McpCommand {
    /// Look for servers in the MCP registry, by a word in their names. Without a word, list them.
    Search {
        words: Vec<String>,
        /// Go on after an earlier page (its `next`).
        #[arg(long, value_name = "NEXT")]
        after: Option<String>,
        /// Print JSON, for apps.
        #[arg(long)]
        json: bool,
    },
    /// Say what a server in the registry is, how it would run, and what it needs from you.
    Show {
        /// Its full name, such as io.github.someone/weather.
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Add a server from the registry to your settings, and try it.
    Add {
        /// Its full name, such as io.github.someone/weather.
        name: String,
        /// What to call it. Its tools are named after this.
        #[arg(long = "as", value_name = "NAME")]
        called: Option<String>,
        /// Which of the ways to use it, by its number in `betty mcp show`.
        #[arg(long, value_name = "NUMBER")]
        way: Option<usize>,
        /// This version rather than the latest.
        #[arg(long)]
        version: Option<String>,
        /// Something it needs, such as --set folder=/home/you/notes. May be repeated. For a key, leave this out and
        /// type it when asked.
        #[arg(long, value_name = "NAME=VALUE")]
        set: Vec<String>,
        /// Add it without asking whether you are sure.
        #[arg(long)]
        yes: bool,
        /// For apps: read the answers from standard input, as one JSON object of names and values, ask nothing, and
        /// print JSON. The server isn't tried.
        #[arg(long)]
        json: bool,
    },
    /// List the servers in your settings.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Take a server out of your settings, and forget its keys.
    Remove { name: String },
    /// Use a server again that was switched off.
    On { name: String },
    /// Leave a server out of new sessions, without forgetting it.
    Off { name: String },
    /// Start a server, or connect to it, and say which tools it has.
    Test {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(command: McpCommand) -> ExitCode {
    let went = match command {
        McpCommand::Search { words, after, json } => search(&words.join(" "), after.as_deref(), json).await,
        McpCommand::Show { name, json } => show(&name, json).await,
        McpCommand::Add {
            name,
            called,
            way,
            version,
            set,
            yes,
            json,
        } => {
            add(Adding {
                name,
                called,
                way,
                version,
                set,
                yes,
                json,
            })
            .await
        }
        McpCommand::List { json } => list(json),
        McpCommand::Remove { name } => servers().and_then(|s| s.remove(&name)).map(|()| {
            println!("{name} is out of your settings. New sessions don't have its tools.");
        }),
        McpCommand::On { name } => servers().and_then(|s| s.switch(&name, true)).map(|()| {
            println!("{name} is on. New sessions have its tools.");
        }),
        McpCommand::Off { name } => servers().and_then(|s| s.switch(&name, false)).map(|()| {
            println!("{name} is off. New sessions don't have its tools.");
        }),
        McpCommand::Test { name, json } => test(&name, json).await,
    };
    match went {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("betty: {e}");
            ExitCode::FAILURE
        }
    }
}

type Went = Result<(), String>;

fn servers() -> Result<Servers, String> {
    Servers::of_the_person()
}

fn registry(settings: &Settings) -> Result<Registry, String> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| paths::home().map(|h| h.join(".cache")))
        .map(|c| c.join("betty/mcp-registry"));
    Registry::new(settings.mcp.registry.as_deref().unwrap_or(OFFICIAL), cache)
}

/// What a registry's server is called in the settings, if it is there.
fn added<'a>(settings: &'a Settings, name: &str) -> Option<&'a str> {
    (settings.mcp.servers.iter())
        .find(|(_, d)| d.from == name)
        .map(|(n, _)| n.as_str())
}

fn as_json(e: &Entry, settings: &Settings) -> Value {
    let mut v = serde_json::to_value(e).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        o.insert("usable".into(), json!(e.usable()));
        o.insert("added".into(), json!(added(settings, &e.name)));
        o.insert("short".into(), json!(short_name(&e.name)));
    }
    v
}

async fn search(words: &str, after: Option<&str>, json: bool) -> Went {
    let settings = servers()?.read()?;
    let page = registry(&settings)?.search(words, after).await?;
    if json {
        let all: Vec<Value> = page.servers.iter().map(|e| as_json(e, &settings)).collect();
        println!("{}", json!({"servers": all, "next": page.next, "old": page.old}));
        return Ok(());
    }
    if page.old {
        eprintln!("The registry can't be reached just now. This is what it said earlier.");
    }
    if page.servers.is_empty() {
        println!("No server has {words:?} in its name. Try another word: the registry looks only at names.");
    }
    for e in &page.servers {
        let mut marks = Vec::new();
        if let Some(n) = added(&settings, &e.name) {
            marks.push(format!("added as {n}"));
        }
        if e.status != "active" {
            marks.push(e.status.clone());
        }
        if !e.usable() {
            marks.push("can't be used by Betty".into());
        }
        let marks = if marks.is_empty() {
            String::new()
        } else {
            format!("  ({})", marks.join(", "))
        };
        println!("{}{marks}\n    {}", e.name, e.description);
    }
    if !page.servers.is_empty() {
        println!("\nSee more about one with: betty mcp show NAME");
    }
    if let Some(next) = page.next {
        println!("There are more: betty mcp search {words} --after {}", quoted(&next));
    }
    Ok(())
}

async fn show(name: &str, json: bool) -> Went {
    let settings = servers()?.read()?;
    let e = registry(&settings)?.entry(name, None).await?;
    if json {
        println!("{}", as_json(&e, &settings));
        return Ok(());
    }
    describe(&e);
    if let Some(n) = added(&settings, name) {
        println!("\nIt is in your settings already, as {n}.");
    } else if e.usable() {
        println!("\nAdd it with: betty mcp add {name}");
    }
    Ok(())
}

fn describe(e: &Entry) {
    println!(
        "{}{}, version {}",
        e.name,
        if e.title.is_empty() {
            String::new()
        } else {
            format!(" ({})", e.title)
        },
        e.version
    );
    println!("{}", e.description);
    for (what, link) in [("Source", &e.repository), ("Website", &e.website)] {
        if !link.is_empty() {
            println!("{what}: {link}");
        }
    }
    if e.status != "active" {
        println!("Its publisher marked it as {}. {}", e.status, e.status_message);
    }
    if e.ways.is_empty() {
        println!("\nIts entry doesn't say how to use it.");
    }
    for w in &e.ways {
        println!(
            "\n{}. {}",
            w.number,
            if w.online {
                format!("A service at {}", w.source)
            } else {
                format!("A program on this computer, from {}", w.source)
            }
        );
        if !w.runs.is_empty() {
            println!("   {}", w.runs);
        }
        if !w.why_not.is_empty() {
            println!("   Betty can't use this one. {}", w.why_not);
            continue;
        }
        if let Some(m) = missing(w) {
            println!("   {m}");
        }
        for n in &w.notes {
            println!("   {n}");
        }
        for i in &w.inputs {
            println!("   <{}>{}", i.id, wants(i));
        }
    }
}

/// What a program is needed for that isn't here.
fn missing(w: &Way) -> Option<String> {
    w.missing.then(|| {
        format!(
            "It needs {}, which isn't installed here. {}",
            w.needs,
            comes_with(w.needs.split(' ').next().unwrap_or(""))
        )
    })
}

/// An input in a few words: ` a key, optional: What it is`.
fn wants(i: &Input) -> String {
    let mut words = Vec::new();
    if i.secret {
        words.push("a key".to_string());
    }
    if !i.required {
        words.push("optional".into());
    }
    if !i.choices.is_empty() {
        words.push(format!("one of {}", i.choices.join(", ")));
    }
    if !i.default.is_empty() && !i.secret {
        words.push(format!("{} if left empty", i.default));
    }
    let words = words.join(", ");
    match (words.is_empty(), i.description.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!(" {}", i.description),
        (false, true) => format!(" ({words})"),
        (false, false) => format!(" ({words}) {}", i.description),
    }
}

struct Adding {
    name: String,
    called: Option<String>,
    way: Option<usize>,
    version: Option<String>,
    set: Vec<String>,
    yes: bool,
    json: bool,
}

async fn add(a: Adding) -> Went {
    let servers = servers()?;
    let settings = servers.read()?;
    let e = registry(&settings)?.entry(&a.name, a.version.as_deref()).await?;
    let asking = !a.json && std::io::stdin().is_terminal();
    if !asking && !a.json && !a.yes {
        return Err("Nobody is at the terminal to say yes. Look at it with `betty mcp show`, then add --yes.".into());
    }
    let called = match &a.called {
        Some(n) => n.trim().to_string(),
        None => free_name(&settings, &short_name(&a.name)),
    };
    let plain_name = called
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !name_fits(&called) || !plain_name || called.len() > 32 {
        return Err(format!(
            "{called:?} can't be its name. Use letters, digits and single dashes, at most 32 of them."
        ));
    }
    if settings.mcp.servers.contains_key(&called) {
        return Err(format!(
            "There is a server called {called} already. Give this one another name."
        ));
    }
    if !a.json {
        describe(&e);
        println!();
    }
    let way = choose(&e, a.way, asking)?;
    let mut answers: BTreeMap<String, String> = BTreeMap::new();
    if a.json {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|e| e.to_string())?;
        if !text.trim().is_empty() {
            answers = serde_json::from_str(&text)
                .map_err(|_| "The answers on standard input have to be a JSON object of names and values.")?;
        }
    }
    for s in &a.set {
        let (k, v) = s
            .split_once('=')
            .ok_or_else(|| format!("--set {s} needs a name and a value: --set NAME=VALUE"))?;
        answers.insert(k.into(), v.into());
    }
    if asking {
        for i in way
            .inputs
            .iter()
            .filter(|i| !answers.contains_key(&i.id))
            .collect::<Vec<_>>()
        {
            answers.insert(i.id.clone(), ask_for(i)?);
        }
    }
    let filled = way.fill(&answers)?;
    if asking && !a.yes {
        println!("\n{CARE}");
        if !way.online {
            println!(
                "It runs on this computer as you, outside Betty's sandbox:\n  {}",
                way.runs
            );
        }
        let sure = prompt(&format!("Add it to your settings as {called}? [y/N] "), false)?;
        if !matches!(sure.to_lowercase().as_str(), "y" | "yes") {
            println!("Nothing was added.");
            return Ok(());
        }
    }
    let def = McpServerDef {
        from: e.name.clone(),
        command: filled.config.command,
        args: filled.config.args,
        env: filled.config.env,
        url: filled.config.url,
        headers: filled.config.headers,
        disabled: false,
    };
    servers.add(&called, &def, &filled.keys)?;
    let file = servers.settings_file().display().to_string();
    if a.json {
        println!("{}", json!({"name": called, "version": e.version, "file": file}));
        return Ok(());
    }
    println!("Added as {called}, in {file}. New sessions have its tools.");
    println!("Trying it. The first time, this can take a few minutes...");
    test(&called, false)
        .await
        .map_err(|e| format!("{e}\nIt stays in your settings. Take it out with: betty mcp remove {called}"))
}

/// `wanted`, or `wanted-2` and so on when there is one already.
fn free_name(settings: &Settings, wanted: &str) -> String {
    let taken = |n: &str| settings.mcp.servers.contains_key(n);
    if !taken(wanted) {
        return wanted.into();
    }
    (2..)
        .map(|n| format!("{wanted}-{n}"))
        .find(|n| !taken(n))
        .unwrap_or_default()
}

fn choose(e: &Entry, number: Option<usize>, asking: bool) -> Result<&Way, String> {
    let can: Vec<&Way> = e.ways.iter().filter(|w| w.why_not.is_empty()).collect();
    if let Some(n) = number {
        let way = (e.ways.iter())
            .find(|w| w.number == n)
            .ok_or_else(|| format!("{} has no way number {n}.", e.name))?;
        return if way.why_not.is_empty() {
            Ok(way)
        } else {
            Err(format!("Betty can't use that one. {}", way.why_not))
        };
    }
    // One whose program is here before one that needs something installed first.
    let first = (can.iter().find(|w| !w.missing).or(can.first())).copied();
    let Some(first) = first else {
        return Err(match e.ways.first() {
            Some(w) => format!("Betty can't use {}. {}", e.name, w.why_not),
            None => format!("The entry for {} doesn't say how to use it.", e.name),
        });
    };
    if !asking || can.len() == 1 {
        return Ok(first);
    }
    let said = prompt(&format!("Which way? [{}] ", first.number), false)?;
    if said.is_empty() {
        return Ok(first);
    }
    (can.into_iter())
        .find(|w| w.number.to_string() == said)
        .ok_or_else(|| format!("{said} isn't one of them. Nothing was added."))
}

fn ask_for(i: &Input) -> Result<String, String> {
    loop {
        let said = prompt(&format!("{}{}: ", i.id, wants(i)), i.secret)?;
        if !said.is_empty() || !i.required || !i.default.is_empty() {
            return Ok(said);
        }
        println!("It can't do without this one. Ctrl-C stops here, and nothing is added.");
    }
}

/// Ask on the terminal. What is `hidden` isn't shown while it is typed.
fn prompt(question: &str, hidden: bool) -> Result<String, String> {
    let stty = |how: &str| {
        std::process::Command::new("stty")
            .arg(how)
            .status()
            .is_ok_and(|s| s.success())
    };
    print!("{question}");
    let _ = std::io::stdout().flush();
    let off = hidden && stty("-echo");
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if off {
        stty("echo");
        println!();
    }
    match read {
        Ok(0) => Err("Nothing was added.".into()),
        Ok(_) => Ok(line.trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn list(json: bool) -> Went {
    let servers = servers()?;
    let settings = servers.read()?;
    let all = &settings.mcp.servers;
    if json {
        let list: Vec<Value> = all
            .iter()
            .map(|(name, d)| {
                json!({
                    "name": name,
                    "from": d.from,
                    "online": !d.url.is_empty(),
                    "runs": runs(d),
                    "on": !d.disabled,
                    "missing": d.url.is_empty() && !starts(&d.command),
                })
            })
            .collect();
        let file = servers.settings_file().display().to_string();
        let registry = settings.mcp.registry.as_deref().unwrap_or(OFFICIAL);
        println!("{}", json!({"servers": list, "file": file, "registry": registry}));
        return Ok(());
    }
    if all.is_empty() {
        println!("There are no MCP servers in your settings. Find some with: betty mcp search");
    }
    for (name, d) in all {
        println!("{name}{}\n    {}", if d.disabled { "  (off)" } else { "" }, runs(d));
    }
    Ok(())
}

/// What a server in the settings runs, or its host: an address may have a key in it.
fn runs(d: &McpServerDef) -> String {
    if d.url.is_empty() {
        let words: Vec<String> = std::iter::once(&d.command).chain(&d.args).map(|w| quoted(w)).collect();
        return clip_middle(&plain(&words.join(" "), 2_000), 500);
    }
    let rest = d.url.split_once("://").map_or(d.url.as_str(), |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    plain(host.rsplit('@').next().unwrap_or(""), 200)
}

fn starts(command: &str) -> bool {
    if command.contains('/') {
        paths::expand_home(command).is_file()
    } else {
        installed(command)
    }
}

async fn test(name: &str, json: bool) -> Went {
    let servers = servers()?;
    let settings = servers.read()?;
    let def = (settings.mcp.servers.get(name)).ok_or_else(|| {
        format!("There is no MCP server called {name} in your settings. `betty mcp list` shows them.")
    })?;
    let went = connect(&servers, name, def).await;
    if json {
        println!(
            "{}",
            match went {
                Ok(tools) => json!({"ok": true, "tools": tools}),
                Err(why) => json!({"ok": false, "why": why}),
            }
        );
        return Ok(());
    }
    let tools = went?;
    println!(
        "{name} works, and has {} tool{}{}",
        tools.len(),
        if tools.len() == 1 { "" } else { "s" },
        if tools.is_empty() { "." } else { ":" }
    );
    for t in tools {
        let text = |k: &str| t[k].as_str().unwrap_or("").to_string();
        println!("  {}  {}", text("name"), text("description"));
    }
    Ok(())
}

/// Connect to a server and list its tools, or say in plain words why not.
async fn connect(servers: &Servers, name: &str, def: &McpServerDef) -> Result<Vec<Value>, String> {
    let def = servers
        .with_keys(name, def)
        .map_err(|e| format!("{name} can't be used: {e}."))?;
    let config = ServerConfig {
        first_wait: Some(FIRST_START),
        ..config(def)
    };
    let client = if config.url.is_empty() {
        McpClient::connect_stdio(name, &config, &current_dir()).await
    } else {
        McpClient::connect_http(name, &config).await
    };
    let client = client.map_err(|e| why(name, &config, &e))?;
    let tools = client.list_tools().await.map_err(|e| why(name, &config, &e))?;
    client.close().await;
    Ok(tools
        .into_iter()
        .map(|t| json!({"name": plain(&t.name, 100), "description": plain(&t.description, 160), "reads": t.read_only}))
        .collect())
}

/// A server from the settings, as the MCP client takes it.
pub fn config(def: McpServerDef) -> ServerConfig {
    ServerConfig {
        command: def.command,
        args: def.args,
        env: def.env,
        url: def.url,
        headers: def.headers,
        first_wait: None,
    }
}

/// Why a server didn't work, with what can be done about it.
fn why(name: &str, config: &ServerConfig, e: &str) -> String {
    let said = plain(e, 1_500);
    if !config.url.is_empty() && (said.contains("answered 401") || said.contains("answered 403")) {
        return if config.headers.is_empty() {
            format!(
                "{name} wants you to sign in. Betty can give a server a key, but can't sign in through a browser yet. \
                 If its website offers a key, remove the server and add it again with that."
            )
        } else {
            format!("{name} doesn't accept the key it was given. Remove it, and add it again with the right one.")
        };
    }
    if config.url.is_empty() && !starts(&config.command) {
        return format!(
            "{name} needs {}, which isn't installed here. {}",
            config.command,
            comes_with(&config.command)
        );
    }
    format!("{name} didn't work: {said}")
}
