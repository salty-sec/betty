//! How pictures go to each API, and what goes in their place for a model that can't read them.
//!
//! A picture is only ever sent to a model whose profile says `vision = true`. For any other model each picture is
//! replaced by a short note saying it was left out, because one picture sent to a server without vision makes it
//! refuse every request after that one (a lesson from Shannon's proxy).
//!
//! Chat completions and Responses can't carry a picture in a tool result, so the pictures from a run of tool results
//! go in one user message straight after them, which says which call each picture came from. Anthropic Messages
//! carries them inside the tool result itself.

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
