//! App-level signals (Python `App.theme_changed_signal`,
//! `App.app_suspend_signal`, `App.app_resume_signal`, `App.mode_change_signal`,
//! `App.screen_change_signal`, `app.py:805-832`).
//!
//! Each is a typed [`Signal`] owned by the runtime and published at the same
//! state transitions as Python:
//!
//! - `theme_changed`: the active theme changed (`App::set_theme_by_name` to a
//!   different theme, or `App::register_theme` replacing the active theme's
//!   definition). Python publishes from `_watch_theme`.
//! - `app_suspend` / `app_resume`: around `App::action_suspend_process`
//!   (Python `_suspend_signal` before `SIGTSTP`, `_resume_signal` once the
//!   process is back).
//! - `mode_change`: `App::switch_mode` changed the current mode.
//! - `screen_change`: a screen stack changed (`switch_mode`, `push_screen`,
//!   `pop_screen`, `dismiss_screen`). The payload names the screen that is now
//!   on top of the affected mode's stack, so a push to an inactive mode
//!   publishes that mode's new top screen, as Python publishes `next_screen`.
//!
//! Subscribers are nodes. From a widget handler (typically `on_mount`) use
//! [`WidgetCtx::subscribe_app_signal`]: the subscription itself is applied by
//! the deferred command flush, and each publish runs the handler against the
//! subscriber widget through the same deferred path (never under a live tree
//! borrow). Subscriptions are dropped when their node unmounts, and pruned at
//! publish time when their tree is gone (a popped screen), like Python's
//! `Signal.publish` skipping nodes that are no longer running.

use super::App;
use super::commands::{WidgetCommand, enqueue_widget_command};
use crate::event::WidgetCtx;
use crate::node_id::NodeId;
use crate::signal::Signal;
use crate::theme::NamedTheme;
use crate::widgets::Widget;

/// Name of the default mode (Python `App.DEFAULT_MODE`): the mode whose stack
/// sits on the app's own compose tree, current until a named mode is entered.
pub const DEFAULT_MODE: &str = "_default";

/// Payload of [`App::screen_change_signal`]: identifies the screen that is now
/// on top of a mode's stack (Python passes the `Screen` object).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenInfo {
    /// `Screen::name()` of the screen, or `None` for the app's own compose
    /// tree (the default mode's base screen, Python's default `Screen`).
    pub name: Option<String>,
    /// `WidgetTree::tree_id()` of the screen's tree, addressable with
    /// [`ScreenRef::Tree`](crate::runtime::ScreenRef::Tree). `None` only when
    /// the app has no tree yet.
    pub tree_id: Option<u64>,
    /// The mode whose stack holds the screen ([`DEFAULT_MODE`] for the
    /// default mode). Differs from [`App::current_mode`] when a screen was
    /// pushed to an inactive mode.
    pub mode: String,
}

/// The App-owned signal set.
#[derive(Default)]
pub(crate) struct AppSignals {
    pub(crate) theme_changed: Signal<NamedTheme>,
    pub(crate) app_suspend: Signal<()>,
    pub(crate) app_resume: Signal<()>,
    pub(crate) mode_change: Signal<String>,
    pub(crate) screen_change: Signal<ScreenInfo>,
}

impl AppSignals {
    /// Drop every subscription of `node` in the tree `tree` (unmount cleanup).
    pub(crate) fn unsubscribe_node(&mut self, node: NodeId, tree: Option<u64>) {
        self.theme_changed.unsubscribe_in_tree(node, tree);
        self.app_suspend.unsubscribe_in_tree(node, tree);
        self.app_resume.unsubscribe_in_tree(node, tree);
        self.mode_change.unsubscribe_in_tree(node, tree);
        self.screen_change.unsubscribe_in_tree(node, tree);
    }
}

impl App {
    /// Signal published when the app's theme changes (Python
    /// `App.theme_changed_signal`). The payload is the now-active theme.
    pub fn theme_changed_signal(&mut self) -> &mut Signal<NamedTheme> {
        &mut self.signals.theme_changed
    }

