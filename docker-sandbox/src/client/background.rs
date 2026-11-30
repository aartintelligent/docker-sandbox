//! The tasks a client runs to their end, whatever their callers do.
//!
//! Some operations do not stop halfway when their caller gives them up: a
//! creation, whose daemon would otherwise keep the network rules of its kits
//! (`sandbox/collection.rs`), and, in the crates built on this one, the rest
//! of a launch, a kit compilation or the removal of a lease. Each finishes in
//! a task of its own, counted by the [`Background`] of its client. A runtime
//! that ends drops those tasks where they are: a program waits for them
//! before it exits.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

/// The tasks of a [`Client`](crate::Client) still under way: operations that
/// go on to their end once their callers gave them up, and remove what they
/// made. Obtained with [`Client::background`](crate::Client::background),
/// shared by the clones of the client; made with [`Background::new`] and
/// given to several clients with
/// [`ClientBuilder::with_background`](crate::ClientBuilder::with_background),
/// shared by them all.
///
/// A program waits for them before it exits, as a runtime that ends drops
/// them halfway: a creation cut short leaves the network rules of its kits,
/// a launch or a removal cut short leaves its sandbox.
///
/// ```no_run
/// use std::time::Duration;
///
/// # async fn run(client: docker_sandbox::Client) {
/// // Before the program exits: the cleanups still under way, 10 s at most.
/// let waited = tokio::time::timeout(Duration::from_secs(10), client.background().wait()).await;
/// if waited.is_err() {
///     tracing::warn!(left = client.background().pending(), "cleanups cut short");
/// }
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Background {
    /// How many tasks are under way, which [`Background::wait`] watches.
    pending: Arc<watch::Sender<usize>>,
}

/// Counts one task of a [`Background`] for as long as it lives: until the
/// task ends, panics or is dropped with its runtime.
#[derive(Debug)]
struct Pending {
    /// The count the task belongs to.
    pending: Arc<watch::Sender<usize>>,
}

impl Background {
    /// No task under way: one to share between clients
    /// ([`ClientBuilder::with_background`](crate::ClientBuilder::with_background)).
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Arc::new(watch::channel(0).0),
        }
    }

    /// Runs `task` to its end in a task of the current runtime, counted
    /// until it ends.
    ///
    /// The crates built on this one run their cleanups this way, so that one
    /// [`Background::wait`] covers them all.
    ///
    /// # Panics
    ///
    /// When called outside a Tokio runtime.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let pending = Pending::new(&self.pending);
        tokio::spawn(async move {
            // Dropped with the task, whether it ends, panics or is dropped.
            let _pending = pending;
            task.await;
        });
    }

    /// How many tasks are under way.
    #[must_use]
    pub fn pending(&self) -> usize {
        *self.pending.borrow()
    }

    /// Waits until no task is under way, those spawned meanwhile included.
    ///
    /// A creation counts until its stream is dropped, and a compilation or a
    /// creation can take minutes: a program bounds the wait with
    /// `tokio::time::timeout`.
    pub async fn wait(&self) {
        let mut pending = self.pending.subscribe();
        // The sender lives as long as `self`: the wait cannot fail.
        let _ = pending.wait_for(|count| *count == 0).await;
    }
}

impl Default for Background {
    /// No task under way, as [`Background::new`].
    fn default() -> Self {
        Self::new()
    }
}

impl Pending {
    /// Counts one more task of `pending`.
    fn new(pending: &Arc<watch::Sender<usize>>) -> Self {
        pending.send_modify(|count| *count += 1);
        Self {
            pending: Arc::clone(pending),
        }
    }
}

impl Drop for Pending {
    /// Counts the task out.
    fn drop(&mut self) {
        self.pending.send_modify(|count| *count -= 1);
    }
}
