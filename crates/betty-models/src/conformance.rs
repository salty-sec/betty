//! The conformance checks: proof that an engine speaks its API the way Betty needs.
//!
//! Each check sends a fixed request to a live server through Betty's own client and says whether it passed. They
//! test the server's side of the API (does it stream, report token counts, return structured tool calls, accept tool
//! results, say when a reply was cut off, reuse its cache), not how clever the model is. `betty check` runs them; the
//! results for each engine and model tried go in `docs/compatibility.md`.
//!
//! A check ends in one of four ways:
//!
//! - **pass**: the server did what the API says.
//! - **fail**: the server broke the API, or answered with an error.
//! - **unproven**: the server accepted the request, but the model's reply didn't show the feature (for example it
//!   answered in words instead of calling a tool). Try a stronger model before blaming the server.
//! - **skipped**: the check doesn't apply yet.

use crate::{
    client::{CallOptions, Client, ToolChoice},
    profile::Api,
};
use betty_core::{Delta, Message, ModelError, Reply, Request, Stop, ToolCall, ToolSpec};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SYSTEM: &str = "You are a helpful assistant. Keep your replies short.";

/// How a check ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    Unproven,
    Skipped,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "FAIL",
            Outcome::Unproven => "unproven",
            Outcome::Skipped => "skipped",
        }
    }
}

/// One check's result.
#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: &'static str,
    pub outcome: Outcome,
    pub detail: String,
    pub seconds: f64,
}

/// Settings for a run.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Run only these checks (by id). Empty means all.
    pub only: Vec<String>,
    /// How long the long-prompt check's prompt is, in tokens. 0 picks a size from the profile's context: half of it,
    /// at most 8,000.
    pub long_tokens: u64,
}

/// Every check, in the order they run: id, title.
pub const CHECKS: &[(&str, &str)] = &[
    ("models", "Lists its models"),
    ("plain", "Plain reply, not streamed"),
    ("stream", "Streamed reply"),
    ("tool_call", "One tool call"),
    ("parallel_calls", "Several tool calls in one reply"),
    ("tool_result", "Accepts tool results, including an error"),
    ("cut_off", "Says when a reply was cut off"),
    ("long_prompt", "A long prompt"),
    ("cache_reuse", "Reuses its cache after a tool call"),
    ("stop_midway", "Survives a reply stopped midway"),
    ("image", "A picture in the request"),
];

/// Run the checks, calling `on_result` as each one finishes.
pub async fn run(client: &Client, opts: &Options, on_result: &(dyn Fn(&CheckResult) + Sync)) -> Vec<CheckResult> {
    let mut results = Vec::new();
    for (id, title) in CHECKS {
        if !opts.only.is_empty() && !opts.only.iter().any(|o| o == id) {
            continue;
        }
        let t0 = Instant::now();
        let limit = Duration::from_secs(client.profile().idle_timeout_s.max(60) * 2);
        let (outcome, detail) = match tokio::time::timeout(limit, one(client, id, opts)).await {
            Ok(r) => r,
            Err(_) => (Outcome::Fail, format!("no answer within {} seconds", limit.as_secs())),
        };
        let result = CheckResult {
            id,
            title,
            outcome,
            detail,
            seconds: t0.elapsed().as_secs_f64(),
        };
        on_result(&result);
        results.push(result);
    }
    results
}

async fn one(client: &Client, id: &str, opts: &Options) -> (Outcome, String) {
    match id {
        "models" => models(client).await,
        "plain" => plain(client).await,
        "stream" => stream(client).await,
        "tool_call" => tool_call(client).await,
        "parallel_calls" => parallel_calls(client).await,
        "tool_result" => tool_result(client).await,
        "cut_off" => cut_off(client).await,
        "long_prompt" => long_prompt(client, opts).await,
        "cache_reuse" => cache_reuse(client).await,
        "stop_midway" => stop_midway(client).await,
        "image" => image(client).await,
        _ => (Outcome::Skipped, "unknown check".into()),
    }
}

