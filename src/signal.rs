//! Typed signal/observer pattern for lightweight pub/sub notifications.
//!
//! [`Signal<T>`] provides a direct emitter → subscriber notification mechanism,
//! bypassing the message bus and widget tree propagation. Useful for simple
//! cross-widget notifications where full message routing is unnecessary.
//!
//! Two subscription kinds mirror Python `Signal.subscribe(node, callback,
//! immediate=...)`:
//!
//! - [`Signal::subscribe`] (`immediate=True`): a plain `fn(&T)` handler run
//!   synchronously inside [`Signal::emit`].
//! - [`Signal::subscribe_widget`] (`immediate=False`, the Python default): a
//!   closure run against the subscriber widget with a fresh
//!   [`WidgetCtx`](crate::event::WidgetCtx). `emit` does not run it in place;
//!   it enqueues a deferred widget command (the same `UpdateWidget` path as
//!   `Handle::update_via`), applied by the post-dispatch flush, so the handler
//!   never runs under a live tree borrow (Python `node.call_next(callback,
//!   data)`).
//!
//! The App-level signals (`App::theme_changed_signal`, `App::mode_change_signal`,
//! `App::screen_change_signal`, `App::app_suspend_signal`,
//! `App::app_resume_signal`) are `Signal`s owned by the runtime; widgets
//! subscribe from a handler with
//! [`WidgetCtx::subscribe_app_signal`](crate::event::WidgetCtx::subscribe_app_signal).
//!
//! # Example
//!
//! ```
//! use textual::signal::{Signal, SignalResponse};
//! use slotmap::SlotMap;
//! use textual::node_id::NodeId;
//!
//! let mut sm = SlotMap::<NodeId, &str>::new();
//! let node = sm.insert("widget-a");
//!
//! let mut sig = Signal::<u32>::new();
//! sig.subscribe(node, |_val| SignalResponse::Continue);
//! assert_eq!(sig.emit(&42), 1);
//! ```

use std::sync::Arc;

use crate::event::WidgetCtx;
use crate::node_id::NodeId;
use crate::widgets::Widget;

/// What a signal handler returns to control notification flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalResponse {
    /// Continue notifying remaining subscribers.
    Continue,
    /// Stop notifying remaining subscribers.
    Stop,
}

/// A deferred widget handler: runs against the subscriber widget (erased,
/// downcast inside) with a fresh `WidgetCtx` during the post-dispatch flush.
type WidgetSignalHandler<T> = Arc<dyn Fn(&mut dyn Widget, &mut WidgetCtx, &T) + Send + Sync>;

/// A typed signal that widgets can subscribe to and emit.
///
/// Unlike messages which bubble through the widget tree, signals are direct:
/// emitter → all subscribers, no propagation semantics. Subscribers are
/// notified in subscription order.
///
/// A single node may hold multiple subscriptions (e.g. with different handler
/// functions). [`unsubscribe`](Signal::unsubscribe) removes **all**
/// subscriptions for the given node.
pub struct Signal<T: Clone + Send + 'static> {
    subscribers: Vec<Subscription<T>>,
}

enum Handler<T: Clone + Send + 'static> {
    /// Synchronous handler run inside `emit` (Python `immediate=True`).
    Immediate(fn(&T) -> SignalResponse),
    /// Deferred handler run against the subscriber widget by the flush
    /// (Python `immediate=False`).
    Widget(WidgetSignalHandler<T>),
}

struct Subscription<T: Clone + Send + 'static> {
    node: NodeId,
    /// Owning `WidgetTree::tree_id()` of `node`, when known. Screens own
    /// separate trees whose slotmap keys collide, so widget subscriptions are
    /// stamped with their tree to resolve (and clean up) against the right one.
    tree: Option<u64>,
    handler: Handler<T>,
}