    /// Signal published just before the app suspends the process (Python
    /// `App.app_suspend_signal`), while the terminal is still in application
    /// mode.
    pub fn app_suspend_signal(&mut self) -> &mut Signal<()> {
        &mut self.signals.app_suspend
    }

    /// Signal published once the app is back from a process suspend (Python
    /// `App.app_resume_signal`), after the terminal was restored.
    pub fn app_resume_signal(&mut self) -> &mut Signal<()> {
        &mut self.signals.app_resume
    }

    /// Signal published when the current mode changes (Python
    /// `App.mode_change_signal`). The payload is the new mode name.
    pub fn mode_change_signal(&mut self) -> &mut Signal<String> {
        &mut self.signals.mode_change
    }

    /// Signal published when a screen stack changes (Python
    /// `App.screen_change_signal`). See [`ScreenInfo`].
    pub fn screen_change_signal(&mut self) -> &mut Signal<ScreenInfo> {
        &mut self.signals.screen_change
    }

    /// Publish `value` on the signal picked by `pick`, after pruning widget
    /// subscriptions whose tree or node is gone.
    pub(crate) fn publish_signal<T: Clone + Send + 'static>(
        &mut self,
        pick: fn(&mut AppSignals) -> &mut Signal<T>,
        value: T,
    ) -> usize {
        // Take the signal out so the liveness check can borrow the trees.
        let mut signal = std::mem::take(pick(&mut self.signals));
        signal.retain_subscribers(|node, tree| match tree {
            Some(tree_id) => self
                .tree_by_id(tree_id)
                .is_some_and(|tree| tree.contains(node)),
            None => true,
        });
        let notified = signal.emit(&value);
        *pick(&mut self.signals) = signal;
        notified
    }

    /// Publish the now-active theme on [`Self::theme_changed_signal`].
    pub(crate) fn publish_theme_changed(&mut self) {
        let Some(theme) = crate::theme::get_theme(&self.theme_name) else {
            return;
        };
        self.publish_signal(|s| &mut s.theme_changed, theme);
    }
}

impl<'a> WidgetCtx<'a> {
    /// Subscribe this widget to an App-level signal (Python
    /// `self.app.theme_changed_signal.subscribe(self, callback)`).
    ///
    /// `signal` picks the signal, e.g. `App::theme_changed_signal`. On each
    /// publish `f` runs against this widget (downcast to `W`) with a fresh
    /// `WidgetCtx`, applied by the post-dispatch flush. The subscription is
    /// itself deferred (applied by the flush of the current dispatch) and is
    /// dropped when this widget unmounts.
    ///
    /// ```ignore
    /// fn on_mount(&mut self, ctx: &mut WidgetCtx) {
    ///     ctx.subscribe_app_signal(App::theme_changed_signal, |me: &mut Self, ctx, theme| {
    ///         me.theme = theme.name.clone();
    ///         ctx.request_repaint();
    ///     });
    /// }
    /// ```
    pub fn subscribe_app_signal<W, T, F>(&mut self, signal: fn(&mut App) -> &mut Signal<T>, f: F)
    where
        W: Widget,
        T: Clone + Send + 'static,
        F: Fn(&mut W, &mut WidgetCtx, &T) + Send + Sync + 'static,
    {
        let node = self.node_id();
        let tree = crate::runtime::dispatch_ctx::dispatch_tree_id();
        enqueue_widget_command(WidgetCommand::WithApp(Box::new(move |app: &mut App| {
            signal(app).subscribe_widget::<W, F>(node, tree, f);
        })));
    }

    /// Remove this widget's subscriptions to an App-level signal (Python
    /// `signal.unsubscribe(self)`). Deferred like
    /// [`subscribe_app_signal`](Self::subscribe_app_signal).
    pub fn unsubscribe_app_signal<T>(&mut self, signal: fn(&mut App) -> &mut Signal<T>)
    where
        T: Clone + Send + 'static,
    {
        let node = self.node_id();
        let tree = crate::runtime::dispatch_ctx::dispatch_tree_id();
        enqueue_widget_command(WidgetCommand::WithApp(Box::new(move |app: &mut App| {
            signal(app).unsubscribe_in_tree(node, tree);
        })));
    }
}
