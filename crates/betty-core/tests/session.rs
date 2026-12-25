//! The session log, written by a real turn and read back.

use betty_core::{
    script::{ScriptCall, ScriptReply, ScriptTool, ScriptedModel, ScriptedTool},
    session::load,
    *,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("betty-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test]
async fn a_log_reads_back_as_the_same_conversation() {
    let dir = temp_dir("log");
    let usage = Usage {
        prompt_tokens: 1_200,
        cached_tokens: 1_000,
        completion_tokens: 40,
        ..Usage::default()
    };
    let model = ScriptedModel::new(vec![
        ScriptReply {
            calls: vec![ScriptCall::raw("read", r#"{"path": "a.txt"}"#)],
            usage: usage.clone(),
            ..Default::default()
        },
        ScriptReply::says("It says 42."),
    ]);
    let read: Arc<dyn Tool> = Arc::new(ScriptedTool::new(ScriptTool {
        name: "read".into(),
        description: String::new(),
        parameters: json!({"type": "object"}),
        changes_things: false,
        outputs: vec![],
    }));
    let log = SessionLog::create(&dir, "s1").unwrap();
    let path = log.path.clone();
    let mut agent = Agent::new(model, "sys").with_tools(vec![read]).with_log(log);
    agent.turn("what's in a.txt?", &Cancel::new()).await.unwrap();

    let saved = load(&path).unwrap();
    assert_eq!(saved.id, "s1");
    assert_eq!(saved.model.as_deref(), Some("script"));
    assert_eq!(saved.skipped, 0);
    assert_eq!(saved.messages, agent.history());
    let steps: Vec<&Event> = saved
        .events
        .iter()
        .filter(|e| matches!(e, Event::Step { .. }))
        .collect();
    assert_eq!(steps.len(), 2);
    assert!(matches!(steps[0], Event::Step { usage: u, .. } if *u == usage));
    assert!(matches!(
        saved.events.last(),
        Some(Event::TurnEnd {
            reason: EndReason::Done,
            ..
        })
    ));

    // Carried on in a new agent, the conversation goes back to the model exactly as it was.
    let model2 = ScriptedModel::new(vec![ScriptReply::says("Still 42.")]);
    let mut again = Agent::new(model2.clone(), "sys");
    again.restore(saved.messages.clone());
    again.turn("are you sure?", &Cancel::new()).await.unwrap();
    assert_eq!(&model2.seen()[0].messages[..saved.messages.len()], &saved.messages[..]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sessions_that_start_in_the_same_second_get_logs_of_their_own() {
    let dir = temp_dir("same-second");
    std::fs::create_dir_all(&dir).unwrap();
    // One that was already there, as every version of Betty names them.
    let first = dir.join("20261225-010434.jsonl");
    std::fs::write(&first, "the first session\n").unwrap();

    let start = std::sync::Barrier::new(8);
    let mut logs: Vec<(String, PathBuf)> = std::thread::scope(|s| {
        let sessions: Vec<_> = (0..8)
            .map(|n| {
                let (dir, start) = (&dir, &start);
                s.spawn(move || {
                    start.wait();
                    let mut log = SessionLog::create(dir, "20261225-010434").unwrap();
                    log.message(&Message::user(format!("session {n}")));
                    let saved = load(&log.path).unwrap();
                    assert_eq!(saved.messages, [Message::user(format!("session {n}"))]);
                    (log.id, log.path)
                })
            })
            .collect();
        sessions.into_iter().map(|t| t.join().unwrap()).collect()
    });
    logs.sort();
    let ids: Vec<&str> = logs.iter().map(|(id, _)| id.as_str()).collect();
    let expected: Vec<String> = (2..=9).map(|n| format!("20261225-010434-{n}")).collect();
    assert_eq!(ids, expected);
    for (id, path) in &logs {
        assert_eq!(path, &dir.join(format!("{id}.jsonl")));
        assert_eq!(load(path).unwrap().messages.len(), 1, "{id} holds only what it wrote");
    }
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "the first session\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_torn_last_line_is_skipped_not_fatal() {
    let dir = temp_dir("torn");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.jsonl");
    std::fs::write(
        &path,
        "{\"t\":0,\"session\":{\"format\":1,\"id\":\"s\",\"cwd\":\"/w\",\"model\":\"m\"}}\n\
         {\"t\":1,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n\
         {\"t\":2,\"message\":{\"role\":\"assis",
    )
    .unwrap();
    let saved = load(&path).unwrap();
    assert_eq!(saved.messages.len(), 1);
    assert_eq!(saved.skipped, 1);
    assert_eq!(saved.cwd.as_deref(), Some(std::path::Path::new("/w")));
    let _ = std::fs::remove_dir_all(&dir);
}