impl<T: Clone + Send + 'static> Signal<T> {
    /// Create a new signal with no subscribers.
    pub fn new() -> Self {
        Self {
            subscribers: Vec::new(),
        }
    }

    /// Subscribe a node to this signal with the given handler.
    ///
    /// The handler runs synchronously inside [`emit`](Self::emit) (Python
    /// `subscribe(node, callback, immediate=True)`). A node may subscribe
    /// multiple times (with the same or different handlers). Each subscription
    /// is notified independently.
    pub fn subscribe(&mut self, node: NodeId, handler: fn(&T) -> SignalResponse) {
        self.subscribers.push(Subscription {
            node,
            tree: None,
            handler: Handler::Immediate(handler),
        });
    }

    /// Subscribe the widget at `node` (in the tree with id `tree`, when known)
    /// with a handler that runs against the concrete widget `W`.
    ///
    /// Python `subscribe(node, callback)` (the default, non-immediate form):
    /// [`emit`](Self::emit) enqueues a deferred widget command carrying a
    /// clone of the payload, and the post-dispatch flush runs `f` with the
    /// resolved `&mut W` and a fresh [`WidgetCtx`], so the handler can post
    /// messages, request a repaint or set reactive fields like any handler.
    /// A node that no longer resolves (unmounted, or its screen was popped)
    /// is skipped; a node of a different concrete type logs and is skipped.
    ///
    /// From a widget handler use
    /// [`WidgetCtx::subscribe_app_signal`](crate::event::WidgetCtx::subscribe_app_signal),
    /// which fills in the node and tree.
    pub fn subscribe_widget<W, F>(&mut self, node: NodeId, tree: Option<u64>, f: F)
    where
        W: Widget,
        F: Fn(&mut W, &mut WidgetCtx, &T) + Send + Sync + 'static,
    {
        let handler: WidgetSignalHandler<T> =
            Arc::new(move |widget: &mut dyn Widget, ctx: &mut WidgetCtx, value: &T| {
                match (widget as &mut dyn std::any::Any).downcast_mut::<W>() {
                    Some(concrete) => f(concrete, ctx, value),
                    None => crate::debug::debug_render(&format!(
                        "[signal] subscriber downcast miss: node is not {}",
                        std::any::type_name::<W>()
                    )),
                }
            });
        self.subscribers.push(Subscription {
            node,
            tree,
            handler: Handler::Widget(handler),
        });
    }

    /// Remove the subscriptions of `node` that belong to the tree `tree`
    /// (plus any unstamped subscription of `node`). Used by the runtime's
    /// unmount cleanup, where the same slotmap key may name a live node in a
    /// different screen tree.
    pub(crate) fn unsubscribe_in_tree(&mut self, node: NodeId, tree: Option<u64>) {
        self.subscribers.retain(|s| {
            !(s.node == node && (tree.is_none() || s.tree.is_none() || s.tree == tree))
        });
    }

    /// Keep only the subscriptions for which `keep(node, tree)` is true (the
    /// runtime's publish-time prune of subscribers whose tree is gone, Python
    /// `Signal.publish` dropping nodes that are no longer running).
    pub(crate) fn retain_subscribers(&mut self, mut keep: impl FnMut(NodeId, Option<u64>) -> bool) {
        self.subscribers.retain(|s| keep(s.node, s.tree));
    }

    /// Remove **all** subscriptions for the given node.
    ///
    /// Call this when a node is removed from the widget tree to prevent stale
    /// subscriptions.
    pub fn unsubscribe(&mut self, node: NodeId) {
        self.subscribers.retain(|s| s.node != node);
    }

    /// Emit a value to all subscribers in subscription order.
    ///
    /// Immediate handlers ([`subscribe`](Self::subscribe)) run now; widget
    /// handlers ([`subscribe_widget`](Self::subscribe_widget)) are enqueued as
    /// deferred widget commands for the post-dispatch flush (so emitting to
    /// widget subscribers must happen on the UI thread).
    ///
    /// Returns the number of subscribers that were actually notified (including
    /// the one that returned [`SignalResponse::Stop`], if any).
    pub fn emit(&self, value: &T) -> usize {
        let mut count = 0;
        for sub in &self.subscribers {
            count += 1;
            match &sub.handler {
                Handler::Immediate(handler) => {
                    if handler(value) == SignalResponse::Stop {
                        break;
                    }
                }
                Handler::Widget(handler) => {
                    let handler = Arc::clone(handler);
                    let value = value.clone();
                    crate::runtime::commands::enqueue_widget_command(
                        crate::runtime::commands::WidgetCommand::UpdateWidget {
                            target: crate::runtime::commands::CommandTarget::Node {
                                node: sub.node,
                                tree: sub.tree,
                            },
                            apply: Box::new(move |widget, ctx| handler(widget, ctx, &value)),
                        },
                    );
                }
            }
        }
        count
    }

    /// Check whether a node has any active subscription on this signal.
    pub fn is_subscribed(&self, node: NodeId) -> bool {
        self.subscribers.iter().any(|s| s.node == node)
    }

    /// Number of active subscriptions.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }
}

