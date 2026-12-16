//! Streaming appends into a [`Markdown`] widget (Python
//! `textual.widgets.markdown.MarkdownStream`).
//!
//! Python's `MarkdownStream` runs an asyncio task: `write()` adds the fragment
//! to a pending list and wakes the task, which joins everything pending and
//! awaits a single `Markdown.append`. Fragments written while an append is in
//! progress are therefore combined into the next one, so a producer that
//! writes faster than the widget can update (LLM token streams easily do) never
//! falls behind.
//!
//! # Rust design
//!
//! A [`MarkdownStream`] is a cheap-to-clone `Send + Sync` handle around a
//! shared pending buffer and the target widget's
//! [`Handle<Markdown>`](crate::handle::Handle). `write()` appends to the
//! buffer and, if no delivery is in flight, schedules one; further writes only
//! grow the buffer. The delivery takes the whole buffer at the moment it runs
//! (on the UI thread, against the live widget) and performs ONE
//! [`Markdown::append`], then splices the changed block widgets into the tree.
//! Every written fragment is delivered exactly once, in write order.
//!
//! Delivery uses the existing cross-node mutation path, never a live borrow:
//!
//! - on the UI thread (a handler, timer or `on_mount`), the delivery is a
//!   deferred `UpdateWidget` command against the Markdown node, applied by the
//!   shared post-dispatch flush;
//! - on any other thread (a worker), the same command is enqueued by a
//!   non-blocking job on the `App::call_from_thread` bridge, so the writer never
//!   waits for the UI.
//!
//! Python batches "between frames" via the event loop; here the batch boundary
//! is "until the previously scheduled delivery runs", which on the live loop is
//! the next loop iteration and in headless tests the next pump.

use std::any::Any;
use std::sync::{Arc, Mutex, MutexGuard};

use super::Markdown;
use crate::event::WidgetCtx;
use crate::handle::Handle;
use crate::runtime::commands::{CommandTarget, WidgetCommand, enqueue_widget_command};

/// Errors returned by [`MarkdownStream::write`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownStreamError {
    /// The stream was stopped (Python raises `RuntimeError("Can't write to
    /// the stream after it has stopped.")`).
    Stopped,
    /// Written from a worker thread after the app's event loop stopped, so
    /// nothing can deliver the fragment. The fragment stays buffered and a
    /// later write retries the delivery.
    AppNotRunning,
}

impl std::fmt::Display for MarkdownStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "Can't write to the stream after it has stopped."),
            Self::AppNotRunning => write!(f, "App is not running"),
        }
    }
}

impl std::error::Error for MarkdownStreamError {}

#[derive(Debug, Default)]
struct StreamState {
    /// Fragments written since the last delivery, joined.
    pending: String,
    /// A delivery is scheduled and has not taken `pending` yet.
    scheduled: bool,
    stopped: bool,
    /// Number of non-empty appends performed (observability for tests).
    deliveries: u64,
}

#[derive(Debug)]
struct StreamShared {
    target: Handle<Markdown>,
    state: Mutex<StreamState>,
}

impl StreamShared {
    fn lock(&self) -> MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take the whole pending batch and clear the scheduled flag, so the next
    /// write schedules a fresh delivery.
    fn take_batch(&self) -> String {
        let mut state = self.lock();
        state.scheduled = false;
        let batch = std::mem::take(&mut state.pending);
        if !batch.is_empty() {
            state.deliveries += 1;
        }
        batch
    }

    /// Enqueue the delivery command (UI thread only).
    fn enqueue_delivery(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        enqueue_widget_command(WidgetCommand::UpdateWidget {
            target: CommandTarget::Node {
                node: self.target.node_id(),
                tree: Some(self.target.tree_id()),
            },
            apply: Box::new(move |widget, ctx: &mut WidgetCtx| {
                let Some(markdown) = (widget as &mut dyn Any).downcast_mut::<Markdown>() else {
                    crate::debug::debug_render(
                        "[markdown-stream] delivery target is not a Markdown widget",
                    );
                    return;
                };
                let batch = shared.take_batch();
                if !batch.is_empty() {
                    markdown.append(&batch);
                    markdown.flush_pending_children(ctx);
                }
            }),
        });
    }

    /// Schedule a delivery from whichever thread we are on.
    fn schedule_delivery(self: &Arc<Self>) -> Result<(), MarkdownStreamError> {
        if on_worker_thread() {
            let shared = Arc::clone(self);
            crate::runtime::post_from_thread(move |_app| shared.enqueue_delivery())
                .map_err(|_| MarkdownStreamError::AppNotRunning)
        } else {
            self.enqueue_delivery();
            Ok(())
        }
    }
}

