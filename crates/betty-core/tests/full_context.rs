//! What happens when the context is full: a summary that doesn't come, a prompt the server refuses, and turns long
//! enough to need room again and again. Each case ended a real agent's turn, or left it stuck, on a small context.

use betty_core::{
    script::{ScriptCall, ScriptReply, ScriptedModel},
    *,
};
use serde_json::{Value, json};
use std::sync::Arc;

struct Probe(String);

impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "probe".into(),
            description: "a probe".into(),
            parameters: json!({"type": "object"}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, _args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = ToolOutput::ok(self.0.clone());
        Box::pin(async move { out })
    }
}

fn agent(replies: Vec<ScriptReply>, output: &str, limits: Limits) -> (Agent, Arc<ScriptedModel>, Arc<event::Collect>) {
    let model = ScriptedModel::new(replies);
    let sink = Arc::new(event::Collect::default());
    let a = Agent::new(model.clone(), "system")
        .with_tools(vec![Arc::new(Probe(output.into()))])
        .with_approver(Arc::new(AllowAll))
        .with_sink(sink.clone())
        .with_session_id("t")
        .with_limits(limits);
    (a, model, sink)
}

fn small() -> Limits {
    Limits {
        context_tokens: Some(16_384),
        trim_at: Some(0.65),
        compact_at: Some(0.8),
        ..Limits::default()
    }
}

fn step(n: u32, prompt_tokens: u64) -> ScriptReply {
    ScriptReply {
        usage: Usage {
            prompt_tokens,
            ..Usage::default()
        },
        ..ScriptReply::calls(vec![ScriptCall::new("probe", json!({"path": format!("file{n}.js")}))])
    }
}

/// A long turn whose results are each too short to be worth trimming: 25 steps, after which 16,384 tokens of context
/// are full enough to compact.
fn long_turn() -> Vec<ScriptReply> {
    (1..=25).map(|n| step(n, 1_000 + u64::from(n) * 400)).collect()
}

/// A reply that spent all its room thinking.
fn only_thinking() -> ScriptReply {
    ScriptReply {
        thinking: "Let me think about what to put in the summary. ".repeat(20),
        stop: Some(Stop::Length),
        ..ScriptReply::default()
    }
}

fn refused() -> ScriptReply {
    ScriptReply {
        error: Some(
            "request (16616 tokens) exceeds the available context size (16384 tokens), try increasing it".into(),
        ),
        ..ScriptReply::default()
    }
}

fn count(sink: &event::Collect, f: impl Fn(&Event) -> bool) -> usize {
    sink.events().iter().filter(|e| f(e)).count()
}

/// Every result follows its call, and every call has its result.
fn assert_paired(messages: &[Message]) {
    let mut open: Vec<String> = Vec::new();
    for m in messages {
        match m {
            Message::Assistant { calls, .. } => {
                assert!(open.is_empty(), "calls left without a result: {open:?}");
                open = calls.iter().map(|c| c.id.clone()).collect();
            }
            Message::Tool { call_id, .. } => {
                let at = open.iter().position(|id| id == call_id);
                open.remove(at.expect("a result without its call"));
            }
            Message::User { .. } => assert!(open.is_empty(), "calls left without a result: {open:?}"),
        }
    }
}

#[tokio::test]
async fn a_summary_lost_to_thinking_is_asked_for_again_with_more_room() {
    let mut replies = long_turn();
    replies.extend([
        only_thinking(),
        ScriptReply::says("THE SUMMARY"),
        ScriptReply::says("done"),
    ]);
    let (mut a, model, sink) = agent(replies, &"o".repeat(1_400), small());
    assert_eq!(a.turn("make a game", &Cancel::new()).await.unwrap(), EndReason::Done);
    let seen = model.seen();
    assert_eq!(seen.len(), 28);
    let (first, second) = (seen[25].max_tokens.unwrap(), seen[26].max_tokens.unwrap());
    assert!(first >= 4_096, "a thinking model needs room for both: {first}");
    assert!(second >= 7_000, "{second} after {first}");
    assert!(
        seen[26].messages[0].user_text().contains("make a game"),
        "the request stays"
    );
    assert_paired(&seen[26].messages);
    assert!(
        seen[26]
            .messages
            .last()
            .unwrap()
            .user_text()
            .contains("Think only briefly")
    );
    assert!(seen[27].messages[0].user_text().contains("THE SUMMARY"));
    assert_eq!(count(&sink, |e| matches!(e, Event::Error { .. })), 0);
}