fn tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "get_weather".into(),
            description: "Get today's weather for a city.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"city": {"type": "string", "enum": ["Paris", "Oslo", "Lima"]}},
                "required": ["city"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "get_time".into(),
            description: "Get the current time in a time zone.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"zone": {"type": "string", "enum": ["UTC", "CET", "PST"]}},
                "required": ["zone"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Collects what streams in, so a check can compare it with the whole reply.
#[derive(Default)]
struct Seen {
    text: String,
    text_deltas: usize,
    thinking_deltas: usize,
    progress: usize,
}

async fn call(
    client: &Client,
    system: &str,
    messages: &[Message],
    tools: &[ToolSpec],
    max_tokens: u32,
    opts: CallOptions,
) -> (Result<Reply, ModelError>, Seen) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = seen.clone();
    let on_delta = move |d: Delta| {
        let mut s = s.lock().unwrap();
        match d {
            Delta::Text(t) => {
                s.text.push_str(&t);
                s.text_deltas += 1;
            }
            Delta::Thinking(_) => s.thinking_deltas += 1,
            Delta::ToolProgress { .. } => s.progress += 1,
        }
    };
    let req = Request {
        system,
        messages,
        tools,
        thinking_from: messages
            .iter()
            .rposition(|m| matches!(m, Message::User { .. }))
            .unwrap_or(0),
        max_tokens: Some(max_tokens),
    };
    let r = client.call(req, &opts, &on_delta).await;
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (r, seen)
}

fn streamed(stream: bool) -> CallOptions {
    CallOptions {
        stream: Some(stream),
        ..CallOptions::default()
    }
}

fn required() -> CallOptions {
    CallOptions {
        tool_choice: ToolChoice::Required,
        ..CallOptions::default()
    }
}

fn failed(e: &ModelError) -> (Outcome, String) {
    (Outcome::Fail, e.to_string())
}

fn counts(r: &Reply) -> String {
    let u = &r.usage;
    let mut s = format!(
        "{} tokens read ({} from cache), {} written, stopped: {:?}",
        u.prompt_tokens, u.cached_tokens, u.completion_tokens, r.stop
    );
    if let (Some(rt), Some(wt)) = (u.read_tps, u.write_tps) {
        s.push_str(&format!(", {rt:.0} read/s, {wt:.0} written/s"));
    }
    s
}

async fn models(client: &Client) -> (Outcome, String) {
    match client.models().await {
        Ok(list) if list.is_empty() => (Outcome::Unproven, "the server answered with an empty list".into()),
        Ok(list) => (Outcome::Pass, format!("{} listed: {}", list.len(), list.join(", "))),
        Err(e) => failed(&e),
    }
}

async fn plain(client: &Client) -> (Outcome, String) {
    let msgs = [Message::user(
        "In one short sentence: what colour is the sky on a clear day?",
    )];
    let (r, _) = call(client, SYSTEM, &msgs, &[], 64, streamed(false)).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    if r.text.trim().is_empty() && r.thinking.trim().is_empty() {
        return (Outcome::Fail, format!("the reply was empty ({})", counts(&r)));
    }
    if r.usage.prompt_tokens == 0 || r.usage.completion_tokens == 0 {
        return (
            Outcome::Unproven,
            "a reply came, but without token counts, so Betty can't size replies to the room left".into(),
        );
    }
    (Outcome::Pass, format!("{:?}; {}", clip(&r.text), counts(&r)))
}

async fn stream(client: &Client) -> (Outcome, String) {
    let msgs = [Message::user("Name three colours of the rainbow, one per line.")];
    let (r, seen) = call(client, SYSTEM, &msgs, &[], 64, streamed(true)).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let pieces = seen.text_deltas + seen.thinking_deltas;
    if pieces < 2 {
        return (
            Outcome::Fail,
            format!(
                "the reply arrived in {pieces} piece(s), not as a stream ({})",
                counts(&r)
            ),
        );
    }
    if seen.text.trim() != r.text.trim() {
        return (
            Outcome::Fail,
            format!(
                "the streamed text and the finished reply differ: {:?} vs {:?}",
                clip(&seen.text),
                clip(&r.text)
            ),
        );
    }
    if r.usage.prompt_tokens == 0 || r.usage.completion_tokens == 0 {
        return (
            Outcome::Unproven,
            format!("{pieces} pieces arrived, but no token counts (stream_options.include_usage)"),
        );
    }
    (Outcome::Pass, format!("{pieces} pieces; {}", counts(&r)))
}

/// A call names one of the tools and its arguments match the schema.
fn call_is_valid(c: &ToolCall, tools: &[ToolSpec]) -> Result<(), String> {
    let Some(spec) = tools.iter().find(|t| t.name == c.name) else {
        return Err(format!("it called {:?}, which isn't one of the tools", c.name));
    };
    if c.args_broken() {
        return Err(format!(
            "{}'s arguments aren't valid JSON: {}",
            c.name,
            clip(&c.args_text())
        ));
    }
    let props = spec.parameters["properties"].as_object().cloned().unwrap_or_default();
    for (key, schema) in &props {
        let Some(v) = c.args.get(key) else {
            return Err(format!("{} is missing its {key:?} argument", c.name));
        };
        if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
            && !allowed.contains(v)
        {
            return Err(format!("{}'s {key:?} is {v}, which the schema doesn't allow", c.name));
        }
    }
    Ok(())
}

fn source(r: &Reply) -> &'static str {
    if r.calls_from_text {
        "picked out of the text by Betty, because the server returned it as text"
    } else {
        "structured, from the server"
    }
}

