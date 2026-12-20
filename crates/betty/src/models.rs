//! Choosing a model, and the commands that only talk to model servers: `betty check` and `betty profiles`.
//! `betty ask` is in `session.rs`.

use betty_core::time::utc_now;
use betty_models::{
    Api, Client, Profile,
    conformance::{self, Outcome},
    profile::{builtin_names, profile_folders},
};
use clap::{Args, ValueEnum};
use std::{path::PathBuf, process::ExitCode};

/// How to choose the model: a profile, or a server address given directly.
#[derive(Args, Debug)]
pub struct ModelArgs {
    /// A model profile: a name (looked up in ./profiles, ~/.config/betty/profiles, then the built-in ones) or a
    /// path to a TOML file. Defaults to the built-in llama-cpp profile when no --url is given.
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
            (None, name) => Profile::find(name.as_deref().unwrap_or("llama-cpp")).map_err(|e| e.to_string())?,
        };
        if let Some(m) = &self.model {
            profile.model = m.clone();
        }
        if let Some(c) = self.context {
            profile.context = c;
        }
        Ok(profile)
    }

    pub fn client(&self) -> Result<Client, String> {
        Client::new(self.profile()?).map_err(|e| e.to_string())
    }
}

pub async fn check(model: ModelArgs, only: Vec<String>, long_tokens: u64, json: bool) -> ExitCode {
    let client = match model.client() {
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

pub fn profiles() -> ExitCode {
    println!("Profiles are looked for, in order, in:");
    for f in profile_folders() {
        println!("  {}", f.display());
    }
    println!("and then among the ones built into Betty.\n");
    let mut seen = std::collections::BTreeSet::new();
    for folder in profile_folders() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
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
                Ok(p) => println!("{name:<20} {:<26} {}  ({})", p.api.label(), p.base_url, path.display()),
                Err(e) => println!("{name:<20} (can't be used: {e})"),
            }
        }
    }
    for name in builtin_names() {
        if !seen.insert(name.to_string()) {
            continue;
        }
        if let Some(p) = Profile::builtin(name) {
            println!("{name:<20} {:<26} {}  (built in)", p.api.label(), p.base_url);
        }
    }
    ExitCode::SUCCESS
}
