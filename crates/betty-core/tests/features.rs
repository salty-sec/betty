//! Milestone 3's additions to the loop: hooks, pictures from tools, trimming, compaction, rewind and effort, all run
//! against the scripted model.

use betty_core::{
    script::{ScriptCall, ScriptReply, ScriptedModel},
    session::{SessionLog, load},
    *,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// A tool that reports what it was given and hands back a picture when asked.
struct Probe {
    seen: Mutex<Vec<(u32, String)>>,
    output: String,
}

impl Probe {
    fn new(output: &str) -> Arc<Self> {
        Arc::new(Probe {
            seen: Mutex::new(Vec::new()),
            output: output.into(),
        })
    }
}

impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "probe".into(),
            description: "looks".into(),
            parameters: json!({"type": "object"}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        self.seen.lock().unwrap().push((ctx.turn, ctx.call_id.clone()));
        let mut out = ToolOutput::ok(self.output.clone());
        if args.get("picture").is_some() {
            out = out.with_image(Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            });
        }
        Box::pin(async move { out })
    }
}

#[derive(Default)]
struct TestHooks {
    block: Option<String>,
    note: Option<String>,
    finish: Mutex<Vec<String>>,
    compacted: Mutex<Vec<String>>,
}

impl Hooks for TestHooks {
    fn before_tool<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, HookVerdict> {
        let v = match &self.block {
            Some(why) => HookVerdict::Block(why.clone()),
            None => HookVerdict::Continue,
        };
        Box::pin(async move { v })
    }
    fn after_tool<'a>(&'a self, _call: &'a ToolCall, _out: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        let n = self.note.clone();
        Box::pin(async move { n })
    }
    fn on_finish<'a>(&'a self, _text: &'a str) -> BoxFuture<'a, Option<String>> {
        let next = self.finish.lock().unwrap().pop();
        Box::pin(async move { next })
    }
    fn on_compact<'a>(&'a self, summary: &'a str) -> BoxFuture<'a, ()> {
        self.compacted.lock().unwrap().push(summary.to_string());
        Box::pin(async {})
    }
}

fn agent(replies: Vec<ScriptReply>, tools: Vec<Arc<dyn Tool>>) -> (Agent, Arc<ScriptedModel>, Arc<event::Collect>) {
    let model = ScriptedModel::new(replies);
    let sink = Arc::new(event::Collect::default());
    let agent = Agent::new(model.clone(), "system")
        .with_tools(tools)
        .with_approver(Arc::new(AllowAll))
        .with_sink(sink.clone())
        .with_session_id("t");
    (agent, model, sink)
}

fn probe_call(args: Value) -> ScriptReply {
    ScriptReply::calls(vec![ScriptCall::new("probe", args)])
}

#[tokio::test]
async fn tools_are_told_the_turn_and_the_call_id() {
    let probe = Probe::new("ok");
    let (mut a, _, _) = agent(
        vec![
            probe_call(json!({})),
            ScriptReply::says("done"),
            probe_call(json!({})),
            ScriptReply::says("done"),
        ],
        vec![probe.clone()],
    );
    a.turn("one", &Cancel::new()).await.unwrap();
    a.turn("two", &Cancel::new()).await.unwrap();
    let seen = probe.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, 1);
    assert_eq!(seen[1].0, 2);
    assert!(!seen[0].1.is_empty());
}

#[tokio::test]
async fn pictures_from_a_tool_reach_the_conversation() {
    let (mut a, model, sink) = agent(
        vec![probe_call(json!({"picture": true})), ScriptReply::says("a cat")],
        vec![Probe::new("here it is")],
    );
    a.turn("look", &Cancel::new()).await.unwrap();
    let second = &model.seen()[1].messages;
    let Some(Message::Tool { images, .. }) = second.last() else {
        panic!("expected a tool result last")
    };
    assert_eq!(images.len(), 1);
    assert!(
        sink.events()
            .iter()
            .any(|e| matches!(e, Event::ToolResult { images: 1, .. }))
    );
}

#[tokio::test]
async fn a_hook_can_block_a_call_before_it_is_approved() {
    let hooks = Arc::new(TestHooks {
        block: Some("no deploys on Friday".into()),
        ..Default::default()
    });
    let probe = Probe::new("ok");
    let (a, _, sink) = agent(
        vec![probe_call(json!({})), ScriptReply::says("ok")],
        vec![probe.clone()],
    );
    let mut a = a.with_hooks(hooks);
    a.turn("go", &Cancel::new()).await.unwrap();
    assert!(probe.seen.lock().unwrap().is_empty(), "the tool must not run");
    let Some(Message::Tool { output, is_error, .. }) = a.history().get(2) else {
        panic!()
    };
    assert!(*is_error);
    assert!(output.contains("no deploys on Friday"));
    assert!(!sink.events().iter().any(|e| matches!(e, Event::ApprovalNeeded { .. })));
}