async fn tool_call(client: &Client) -> (Outcome, String) {
    let tools = tools();
    let msgs = [Message::user(
        "What's the weather in Paris today? Use the get_weather tool.",
    )];
    let (r, seen) = call(client, SYSTEM, &msgs, &tools, 256, required()).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let Some(first) = r.calls.first() else {
        return (
            Outcome::Unproven,
            format!("the model answered without calling a tool: {:?}", clip(&r.text)),
        );
    };
    if r.calls.iter().all(ToolCall::args_broken) && r.stop == Stop::Length {
        return (
            Outcome::Unproven,
            format!(
                "the reply reached the {}-token limit before the model finished its call to {}",
                256, first.name
            ),
        );
    }
    let first = r.calls.iter().find(|c| !c.args_broken()).unwrap_or(first);
    if let Err(why) = call_is_valid(first, &tools) {
        return (Outcome::Fail, why);
    }
    let progress = if seen.progress > 0 {
        ", with progress while its arguments streamed"
    } else {
        ""
    };
    (
        Outcome::Pass,
        format!(
            "{}({}), {}{progress}; {}",
            first.name,
            first.args,
            source(&r),
            counts(&r)
        ),
    )
}

async fn parallel_calls(client: &Client) -> (Outcome, String) {
    let tools = tools();
    let msgs = [Message::user(
        "Get the weather in Oslo and the time in CET. Call both tools at once, in the same reply.",
    )];
    let (r, _) = call(client, SYSTEM, &msgs, &tools, 512, required()).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let whole: Vec<&ToolCall> = r.calls.iter().filter(|c| !c.args_broken()).collect();
    if whole.len() < 2 {
        return (
            Outcome::Unproven,
            format!("the model made {} whole call(s), not two", whole.len()),
        );
    }
    if let Some(why) = whole.iter().find_map(|c| call_is_valid(c, &tools).err()) {
        return (Outcome::Fail, why);
    }
    let ids: std::collections::HashSet<&str> = whole.iter().map(|c| c.id.as_str()).collect();
    let id_note = if ids.len() == whole.len() && !ids.contains("") {
        "each with its own id"
    } else {
        "without their own ids (Betty gives each one an id)"
    };
    (
        Outcome::Pass,
        format!("{} calls, {id_note}, {}", whole.len(), source(&r)),
    )
}

/// A conversation that has called a tool, with the call's arguments spaced the way a model might write them.
fn after_a_failed_call() -> Vec<Message> {
    vec![
        Message::user("What's the weather in Lima?"),
        Message::Assistant {
            text: String::new(),
            thinking: String::new(),
            calls: vec![ToolCall::from_raw(
                "call_lima_1",
                "get_weather",
                "{\"city\":  \"Lima\"}",
            )],
            server_state: None,
        },
        Message::tool(
            "call_lima_1",
            "get_weather",
            "The weather service didn't answer. Try again later.",
            true,
        ),
    ]
}

/// A 16 by 16 picture, all red, as a PNG in base64.
pub const RED_SQUARE_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFklEQVR42mO4q6REEmIY1TCqYfhqAABgBSEQyOpzHwAAAABJRU5ErkJggg==";