#[tokio::test]
async fn without_any_summary_the_older_part_is_left_out_and_the_turn_goes_on() {
    let mut replies = long_turn();
    replies.extend([only_thinking(), only_thinking(), ScriptReply::says("done")]);
    let (mut a, model, sink) = agent(replies, &"o".repeat(1_400), small());
    assert_eq!(a.turn("make a game", &Cancel::new()).await.unwrap(), EndReason::Done);
    let last = model.seen().last().unwrap().messages.clone();
    let opening = last[0].user_text();
    assert!(opening.contains("no summary of it"), "{opening}");
    assert!(opening.contains("- probe file1.js"), "{opening}");
    assert_eq!(opening.matches("make a game").count(), 1, "the request is there, once");
    assert!(last.len() > 1, "the latest steps are kept");
    assert_paired(&last);
    assert_eq!(count(&sink, |e| matches!(e, Event::Compacted { .. })), 1);
    assert_eq!(count(&sink, |e| matches!(e, Event::Error { .. })), 0);
}

#[tokio::test]
async fn a_prompt_the_server_refuses_as_too_big_is_shortened_and_sent_again() {
    // The server counts far more tokens in the results than four characters each, so nothing looked full.
    let replies = vec![
        step(1, 5_000),
        step(2, 7_000),
        step(3, 9_000),
        refused(),
        ScriptReply::says("done"),
    ];
    let (mut a, model, sink) = agent(replies, &"o".repeat(4_000), small());
    assert_eq!(a.turn("make a game", &Cancel::new()).await.unwrap(), EndReason::Done);
    let seen = model.seen();
    let size = |k: usize| seen[k].messages.iter().map(Message::approx_chars).sum::<usize>();
    assert!(size(4) < size(3), "{} then {}", size(3), size(4));
    assert_paired(&seen[4].messages);
    assert_eq!(count(&sink, |e| matches!(e, Event::Error { .. })), 0);
}

#[tokio::test]
async fn refused_again_and_again_the_turn_ends_with_the_servers_words() {
    let mut replies = vec![step(1, 5_000), step(2, 7_000)];
    replies.extend((0..8).map(|_| refused()));
    let (mut a, model, sink) = agent(replies, &"o".repeat(4_000), small());
    let e = a.turn("make a game", &Cancel::new()).await.unwrap_err();
    assert!(e.context_full(), "{e}");
    assert!(model.seen().len() < 10, "it gives up");
    assert_eq!(count(&sink, |e| matches!(e, Event::TurnEnd { .. })), 1);
    assert_paired(a.history());
}

#[tokio::test]
async fn with_making_room_turned_off_a_refusal_is_passed_on() {
    let limits = Limits {
        context_tokens: Some(16_384),
        ..Limits::default()
    };
    let (mut a, model, _) = agent(vec![refused()], "x", limits);
    assert!(a.turn("go", &Cancel::new()).await.is_err());
    assert_eq!(model.seen().len(), 1);
}

#[tokio::test]
async fn a_long_turn_on_a_small_context_is_compacted_as_often_as_it_needs() {
    let mut replies = Vec::new();
    for round in 0..4 {
        for n in 0..5 {
            replies.push(step(round * 10 + n, 6_000));
        }
        replies.push(step(round * 10 + 5, 13_500));
        replies.push(ScriptReply::says(format!("summary {round}")));
    }
    replies.push(ScriptReply::says("done"));
    let (mut a, model, sink) = agent(replies, "x", small());
    assert_eq!(a.turn("make a game", &Cancel::new()).await.unwrap(), EndReason::Done);
    assert_eq!(count(&sink, |e| matches!(e, Event::Compacted { .. })), 4);
    assert_eq!(model.remaining(), 0);
}

#[test]
fn servers_words_for_a_full_context_are_known() {
    let says = |status, message: &str| ModelError::Server {
        status,
        message: message.into(),
    };
    for m in [
        "request (16616 tokens) exceeds the available context size (16384 tokens), try increasing it",
        "This model's maximum context length is 32768 tokens. However, you requested 40000 tokens",
        "prompt is too long: 210000 tokens > 200000 maximum",
        "{\"type\":\"exceed_context_size_error\"}",
    ] {
        assert!(says(Some(400), m).context_full(), "{m}");
    }
    assert!(!says(Some(400), "unknown field: context").context_full());
    assert!(!says(Some(429), "too many requests, maximum context length").context_full());
    assert!(!ModelError::Unreachable("exceeds the available context".into()).context_full());
}
