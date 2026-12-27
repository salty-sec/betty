//! The loop, run against a scripted model and scripted tools: no server, no processes.

use betty_core::{
    script::{ScriptCall, ScriptOutput, ScriptReply, ScriptTool, ScriptedModel, ScriptedTool},
    *,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

fn tool(name: &str, changes_things: bool, outputs: Vec<ScriptOutput>) -> Arc<dyn Tool> {
    Arc::new(ScriptedTool::new(ScriptTool {
        name: name.into(),
        description: format!("the {name} tool"),
        parameters: json!({"type": "object"}),
        changes_things,
        outputs,
    }))
}

fn text(s: &str) -> ScriptOutput {
    ScriptOutput::Text(s.into())
}

fn slow(s: &str, delay_ms: u64) -> ScriptOutput {
    ScriptOutput::Full {
        text: s.into(),
        error: false,
        delay_ms,
    }
}

struct Run {
    agent: Agent,
    model: Arc<ScriptedModel>,
    sink: Arc<event::Collect>,
}

fn setup(replies: Vec<ScriptReply>, tools: Vec<Arc<dyn Tool>>, approver: Arc<dyn Approver>) -> Run {
    let model = ScriptedModel::new(replies);
    let sink = Arc::new(event::Collect::default());
    let agent = Agent::new(model.clone(), "system prompt")
        .with_tools(tools)
        .with_approver(approver)
        .with_sink(sink.clone())
        .with_session_id("test");
    Run { agent, model, sink }
}

fn kinds(events: &[Event]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            Event::Ready { .. } => "ready",
            Event::TurnStart { .. } => "turn_start",
            Event::MessageRead { .. } => "message_read",
            Event::Text { .. } => "text",
            Event::Thinking { .. } => "thinking",
            Event::ToolProgress { .. } => "tool_progress",
            Event::ToolCall { .. } => "tool_call",
            Event::ApprovalNeeded { .. } => "approval_needed",
            Event::ApprovalGiven { .. } => "approval_given",
            Event::ToolResult { .. } => "tool_result",
            Event::Step { .. } => "step",
            Event::TurnEnd { .. } => "turn_end",
            Event::Error { .. } => "error",
            Event::Notice { .. } => "notice",
            Event::Trimmed { .. } => "trimmed",
            Event::Compacted { .. } => "compacted",
            Event::Rewound { .. } => "rewound",
            Event::RewindPlan { .. } => "rewind_plan",
            Event::FilesPutBack { .. } => "files_put_back",
            Event::Redone { .. } => "redone",
            Event::EffortChanged { .. } => "effort_changed",
            Event::ModeChanged { .. } => "mode_changed",
            Event::Question { .. } => "question",
            Event::ApprovalRequest { .. } => "approval_request",
            Event::PlanReady { .. } => "plan_ready",
            Event::Server { .. } => "server",
        })
        .collect()
}

fn tool_outputs(history: &[Message]) -> Vec<(String, bool)> {
    history
        .iter()
        .filter_map(|m| match m {
            Message::Tool { output, is_error, .. } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

/// Every tool call in the conversation has exactly one result, right after the reply that made it.
fn assert_well_formed(history: &[Message]) {
    let mut i = 0;
    while i < history.len() {
        if let Message::Assistant { calls, .. } = &history[i] {
            for (k, call) in calls.iter().enumerate() {
                match history.get(i + 1 + k) {
                    Some(Message::Tool { call_id, .. }) => assert_eq!(call_id, &call.id, "result out of order"),
                    other => panic!("call {} has no result; found {other:?}", call.id),
                }
            }
            i += 1 + calls.len();
        } else {
            i += 1;
        }
    }
}

#[tokio::test]
async fn a_plain_answer_ends_the_turn() {
    let mut run = setup(
        vec![ScriptReply::says("Hello there, how can I help?")],
        vec![],
        Arc::new(AllowAll),
    );
    let end = run.agent.turn("hi", &Cancel::new()).await.unwrap();
    assert_eq!(end, EndReason::Done);
    let events = run.sink.events();
    let k = kinds(&events);
    assert_eq!(k.first(), Some(&"ready"));
    assert_eq!(k[1], "turn_start");
    assert!(k.contains(&"text"));
    assert_eq!(&k[k.len() - 2..], ["step", "turn_end"]);
    let streamed: String = events
        .iter()
        .filter_map(|e| {
            if let Event::Text { delta } = e {
                Some(delta.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(streamed, "Hello there, how can I help?");
    assert_eq!(run.agent.history().len(), 2);
}

#[tokio::test]
async fn tool_results_go_back_to_the_model() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("read", json!({"path": "a.txt"}))]),
            ScriptReply::says("It says 42."),
        ],
        vec![tool("read", false, vec![text("42")])],
        Arc::new(DenyAll("should not be asked".into())),
    );
    let end = run.agent.turn("what's in a.txt?", &Cancel::new()).await.unwrap();
    assert_eq!(end, EndReason::Done);
    let seen = run.model.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].tools, ["read"]);
    let last = seen[1].messages.last().unwrap();
    assert!(matches!(last, Message::Tool { output, is_error: false, .. } if output == "42"));
    // A tool that only looks never asks for approval.
    assert!(!kinds(&run.sink.events()).contains(&"approval_needed"));
    assert_well_formed(run.agent.history());
}

