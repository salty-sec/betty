//! Choosing a model, and the commands that only talk to model servers: `betty check` and `betty profiles`.
//! `betty ask` is in `session.rs`.

use betty_core::time::utc_now;
use betty_models::{
    Api, Client, Profile, ServerConfig,
    conformance::{self, Outcome},
    profile::{PROJECT_FOLDER, builtin_names, user_profile_folder},
    set_server_commands,
};
use clap::{Args, ValueEnum};
use std::{path::PathBuf, process::ExitCode};

/// How to choose the model: a profile, or a server address given directly.
#[derive(Args, Debug)]
pub struct ModelArgs {
    /// A model profile: a name (looked up in ~/.config/betty/profiles, then the built-in ones, then ./profiles if
    /// you trust this project) or a path to a TOML file (with a / in it, or ending in .toml). Defaults to the
    /// built-in llama-cpp profile when no --url is given.
    #[arg(long, short = 'p', value_name = "NAME")]
    profile: Option<String>,
    /// Talk to the server at this address instead of using a profile, such as http://127.0.0.1:8080/v1.
    #[arg(long, value_name = "URL", conflicts_with = "profile")]
    url: Option<String>,
    /// The API to speak with --url.
    #[arg(long, value_enum, default_value_t = ApiArg::Chat, requires = "url")]
    api: ApiArg,
    /// The model to ask for, overriding the profile's.
    #[arg(long, short = 'm', value_name = "NAME")]
    model: Option<String>,
    /// The model's context window in tokens, overriding the profile's.
    #[arg(long, value_name = "TOKENS")]
    context: Option<u64>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ApiArg {
    /// OpenAI chat completions.
    Chat,
    /// Anthropic Messages.
    Messages,
    /// OpenAI Responses.
    Responses,
}

impl ModelArgs {
    fn profile(&self) -> Result<Profile, String> {
        let mut profile = match (&self.url, &self.profile) {
            (Some(url), _) => {
                let api = match self.api {
                    ApiArg::Chat => Api::Chat,
                    ApiArg::Messages => Api::Messages,
                    ApiArg::Responses => Api::Responses,
                };
                Profile::for_url(api, url, self.model.as_deref().unwrap_or(""))
            }
            (None, name) => {
                Profile::find(name.as_deref().unwrap_or("llama-cpp"), project_trusted()).map_err(|e| e.to_string())?
            }
        };
        if let Some(m) = &self.model {
            profile.model = m.clone();
        }
        if let Some(c) = self.context {
            profile.context = c;
        }
        Ok(profile)
    }

