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
