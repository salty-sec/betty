//! Messages that come while the model works: when it reads them, and what becomes of them when its context is
//! summarised. The case behind these is a real one: on a team of agents, "stop checking and hand it over" waited two
//! hours for the turn it was about to end.

use betty_core::{
    script::{ScriptCall, ScriptReply, ScriptedModel},
    *,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// A mailbox, and a tool that puts the next planned message in it when it is called: something that comes mid-step.
#[derive(Default)]
struct Post {
    waiting: Mutex<Vec<Told>>,
    planned: Mutex<Vec<Option<&'static str>>>,
}

impl Mail for Post {
    fn take(&self) -> Vec<Told> {
        std::mem::take(&mut *self.waiting.lock().unwrap())
    }
}

struct Work(Arc<Post>);

impl Tool for Work {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "work".into(),
            description: "work".into(),
            parameters: json!({"type": "object"}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, _args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let mut planned = self.0.planned.lock().unwrap();
        if !planned.is_empty()
            && let Some(text) = planned.remove(0)
        {
            self.0.waiting.lock().unwrap().push(Told {
                id: Some(text.split(' ').next().unwrap().into()),
                content: vec![Part::text(text)],
            });
        }
        Box::pin(async { ToolOutput::ok("worked") })
    }
}

fn agent(
    replies: Vec<ScriptReply>,
    planned: Vec<Option<&'static str>>,
    limits: Limits,
) -> (Agent, Arc<ScriptedModel>, Arc<event::Collect>, Arc<Post>) {
    let model = ScriptedModel::new(replies);
    let sink = Arc::new(event::Collect::default());
    let mail = Arc::new(Post {
        planned: Mutex::new(planned),
        ..Default::default()
    });
    let a = Agent::new(model.clone(), "system")
        .with_tools(vec![Arc::new(Work(mail.clone()))])
        .with_approver(Arc::new(AllowAll))
        .with_sink(sink.clone())
        .with_session_id("t")
        .with_mail(mail.clone())
        .with_limits(limits);
    (a, model, sink, mail)
}

fn work(args: Value) -> ScriptReply {
    ScriptReply::calls(vec![ScriptCall::new("work", args)])
}

fn at(prompt_tokens: u64, reply: ScriptReply) -> ScriptReply {
    ScriptReply {
        usage: Usage {
            prompt_tokens,
            ..Usage::default()
        },
        ..reply
    }
}

#[tokio::test]
async fn a_message_reaches_the_model_with_its_next_step() {
    let replies = vec![work(json!({})), work(json!({"n": 2})), ScriptReply::says("handed over")];
    let (mut a, model, sink, _) = agent(replies, vec![Some("8 stop and hand it over")], Limits::default());
    assert_eq!(a.turn("build it", &Cancel::new()).await.unwrap(), EndReason::Done);

    let seen = model.seen();
    assert_eq!(seen.len(), 3, "one turn, not two");
    let second = &seen[1].messages;
    // After everything the server had read, which stays as it was.
    assert_eq!(second[..seen[0].messages.len()], seen[0].messages[..]);
    assert!(matches!(second[second.len() - 2], Message::Tool { .. }));
    let last = second.last().unwrap();
    assert!(last.came_while_working() && !last.is_request());
    assert_eq!(last.user_text(), "8 stop and hand it over");
    // The thinking of the turn so far still goes back: this is no new request.
    assert_eq!(seen[2].thinking_from, 0);
    assert_eq!(a.requests(), ["build it"]);

    let events = sink.events();
    let read = events.iter().filter_map(|e| match e {
        Event::MessageRead {
            id,
            text,
            while_working,
        } => Some((id.clone(), text.clone(), *while_working)),
        _ => None,
    });
    let expected = (Some("8".to_string()), "8 stop and hand it over".to_string(), true);
    assert_eq!(read.collect::<Vec<_>>(), [expected]);
    assert!(matches!(
        events[0],
        Event::Ready {
            takes_messages: true,
            ..
        }
    ));
}

#[tokio::test]
async fn what_comes_during_the_last_step_is_left_for_the_next_turn() {
    let (mut a, model, _, mail) = agent(vec![ScriptReply::says("done")], vec![], Limits::default());
    assert_eq!(a.turn("build it", &Cancel::new()).await.unwrap(), EndReason::Done);
    mail.waiting.lock().unwrap().push(Told {
        id: None,
        content: vec![Part::text("one more thing")],
    });
    assert_eq!(model.seen().len(), 1);
    assert_eq!(mail.take().len(), 1);
}

#[tokio::test]
async fn a_message_near_the_step_limit_leaves_room_to_act_on_it() {
    let limits = Limits {
        max_steps: 2,
        ..Limits::default()
    };
    let replies = || (1..=9).map(|n| work(json!({"n": n}))).collect::<Vec<_>>();
    let (mut a, model, _, _) = agent(replies(), vec![], limits.clone());
    assert_eq!(a.turn("go", &Cancel::new()).await.unwrap(), EndReason::MaxSteps);
    assert_eq!(model.seen().len(), 2);

    // It comes during step 1 and is read at step 2, so steps 2 and 3 are its own.
    let (mut a, model, sink, _) = agent(replies(), vec![Some("deliver now")], limits);
    assert_eq!(a.turn("go", &Cancel::new()).await.unwrap(), EndReason::MaxSteps);
    assert_eq!(model.seen().len(), 3);
    let steps = sink.events().iter().rev().find_map(|e| match e {
        Event::TurnEnd { steps, .. } => Some(*steps),
        _ => None,
    });
    assert_eq!(steps, Some(3));
}

#[tokio::test]
async fn a_call_asked_for_again_is_no_repetition() {
    let limits = Limits {
        repeat_note: 2,
        repeat_skip: 3,
        ..Limits::default()
    };
    let replies = (0..4)
        .map(|_| work(json!({})))
        .chain([ScriptReply::says("ok")])
        .collect();
    let planned = vec![None, Some("run it again, twice")];
    let (mut a, _, sink, _) = agent(replies, planned, limits);
    a.turn("go", &Cancel::new()).await.unwrap();
    let results: Vec<bool> = sink
        .events()
        .iter()
        .filter_map(|e| match e {
            Event::ToolResult { output, .. } => Some(output == "worked"),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [true, false, true, false],
        "the second and fourth carry the note, none is skipped"
    );
}

#[tokio::test]
async fn a_summary_carries_the_request_and_what_came_after_it() {
    let limits = Limits {
        context_tokens: Some(10_000),
        compact_at: Some(0.8),
        ..Limits::default()
    };
    let replies = vec![
        work(json!({"n": 1})),
        at(9_000, work(json!({"n": 2}))),
        ScriptReply::says("THE SUMMARY"),
        at(9_000, work(json!({"n": 3}))),
        ScriptReply::says("ANOTHER SUMMARY"),
        ScriptReply::says("done"),
    ];
    let planned = vec![Some("6 the real file has come"), Some("8 stop and hand it over")];
    let (mut a, model, _, _) = agent(replies, planned, limits);
    assert_eq!(
        a.turn("task 3: build the shell", &Cancel::new()).await.unwrap(),
        EndReason::Done
    );
    // However many times it is summarised, all of it is there, in order and once.
    for (at, summary) in [(3, "THE SUMMARY"), (5, "ANOTHER SUMMARY")] {
        let text = model.seen()[at].messages[0].user_text();
        let mut from = 0;
        for part in [
            summary,
            "task 3: build the shell",
            "6 the real file",
            "8 stop and hand it over",
            "the latest counts",
        ] {
            let found = text[from..]
                .find(part)
                .unwrap_or_else(|| panic!("no {part:?} after {from} in {text}"));
            from += found + part.len();
        }
        assert_eq!(text.matches("8 stop and hand it over").count(), 1);
    }
}

#[tokio::test]
async fn left_out_without_a_summary_what_came_is_still_said_once() {
    let limits = Limits {
        context_tokens: Some(10_000),
        compact_at: Some(0.8),
        ..Limits::default()
    };
    let nothing = || ScriptReply {
        stop: Some(Stop::Length),
        ..ScriptReply::default()
    };
    let replies = vec![
        work(json!({"n": 1})),
        at(9_000, work(json!({"n": 2}))),
        nothing(),
        nothing(),
        ScriptReply::says("done"),
    ];
    let (mut a, model, _, _) = agent(replies, vec![Some("8 stop and hand it over")], limits);
    assert_eq!(a.turn("build it", &Cancel::new()).await.unwrap(), EndReason::Done);
    let last = model.seen().pop().unwrap().messages;
    let said: usize = last
        .iter()
        .map(|m| m.user_text().matches("8 stop and hand it over").count())
        .sum();
    assert_eq!(said, 1, "{last:#?}");
}

#[tokio::test]
async fn a_carried_on_session_counts_only_the_persons_requests() {
    let mut a = Agent::new(ScriptedModel::new(vec![]), "system");
    a.restore(vec![
        Message::user("build it"),
        Message::from_betty(Origin::WhileWorking, "hand it over"),
        Message::Assistant {
            text: "done".into(),
            thinking: String::new(),
            calls: vec![],
            server_state: None,
        },
    ]);
    assert_eq!(a.requests(), ["build it"]);
    assert_eq!(a.turns(), 1);
}
