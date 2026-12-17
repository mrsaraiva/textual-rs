//! Per-mode screen stacks (Python `App._screen_stacks`, `push_screen(mode=)`,
//! `get_screen_stack`, and dismissing a screen that is not the active top).
//!
//! Every mode owns a screen stack. The current mode's stack is
//! `App::screen_stack` (so the render/dispatch paths only ever look at one
//! stack); the stacks of the other modes are parked in `App::mode_stacks`,
//! keyed by mode name, with [`DEFAULT_MODE`] holding the default mode's stack
//! (screens pushed over the app's own compose tree) while a named mode is
//! current. `switch_mode` swaps stacks instead of rebuilding screens, so a
//! mode keeps its screens (and their state) across switches, as in Python.
//!
//! Python 8.0.0 (PR #6362) added `push_screen(screen, mode=...)`, which pushes
//! onto a non-current mode's stack without showing the screen, and made
//! dismissing a non-active screen work instead of a logged no-op. Here
//! [`App::push_screen_to_mode`] is the mode-targeted push and
//! [`App::dismiss_screen_on`] (plus a screen handler's `ctx.dismiss(..)`, which
//! the runtime now drains from every stack, not just the active top) dismiss
//! any stacked screen: the dismissed screen is removed from the stack that
//! holds it and its result callback receives the result. Python's `dismiss`
//! always pops the *current* stack's top after running the callback; that
//! would remove an unrelated screen when the dismissed one is elsewhere, so
//! the port removes the dismissed screen itself.

use super::signals::{DEFAULT_MODE, ScreenInfo};
use super::{App, ScreenRef};
use crate::screen::{Screen, ScreenResult, ScreenResultCallback, ScreenStack};

impl App {
    /// The current mode's name ([`DEFAULT_MODE`] in the default mode).
    pub(super) fn current_mode_name(&self) -> &str {
        self.current_mode.as_deref().unwrap_or(DEFAULT_MODE)
    }

    /// Make the default mode current again, restoring its parked stack. Used
    /// when a named mode's stack runs out of screens (its base screen was
    /// popped) or the current mode is removed.
    pub(super) fn return_to_default_mode(&mut self) {
        let mut stack = self.mode_stacks.remove(DEFAULT_MODE).unwrap_or_default();
        stack.resume_top();
        self.screen_stack = stack;
        self.current_mode = None;
    }

    /// The top screen of `stack` (the app's compose tree for an empty default
    /// stack), as a [`ScreenInfo`] for `mode`.
    fn stack_top_info(&self, stack: &ScreenStack, mode: &str) -> ScreenInfo {
        match stack.top_tree_id() {
            Some(tree_id) => ScreenInfo {
                name: stack.top_screen_name(),
                tree_id: Some(tree_id),
                mode: mode.to_string(),
            },
            None => ScreenInfo {
                name: None,
                tree_id: self.widget_tree.as_ref().map(|t| t.tree_id()),
                mode: mode.to_string(),
            },
        }
    }

    /// The active screen (Python `App.screen`) as a [`ScreenInfo`].
    pub fn active_screen_info(&self) -> ScreenInfo {
        self.stack_top_info(&self.screen_stack, self.current_mode_name())
    }

    /// Publish the active screen on `screen_change_signal`.
    pub(super) fn publish_active_screen_change(&mut self) {
        let info = self.active_screen_info();
        self.publish_signal(|s| &mut s.screen_change, info);
    }

    /// Push a screen onto the stack of `mode` (Python
    /// `push_screen(screen, mode=mode)`).
    ///
    /// When `mode` is the current mode ([`DEFAULT_MODE`] for the default
    /// mode) this is [`push_screen`](Self::push_screen). Otherwise the screen
    /// is mounted on top of that mode's parked stack and is not shown until
    /// the app switches to the mode. Publishes `screen_change_signal` with
    /// the pushed screen, as Python does for both cases.
    ///
    /// Returns `false` (and drops the screen) when `mode` has no stack: it is
    /// not registered, or it was never switched to (Python raises
    /// `UnknownModeError` for both).
    pub fn push_screen_to_mode(&mut self, mode: &str, screen: Box<dyn Screen>) -> bool {
        self.push_screen_to_mode_inner(mode, screen, None)
    }

    /// [`push_screen_to_mode`](Self::push_screen_to_mode) with a result
    /// callback, invoked when the screen is dismissed (Python
    /// `push_screen(screen, callback, mode=mode)`).
    pub fn push_screen_to_mode_with_callback(
        &mut self,
        mode: &str,
        screen: Box<dyn Screen>,
        callback: ScreenResultCallback,
    ) -> bool {
        self.push_screen_to_mode_inner(mode, screen, Some(callback))
    }