#[tokio::test]
async fn a_hook_can_add_a_note_to_a_result() {
    let hooks = Arc::new(TestHooks {
        note: Some("2 lint warnings".into()),
        ..Default::default()
    });
    let (a, _, _) = agent(
        vec![probe_call(json!({})), ScriptReply::says("ok")],
        vec![Probe::new("ran")],
    );
    let mut a = a.with_hooks(hooks);
    a.turn("go", &Cancel::new()).await.unwrap();
    let Some(Message::Tool { output, .. }) = a.history().get(2) else {
        panic!()
    };
    assert_eq!(output, "ran\n\n[note from a hook] 2 lint warnings");
}

#[tokio::test]
async fn a_hook_can_send_the_model_back_to_work_a_limited_number_of_times() {
    let hooks = Arc::new(TestHooks::default());
    hooks
        .finish
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n("again".to_string(), 5));
    let replies = (0..10).map(|i| ScriptReply::says(format!("finished {i}"))).collect();
    let (a, model, _) = agent(replies, vec![]);
    let mut a = a.with_hooks(hooks).with_limits(Limits {
        max_hook_continues: 2,
        ..Limits::default()
    });
    let end = a.turn("go", &Cancel::new()).await.unwrap();
    assert_eq!(end, EndReason::Done);
    assert_eq!(model.seen().len(), 3, "one answer plus two sent back");
    let hook_messages = a
        .history()
        .iter()
        .filter(|m| {
            matches!(
                m,
                Message::User {
                    origin: Some(Origin::Hook),
                    ..
                }
            )
        })
        .count();
    assert_eq!(hook_messages, 2);
    assert_eq!(a.requests().len(), 1, "a hook's message isn't a request");
}

#[tokio::test]
async fn old_output_is_trimmed_in_one_sweep_and_the_latest_is_kept() {
    let long = "x".repeat(5_000);
    let replies = vec![
        probe_call(json!({"n": 1})),
        probe_call(json!({"n": 2})),
        probe_call(json!({"n": 3})),
        ScriptReply::says("done"),
    ];
    let (mut a, model, sink) = agent(replies, vec![Probe::new(&long)]);
    a = a.with_limits(Limits {
        context_tokens: Some(4_000),
        min_reply: 100,
        max_reply: 500,
        reply_margin: 0,
        trim_at: Some(0.5),
        trim_keep: 300,
        ..Limits::default()
    });
    a.turn("go", &Cancel::new()).await.unwrap();
    let trims: Vec<usize> = sink
        .events()
        .iter()
        .filter_map(|e| match e {
            Event::Trimmed { results, .. } => Some(*results),
            _ => None,
        })
        .collect();
    assert!(!trims.is_empty(), "output should have been trimmed");
    let last = model.seen().last().unwrap().messages.clone();
    let outputs: Vec<&String> = last
        .iter()
        .filter_map(|m| match m {
            Message::Tool { output, .. } => Some(output),
            _ => None,
        })
        .collect();
    assert!(outputs[0].starts_with("[older output trimmed"));
    assert_eq!(outputs.last().unwrap().len(), 5_000, "the latest result stays whole");
}

