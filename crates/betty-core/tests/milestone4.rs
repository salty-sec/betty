//! Milestone 4's fixes to the loop and its additions (loop guarding and questions to the side), run against the
//! scripted model.

use betty_core::{
    script::{ScriptCall, ScriptOutput, ScriptReply, ScriptTool, ScriptedModel, ScriptedTool},
    session::{SessionLog, load},
    *,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("betty-m4-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A tool that only looks, hands back `output`, and counts its runs.
struct Probe {
    name: String,
    output: String,
    runs: Mutex<u32>,
}

impl Probe {
    fn new(output: &str) -> Arc<Self> {
        Self::named("probe", output)
    }
    fn named(name: &str, output: &str) -> Arc<Self> {
        Arc::new(Probe {
            name: name.into(),
            output: output.into(),
            runs: Mutex::new(0),
        })
    }
    fn runs(&self) -> u32 {
        *self.runs.lock().unwrap()
    }
}

impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: "looks".into(),
            parameters: json!({"type": "object"}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, _args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        *self.runs.lock().unwrap() += 1;
        let out = ToolOutput::ok(self.output.clone());
        Box::pin(async move { out })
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

fn with_prompt(reply: ScriptReply, prompt_tokens: u64) -> ScriptReply {
    ScriptReply {
        usage: Usage {
            prompt_tokens,
            ..Usage::default()
        },
        ..reply
    }
}

fn reply_with_calls(ids: &[&str]) -> Message {
    Message::Assistant {
        text: String::new(),
        thinking: String::new(),
        calls: ids.iter().map(|id| ToolCall::new(*id, "probe", json!({}))).collect(),
        server_state: None,
    }
}

/// Every call has exactly one result, straight after the reply that made it.
fn assert_well_formed(history: &[Message]) {
    for (i, m) in history.iter().enumerate() {
        if let Message::Assistant { calls, .. } = m {
            for (k, call) in calls.iter().enumerate() {
                match history.get(i + 1 + k) {
                    Some(Message::Tool { call_id, .. }) => assert_eq!(call_id, &call.id, "result out of order"),
                    other => panic!("call {} has no result: {other:?}", call.id),
                }
            }
        }
    }
}

fn notices(sink: &event::Collect) -> Vec<String> {
    sink.events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Notice { message } => Some(message),
            _ => None,
        })
        .collect()
}

fn tool_outputs(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter_map(|m| match m {
            Message::Tool { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn count<F: Fn(&Event) -> bool>(sink: &event::Collect, f: F) -> usize {
    sink.events().iter().filter(|e| f(e)).count()
}

// 1. A log cut off between a tool call and its result.

#[tokio::test]
async fn a_session_killed_mid_tool_carries_on_with_every_call_answered() {
    let dir = temp_dir("killed");
    let path = dir.join("s.jsonl");
    {
        // What a log looks like when Betty was killed while the tool ran: the reply with its call, then nothing.
        let mut log = SessionLog::open(&path).unwrap();
        log.header(std::path::Path::new("/w"), "m", None);
        log.message(&Message::user("read it"));
        log.message(&reply_with_calls(&["c1"]));
    }
    let saved = load(&path).unwrap();
    assert_eq!(saved.messages.len(), 2);

    let (mut a, model, sink) = agent(vec![ScriptReply::says("carrying on")], vec![Probe::new("x")]);
    a.restore(saved.messages);
    let log = SessionLog::open(&path).unwrap();
    let mut a = a.with_log(log);
    a.turn("go on", &Cancel::new()).await.unwrap();
    // The notice comes after `ready`, which an app always hears first.
    let events = sink.events();
    assert!(matches!(events[0], Event::Ready { .. }));
    assert!(matches!(&events[1], Event::Notice { message } if message.contains("1 tool call")));

    let sent = &model.seen()[0].messages;
    assert!(matches!(&sent[2], Message::Tool { call_id, output, is_error: true, .. }
        if call_id == "c1" && output == ENDED_BEFORE_RESULT));
    assert!(sent[3].is_request());
    assert_well_formed(a.history());
    // The log says the conversation was repaired, so reading it back gives the same conversation.
    let again = load(&path).unwrap();
    assert_eq!(again.messages, a.history());
    // A rewind after the repair cuts at the right place in the log too.
    a.rewind(2).unwrap();
    assert_eq!(load(&path).unwrap().messages, a.history());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_restore_into_an_agent_with_a_log_writes_the_repair_at_once() {
    let dir = temp_dir("repair-now");
    let log = SessionLog::create(&dir, "s").unwrap();
    let path = log.path.clone();
    let (a, _, _) = agent(vec![], vec![]);
    let mut a = a.with_log(log);
    a.restore(vec![Message::user("go"), reply_with_calls(&["a", "b"])]);
    assert_eq!(a.history().len(), 4);
    assert_eq!(load(&path).unwrap().messages, a.history());
    let _ = std::fs::remove_dir_all(dir);
}

// 2. Small contexts.

#[tokio::test]
async fn one_big_result_on_a_small_context_is_clipped_to_the_room_left() {
    let huge = "y".repeat(40_000);
    let replies = (0..6)
        .map(|i| probe_call(json!({ "n": i })))
        .chain([ScriptReply::says("done")])
        .collect();
    let (a, model, _) = agent(replies, vec![Probe::new(&huge)]);
    let mut a = a.with_limits(Limits {
        context_tokens: Some(4_000),
        min_reply: 100,
        reply_margin: 0,
        trim_at: Some(0.65),
        ..Limits::default()
    });
    let opening = a.opening_tokens() as u64;
    assert_eq!(a.turn("go", &Cancel::new()).await.unwrap(), EndReason::Done);
    for (i, seen) in model.seen().iter().enumerate() {
        let chars: usize = seen.messages.iter().map(|m| m.approx_chars_sent(true)).sum();
        let tokens = opening + (chars as u64).div_ceil(4);
        assert!(tokens < 4_000, "request {i} is about {tokens} tokens, past the window");
    }
}

#[tokio::test]
async fn a_tools_output_is_clipped_to_half_the_room_left() {
    let (a, _, _) = agent(
        vec![probe_call(json!({})), ScriptReply::says("ok")],
        vec![Probe::new(&"y".repeat(40_000))],
    );
    let mut a = a.with_limits(Limits {
        context_tokens: Some(4_000),
        reply_margin: 0,
        ..Limits::default()
    });
    a.turn("go", &Cancel::new()).await.unwrap();
    let out = &tool_outputs(a.history())[0];
    // About 4,000 tokens of room, at four characters a token, half of it for the output.
    let n = out.chars().count();
    assert!((7_000..8_100).contains(&n), "{n} characters");
}

#[tokio::test]
async fn when_nothing_else_helps_the_latest_results_are_trimmed_too() {
    // The server says the prompt is nearly the whole window after one result; old output alone can't make room.
    let replies = vec![
        with_prompt(probe_call(json!({"n": 1})), 3_950),
        ScriptReply::says("done"),
    ];
    let (a, model, sink) = agent(replies, vec![Probe::new(&"z".repeat(3_000))]);
    let mut a = a.with_limits(Limits {
        context_tokens: Some(4_000),
        min_reply: 100,
        reply_margin: 0,
        trim_at: Some(0.65),
        trim_keep: 300,
        ..Limits::default()
    });
    a.turn("go", &Cancel::new()).await.unwrap();
    assert!(count(&sink, |e| matches!(e, Event::Trimmed { .. })) > 0);
    let last = model.seen().last().unwrap().messages.clone();
    let out = tool_outputs(&last);
    assert!(out[0].starts_with("[older output trimmed"), "{}", out[0]);
}

#[tokio::test]
async fn compaction_that_would_not_fit_sends_a_shortened_copy() {
    let replies = vec![
        with_prompt(probe_call(json!({"n": 1})), 2_000),
        with_prompt(probe_call(json!({"n": 2})), 9_500),
        ScriptReply::says("the summary"),
        ScriptReply::says("done"),
    ];
    let (a, model, _) = agent(replies, vec![Probe::new(&"w".repeat(8_000))]);
    let mut a = a.with_limits(Limits {
        context_tokens: Some(10_000),
        compact_at: Some(0.8),
        ..Limits::default()
    });
    assert_eq!(a.turn("go", &Cancel::new()).await.unwrap(), EndReason::Done);
    let seen = model.seen();
    let compaction = &seen[2];
    let ask = compaction.messages.last().unwrap().user_text();
    assert!(ask.contains("shortened"), "{ask}");
    // The copy was shortened; the conversation itself wasn't, until the summary replaced it.
    let outputs = tool_outputs(&compaction.messages);
    assert!(outputs.iter().any(|o| o.starts_with("[older output trimmed")));
    assert_eq!(seen[3].messages.len(), 1);
}

// 3. Compaction keeps the cache prefix.

#[tokio::test]
async fn the_compaction_request_matches_the_last_request_plus_what_followed() {
    let replies = vec![
        ScriptReply::says("hello"),
        with_prompt(probe_call(json!({})), 9_000),
        ScriptReply::says("SUMMARY"),
        ScriptReply::says("done"),
    ];
    let (a, model, _) = agent(replies, vec![Probe::new("contents")]);
    let mut a = a.with_limits(Limits {
        context_tokens: Some(20_000),
        compact_at: Some(0.4),
        ..Limits::default()
    });
    a.turn("hi", &Cancel::new()).await.unwrap();
    a.turn("read it", &Cancel::new()).await.unwrap();
    let seen = model.seen();
    let (last, compaction) = (&seen[1], &seen[2]);
    assert_eq!(last.thinking_from, 2);
    assert_eq!(
        compaction.thinking_from, last.thinking_from,
        "the same thinking is sent as last time"
    );
    assert_eq!(&compaction.messages[..last.messages.len()], &last.messages[..]);
    // What followed the last request: the reply, its result, then the request for the summary.
    assert_eq!(compaction.messages.len(), last.messages.len() + 3);
    assert_eq!(seen[3].thinking_from, 0);
}

// 4. More than one compaction in a turn.

#[tokio::test]
async fn a_second_compaction_in_a_turn_still_carries_the_request_word_for_word() {
    let picture = Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    };
    let replies = vec![
        with_prompt(probe_call(json!({"n": 1})), 9_000),
        ScriptReply::says("first summary"),
        with_prompt(probe_call(json!({"n": 2})), 9_000),
        ScriptReply::says("second summary"),
        ScriptReply::says("done"),
    ];
    let (a, model, _) = agent(replies, vec![Probe::new("x")]);
    let mut a = a.with_limits(Limits {
        context_tokens: Some(10_000),
        compact_at: Some(0.8),
        ..Limits::default()
    });
    a.turn_with(
        vec![Part::text("fix the bug in the picture"), Part::Image(picture.clone())],
        &Cancel::new(),
    )
    .await
    .unwrap();
    let seen = model.seen();
    assert_eq!(seen.len(), 5);
    let summary = &seen[4].messages[0];
    assert!(summary.user_text().contains("second summary"));
    assert!(summary.user_text().contains("fix the bug in the picture"));
    assert_eq!(summary.images(), vec![&picture]);
}

#[tokio::test]
async fn compaction_that_cannot_make_room_is_not_tried_on_every_step() {
    // The system prompt alone fills most of the window, so no summary can bring it under the limit.
    let system = "s".repeat(36_000);
    // It is over the limit before the first reply, so the summary comes first.
    let mut replies = vec![ScriptReply::says("summary")];
    replies.extend((0..5).map(|i| probe_call(json!({ "n": i }))));
    replies.push(ScriptReply::says("done"));
    let model = ScriptedModel::new(replies);
    let sink = Arc::new(event::Collect::default());
    let mut a = Agent::new(model.clone(), system)
        .with_tools(vec![Probe::new("x")])
        .with_sink(sink.clone())
        .with_limits(Limits {
            context_tokens: Some(10_000),
            compact_at: Some(0.8),
            min_reply: 100,
            ..Limits::default()
        });
    assert_eq!(a.turn("go", &Cancel::new()).await.unwrap(), EndReason::Done);
    let compactions = count(&sink, |e| matches!(e, Event::Compacted { .. }));
    assert_eq!(compactions, 1, "one compaction, then no more");
    assert!(
        notices(&sink)
            .iter()
            .any(|n| n.contains("won't be compacted by itself again"))
    );
    assert_eq!(model.remaining(), 0);
}

// 5. A summary cut short.

#[tokio::test]
async fn a_summary_cut_short_is_kept_with_a_note() {
    let (mut a, _, sink) = agent(
        vec![
            ScriptReply::says("hello"),
            ScriptReply {
                stop: Some(Stop::Length),
                ..ScriptReply::says("the user wanted")
            },
        ],
        vec![],
    );
    a.turn("hi", &Cancel::new()).await.unwrap();
    assert!(a.compact(&Cancel::new(), None).await.unwrap());
    let text = a.history()[0].user_text();
    assert!(text.contains("the user wanted"));
    assert!(text.contains("cut short"));
    assert!(notices(&sink).iter().any(|n| n.contains("cut short")));
}

// 6. Call ids after a rewind and a resume.

#[tokio::test]
async fn call_ids_never_repeat_an_earlier_one() {
    // Turn 2 was rewound away before the session was saved, so carried on, the next turn is numbered 3 again: a
    // made-up id for its first call would be `call_3_1_0`, which an earlier reply already used. And the scripted
    // model, like some servers, numbers its ids from 0 in every reply.
    let earlier = vec![
        Message::user("a"),
        Message::Assistant {
            text: "ok".into(),
            thinking: String::new(),
            calls: vec![],
            server_state: None,
        },
        Message::user("c"),
        reply_with_calls(&["script_0", "call_3_1_0"]),
        Message::tool("script_0", "probe", "x", false),
        Message::tool("call_3_1_0", "probe", "x", false),
        Message::Assistant {
            text: "done".into(),
            thinking: String::new(),
            calls: vec![],
            server_state: None,
        },
    ];
    let (mut a, _, _) = agent(
        vec![probe_call(json!({})), ScriptReply::says("ok")],
        vec![Probe::new("x")],
    );
    a.restore(earlier);
    a.turn("d", &Cancel::new()).await.unwrap();
    assert_eq!(a.turns(), 3);
    let ids: Vec<String> = a
        .history()
        .iter()
        .flat_map(|m| match m {
            Message::Assistant { calls, .. } => calls.iter().map(|c| c.id.clone()).collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(ids.len(), 3);
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 3, "{ids:?}");
    assert_well_formed(a.history());
}

// 7 and 9. Trimming is logged, and leaves a gap before the next sweep.

#[tokio::test]
async fn trimming_is_logged_and_waits_for_the_conversation_to_grow() {
    let dir = temp_dir("trim");
    let log = SessionLog::create(&dir, "s").unwrap();
    let path = log.path.clone();
    // A long request keeps the prompt over the trimming level whatever is trimmed, the case where trimming used to
    // run (and break the server's cache) on every step.
    let request = "r".repeat(21_000);
    let mut replies: Vec<ScriptReply> = (0..8).map(|i| probe_call(json!({ "n": i }))).collect();
    replies.push(ScriptReply::says("done"));
    let (a, _, sink) = agent(replies, vec![Probe::new(&"o".repeat(2_000))]);
    let mut a = a.with_log(log).with_limits(Limits {
        context_tokens: Some(10_000),
        min_reply: 100,
        reply_margin: 0,
        trim_at: Some(0.5),
        trim_keep: 200,
        ..Limits::default()
    });
    a.turn(request, &Cancel::new()).await.unwrap();
    let sweeps = count(&sink, |e| matches!(e, Event::Trimmed { .. }));
    assert!(sweeps >= 1, "output should have been trimmed");
    assert!(
        sweeps <= 3,
        "{sweeps} sweeps in 8 steps: trimming ran on nearly every step"
    );
    let saved = load(&path).unwrap();
    assert_eq!(saved.skipped, 0);
    assert_eq!(saved.messages, a.history(), "a resumed session sees the trimmed output");
    assert!(
        tool_outputs(&saved.messages)
            .iter()
            .any(|o| o.starts_with("[older output trimmed"))
    );
    let _ = std::fs::remove_dir_all(dir);
}

// 8. Two tools with one name.

#[tokio::test]
async fn of_two_tools_with_one_name_only_the_first_is_kept() {
    let first = Probe::named("look", "first");
    let second = Probe::named("look", "second");
    let (mut a, model, sink) = agent(
        vec![
            ScriptReply::calls(vec![ScriptCall::new("look", json!({}))]),
            ScriptReply::says("ok"),
        ],
        vec![first.clone(), second.clone()],
    );
    assert_eq!(a.tool_names(), ["look"]);
    a.turn("go", &Cancel::new()).await.unwrap();
    assert_eq!(model.seen()[0].tools, ["look"]);
    assert_eq!((first.runs(), second.runs()), (1, 0));
    assert!(notices(&sink).iter().any(|n| n.contains("look")));
}

// 10. The log's lines.

#[test]
fn a_log_reopened_after_a_torn_line_starts_on_a_fresh_line() {
    let dir = temp_dir("torn");
    let path = dir.join("s.jsonl");
    std::fs::write(
        &path,
        "{\"t\":0,\"session\":{\"format\":2,\"id\":\"s\",\"cwd\":\"/old\",\"model\":\"m\"}}\n\
         {\"t\":1,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n\
         {\"t\":2,\"message\":{\"role\":\"assis",
    )
    .unwrap();
    let mut log = SessionLog::open(&path).unwrap();
    log.header(std::path::Path::new("/new"), "m", None);
    log.message(&Message::user("again"));
    drop(log);
    let saved = load(&path).unwrap();
    assert_eq!(saved.skipped, 1, "only the torn line is lost");
    assert_eq!(saved.cwd.as_deref(), Some(std::path::Path::new("/new")));
    assert_eq!(saved.messages.len(), 2);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with('\n'));
    let _ = std::fs::remove_dir_all(dir);
}

// 11. Timing.

struct SlowYes(u64);

impl Approver for SlowYes {
    fn decide<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        let ms = self.0;
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Decision::Allow
        })
    }
}

fn changer(outputs: Vec<ScriptOutput>) -> Arc<dyn Tool> {
    Arc::new(ScriptedTool::new(ScriptTool {
        name: "edit".into(),
        description: String::new(),
        parameters: json!({"type": "object"}),
        changes_things: true,
        outputs,
    }))
}

#[tokio::test]
async fn a_tools_time_leaves_out_the_wait_for_approval() {
    let model = ScriptedModel::new(vec![
        ScriptReply::calls(vec![ScriptCall::new("edit", json!({}))]),
        ScriptReply::says("ok"),
    ]);
    let sink = Arc::new(event::Collect::default());
    let mut a = Agent::new(model, "s")
        .with_tools(vec![changer(vec![])])
        .with_approver(Arc::new(SlowYes(200)))
        .with_sink(sink.clone());
    a.turn("go", &Cancel::new()).await.unwrap();
    let (ms, wait_ms) = sink
        .events()
        .into_iter()
        .find_map(|e| match e {
            Event::ToolResult { ms, wait_ms, .. } => Some((ms, wait_ms)),
            _ => None,
        })
        .unwrap();
    assert!(ms < 150, "the tool itself took {ms} ms");
    assert!(wait_ms >= 150, "the approval took {wait_ms} ms");
}

// 12, 13, 14 and 15. Stopping at every wait.

/// Hooks that never answer, to stand in for a slow command.
struct Stuck;

fn never<T: Send + 'static>() -> BoxFuture<'static, T> {
    Box::pin(async {
        tokio::time::sleep(Duration::from_secs(3_600)).await;
        unreachable!()
    })
}

impl Hooks for Stuck {
    fn on_finish<'a>(&'a self, _text: &'a str) -> BoxFuture<'a, Option<String>> {
        never()
    }
    fn keep_through_compaction<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        never()
    }
}

/// Stop the switch after `ms`.
fn stop_after(cancel: &Cancel, ms: u64) {
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        c.cancel();
    });
}