#[tokio::test]
async fn tool_calls_go_back_byte_for_byte() {
    let raw = r#"{"path":"game.js",   "content":"let x = 1;", "append":false}"#;
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::raw("write", raw)]),
            ScriptReply::says("Done."),
        ],
        vec![tool("write", true, vec![text("wrote 10 characters")])],
        Arc::new(AllowAll),
    );
    run.agent.turn("write it", &Cancel::new()).await.unwrap();
    let second = &run.model.seen()[1];
    let Message::Assistant { calls, .. } = &second.messages[1] else {
        panic!("expected the model's reply")
    };
    assert_eq!(calls[0].raw.as_deref(), Some(raw));
    assert_eq!(calls[0].args_text(), raw);
    let keys: Vec<&String> = calls[0].args.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["path", "content", "append"]);
}

#[tokio::test]
async fn changes_wait_for_a_yes_and_a_no_is_explained() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("delete", json!({"path": "important.txt"}))]),
            ScriptReply::says("All right, I'll leave it."),
        ],
        vec![tool("delete", true, vec![text("deleted")])],
        Arc::new(DenyAll("keep that file".into())),
    );
    run.agent.turn("tidy up", &Cancel::new()).await.unwrap();
    let outputs = tool_outputs(run.agent.history());
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].1, "a refusal is an error result");
    assert!(outputs[0].0.contains("wasn't approved") && outputs[0].0.contains("keep that file"));
    let events = run.sink.events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ApprovalGiven { allowed: false, reason, .. } if reason == "keep that file"))
    );
    assert!(events.iter().any(|e| matches!(e, Event::ToolResult { ok: false, .. })));
}

#[tokio::test]
async fn the_default_approver_says_no() {
    let model = ScriptedModel::new(vec![
        ScriptReply::calls(vec![ScriptCall::new("write", json!({}))]),
        ScriptReply::says("ok"),
    ]);
    let mut agent = Agent::new(model, "s").with_tools(vec![tool("write", true, vec![])]);
    agent.turn("go", &Cancel::new()).await.unwrap();
    assert!(tool_outputs(agent.history())[0].0.contains("wasn't approved"));
}

#[tokio::test]
async fn an_unknown_tool_is_named_with_the_real_ones() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("teleport", json!({}))]),
            ScriptReply::says("sorry"),
        ],
        vec![tool("read", false, vec![]), tool("write", true, vec![])],
        Arc::new(AllowAll),
    );
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let (out, err) = &tool_outputs(run.agent.history())[0];
    assert!(err);
    assert!(out.contains("\"teleport\"") && out.contains("read, write"), "{out}");
}

#[tokio::test]
async fn broken_arguments_are_not_run() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::raw("write", r#"{"path": "a.txt", "content": "oops}"#)]),
            ScriptReply::says("ok"),
        ],
        vec![tool("write", true, vec![text("wrote it")])],
        Arc::new(AllowAll),
    );
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let (out, err) = &tool_outputs(run.agent.history())[0];
    assert!(err);
    assert!(out.contains("weren't valid JSON"), "{out}");
    assert!(
        !kinds(&run.sink.events()).contains(&"approval_needed"),
        "nothing to approve when it can't run"
    );
}