    fn push_screen_to_mode_inner(
        &mut self,
        mode: &str,
        screen: Box<dyn Screen>,
        callback: Option<ScreenResultCallback>,
    ) -> bool {
        if mode == self.current_mode_name() {
            self.push_screen_active(screen, callback);
            self.publish_active_screen_change();
            return true;
        }
        let Some(stack) = self.mode_stacks.get_mut(mode) else {
            return false;
        };
        stack.push_inactive(screen, callback);
        let info = self
            .mode_stacks
            .get(mode)
            .map(|stack| self.stack_top_info(stack, mode));
        if let Some(info) = info {
            self.publish_signal(|s| &mut s.screen_change, info);
        }
        true
    }

    /// The screens of `mode`'s stack, bottom first (Python
    /// `App.get_screen_stack(mode)`); `None` means the current mode.
    ///
    /// The default mode's list starts with the app's own compose tree (its
    /// base screen, `name: None`). Returns `None` when the mode has no stack
    /// (Python raises `KeyError`).
    pub fn get_screen_stack(&self, mode: Option<&str>) -> Option<Vec<ScreenInfo>> {
        let mode = mode.unwrap_or(self.current_mode_name());
        let stack = if mode == self.current_mode_name() {
            &self.screen_stack
        } else {
            self.mode_stacks.get(mode)?
        };
        let mut screens = Vec::with_capacity(stack.len() + 1);
        if mode == DEFAULT_MODE {
            screens.push(ScreenInfo {
                name: None,
                tree_id: self.widget_tree.as_ref().map(|t| t.tree_id()),
                mode: mode.to_string(),
            });
        }
        screens.extend(
            stack
                .screen_names_and_trees()
                .into_iter()
                .map(|(name, tree_id)| ScreenInfo {
                    name: Some(name),
                    tree_id: Some(tree_id),
                    mode: mode.to_string(),
                }),
        );
        Some(screens)
    }

    /// Dismiss the addressed screen with `result`, wherever it is stacked
    /// (Python `screen.dismiss(result)`, which since 8.0.0 also works for a
    /// screen that is not active).
    ///
    /// - The active top: same as [`dismiss_screen`](Self::dismiss_screen).
    /// - Below the active top, or in an inactive mode's stack: the screen is
    ///   removed from its stack and its result callback receives `result`; the
    ///   screens around it are untouched. Removing the top of an inactive
    ///   mode publishes `screen_change_signal` for that mode's new top; when
    ///   it was the mode's last screen the mode's stack is dropped, and the
    ///   next `switch_mode` to it starts over from its factory.
    ///
    /// Returns `false` if the reference resolves to no stacked screen (the
    /// app's compose tree cannot be dismissed) or names a mode's base screen
    /// that still has screens above it.
    pub fn dismiss_screen_on(&mut self, screen: ScreenRef<'_>, result: ScreenResult) -> bool {
        let Some(tree_id) = self.resolve_screen_ref(screen) else {
            return false;
        };
        self.dismiss_screen_in_tree(tree_id, result)
    }

    /// Dismiss the stacked screen whose tree is `tree_id` (see
    /// [`Self::dismiss_screen_on`]).
    pub(super) fn dismiss_screen_in_tree(&mut self, tree_id: u64, result: ScreenResult) -> bool {
        if let Some(index) = self.screen_stack.position_by_tree_id(tree_id) {
            if index + 1 == self.screen_stack.len() {
                return self.dismiss_screen(result);
            }
            if self.screen_stack.is_mode_base(index) {
                return false;
            }
            // Below the active top: remove it in place, the top is unchanged.
            self.screen_stack.remove_at(index, result);
            self.pending_force_relayout = true;
            return true;
        }

        let Some(mode) = self.mode_stacks.iter().find_map(|(mode, stack)| {
            stack
                .position_by_tree_id(tree_id)
                .map(|_| mode.clone())
        }) else {
            return false;
        };
        let Some(stack) = self.mode_stacks.get_mut(&mode) else {
            return false;
        };
        let Some(index) = stack.position_by_tree_id(tree_id) else {
            return false;
        };
        let was_top = index + 1 == stack.len();
        if stack.is_mode_base(index) && !was_top {
            return false;
        }
        stack.remove_at(index, result);
        if stack.is_empty() && mode != DEFAULT_MODE {
            // The mode lost its base screen: drop its stack so the next
            // `switch_mode` re-creates it from the factory.
            self.mode_stacks.remove(&mode);
        } else if was_top {
            let info = self
                .mode_stacks
                .get(&mode)
                .map(|stack| self.stack_top_info(stack, &mode));
            if let Some(info) = info {
                self.publish_signal(|s| &mut s.screen_change, info);
            }
        }
        true
    }

    /// Take the first dismissal a screen handler staged with
    /// `ctx.dismiss(..)`, from any stack: the active stack first (top down),
    /// then the inactive modes' stacks.
    pub(super) fn take_staged_dismissal(&self) -> Option<(u64, ScreenResult)> {
        self.screen_stack.take_staged_dismissal().or_else(|| {
            self.mode_stacks
                .values()
                .find_map(ScreenStack::take_staged_dismissal)
        })
    }
}