#[tokio::test]
async fn stopping_while_a_finish_hook_runs_ends_the_turn_as_stopped() {
    let (a, _, _) = agent(vec![ScriptReply::says("done")], vec![]);
    let mut a = a.with_hooks(Arc::new(Stuck));
    let cancel = Cancel::new();
    stop_after(&cancel, 50);
    assert_eq!(a.turn("go", &cancel).await.unwrap(), EndReason::Cancelled);
}

struct NeverDecides;

impl Approver for NeverDecides {
    fn decide<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        never()
    }
}

#[tokio::test]
async fn stopping_while_waiting_for_approval_closes_the_approval() {
    let model = ScriptedModel::new(vec![ScriptReply::calls(vec![ScriptCall::new("edit", json!({}))])]);
    let sink = Arc::new(event::Collect::default());
    let mut a = Agent::new(model, "s")
        .with_tools(vec![changer(vec![])])
        .with_approver(Arc::new(NeverDecides))
        .with_sink(sink.clone());
    let cancel = Cancel::new();
    stop_after(&cancel, 50);
    assert_eq!(a.turn("go", &cancel).await.unwrap(), EndReason::Cancelled);
    assert!(sink.events().iter().any(|e| matches!(e,
        Event::ApprovalGiven { allowed: false, reason, .. } if reason == "stopped")));
    assert_well_formed(a.history());
}

