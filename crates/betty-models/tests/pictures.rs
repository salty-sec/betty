//! Pictures in each API's request, the notes that replace them for a model without vision, and changing effort
//! during a session.

use betty_core::{Image, Message, Model, Part, Request, ToolCall};
use betty_models::{Api, Client, Profile, chat, client::CallOptions, messages, responses};
use serde_json::{Value, json};

fn picture() -> Image {
    Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    }
}

/// A request, a tool call that read a picture, and its result.
fn conversation() -> Vec<Message> {
    vec![
        Message::user_parts(vec![Part::text("compare these"), Part::Image(picture())]),
        Message::Assistant {
            text: String::new(),
            thinking: String::new(),
            calls: vec![
                ToolCall::from_raw("c1", "read", r#"{"path": "a.png"}"#),
                ToolCall::from_raw("c2", "read", r#"{"path": "notes.txt"}"#),
            ],
            server_state: None,
        },
        Message::Tool {
            call_id: "c1".into(),
            name: "read".into(),
            output: "a.png, 16x16".into(),
            is_error: false,
            images: vec![picture()],
        },
        Message::tool("c2", "read", "some notes", false),
    ]
}

fn profile(api: Api, vision: bool) -> Profile {
    let mut p = Profile::for_url(api, "http://127.0.0.1:1/v1", "m");
    p.vision = vision;
    p
}

fn body(api: Api, vision: bool) -> Value {
    let msgs = conversation();
    let req = Request {
        system: "sys",
        messages: &msgs,
        tools: &[],
        thinking_from: 0,
        max_tokens: Some(100),
    };
    let p = profile(api, vision);
    let opts = CallOptions::default();
    match api {
        Api::Chat => chat::body(&p, &req, &opts, false),
        Api::Messages => messages::body(&p, &req, &opts, false),
        Api::Responses => responses::body(&p, &req, &opts, false),
    }
}

#[test]
fn chat_completions_sends_pictures_as_data_addresses_after_the_tool_results() {
    let b = body(Api::Chat, true);
    let msgs = b["messages"].as_array().unwrap();
    // system, user, assistant, tool, tool, then one user message with the tool's picture.
    assert_eq!(msgs.len(), 6);
    assert_eq!(msgs[1]["content"][1]["type"], "image_url");
    assert_eq!(
        msgs[1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[4]["role"], "tool", "no user message may go between tool results");
    assert_eq!(msgs[5]["role"], "user");
    assert!(
        msgs[5]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read call (c1)")
    );
    assert_eq!(msgs[5]["content"][1]["type"], "image_url");
}

#[test]
fn a_model_without_vision_gets_notes_and_never_a_picture() {
    for api in [Api::Chat, Api::Messages, Api::Responses] {
        let b = body(api, false).to_string();
        assert!(
            !b.contains("iVBORw0KGgo"),
            "{api:?} sent a picture to a model without vision"
        );
        assert_eq!(
            b.matches("this model can't read pictures").count(),
            2,
            "{api:?} should leave a note for each picture"
        );
    }
}

#[test]
fn anthropic_messages_keeps_pictures_inside_the_tool_result() {
    let b = body(Api::Messages, true);
    let msgs = b["messages"].as_array().unwrap();
    assert_eq!(msgs[0]["content"][1]["type"], "image");
    assert_eq!(msgs[0]["content"][1]["source"]["type"], "base64");
    let results = msgs[2]["content"].as_array().unwrap();
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[0]["content"][1]["type"], "image");
    assert_eq!(results[1]["content"], "some notes");
}

#[test]
fn responses_sends_input_images() {
    let b = body(Api::Responses, true);
    let input = b["input"].as_array().unwrap();
    assert_eq!(input[0]["content"][1]["type"], "input_image");
    let last = input.last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][1]["type"], "input_image");
}

#[test]
fn requests_without_pictures_are_unchanged() {
    let msgs = vec![Message::user("hello")];
    let req = Request {
        system: "",
        messages: &msgs,
        tools: &[],
        thinking_from: 0,
        max_tokens: None,
    };
    let b = chat::body(&profile(Api::Chat, true), &req, &CallOptions::default(), false);
    assert_eq!(b["messages"][0], json!({"role": "user", "content": "hello"}));
}

#[test]
fn effort_can_change_during_a_session() {
    let mut p = profile(Api::Chat, false);
    p.effort.insert(
        "low".into(),
        json!({"reasoning_effort": "low"}).as_object().unwrap().clone(),
    );
    p.effort.insert(
        "high".into(),
        json!({"reasoning_effort": "high"}).as_object().unwrap().clone(),
    );
    let client = Client::new(p).unwrap();
    assert_eq!(client.efforts(), ["low", "high"]);
    assert_eq!(client.effort(), None);
    let msgs = vec![Message::user("hi")];
    let req = Request {
        system: "",
        messages: &msgs,
        tools: &[],
        thinking_from: 0,
        max_tokens: None,
    };
    assert!(
        client
            .request_body(&req, &CallOptions::default())
            .get("reasoning_effort")
            .is_none()
    );
    client.set_effort("high").unwrap();
    assert_eq!(
        client.request_body(&req, &CallOptions::default())["reasoning_effort"],
        "high"
    );
    assert_eq!(client.effort().as_deref(), Some("high"));
    let err = client.set_effort("turbo").unwrap_err();
    assert!(err.contains("low, high"), "{err}");
    client.set_effort("").unwrap();
    assert!(
        client
            .request_body(&req, &CallOptions::default())
            .get("reasoning_effort")
            .is_none()
    );
}
