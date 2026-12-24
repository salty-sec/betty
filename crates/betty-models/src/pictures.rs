//! How pictures go to each API, and what goes in their place for a model that can't read them.
//!
//! A picture is only ever sent to a model whose profile says `vision = true`. For any other model each picture is
//! replaced by a short note saying it was left out, because one picture sent to a server without vision makes it
//! refuse every request after that one (a lesson from Shannon's proxy).
//!
//! Chat completions and Responses can't carry a picture in a tool result, so the pictures from a run of tool results
//! go in one user message straight after them, which says which call each picture came from. Anthropic Messages
//! carries them inside the tool result itself.

use crate::told;
use betty_core::{Image, Message};
use serde_json::{Value, json};

/// The picture as a `data:` address, the form chat completions and Responses take.
pub fn data_url(image: &Image) -> String {
    format!("data:{};base64,{}", image.media_type, image.data)
}

/// A user message's text, with a note for each picture when the model can't read them.
pub fn text_with_notes(m: &Message) -> String {
    let mut text = m.user_text();
    for image in m.images() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&image.note());
    }
    text
}

/// A tool result's output, with a note for each picture when the model can't read them.
pub fn output_with_notes(output: &str, images: &[Image]) -> String {
    let mut text = output.to_string();
    for image in images {
        text.push_str("\n\n");
        text.push_str(&image.note());
    }
    text
}

/// For chat completions and Responses: the pictures from the tool results in `run` (consecutive tool messages), as
/// the parts of one user message to send after them, or None when there are no pictures. `part` turns one picture
/// into the API's own part, `text` one piece of text.
pub fn after_tool_results(
    run: &[&Message],
    text: impl Fn(&str) -> Value,
    part: impl Fn(&Image) -> Value,
) -> Option<Value> {
    let mut parts = Vec::new();
    for m in run {
        if let Message::Tool {
            name, images, call_id, ..
        } = m
            && !images.is_empty()
        {
            let what = if images.len() == 1 { "picture" } else { "pictures" };
            parts.push(text(&format!("The {what} from the {name} call ({call_id}):")));
            parts.extend(images.iter().map(&part));
        }
    }
    (!parts.is_empty()).then(|| json!({"role": "user", "content": parts}))
}

/// For chat completions and Responses, which write pictures the same way but name the parts differently: the
/// content of a user message. Plain text when it has no pictures; the text and each picture as parts when the model
/// can read them; the text with a note for each picture when it can't.
pub fn user_content(m: &Message, vision: bool, text: impl Fn(&str) -> Value, part: impl Fn(&Image) -> Value) -> Value {
    let images = m.images();
    if images.is_empty() {
        json!(m.user_text())
    } else if vision {
        let mut parts = Vec::new();
        let words = m.user_text();
        if !words.is_empty() {
            parts.push(text(&words));
        }
        parts.extend(images.into_iter().map(part));
        Value::Array(parts)
    } else {
        json!(text_with_notes(m))
    }
}

/// A tool result's output for chat completions and Responses: as it is when the model can read the pictures (they
/// follow in a message of their own, see [`flush_tool_run`]) or there are none, and with notes in their place when it
/// can't.
pub fn tool_output(output: &str, images: &[Image], vision: bool) -> String {
    let output = told::unmarked(output);
    if vision || images.is_empty() {
        output.into_owned()
    } else {
        output_with_notes(&output, images)
    }
}

/// For chat completions and Responses: the pictures that came with a message sent while the model worked, as a user
/// message of their own to send after it. None when there are none, or when the model can't read them (their notes
/// are in the message then).
pub fn with_message(
    m: &Message,
    vision: bool,
    text: impl Fn(&str) -> Value,
    part: impl Fn(&Image) -> Value,
) -> Option<Value> {
    let images = m.images();
    if !vision || images.is_empty() {
        return None;
    }
    let mut parts = vec![text("With the message that was sent to you while you were working:")];
    parts.extend(images.into_iter().map(part));
    Some(json!({"role": "user", "content": parts}))
}

/// For chat completions and Responses: the end of a run of tool results. When the model can read pictures, the
/// pictures from the run go into `out` as one user message (see [`after_tool_results`]). The run is emptied either
/// way.
pub fn flush_tool_run(
    vision: bool,
    run: &mut Vec<&Message>,
    out: &mut Vec<Value>,
    text: impl Fn(&str) -> Value,
    part: impl Fn(&Image) -> Value,
) {
    if vision && let Some(m) = after_tool_results(run, text, part) {
        out.push(m);
    }
    run.clear();
}