/// `true` when called off the UI thread while an event loop is running (a
/// worker). Without a registered event loop (unit tests, pre-run setup) the
/// caller is treated as the UI thread.
fn on_worker_thread() -> bool {
    crate::runtime::ui_thread_running() && !crate::runtime::App::is_ui_thread()
}

/// A handle for streaming Markdown fragments into a mounted [`Markdown`]
/// widget, combining fragments written faster than they can be rendered
/// (Python `MarkdownStream`). Usually created by [`Markdown::get_stream`].
///
/// Cheap to clone and `Send + Sync`: move it into a worker and write to it as
/// data arrives, then call [`stop`](Self::stop).
///
/// ```ignore
/// let stream = Markdown::get_stream(markdown_handle);
/// ctx.request_worker_task(Some("llm"), move |_token| {
///     for chunk in response_chunks() {
///         stream.write(&chunk).map_err(|e| e.to_string())?;
///     }
///     stream.stop();
///     Ok(())
/// });
/// ```
#[derive(Debug, Clone)]
pub struct MarkdownStream {
    shared: Arc<StreamShared>,
}

impl MarkdownStream {
    /// Create a stream that appends to the Markdown widget behind `markdown`.
    ///
    /// Unlike Python there is no background task to `start()`: deliveries are
    /// scheduled on demand by [`write`](Self::write).
    pub fn new(markdown: Handle<Markdown>) -> Self {
        Self {
            shared: Arc::new(StreamShared {
                target: markdown,
                state: Mutex::new(StreamState::default()),
            }),
        }
    }

    /// The Markdown widget this stream appends to.
    pub fn markdown(&self) -> Handle<Markdown> {
        self.shared.target
    }

    /// Append or enqueue a Markdown fragment (Python `MarkdownStream.write`).
    ///
    /// Never blocks on the UI. If a delivery is already scheduled the fragment
    /// joins it; otherwise a new delivery is scheduled. Empty fragments are
    /// ignored.
    ///
    /// # Errors
    ///
    /// - [`MarkdownStreamError::Stopped`] after [`stop`](Self::stop).
    /// - [`MarkdownStreamError::AppNotRunning`] when written from a worker
    ///   thread with no app running; the fragment stays buffered and is
    ///   delivered by a later successful write or `stop`.
    pub fn write(&self, markdown_fragment: &str) -> Result<(), MarkdownStreamError> {
        let schedule = {
            let mut state = self.shared.lock();
            if state.stopped {
                return Err(MarkdownStreamError::Stopped);
            }
            if markdown_fragment.is_empty() {
                return Ok(());
            }
            state.pending.push_str(markdown_fragment);
            !std::mem::replace(&mut state.scheduled, true)
        };
        if schedule && let Err(err) = self.shared.schedule_delivery() {
            self.shared.lock().scheduled = false;
            return Err(err);
        }
        Ok(())
    }

    /// Stop the stream, delivering anything still pending (Python
    /// `MarkdownStream.stop`). Further writes return
    /// [`MarkdownStreamError::Stopped`]; stopping twice is a no-op.
    ///
    /// From a worker thread this blocks until the UI thread has accepted the
    /// final delivery (the analogue of awaiting `stop()`); the final append is
    /// applied by the same flush that applies every delivery. On the UI thread
    /// it only schedules the final delivery.
    pub fn stop(&self) {
        let schedule = {
            let mut state = self.shared.lock();
            if state.stopped {
                return;
            }
            state.stopped = true;
            let needed = !state.pending.is_empty() && !state.scheduled;
            if needed {
                state.scheduled = true;
            }
            needed
        };
        if on_worker_thread() {
            // Barrier: FIFO behind every delivery job this stream already
            // posted, so when it returns all written text has reached the UI.
            let shared = Arc::clone(&self.shared);
            let _ = crate::runtime::App::call_from_thread(move |_app| {
                if schedule {
                    shared.enqueue_delivery();
                }
            });
        } else if schedule {
            self.shared.enqueue_delivery();
        }
    }

    /// Whether [`stop`](Self::stop) has been called.
    pub fn is_stopped(&self) -> bool {
        self.shared.lock().stopped
    }

    /// Number of appends performed so far (each one delivers a whole batch).
    #[doc(hidden)]
    pub fn deliveries(&self) -> u64 {
        self.shared.lock().deliveries
    }
}