impl<T: Clone + Send + 'static> Default for Signal<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Helper: create a SlotMap and insert `n` nodes, returning (map, vec-of-ids).
    fn make_nodes(n: usize) -> (SlotMap<NodeId, &'static str>, Vec<NodeId>) {
        let mut sm = SlotMap::new();
        let ids: Vec<NodeId> = (0..n)
            .map(|i| {
                sm.insert(if i == 0 {
                    "a"
                } else if i == 1 {
                    "b"
                } else {
                    "c"
                })
            })
            .collect();
        (sm, ids)
    }

    #[test]
    fn basic_subscribe_and_emit() {
        let (_sm, ids) = make_nodes(1);
        let mut sig = Signal::<u32>::new();
        sig.subscribe(ids[0], |val| {
            assert_eq!(*val, 42);
            SignalResponse::Continue
        });
        assert_eq!(sig.emit(&42), 1);
    }

    #[test]
    fn multiple_subscribers_all_receive_value() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let (_sm, ids) = make_nodes(3);
        let mut sig = Signal::<u32>::new();

        COUNTER.store(0, Ordering::SeqCst);

        for &id in &ids {
            sig.subscribe(id, |_| {
                COUNTER.fetch_add(1, Ordering::SeqCst);
                SignalResponse::Continue
            });
        }

        let notified = sig.emit(&99);
        assert_eq!(notified, 3);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn subscribers_notified_in_order() {
        use std::sync::Mutex;
        static ORDER: Mutex<Vec<u32>> = Mutex::new(Vec::new());

        let (_sm, ids) = make_nodes(3);
        let mut sig = Signal::<u32>::new();

        ORDER.lock().unwrap().clear();

        // Use the emitted value to identify subscription order.
        // We subscribe node 0 with handler that pushes 0, node 1 → 1, node 2 → 2.
        // Since fn pointers can't capture, we encode the order in the *signal value*
        // differently. Instead, use three distinct handlers:
        sig.subscribe(ids[0], |_| {
            ORDER.lock().unwrap().push(0);
            SignalResponse::Continue
        });
        sig.subscribe(ids[1], |_| {
            ORDER.lock().unwrap().push(1);
            SignalResponse::Continue
        });
        sig.subscribe(ids[2], |_| {
            ORDER.lock().unwrap().push(2);
            SignalResponse::Continue
        });

        sig.emit(&0);
        assert_eq!(*ORDER.lock().unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn unsubscribe_removes_node() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let (_sm, ids) = make_nodes(2);
        let mut sig = Signal::<u32>::new();

        sig.subscribe(ids[0], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });
        sig.subscribe(ids[1], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });

        sig.unsubscribe(ids[0]);

        COUNTER.store(0, Ordering::SeqCst);
        let notified = sig.emit(&1);
        assert_eq!(notified, 1);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 1);
        assert!(!sig.is_subscribed(ids[0]));
        assert!(sig.is_subscribed(ids[1]));
    }

    #[test]
    fn signal_response_stop_halts_remaining() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let (_sm, ids) = make_nodes(3);
        let mut sig = Signal::<u32>::new();

        COUNTER.store(0, Ordering::SeqCst);

        sig.subscribe(ids[0], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });
        sig.subscribe(ids[1], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Stop // stop here
        });
        sig.subscribe(ids[2], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });

        let notified = sig.emit(&0);
        // First two notified, third skipped.
        assert_eq!(notified, 2);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn emit_with_no_subscribers_returns_zero() {
        let sig = Signal::<String>::new();
        assert_eq!(sig.emit(&"hello".to_string()), 0);
    }

    #[test]
    fn is_subscribed_before_and_after() {
        let (_sm, ids) = make_nodes(1);
        let mut sig = Signal::<u32>::new();

        assert!(!sig.is_subscribed(ids[0]));
        sig.subscribe(ids[0], |_| SignalResponse::Continue);
        assert!(sig.is_subscribed(ids[0]));
        sig.unsubscribe(ids[0]);
        assert!(!sig.is_subscribed(ids[0]));
    }

    #[test]
    fn subscriber_count_tracks_correctly() {
        let (_sm, ids) = make_nodes(2);
        let mut sig = Signal::<u32>::new();

        assert_eq!(sig.subscriber_count(), 0);
        sig.subscribe(ids[0], |_| SignalResponse::Continue);
        assert_eq!(sig.subscriber_count(), 1);
        sig.subscribe(ids[1], |_| SignalResponse::Continue);
        assert_eq!(sig.subscriber_count(), 2);
        sig.unsubscribe(ids[0]);
        assert_eq!(sig.subscriber_count(), 1);
        sig.unsubscribe(ids[1]);
        assert_eq!(sig.subscriber_count(), 0);
    }

    #[test]
    fn multiple_subscriptions_same_node_both_fire() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let (_sm, ids) = make_nodes(1);
        let mut sig = Signal::<u32>::new();

        COUNTER.store(0, Ordering::SeqCst);

        // Same node, two subscriptions.
        sig.subscribe(ids[0], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });
        sig.subscribe(ids[0], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });

        assert_eq!(sig.subscriber_count(), 2);
        let notified = sig.emit(&7);
        assert_eq!(notified, 2);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 2);

        // Unsubscribe removes both.
        sig.unsubscribe(ids[0]);
        assert_eq!(sig.subscriber_count(), 0);
    }

    #[test]
    fn default_trait_works() {
        let sig: Signal<f64> = Signal::default();
        assert_eq!(sig.subscriber_count(), 0);
        assert_eq!(sig.emit(&2.5), 0);
    }

    #[test]
    fn handler_receives_correct_value() {
        let (_sm, ids) = make_nodes(1);
        let mut sig = Signal::<String>::new();

        sig.subscribe(ids[0], |val| {
            assert_eq!(val, "expected");
            SignalResponse::Continue
        });

        sig.emit(&"expected".to_string());
    }

    #[test]
    fn stop_on_first_subscriber() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let (_sm, ids) = make_nodes(2);
        let mut sig = Signal::<u32>::new();

        COUNTER.store(0, Ordering::SeqCst);

        sig.subscribe(ids[0], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Stop
        });
        sig.subscribe(ids[1], |_| {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            SignalResponse::Continue
        });

        let notified = sig.emit(&0);
        assert_eq!(notified, 1);
        assert_eq!(COUNTER.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unsubscribe_nonexistent_node_is_noop() {
        let (_sm, ids) = make_nodes(2);
        let mut sig = Signal::<u32>::new();

        sig.subscribe(ids[0], |_| SignalResponse::Continue);
        // Unsubscribe a node that was never subscribed — should be a no-op.
        sig.unsubscribe(ids[1]);
        assert_eq!(sig.subscriber_count(), 1);
        assert!(sig.is_subscribed(ids[0]));
    }
}
