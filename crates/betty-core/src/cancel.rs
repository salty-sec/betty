//! Stopping a running turn cleanly.
//!
//! The person (or the app) holds a [`Cancel`] and the loop is handed a reference to it. Cancelling stops the model
//! call or tool call in progress at once, and the loop then leaves the conversation in a state the server will
//! accept: every tool call the model made gets an answer, even if that answer is "this didn't run".

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Notify;

/// A switch that stops a turn. Cheap to clone; every clone is the same switch.
#[derive(Clone, Debug, Default)]
pub struct Cancel {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop the turn. Safe to call more than once, and from any thread.
    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// Finishes when the switch is thrown (at once if it already was).
    pub async fn cancelled(&self) {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            // Register before checking the flag, so a cancel between the check and the wait isn't missed.
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}