#[tokio::test]
async fn stopping_while_a_compaction_hook_runs_leaves_the_conversation_alone() {
    let (a, _, sink) = agent(vec![ScriptReply::says("hello"), ScriptReply::says("summary")], vec![]);
    let mut a = a.with_hooks(Arc::new(Stuck)).with_limits(Limits {
        max_hook_continues: 0,
        ..Limits::default()
    });
    a.turn("hi", &Cancel::new()).await.unwrap();
    let cancel = Cancel::new();
    stop_after(&cancel, 50);
    assert_eq!(a.compact(&cancel, None).await, Ok(false));
    assert_eq!(a.history().len(), 2);
    assert!(notices(&sink).iter().any(|n| n.contains("stopped")));
}

#[tokio::test]
async fn a_stopped_compaction_is_not_reported_as_a_server_error() {
    let (mut a, _, sink) = agent(
        vec![
            ScriptReply::says("hello"),
            ScriptReply {
                delay_ms: 60_000,
                ..ScriptReply::says("summary")
            },
        ],
        vec![],
    );
    a.turn("hi", &Cancel::new()).await.unwrap();
    let cancel = Cancel::new();
    stop_after(&cancel, 50);
    assert_eq!(a.compact(&cancel, None).await, Ok(false));
    assert_eq!(count(&sink, |e| matches!(e, Event::Error { .. })), 0);
    assert!(notices(&sink).iter().any(|n| n.contains("stopped")));
}

