//! What reaches the model while it works.
//!
//! A turn can take hours on local hardware, and whoever gave the work often has something to add before it ends:
//! "stop there and hand it over", "the file you were waiting for has arrived". Between steps the loop asks its
//! [`Mail`] what has come, and the model reads it with its next call. Nothing is interrupted, and what the server has
//! already read stays as it was, so its cached prefix still matches.
//!
//! What comes while no turn runs isn't for the loop: the front end starts a turn with it, as with any request.

use crate::message::Part;

/// One message for the model.
#[derive(Clone, Debug, PartialEq)]
pub struct Told {
    /// The sender's own name for it, given back in the `message_read` event.
    pub id: Option<String>,
    pub content: Vec<Part>,
}

/// Where the loop looks for messages.
pub trait Mail: Send + Sync {
    /// Everything that has come since the last look, oldest first. Each message is given out once.
    fn take(&self) -> Vec<Told>;
}