async fn image(client: &Client) -> (Outcome, String) {
    if !client.profile().vision {
        return (
            Outcome::Skipped,
            "the profile says this model can't read pictures (vision = false), so Betty never sends it one".into(),
        );
    }
    let msgs = vec![Message::user_parts(vec![
        betty_core::Part::text("What colour is this picture? Answer with one word."),
        betty_core::Part::Image(betty_core::Image {
            media_type: "image/png".into(),
            data: RED_SQUARE_PNG.into(),
        }),
    ])];
    let (r, _) = call(client, SYSTEM, &msgs, &[], 64, CallOptions::default()).await;
    match r {
        Ok(r) if r.text.to_lowercase().contains("red") => {
            (Outcome::Pass, format!("it read the picture: {:?}", clip(&r.text)))
        }
        Ok(r) => (
            Outcome::Unproven,
            format!(
                "the server took the picture, but the answer doesn't say red: {:?}",
                clip(&r.text)
            ),
        ),
        Err(e) => failed(&e),
    }
}

async fn tool_result(client: &Client) -> (Outcome, String) {
    let tools = tools();
    let msgs = after_a_failed_call();
    let (r, _) = call(client, SYSTEM, &msgs, &tools, 128, CallOptions::default()).await;
    match r {
        Ok(r) if r.text.trim().is_empty() && r.calls.is_empty() && r.thinking.is_empty() => (
            Outcome::Fail,
            format!("the server accepted it but replied with nothing ({})", counts(&r)),
        ),
        Ok(r) => {
            let what = if r.calls.is_empty() {
                format!("replied {:?}", clip(&r.text))
            } else {
                format!("called {} again", r.calls[0].name)
            };
            (Outcome::Pass, format!("{what}; {}", counts(&r)))
        }
        Err(e) => failed(&e),
    }
}

async fn cut_off(client: &Client) -> (Outcome, String) {
    let msgs = [Message::user(
        "Count from 1 to 300, one number per line, with no other words.",
    )];
    let opts = CallOptions {
        trust_server_stop: true,
        ..streamed(client.profile().stream)
    };
    let (r, _) = call(client, SYSTEM, &msgs, &[], 16, opts).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    match r.stop {
        Stop::Length => (
            Outcome::Pass,
            format!("stopped at the 16-token limit and said so; {}", counts(&r)),
        ),
        _ if r.usage.completion_tokens > 0 && r.usage.completion_tokens < 16 => (
            Outcome::Unproven,
            format!("the model finished before the limit ({})", counts(&r)),
        ),
        other => (
            Outcome::Fail,
            format!(
                "the reply reached the limit but the server said it stopped for {other:?}; Betty counts a reply as \
                 long as the limit as cut off, so this is worked around ({})",
                counts(&r)
            ),
        ),
    }
}

/// About `tokens` tokens of numbered sentences, with a word to remember at the start.
fn long_text(tokens: u64) -> String {
    let mut s = String::from("Remember this word: lighthouse.\n");
    let mut n = 1;
    while (s.len() as u64) / 4 < tokens {
        s.push_str(&format!(
            "Sentence {n}: the tide came in over the grey stones and went out again.\n"
        ));
        n += 1;
    }
    s.push_str("What was the word to remember? Answer with the word only.");
    s
}