// 16. The estimate.

#[tokio::test]
async fn the_estimate_counts_characters_and_leaves_out_old_thinking() {
    let (mut a, _, _) = agent(vec![], vec![]);
    let opening = a.opening_tokens() as u64;
    a.restore(vec![
        Message::user("ü".repeat(4_000)),
        Message::Assistant {
            text: String::new(),
            thinking: "t".repeat(40_000),
            calls: vec![],
            server_state: None,
        },
        Message::user("next"),
    ]);
    assert_eq!(a.prompt_estimate(), opening + 1_001);
}

// 17. A hook's note.

struct Chatty;

impl Hooks for Chatty {
    fn after_tool<'a>(&'a self, _call: &'a ToolCall, _out: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { Some("n".repeat(50_000)) })
    }
}

#[tokio::test]
async fn a_hooks_note_is_clipped() {
    let (a, _, _) = agent(
        vec![probe_call(json!({})), ScriptReply::says("ok")],
        vec![Probe::new("ran")],
    );
    let mut a = a.with_hooks(Arc::new(Chatty));
    a.turn("go", &Cancel::new()).await.unwrap();
    let out = &tool_outputs(a.history())[0];
    assert!(out.starts_with("ran\n\n[note from a hook] "));
    assert!(out.chars().count() < 2_200, "{} characters", out.chars().count());
}