#[tokio::test]
async fn arguments_that_are_not_an_object_are_not_run() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::raw("read", "[1, 2]")]),
            ScriptReply::says("ok"),
        ],
        vec![tool("read", false, vec![text("never")])],
        Arc::new(AllowAll),
    );
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    assert!(tool_outputs(run.agent.history())[0].0.contains("must be a JSON object"));
}

#[tokio::test]
async fn a_cut_off_call_is_explained_as_running_out_of_room() {
    let cut = ScriptReply {
        calls: vec![ScriptCall::raw(
            "write",
            r#"{"path": "game.js", "content": "function main() {"#,
        )],
        stop: Some(Stop::Length),
        ..Default::default()
    };
    let mut run = setup(
        vec![cut, ScriptReply::says("I'll write it in parts.")],
        vec![tool("write", true, vec![])],
        Arc::new(AllowAll),
    );
    run.agent.turn("write the game", &Cancel::new()).await.unwrap();
    let (out, _) = &tool_outputs(run.agent.history())[0];
    assert!(out.contains("reached the reply limit"), "{out}");
}

#[tokio::test]
async fn a_reply_cut_off_without_calls_ends_with_length() {
    let reply = ScriptReply {
        text: "The answer is".into(),
        stop: Some(Stop::Length),
        ..Default::default()
    };
    let mut run = setup(vec![reply], vec![], Arc::new(AllowAll));
    assert_eq!(run.agent.turn("go", &Cancel::new()).await.unwrap(), EndReason::Length);
}

#[tokio::test]
async fn the_step_limit_stops_a_model_that_never_finishes() {
    let replies = (0..10)
        .map(|_| ScriptReply::calls(vec![ScriptCall::new("read", json!({}))]))
        .collect();
    let mut run = setup(
        replies,
        vec![tool("read", false, vec![text("same again")])],
        Arc::new(AllowAll),
    );
    run.agent = run.agent.with_limits(Limits {
        max_steps: 3,
        ..Limits::default()
    });
    assert_eq!(run.agent.turn("go", &Cancel::new()).await.unwrap(), EndReason::MaxSteps);
    assert_eq!(run.model.seen().len(), 3);
    assert_well_formed(run.agent.history());
}