async fn long_prompt(client: &Client, opts: &Options) -> (Outcome, String) {
    let ctx = client.profile().context;
    let tokens = if opts.long_tokens > 0 {
        opts.long_tokens
    } else if ctx > 0 {
        (ctx / 2).min(8_000)
    } else {
        4_000
    };
    let msgs = [Message::user(long_text(tokens))];
    let (r, _) = call(client, SYSTEM, &msgs, &[], 32, streamed(client.profile().stream)).await;
    let r = match r {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let read = r.usage.prompt_tokens;
    if read == 0 {
        return (Outcome::Unproven, "a reply came, but without token counts".into());
    }
    if read * 10 < tokens * 6 {
        return (
            Outcome::Fail,
            format!("sent about {tokens} tokens but the server counted {read}: it may have cut the prompt"),
        );
    }
    let remembered = if r.text.to_lowercase().contains("lighthouse") {
        "the model gave the word back"
    } else {
        "the model didn't give the word back (a matter for the model, not the server)"
    };
    (
        Outcome::Pass,
        format!("about {tokens} tokens sent; {remembered}; {}", counts(&r)),
    )
}

async fn cache_reuse(client: &Client) -> (Outcome, String) {
    let tools = tools();
    // A prefix long enough for any server to cache (Anthropic's API caches 1,024 tokens or more).
    let system = format!("{SYSTEM}\n\nBackground notes:\n{}", long_text(1_600));
    let mut msgs = vec![Message::user("What's the weather in Oslo? Use the get_weather tool.")];
    let (first, _) = call(client, &system, &msgs, &tools, 256, required()).await;
    let first = match first {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    // Send back only the reply's first whole call, as a loop running one tool at a time would see it.
    let calls: Vec<ToolCall> = first
        .calls
        .iter()
        .filter(|c| !c.args_broken())
        .take(1)
        .cloned()
        .collect();
    let made_call = !calls.is_empty();
    msgs.push(Message::Assistant {
        text: first.text.clone(),
        thinking: first.thinking.clone(),
        calls: calls.clone(),
        server_state: first.server_state.clone(),
    });
    if made_call {
        for c in &calls {
            msgs.push(Message::tool(
                c.id.clone(),
                c.name.clone(),
                "Oslo: 4 degrees, light rain.",
                false,
            ));
        }
    } else {
        msgs.push(Message::user("Thanks. And in Paris?"));
    }
    let (second, _) = call(client, &system, &msgs, &tools, 64, CallOptions::default()).await;
    let second = match second {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let had = first.usage.prompt_tokens;
    let reused = second.usage.cached_tokens;
    let what = if made_call {
        "sending back the model's own tool call"
    } else {
        "sending back the model's reply (it didn't call a tool)"
    };
    if reused == 0 {
        return (
            Outcome::Unproven,
            format!(
                "the second request reported no cached tokens: the server may not cache, or may not say so. \
                 First: {}. Second: {}",
                counts(&first),
                counts(&second)
            ),
        );
    }
    if had > 0 && reused * 100 < had * 90 {
        return (
            Outcome::Fail,
            format!(
                "after {what}, the server reused only {reused} of the {had} tokens it had read: something in the \
                 request changed between calls"
            ),
        );
    }
    (
        Outcome::Pass,
        format!(
            "after {what}, the server reused {reused} tokens of the {} in the second request (the first prompt \
             was {had})",
            second.usage.prompt_tokens
        ),
    )
}

async fn stop_midway(client: &Client) -> (Outcome, String) {
    let msgs = [Message::user(
        "Write a long story about a lighthouse keeper, at least 500 words.",
    )];
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx = Mutex::new(Some(tx));
    let on_delta = move |_d: Delta| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    };
    let req = Request {
        system: SYSTEM,
        messages: &msgs,
        tools: &[],
        thinking_from: 0,
        max_tokens: Some(2_000),
    };
    let opts = streamed(true);
    let stopped = tokio::select! {
        r = client.call(req, &opts, &on_delta) => match r {
            Ok(_) => false,
            Err(e) => return failed(&e),
        },
        _ = rx => true,
    };
    let (r, _) = call(client, SYSTEM, &[Message::user("Say hello.")], &[], 16, streamed(true)).await;
    match r {
        Ok(r) if stopped => (
            Outcome::Pass,
            format!(
                "stopped after the first piece; the next request worked ({})",
                counts(&r)
            ),
        ),
        Ok(_) => (
            Outcome::Unproven,
            "the reply finished before it could be stopped".into(),
        ),
        Err(e) => (
            Outcome::Fail,
            format!("after a reply was stopped midway, the next request failed: {e}"),
        ),
    }
}

fn clip(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= 80 {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(80).collect::<String>())
    }
}

/// One line summing up a run.
pub fn summary(results: &[CheckResult], api: Api) -> String {
    let count = |o: Outcome| results.iter().filter(|r| r.outcome == o).count();
    format!(
        "{} checks over {}: {} passed, {} failed, {} unproven, {} skipped",
        results.len(),
        api.label(),
        count(Outcome::Pass),
        count(Outcome::Fail),
        count(Outcome::Unproven),
        count(Outcome::Skipped)
    )
}