// 20. Loop guarding.

#[tokio::test]
async fn the_same_call_made_again_and_again_is_noted_then_skipped() {
    let mut replies: Vec<ScriptReply> = (0..5)
        .map(|_| ScriptReply::calls(vec![ScriptCall::raw("probe", r#"{"path": "a.txt"}"#)]))
        .collect();
    replies.push(ScriptReply::says("ok, something else then"));
    let probe = Probe::new("same as before");
    let (mut a, _, _) = agent(replies, vec![probe.clone()]);
    a.turn("go", &Cancel::new()).await.unwrap();
    assert_eq!(probe.runs(), 4, "the fifth identical call isn't run");
    let outs = tool_outputs(a.history());
    assert_eq!(outs.len(), 5);
    assert_eq!(outs[0], "same as before");
    assert_eq!(outs[1], "same as before");
    assert!(outs[2].contains("You have made this exact call 3 times in this request"));
    assert!(outs[3].contains("4 times"));
    assert!(outs[4].contains("skipped"));
    assert!(matches!(&a.history()[10], Message::Tool { is_error: true, .. }));
    assert_well_formed(a.history());

    // A new request starts the count again.
    let (mut b, _, _) = agent(
        vec![
            probe_call(json!({})),
            probe_call(json!({})),
            ScriptReply::says("one"),
            probe_call(json!({})),
            ScriptReply::says("two"),
        ],
        vec![Probe::new("x")],
    );
    b.turn("first", &Cancel::new()).await.unwrap();
    b.turn("second", &Cancel::new()).await.unwrap();
    assert!(tool_outputs(b.history()).iter().all(|o| o == "x"));
}

#[tokio::test]
async fn loop_guarding_can_be_switched_off() {
    let replies: Vec<ScriptReply> = (0..6)
        .map(|_| probe_call(json!({})))
        .chain([ScriptReply::says("ok")])
        .collect();
    let probe = Probe::new("x");
    let (a, _, _) = agent(replies, vec![probe.clone()]);
    let mut a = a.with_limits(Limits {
        repeat_note: 0,
        repeat_skip: 0,
        ..Limits::default()
    });
    a.turn("go", &Cancel::new()).await.unwrap();
    assert_eq!(probe.runs(), 6);
    assert!(tool_outputs(a.history()).iter().all(|o| o == "x"));
}

// 21. Questions to the side.

#[tokio::test]
async fn a_question_to_the_side_leaves_the_conversation_and_log_alone() {
    let dir = temp_dir("aside");
    let log = SessionLog::create(&dir, "s").unwrap();
    let path = log.path.clone();
    let (a, model, sink) = agent(
        vec![
            probe_call(json!({})),
            ScriptReply::says("all done"),
            ScriptReply {
                calls: vec![ScriptCall::new("probe", json!({}))],
                ..ScriptReply::says("  Yes: the tests pass.  ")
            },
        ],
        vec![Probe::new("x")],
    );
    let mut a = a.with_log(log);
    a.turn("make the tests pass", &Cancel::new()).await.unwrap();
    let before = a.history().to_vec();
    let answer = a
        .ask_aside("Has the goal been met? Answer yes or no.", 200, &Cancel::new())
        .await
        .unwrap();
    assert_eq!(answer, "Yes: the tests pass.");
    assert_eq!(a.history(), &before[..], "nothing is added to the conversation");

    let seen = model.seen();
    let (last, aside) = (&seen[1], &seen[2]);
    assert_eq!(aside.tools, last.tools, "the same tools, so the cached prefix matches");
    assert_eq!(aside.thinking_from, last.thinking_from);
    assert_eq!(&aside.messages[..before.len()], &before[..]);
    assert!(matches!(
        aside.messages.last(),
        Some(Message::User {
            origin: Some(Origin::Aside),
            ..
        })
    ));
    assert_eq!(aside.max_tokens, Some(200));

    // Its cost is recorded, as a step numbered 0.
    assert!(matches!(sink.events().last(), Some(Event::Step { n: 0, .. })));
    let saved = load(&path).unwrap();
    assert_eq!(saved.messages, before);
    assert!(matches!(saved.events.last(), Some(Event::Step { n: 0, .. })));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_question_to_the_side_can_be_stopped() {
    let (mut a, _, _) = agent(
        vec![
            ScriptReply::says("hello"),
            ScriptReply {
                delay_ms: 60_000,
                ..ScriptReply::says("yes")
            },
        ],
        vec![],
    );
    a.turn("hi", &Cancel::new()).await.unwrap();
    let cancel = Cancel::new();
    stop_after(&cancel, 50);
    assert!(a.ask_aside("done?", 100, &cancel).await.is_err());
    assert!(cancel.is_cancelled());
    assert_eq!(a.history().len(), 2);
}

// Thinking from earlier turns, for a model that keeps it.

fn thinks(reply: ScriptReply, thinking: &str) -> ScriptReply {
    ScriptReply {
        thinking: thinking.into(),
        ..reply
    }
}

#[tokio::test]
async fn a_model_that_keeps_its_thinking_gets_the_same_conversation_in_the_next_turn() {
    let replies = || {
        vec![
            thinks(probe_call(json!({})), "look first"),
            ScriptReply::says("one"),
            ScriptReply::says("two"),
        ]
    };
    for keeps in [true, false] {
        let (mut a, model, _) = agent(replies(), vec![Probe::new("contents")]);
        if keeps {
            model.keep_thinking();
        }
        a.turn("first", &Cancel::new()).await.unwrap();
        a.turn("second", &Cancel::new()).await.unwrap();
        let from: Vec<usize> = model.seen().iter().map(|s| s.thinking_from).collect();
        assert_eq!(from, if keeps { [0, 0, 0] } else { [0, 0, 4] });
    }
}

#[tokio::test]
async fn old_thinking_goes_first_when_room_is_needed_and_stays_away() {
    let long = "thought ".repeat(3_000);
    let output = "x".repeat(4_000);
    let replies = vec![
        // About 6,000 tokens of thinking and 1,000 of output.
        thinks(probe_call(json!({})), &long),
        with_prompt(ScriptReply::says("one"), 7_200),
        with_prompt(probe_call(json!({"n": 2})), 7_300),
        ScriptReply::says("two"),
        ScriptReply::says("three"),
    ];
    let (a, model, sink) = agent(replies, vec![Probe::new(&output)]);
    model.keep_thinking();
    let mut a = a.with_limits(Limits {
        context_tokens: Some(16_000),
        trim_at: Some(0.5),
        ..Limits::default()
    });
    a.turn("first", &Cancel::new()).await.unwrap();
    a.turn("second", &Cancel::new()).await.unwrap();
    assert!(a.prompt_estimate() < 4_000, "{}", a.prompt_estimate());
    a.turn("third", &Cancel::new()).await.unwrap();
    let seen = model.seen();
    let from: Vec<usize> = seen.iter().map(|s| s.thinking_from).collect();
    // Past the limit in the middle of the second turn: only that turn's thinking is sent from there on.
    assert_eq!(from, [0, 0, 0, 4, 4]);
    // That made room enough, so no output was cut.
    assert!(tool_outputs(&seen[4].messages).iter().all(|o| o.len() == output.len()));
    assert!(!sink.events().iter().any(|e| matches!(e, Event::Trimmed { .. })));
}