#[tokio::test]
async fn a_failed_model_call_is_reported_and_returned() {
    let reply = ScriptReply {
        error: Some("out of memory".into()),
        ..Default::default()
    };
    let mut run = setup(vec![reply], vec![], Arc::new(AllowAll));
    let err = run.agent.turn("go", &Cancel::new()).await.unwrap_err();
    assert!(err.to_string().contains("out of memory"));
    let events = run.sink.events();
    assert!(events.iter().any(|e| matches!(e, Event::Error { .. })));
    assert!(matches!(
        events.last(),
        Some(Event::TurnEnd {
            reason: EndReason::Error,
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn stopping_during_a_model_call_ends_the_turn_cleanly() {
    let reply = ScriptReply {
        text: "never seen".into(),
        delay_ms: 60_000,
        ..Default::default()
    };
    let mut run = setup(vec![reply], vec![], Arc::new(AllowAll));
    let cancel = Cancel::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stopper.cancel();
    });
    assert_eq!(run.agent.turn("go", &cancel).await.unwrap(), EndReason::Cancelled);
    assert_eq!(run.agent.history().len(), 1, "only the user's words; no half reply");
}

#[tokio::test(start_paused = true)]
async fn stopping_during_a_tool_answers_every_call() {
    let reply = ScriptReply::calls(vec![
        ScriptCall::new("build", json!({})),
        ScriptCall::new("test", json!({})),
        ScriptCall::new("deploy", json!({})),
    ]);
    let mut run = setup(
        vec![reply],
        vec![
            tool("build", false, vec![text("built")]),
            tool("test", false, vec![slow("passed", 60_000)]),
            tool("deploy", false, vec![text("deployed")]),
        ],
        Arc::new(AllowAll),
    );
    let cancel = Cancel::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stopper.cancel();
    });
    assert_eq!(run.agent.turn("ship it", &cancel).await.unwrap(), EndReason::Cancelled);
    let history = run.agent.history();
    assert_well_formed(history);
    let outputs = tool_outputs(history);
    assert_eq!(outputs[0].0, "built");
    assert!(outputs[1].0.contains("while this was running"));
    assert_eq!(outputs[2].0, NOT_RUN_CANCELLED);
    // Every call that was announced to the watcher also got a result event.
    let events = run.sink.events();
    let calls = events.iter().filter(|e| matches!(e, Event::ToolCall { .. })).count();
    let results = events.iter().filter(|e| matches!(e, Event::ToolResult { .. })).count();
    assert_eq!((calls, results), (3, 3));
}

#[tokio::test]
async fn a_turn_stopped_before_it_starts_calls_no_model() {
    let mut run = setup(vec![ScriptReply::says("hi")], vec![], Arc::new(AllowAll));
    let cancel = Cancel::new();
    cancel.cancel();
    assert_eq!(run.agent.turn("go", &cancel).await.unwrap(), EndReason::Cancelled);
    assert!(run.model.seen().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_tool_that_runs_too_long_is_given_up_on() {
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("sleep", json!({}))]),
            ScriptReply::says("it hung"),
        ],
        vec![tool("sleep", false, vec![slow("finally", 120_000)])],
        Arc::new(AllowAll),
    );
    run.agent = run.agent.with_ctx(ToolCtx {
        timeout: Duration::from_secs(5),
        ..ToolCtx::default()
    });
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let (out, err) = &tool_outputs(run.agent.history())[0];
    assert!(*err && out.contains("still running after 5 seconds"), "{out}");
}

#[tokio::test]
async fn long_output_is_cut_in_the_middle() {
    let long = format!("first line\n{}\nlast line", "x".repeat(50_000));
    let mut run = setup(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("cat", json!({}))]),
            ScriptReply::says("ok"),
        ],
        vec![tool("cat", false, vec![ScriptOutput::Text(long)])],
        Arc::new(AllowAll),
    );
    run.agent = run.agent.with_ctx(ToolCtx {
        max_output: 1_000,
        ..ToolCtx::default()
    });
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let (out, _) = &tool_outputs(run.agent.history())[0];
    assert!(out.starts_with("first line") && out.ends_with("last line"));
    assert!(out.chars().count() < 1_100);
}

#[tokio::test]
async fn replies_are_sized_to_the_room_left() {
    let big = ScriptReply {
        calls: vec![ScriptCall::new("read", json!({}))],
        usage: Usage {
            prompt_tokens: 7_000,
            ..Usage::default()
        },
        ..Default::default()
    };
    let mut run = setup(
        vec![big, ScriptReply::says("ok")],
        vec![tool("read", false, vec![text(&"y".repeat(400))])],
        Arc::new(AllowAll),
    );
    run.agent = run.agent.with_limits(Limits {
        context_tokens: Some(8_192),
        max_reply: 4_096,
        min_reply: 256,
        ..Limits::default()
    });
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let limits: Vec<Option<u32>> = run.model.seen().iter().map(|s| s.max_tokens).collect();
    assert_eq!(limits[0], Some(4_096), "plenty of room at first");
    // 8,192 in the window - 7,000 the server counted - 102 for the 406 characters added since - 512 kept free.
    assert_eq!(limits[1], Some(578));
}

#[tokio::test]
async fn the_reply_limit_never_drops_below_the_floor() {
    let full = ScriptReply {
        calls: vec![ScriptCall::new("read", json!({}))],
        usage: Usage {
            prompt_tokens: 8_100,
            ..Usage::default()
        },
        ..Default::default()
    };
    let mut run = setup(
        vec![full, ScriptReply::says("ok")],
        vec![tool("read", false, vec![])],
        Arc::new(AllowAll),
    );
    run.agent = run.agent.with_limits(Limits {
        context_tokens: Some(8_192),
        ..Limits::default()
    });
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    assert_eq!(run.model.seen()[1].max_tokens, Some(1_024));
}