#[tokio::test]
async fn compaction_replaces_the_conversation_with_a_summary_and_keeps_the_request() {
    let hooks = Arc::new(TestHooks::default());
    let big_read = ScriptReply {
        calls: vec![ScriptCall::new("probe", json!({}))],
        usage: Usage {
            prompt_tokens: 9_000,
            ..Usage::default()
        },
        ..Default::default()
    };
    let replies = vec![
        big_read,
        ScriptReply::says("SUMMARY: read the file, nothing changed yet"),
        ScriptReply::says("all done"),
    ];
    let (a, model, sink) = agent(replies, vec![Probe::new("contents")]);
    let mut a = a.with_hooks(hooks.clone()).with_limits(Limits {
        context_tokens: Some(10_000),
        compact_at: Some(0.8),
        ..Limits::default()
    });
    let end = a.turn("fix the parser in src/parse.rs", &Cancel::new()).await.unwrap();
    assert_eq!(end, EndReason::Done);
    let seen = model.seen();
    assert_eq!(seen.len(), 3);
    // The summary request goes on the end of what the server already read.
    let ask = seen[1].messages.last().unwrap().user_text();
    assert!(ask.contains("summary"), "{ask}");
    assert_eq!(seen[1].messages.len(), seen[0].messages.len() + 3);
    // After compaction the model sees one message: the summary, with the request in the user's words.
    assert_eq!(seen[2].messages.len(), 1);
    let summary = seen[2].messages[0].user_text();
    assert!(summary.contains("SUMMARY: read the file"));
    assert!(summary.contains("fix the parser in src/parse.rs"));
    assert_eq!(seen[2].thinking_from, 0);
    assert!(sink.events().iter().any(|e| matches!(e, Event::Compacted { .. })));
    assert_eq!(hooks.compacted.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compaction_on_request_takes_the_persons_focus() {
    let (mut a, model, _) = agent(
        vec![ScriptReply::says("hello"), ScriptReply::says("the summary")],
        vec![],
    );
    a.turn("hi", &Cancel::new()).await.unwrap();
    assert!(a.compact(&Cancel::new(), Some("keep the port numbers")).await.unwrap());
    let ask = model.seen()[1].messages.last().unwrap().user_text();
    assert!(ask.contains("keep the port numbers"));
    assert_eq!(a.history().len(), 1);
    assert!(!a.history()[0].user_text().contains("being worked on"));
}

#[tokio::test]
async fn a_summary_that_comes_back_empty_leaves_the_conversation_alone() {
    let (mut a, _, sink) = agent(vec![ScriptReply::says("hello"), ScriptReply::says("   ")], vec![]);
    a.turn("hi", &Cancel::new()).await.unwrap();
    assert!(!a.compact(&Cancel::new(), None).await.unwrap());
    assert_eq!(a.history().len(), 2);
    assert!(sink.events().iter().any(|e| matches!(e, Event::Error { .. })));
}

#[tokio::test]
async fn rewind_goes_back_to_a_request_and_says_which_turn_it_started() {
    let (mut a, _, _) = agent(
        vec![
            ScriptReply::says("one"),
            ScriptReply::says("two"),
            ScriptReply::says("three"),
            ScriptReply::says("two again"),
        ],
        vec![],
    );
    for q in ["first", "second", "third"] {
        a.turn(q, &Cancel::new()).await.unwrap();
    }
    assert_eq!(a.requests(), ["first", "second", "third"]);
    let back = a.rewind(2).unwrap();
    assert_eq!(back.turn, 2);
    assert_eq!(back.messages_removed, 4);
    assert_eq!(back.request, vec![Part::text("second")]);
    assert_eq!(a.requests(), ["first"]);
    assert!(a.rewind(5).is_err());
    a.turn("second, differently", &Cancel::new()).await.unwrap();
    assert_eq!(a.requests(), ["first", "second, differently"]);
    assert_eq!(a.turns(), 4, "turn numbers never repeat");
}

#[tokio::test]
async fn the_log_replays_rewinds_and_compaction() {
    let dir = std::env::temp_dir().join(format!("betty-features-{}", std::process::id()));
    let log = SessionLog::create(&dir, "s1").unwrap();
    let path = log.path.clone();
    let (a, _, _) = agent(
        vec![
            ScriptReply::says("one"),
            ScriptReply::says("two"),
            ScriptReply::says("summary of one"),
            ScriptReply::says("three"),
        ],
        vec![],
    );
    let mut a = a.with_log(log);
    a.turn("first", &Cancel::new()).await.unwrap();
    a.turn("second", &Cancel::new()).await.unwrap();
    a.rewind(2).unwrap();
    a.compact(&Cancel::new(), None).await.unwrap();
    a.turn("third", &Cancel::new()).await.unwrap();
    let saved = load(&path).unwrap();
    assert_eq!(saved.skipped, 0);
    assert_eq!(saved.messages, a.history());
    assert_eq!(saved.messages.len(), 3);
    let _ = std::fs::remove_dir_all(dir);

    // Carrying the saved conversation on counts its requests as turns.
    let (mut b, _, _) = agent(vec![], vec![]);
    b.restore(saved.messages);
    assert_eq!(b.requests(), ["third"]);
    assert_eq!(b.turns(), 1);
}

#[tokio::test]
async fn pictures_in_a_request_are_counted_and_kept() {
    let (mut a, model, _) = agent(vec![ScriptReply::says("a diagram")], vec![]);
    let picture = Image {
        media_type: "image/jpeg".into(),
        data: "/9j/4AAQ".into(),
    };
    a.turn_with(
        vec![Part::text("what is this?"), Part::Image(picture.clone())],
        &Cancel::new(),
    )
    .await
    .unwrap();
    assert_eq!(model.seen()[0].messages[0].images(), vec![&picture]);
    assert_eq!(a.requests(), ["what is this? [1 picture]"]);
}

#[test]
fn a_model_without_effort_levels_says_so() {
    let model = ScriptedModel::new(vec![]);
    let a = Agent::new(model, "s");
    assert_eq!(a.efforts(), (vec![], None));
    assert!(a.set_effort("high").is_err());
    assert!(a.set_effort("").is_ok());
}