    /// The client for the chosen model. When the profile came from a file, says which file on standard error, so
    /// the person can see what decides where their requests go.
    ///
    /// With `start_server`, the model's server is started when it isn't running, and left running at the end.
    pub fn client(&self, start_server: bool) -> Result<Client, String> {
        let mut profile = self.profile()?;
        if start_server {
            profile.look_after_server(true);
        }
        if !profile.source.is_empty() && profile.source != "built in" {
            eprintln!("betty: using the profile in {}", profile.source);
        }
        Client::new(profile).map_err(|e| e.to_string())
    }
}

/// Whether the person trusts the project in the current folder (it is listed under `trusted_projects` in their own
/// settings), which lets its `profiles/` folder be read. A profile says where requests and keys go, so a project
/// someone else wrote mustn't choose one by itself (`docs/decisions/0009-project-settings-need-trust-to-loosen.md`).
fn project_trusted() -> bool {
    betty_tools::settings::load(&crate::current_dir()).project_trusted
}

pub async fn check(model: ModelArgs, only: Vec<String>, long_tokens: u64, json: bool) -> ExitCode {
    let client = match model.client(false) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    let unknown: Vec<&String> = only
        .iter()
        .filter(|o| !conformance::CHECKS.iter().any(|(id, _)| id == o))
        .collect();
    if !unknown.is_empty() {
        let ids: Vec<&str> = conformance::CHECKS.iter().map(|(id, _)| *id).collect();
        eprintln!(
            "betty: there is no check called {}. The checks are: {}",
            unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
            ids.join(", ")
        );
        return ExitCode::from(2);
    }
    let p = client.profile();
    if !json {
        eprintln!(
            "Checking {} ({}, {}{})",
            p.name,
            p.api.label(),
            p.base_url,
            if p.model.is_empty() {
                String::new()
            } else {
                format!(", model {}", p.model)
            }
        );
    }
    let opts = conformance::Options { only, long_tokens };
    let print = |r: &conformance::CheckResult| {
        if !json {
            println!(
                "{:<9} {:<15} {:>6.1}s  {}",
                r.outcome.label(),
                r.id,
                r.seconds,
                r.detail
            );
        }
    };
    let results = conformance::run(&client, &opts, &print).await;
    if json {
        let out = serde_json::json!({
            "profile": p.name,
            "api": format!("{:?}", p.api).to_lowercase(),
            "base_url": p.base_url,
            "model": p.model,
            "date": utc_now().0,
            "results": results,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!("{}", conformance::summary(&results, p.api));
    }
    if results.iter().any(|r| r.outcome == Outcome::Fail) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// One profile as `betty profiles --json` lists it. `server` says what `betty server` can do for it: null when the
/// profile has no `[server]` table, or has one from a place whose commands Betty doesn't run. Its commands are there
/// for a form that changes them (`betty server setup`).
fn profile_json(name: &str, p: &Profile, source: &str) -> serde_json::Value {
    let server = p.server.as_ref().filter(|_| p.server_allowed).map(|s| {
        let start = !s.start.trim().is_empty();
        // Without a stop command, Betty can still stop a server it started.
        serde_json::json!({
            "start": start,
            "stop": start || !s.stop.trim().is_empty(),
            "start_command": s.start,
            "stop_command": s.stop,
        })
    });
    serde_json::json!({
        "name": name,
        "display": if p.name.is_empty() { name } else { p.name.as_str() },
        "api": match p.api { Api::Chat => "chat", Api::Messages => "messages", Api::Responses => "responses" },
        "base_url": p.base_url,
        "model": p.model,
        "context": p.context,
        "max_reply": p.max_reply,
        "vision": p.vision,
        "efforts": p.effort_names(),
        "effort": p.effort_level,
        "server": server,
        "source": source,
    })
}

pub fn profiles(json: bool) -> ExitCode {
    let trusted = project_trusted();
    let user = user_profile_folder();
    if !json {
        println!("Profiles are looked for, in order, in:");
        if let Some(f) = &user {
            println!("  {}", f.display());
        }
        println!("  the ones built into Betty");
        if trusted {
            println!("  {PROJECT_FOLDER}/ (this project, which you trust)");
        } else if std::path::Path::new(PROJECT_FOLDER).is_dir() {
            println!(
                "This project's {PROJECT_FOLDER}/ folder isn't read, because the project isn't one you've said you trust. \
                 Give a profile's path to use it, or add the project to trusted_projects in your own settings."
            );
        }
        println!();
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut listed: Vec<serde_json::Value> = Vec::new();
    let list_folder = |folder: &std::path::Path,
                       seen: &mut std::collections::BTreeSet<String>,
                       listed: &mut Vec<serde_json::Value>| {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        paths.sort();
        for path in paths {
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if !seen.insert(name.clone()) {
                continue;
            }
            match Profile::from_file(&path) {
                Ok(mut p) if json => {
                    // Only folders whose `[server]` commands Betty runs are listed (see `Profile::find`).
                    p.server_allowed = true;
                    listed.push(profile_json(&name, &p, &path.display().to_string()));
                }
                Ok(p) => println!("{name:<20} {:<26} {}  ({})", p.api.label(), p.base_url, path.display()),
                Err(e) if json => listed.push(
                    serde_json::json!({"name": name, "error": e.to_string(), "source": path.display().to_string()}),
                ),
                Err(e) => println!("{name:<20} (can't be used: {e})"),
            }
        }
    };
    if let Some(f) = &user {
        list_folder(f, &mut seen, &mut listed);
    }
    for name in builtin_names() {
        if !seen.insert(name.to_string()) {
            continue;
        }
        if let Some(p) = Profile::builtin(name) {
            if json {
                listed.push(profile_json(name, &p, "built in"));
            } else {
                println!("{name:<20} {:<26} {}  (built in)", p.api.label(), p.base_url);
            }
        }
    }
    if trusted {
        list_folder(std::path::Path::new(PROJECT_FOLDER), &mut seen, &mut listed);
    }
    if json {
        println!("{}", serde_json::Value::Array(listed));
    }
    ExitCode::SUCCESS
}

/// What `betty server` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ServerAction {
    /// Start it, wait until it is ready, and leave it running.
    Start,
    /// Stop it, and free its memory.
    Stop,
    /// Stop it if it runs, and start it again: for one that no longer answers.
    Restart,
    /// Say whether it answers, and who started it.
    Status,
    /// Say how it is started (--start), and stopped (--stop) if that takes a command, in your own profile.
    Setup,
}

/// `betty server`: look after a profile's model server from outside a session.
pub async fn server(
    action: ServerAction,
    model: ModelArgs,
    json: bool,
    start: Option<String>,
    stop: Option<String>,
) -> ExitCode {
    if action == ServerAction::Setup {
        return setup(&model, start.as_deref(), stop.as_deref().unwrap_or_default());
    }
    if start.is_some() || stop.is_some() {
        eprintln!("betty: --start and --stop go with `betty server setup`, which saves them in the profile");
        return ExitCode::from(2);
    }
    let mut profile = match model.profile() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    if !json && !profile.source.is_empty() && profile.source != "built in" {
        eprintln!("betty: using the profile in {}", profile.source);
    }
    if action == ServerAction::Status && profile.server.is_none() {
        // Looking is all right wherever it is.
        profile.server = Some(ServerConfig::default());
        profile.server_allowed = true;
    }
    profile.look_after_server(false);
    let local = profile.is_local();
    let client = match Client::new(profile) {
        Ok(c) => c.with_notices(std::sync::Arc::new(|_, message: String| eprintln!("{message}"))),
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    let Some(keeper) = client.server() else {
        eprintln!(
            "{}",
            client.profile().server_blocked().unwrap_or_else(|| {
                "This profile has no [server] table and its server is on another computer, so Betty doesn't look after \
                 it."
                .into()
            })
        );
        return ExitCode::from(2);
    };
    let how = "Tell Betty how with: betty server setup -p PROFILE --start 'THE COMMAND THAT STARTS IT'";
    match action {
        ServerAction::Status => {
            let s = keeper.status().await;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "answering": s.answering,
                        "running": s.pid.is_some() || s.left_running.is_some(),
                        "stopped": s.stopped,
                        "can_start": s.can_start,
                        "can_stop": s.can_stop,
                        "local": local,
                        "log": s.log,
                    })
                );
            } else {
                println!("{s}");
            }
            ExitCode::SUCCESS
        }
        ServerAction::Start | ServerAction::Restart => {
            let went = if action == ServerAction::Start {
                keeper.ensure_running().await
            } else {
                keeper.restart().await
            };
            match went {
                Ok(()) => {
                    // Left running when this command ends: that is what starting it from here is for.
                    keeper.release();
                    println!(
                        "The model server is answering. Its output goes to {}.",
                        keeper.log_path().display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("betty: the model server couldn't be started: {e}");
                    if keeper.config().start.trim().is_empty() {
                        eprintln!("{how}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        ServerAction::Stop => match keeper.stop().await {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("betty: {e}");
                ExitCode::FAILURE
            }
        },
        ServerAction::Setup => ExitCode::SUCCESS,
    }
}

/// `betty server setup`: put the commands in the person's own profile.
fn setup(model: &ModelArgs, start: Option<&str>, stop: &str) -> ExitCode {
    let (Some(name), Some(start)) = (&model.profile, start) else {
        eprintln!(
            "betty: say which profile, and the command that starts its server, as you would type it in a terminal:\n  \
             betty server setup -p NAME --start 'llama-server -m ~/models/model.gguf --port 8080'"
        );
        return ExitCode::from(2);
    };
    match set_server_commands(name, start, stop) {
        Ok(path) => {
            println!("Saved in {}. Try it with: betty server start -p {name}", path.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("betty: {e}");
            ExitCode::FAILURE
        }
    }
}