#[tokio::test]
async fn each_turn_says_where_it_began() {
    let mut run = setup(
        vec![ScriptReply::says("one"), ScriptReply::says("two")],
        vec![],
        Arc::new(AllowAll),
    );
    run.agent.turn("first", &Cancel::new()).await.unwrap();
    run.agent.turn("second", &Cancel::new()).await.unwrap();
    let seen = run.model.seen();
    assert_eq!(seen[0].thinking_from, 0);
    assert_eq!(seen[1].thinking_from, 2, "thinking before this point isn't sent back");
    let ends: Vec<u32> = run
        .sink
        .events()
        .iter()
        .filter_map(|e| {
            if let Event::TurnEnd { turn, .. } = e {
                Some(*turn)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ends, [1, 2]);
    assert_eq!(kinds(&run.sink.events()).iter().filter(|k| **k == "ready").count(), 1);
}

#[tokio::test]
async fn missing_and_repeated_call_ids_are_replaced() {
    let reply = ScriptReply::calls(vec![
        ScriptCall {
            id: "same".into(),
            ..ScriptCall::new("read", json!({}))
        },
        ScriptCall {
            id: "same".into(),
            ..ScriptCall::new("read", json!({}))
        },
    ]);
    let mut run = setup(
        vec![reply, ScriptReply::says("ok")],
        vec![tool("read", false, vec![])],
        Arc::new(AllowAll),
    );
    run.agent.turn("go", &Cancel::new()).await.unwrap();
    let Message::Assistant { calls, .. } = &run.agent.history()[1] else {
        panic!()
    };
    assert_eq!(calls[0].id, "same", "the server's own id is kept");
    assert_ne!(calls[1].id, "same");
    assert_well_formed(run.agent.history());
}

#[tokio::test]
async fn the_prompt_never_reaches_the_model_with_a_model_name() {
    let mut run = setup(vec![ScriptReply::says("hi")], vec![], Arc::new(AllowAll));
    run.agent.turn("hi", &Cancel::new()).await.unwrap();
    let system = &run.model.seen()[0].system;
    assert!(
        !system.contains("script"),
        "the model's name is for people, not the prompt"
    );
}

#[test]
fn events_have_stable_json_shapes() {
    let event = Event::ToolResult {
        id: "c1".into(),
        name: "read".into(),
        ok: true,
        output: "hi".into(),
        ms: 3,
        wait_ms: 0,
        images: 0,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        json!({"type": "tool_result", "id": "c1", "name": "read", "ok": true, "output": "hi", "ms": 3})
    );
    let end = Event::TurnEnd {
        turn: 1,
        steps: 2,
        reason: EndReason::MaxSteps,
    };
    assert_eq!(
        serde_json::to_value(&end).unwrap(),
        json!({"type": "turn_end", "turn": 1, "steps": 2, "reason": "max_steps"})
    );
    let back: Event = serde_json::from_value(serde_json::to_value(&end).unwrap()).unwrap();
    assert_eq!(back, end);
}

#[test]
fn messages_have_stable_json_shapes() {
    let user = Message::user("hello");
    assert_eq!(
        serde_json::to_value(&user).unwrap(),
        json!({"role": "user", "content": [{"type": "text", "text": "hello"}]})
    );
    let tool: Value = serde_json::to_value(Message::tool("c1", "read", "x", false)).unwrap();
    assert_eq!(
        tool,
        json!({"role": "tool", "call_id": "c1", "name": "read", "output": "x"})
    );
    let picture = Message::user_parts(vec![
        Part::text("what is this?"),
        Part::Image(Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        }),
    ]);
    assert_eq!(
        serde_json::to_value(&picture).unwrap(),
        json!({"role": "user", "content": [
            {"type": "text", "text": "what is this?"},
            {"type": "image", "media_type": "image/png", "data": "AAAA"}
        ]})
    );
    let hook = Message::from_betty(Origin::Hook, "run the tests");
    assert_eq!(
        serde_json::to_value(&hook).unwrap(),
        json!({"role": "user", "content": [{"type": "text", "text": "run the tests"}], "origin": "hook"})
    );
}
