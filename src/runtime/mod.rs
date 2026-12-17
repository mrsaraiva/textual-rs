pub(crate) mod commands;
pub use commands::TimerTick;
#[doc(hidden)]
pub use commands::{
    drain_absorb_outcomes_for_test, drain_class_commands_for_test, drain_mount_posts_for_test,
};
mod cross_screen;
pub use cross_screen::ScreenRef;
mod devtools;
pub mod dispatch_ctx;
mod event_loop;
#[cfg(test)]
mod frozen_bg_regression;
#[cfg(test)]
mod loading_cover_regression;
#[cfg(test)]
mod toast_rack_regression;
#[cfg(test)]
mod tooltip_regression;
#[cfg(test)]
mod hidden_focus_reset_regression;
mod overlay_focus_regression;
mod pointer_focus_regression;
#[cfg(test)]
mod screen_padding_click_regression;
#[cfg(test)]
mod signals_regression;
#[cfg(test)]
mod modes_regression;
mod widget_ctx;
mod helpers;
mod layers;
pub mod pilot;
mod render;
mod routing;
mod modes;
mod signals;
pub use signals::{DEFAULT_MODE, ScreenInfo};
mod tasks;
mod timers;
mod types;

// Public re-exports for integration testing via `textual::runtime::*`.
pub use event_loop::resolve_transition_for_property;
#[doc(hidden)]
pub use event_loop::take_unhandled_binding_reports;
pub use pilot::{Pilot, parse_key};
pub use helpers::{call_on_mouse_move_tree, tree_content_local_coords, widget_at_tree_layout};
pub use render::{
    apply_text_overflow_to_line, constrain_overlay_position, render_tree_to_frame,
    render_tree_to_frame_with_debug, render_tree_to_frame_with_stylesheet, resolve_axis_constrain,
    run_layout_pass, text_overflow_mode,
};
pub use routing::{
    BindingClash, BindingSource, dispatch_event_to_target_tree, dispatch_event_tree,
    dispatch_message_queue_tree, focused_node_id_tree,
};
pub use types::DispatchOutcome;
pub use widget_ctx::WidgetQuery;

use crate::animation::{Animator, animation_level_from_env};
use crate::compose::{ChildDecl, WidgetBuilder};
use crate::css::{StyleSheet, default_widget_stylesheet};
use crate::debug::{DebugLayout, debug_input, debug_render};
use crate::driver::{DriverOptions, KeyboardProtocol, PointerShape, TerminalDriver};
use crate::event::{ActionMap, BindingHint, Event, EventCtx, KeyBind};
use crate::message::MessageEvent;
use crate::node_id::NodeId;
use crate::node_id::node_id_from_ffi;
use crate::node_id::node_id_to_ffi;
use crate::render::FrameBuffer;
use crate::screen::ScreenStack;
use crate::style::{Theme, Visibility};
use crate::widget_tree::{QueryError, WidgetTree};
use crate::widgets::{
    BindingDecl, HelpPanel, SYSTEM_TOAST_RACK_ID, SYSTEM_TOOLTIP_STYLE_ID, ToastSeverity, Tooltip,
    Widget, WidgetSelectionAnchor, WidgetStyles,
};
use crate::{Error, Result};
use crossterm::event::{KeyCode, KeyModifiers};
use rich_rs::{Console, ConsoleOptions, MetaValue};
use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tasks::AsyncTaskRuntime;
pub use tasks::CallFromThreadError;
pub use tasks::PushScreenWaitError;
pub(crate) use tasks::{post_from_thread, ui_thread_running};
use timers::{TimerCallback, TimerRuntime};
use types::{
    AppNotification, BindingHintEntry, DEFAULT_NOTIFICATION_TIMEOUT, HitTestMap, PendingInvalidation,
    StylesheetReload, StylesheetWatcher,
};

use helpers::{ClickTracker, apply_size, collect_focus_chain_tree, default_action_map};

/// Opaque handle to an app-level timer scheduled via [`App::set_interval`] /
/// [`App::set_timer`]. Pass it to [`App::stop_timer`], [`App::pause_timer`],
/// [`App::resume_timer`], or [`App::reset_timer`] to control the timer —
/// mirroring the methods on Python's returned `Timer` object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerHandle(u64);

impl TimerHandle {
    /// Pause this timer (Python `Timer.pause`). **Deferred**: enqueues a command
    /// applied by the next post-dispatch flush, so it is callable from a widget
    /// handler / timer callback (which hold no `&mut App`). For app-level,
    /// immediate control use [`App::pause_timer`].
    pub fn pause(self) {
        commands::enqueue_widget_command(commands::WidgetCommand::PauseTimer(self.0));
    }

    /// Resume this timer (Python `Timer.resume`). Deferred; see [`TimerHandle::pause`].
    pub fn resume(self) {
        commands::enqueue_widget_command(commands::WidgetCommand::ResumeTimer(self.0));
    }

    /// Stop + forget this timer (Python `Timer.stop`). Deferred; see [`TimerHandle::pause`].
    pub fn stop(self) {
        commands::enqueue_widget_command(commands::WidgetCommand::StopTimer(self.0));
    }
}

impl TimerHandle {
    /// Crate-internal constructor for widget-owned timers (id pre-allocated by
    /// `commands::alloc_widget_timer_id`).
    pub(crate) fn from_id(id: u64) -> Self {
        Self(id)
    }
}

type SuspendProcessFn = fn() -> io::Result<()>;
type DataBindApplyFn =
    dyn Fn(&mut dyn Widget, &(dyn Any + Send + Sync)) -> bool + Send + Sync + 'static;
const COMMAND_PALETTE_TOOLTIP_COOLDOWN: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct DataBinding {
    key: String,
    selector: String,
    apply: Arc<DataBindApplyFn>,
}

/// Callback invoked when a watched reactive field changes. Receives the app
/// (so the callback can query/mutate widgets) and the new value, type-erased.
type DynamicWatcherFn = dyn Fn(&mut App, &(dyn Any + Send)) + Send + Sync + 'static;

/// A dynamic reactive watcher registered via [`App::watch_reactive`].
#[derive(Clone)]
struct DynamicWatcher {
    target: NodeId,
    field: String,
    callback: Arc<DynamicWatcherFn>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SelectionClickState {
    pub target: NodeId,
    pub button: u8,
    pub screen_x: u16,
    pub screen_y: u16,
    pub at: Instant,
    pub count: u8,
}

#[cfg(unix)]
fn suspend_process_default() -> io::Result<()> {
    let pid = std::process::id().to_string();
    let status = Command::new("kill").arg("-TSTP").arg(&pid).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`kill -TSTP {pid}` exited with status {status}"
        )))
    }
}

#[cfg(not(unix))]
fn suspend_process_default() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "app.suspend_process is not supported on this platform",
    ))
}

/// Truthy env-flag check: `1`/`true`/`yes`/`on` (case-insensitive) enable it.
fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            matches!(value.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

/// Seed `App::ansi_color` from `TEXTUAL_APP_ANSI`: `1` forces native ANSI on,
/// `0` forces it off, anything else (including unset) follows the theme.
fn ansi_color_from_env(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

/// Python `App.no_color = environ.pop("NO_COLOR", None) is not None`: any
/// `NO_COLOR` value (even empty) enables it. `TEXTUAL_APP_NOCOLOR=1` is kept
/// as the older Rust-only switch.
fn no_color_from_env(no_color_set: bool, textual_app_nocolor: Option<&str>) -> bool {
    no_color_set || textual_app_nocolor == Some("1")
}

/// Snapshot-style query result over arena node ids.
#[derive(Debug, Clone)]
pub struct DomQuery {
    nodes: Vec<NodeId>,
}

impl DomQuery {
    fn from_nodes(nodes: Vec<NodeId>) -> Self {
        Self { nodes }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn ids(&self) -> &[NodeId] {
        &self.nodes
    }

    pub fn into_ids(self) -> Vec<NodeId> {
        self.nodes
    }

    pub fn first(&self) -> std::result::Result<NodeId, QueryError> {
        self.nodes.first().copied().ok_or(QueryError::NoMatch)
    }

    pub fn last(&self) -> std::result::Result<NodeId, QueryError> {
        self.nodes.last().copied().ok_or(QueryError::NoMatch)
    }

    pub fn only_one(&self) -> std::result::Result<NodeId, QueryError> {
        match self.nodes.len() {
            0 => Err(QueryError::NoMatch),
            1 => Ok(self.nodes[0]),
            n => Err(QueryError::TooManyMatches(n)),
        }
    }

    pub fn results(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.nodes.iter().copied()
    }

    pub fn results_where(self, app: &App, mut predicate: impl FnMut(&dyn Widget) -> bool) -> Self {
        let Some(tree) = app.widget_tree.as_ref() else {
            return Self::from_nodes(Vec::new());
        };
        let filtered = self
            .nodes
            .into_iter()
            .filter(|id| {
                tree.get(*id)
                    .is_some_and(|node| predicate(node.widget.as_ref()))
            })
            .collect();
        Self::from_nodes(filtered)
    }

    pub fn filter(self, app: &App, selector: &str) -> std::result::Result<Self, QueryError> {
        let matched = app.query(selector)?;
        let matched_set: HashSet<NodeId> = matched.nodes.into_iter().collect();
        let filtered = self
            .nodes
            .into_iter()
            .filter(|id| matched_set.contains(id))
            .collect();
        Ok(Self::from_nodes(filtered))
    }

    pub fn exclude(self, app: &App, selector: &str) -> std::result::Result<Self, QueryError> {
        let matched = app.query(selector)?;
        let matched_set: HashSet<NodeId> = matched.nodes.into_iter().collect();
        let filtered = self
            .nodes
            .into_iter()
            .filter(|id| !matched_set.contains(id))
            .collect();
        Ok(Self::from_nodes(filtered))
    }
}

impl IntoIterator for DomQuery {
    type Item = NodeId;
    type IntoIter = std::vec::IntoIter<NodeId>;

    fn into_iter(self) -> Self::IntoIter {
        self.nodes.into_iter()
    }
}

/// Mutable query handle with chainable bulk mutation helpers.
pub struct DomQueryMut<'a> {
    app: &'a mut App,
    nodes: Vec<NodeId>,
}

impl<'a> DomQueryMut<'a> {
    fn new(app: &'a mut App, nodes: Vec<NodeId>) -> Self {
        Self { app, nodes }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn ids(&self) -> &[NodeId] {
        &self.nodes
    }

    pub fn set_class(self, add: bool, class_names: &[&str]) -> Self {
        let mut changed_nodes: Vec<NodeId> = Vec::new();
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                let mut changed = false;
                for class in class_names {
                    if add {
                        if !tree.has_class(id, class) && tree.contains(id) {
                            tree.add_class(id, class);
                            changed = true;
                        }
                    } else if tree.has_class(id, class) {
                        tree.remove_class(id, class);
                        changed = true;
                    }
                }
                if changed {
                    changed_nodes.push(id);
                }
            }
        }
        self.absorb_class_change(changed_nodes)
    }

    pub fn add_class(self, class: &str) -> Self {
        self.add_classes(&[class])
    }

    pub fn add_classes(self, class_names: &[&str]) -> Self {
        self.set_class(true, class_names)
    }

    pub fn remove_class(self, class: &str) -> Self {
        self.remove_classes(&[class])
    }

    pub fn remove_classes(self, class_names: &[&str]) -> Self {
        self.set_class(false, class_names)
    }

    pub fn toggle_class(self, class: &str) -> Self {
        self.toggle_classes(&[class])
    }

    pub fn toggle_classes(self, class_names: &[&str]) -> Self {
        let mut changed_nodes: Vec<NodeId> = Vec::new();
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                let mut changed = false;
                for class in class_names {
                    if tree.contains(id) {
                        tree.toggle_class(id, class);
                        changed = true;
                    }
                }
                if changed {
                    changed_nodes.push(id);
                }
            }
        }
        self.absorb_class_change(changed_nodes)
    }

    pub fn set_classes(self, classes: &[&str]) -> Self {
        let mut changed_nodes: Vec<NodeId> = Vec::new();
        if let Some(tree) = self.app.widget_tree.as_mut() {
            let target: std::collections::HashSet<&str> = classes.iter().copied().collect();
            for &id in &self.nodes {
                let same = tree.get(id).is_some_and(|node| {
                    node.classes.len() == target.len()
                        && node.classes.iter().all(|c| target.contains(c.as_str()))
                });
                if !same && tree.contains(id) {
                    tree.set_classes(id, classes);
                    changed_nodes.push(id);
                }
            }
        }
        self.absorb_class_change(changed_nodes)
    }

    /// Add and remove classes in one atomic batch on every matched node
    /// (Python `DOMNode.update_classes` / `DOMQuery` per node). Each
    /// `(name, add)` pair adds `name` when `add` is true and removes it
    /// otherwise; a name listed twice takes its last entry (mapping
    /// semantics).
    ///
    /// The whole batch raises ONE restyle/relayout request, and none when no
    /// matched node's class set changed (Python only calls
    /// `update_node_styles` when the class set differs).
    ///
    /// ```ignore
    /// app.query_mut("#panel")?.update_classes([("-active", true), ("-idle", false)]);
    /// ```
    pub fn update_classes<I, S>(self, classes: I) -> Self
    where
        I: IntoIterator<Item = (S, bool)>,
        S: AsRef<str>,
    {
        let classes: Vec<(S, bool)> = classes.into_iter().collect();
        let mut changed_nodes: Vec<NodeId> = Vec::new();
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                let batch = classes.iter().map(|(name, add)| (name.as_ref(), *add));
                if tree.update_classes(id, batch) {
                    changed_nodes.push(id);
                }
            }
        }
        self.absorb_class_change(changed_nodes)
    }

    /// Shared invalidation for the class-mutation helpers above.
    ///
    /// Python parity: `DOMNode.add_class`/`remove_class`/`toggle_class` funnel
    /// into `_update_styles()`, which re-applies the stylesheet and refreshes
    /// with `layout=True` when the resolved rules changed (`dom.py`). A class
    /// flip can change `display`/`visibility` and any other layout-affecting
    /// CSS on the matched nodes or their descendants (via descendant
    /// selectors), so raise the same signal an explicit `request_layout()`
    /// does. This matches every dispatch-path class-op site (`absorb_outcome`,
    /// `apply_widget_command`, the reactive drain), which already relayout on
    /// class change; before this helper the app-level query path requested no
    /// invalidation at all, leaving a `display` flip invisible until an
    /// unrelated relayout. A no-op class op (class set unchanged) requests
    /// nothing.
    fn absorb_class_change(self, changed_nodes: Vec<NodeId>) -> Self {
        if !changed_nodes.is_empty() {
            self.app.pending_force_relayout = true;
            self.app.request_query_refresh(&changed_nodes);
        }
        self
    }

    pub fn update(self, mut f: impl FnMut(&mut dyn Widget)) -> Self {
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                if let Some(node) = tree.get_mut(id) {
                    f(node.widget.as_mut());
                }
            }
        }
        self
    }

    pub fn set_styles(self, f: impl FnMut(&mut WidgetStyles)) -> Self {
        let mut f = f;
        let mut layout_changed = false;
        let mut changed_nodes: Vec<NodeId> = Vec::new();
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                let before = tree.styles(id).cloned();
                tree.update_styles(id, |s| f(s));
                let after = tree.styles(id).cloned();
                if before == after {
                    continue;
                }
                changed_nodes.push(id);
                match (&before, &after) {
                    (Some(before), Some(after)) => {
                        if before.layout != after.layout
                            || !crate::css::layout_fields_equal(&before.style, &after.style)
                        {
                            layout_changed = true;
                        }
                    }
                    _ => layout_changed = true,
                }
            }
        }
        // Python parity: every style-property setter refreshes the widget, and
        // layout-affecting properties (width, margin, `offset`, …) refresh with
        // `layout=True` (`css/_style_properties.py`). Without the relayout, a
        // runtime `offset` mutation (guide/input `mouse01`'s Ball) repaints
        // with the STALE layout rect and the widget never moves.
        if layout_changed {
            self.app.pending_force_relayout = true;
        }
        if !changed_nodes.is_empty() {
            self.app.request_query_refresh(&changed_nodes);
        }
        self
    }

    pub fn set_focus(self, focused: bool) -> Self {
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                tree.set_focus_state(id, focused);
            }
        }
        self
    }

    pub fn focus(self) -> Self {
        for &id in &self.nodes {
            let eligible = self
                .app
                .with_widget_mut(id, |widget| widget.focusable())
                .unwrap_or(false);
            if eligible {
                let _ = self.app.set_focus_node(id);
                break;
            }
        }
        self
    }

    pub fn blur(self) -> Self {
        let focused = self
            .app
            .widget_tree
            .as_ref()
            .and_then(routing::focused_node_id_tree);
        if let Some(focused_id) = focused
            && self.nodes.contains(&focused_id)
            && let Some(tree) = self.app.widget_tree.as_mut()
        {
            tree.set_focus_state(focused_id, false);
        }
        self
    }

    pub fn set_display(self, display: bool) -> Self {
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                tree.set_runtime_display(id, display);
            }
        }
        self
    }

    pub fn set_visible(self, visible: bool) -> Self {
        if let Some(tree) = self.app.widget_tree.as_mut() {
            let visibility = if visible {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
            for &id in &self.nodes {
                tree.set_visibility(id, visibility);
            }
        }
        self
    }

    pub fn set(
        self,
        display: Option<bool>,
        visible: Option<bool>,
        disabled: Option<bool>,
        loading: Option<bool>,
    ) -> Self {
        let query = if let Some(display) = display {
            self.set_display(display)
        } else {
            self
        };

        let query = if let Some(visible) = visible {
            query.set_visible(visible)
        } else {
            query
        };

        let query = if let Some(disabled) = disabled {
            if let Some(tree) = query.app.widget_tree.as_mut() {
                for &id in &query.nodes {
                    tree.set_disabled(id, disabled);
                }
            }
            query
        } else {
            query
        };

        if let Some(loading) = loading {
            if let Some(tree) = query.app.widget_tree.as_mut() {
                for &id in &query.nodes {
                    tree.set_loading(id, loading);
                }
            }
            // Python `Widget._cover`/`_uncover` (the `loading` reactive's
            // watcher) end with `self.refresh(layout=True)`: repaint the
            // covered/uncovered nodes so the LoadingIndicator appears or the
            // widget's own content returns without waiting for other activity.
            let nodes = query.nodes.clone();
            query.app.request_query_refresh(&nodes);
            query
        } else {
            query
        }
    }

    pub fn remove(self) -> Self {
        if let Some(tree) = self.app.widget_tree.as_mut() {
            for &id in &self.nodes {
                if tree.contains(id) {
                    tree.remove(id);
                }
            }
        }
        self
    }

    pub fn refresh(self) -> Self {
        self.app.request_query_refresh(&self.nodes);
        self
    }
}

pub struct App {
    driver: TerminalDriver,
    console: Console,
    options: ConsoleOptions,
    frame: FrameBuffer,
    /// Headless mode (set by `App::run_test`): suppress real terminal I/O and
    /// pin a virtual screen size so the event loop renders into the in-memory
    /// [`FrameBuffer`] without a TTY. See `src/runtime/pilot.rs`.
    headless: bool,
    /// Virtual terminal size used while `headless` is set.
    headless_size: (u16, u16),
    /// Sticky flag: set once any dispatched outcome under the headless pump
    /// requested the app to stop (`ctx.request_stop()`). The live loop breaks on
    /// stop, but the headless pump keeps running so the test body can inspect
    /// state; this records that a stop *was* requested so Pilot-driven tests can
    /// assert exit-on-interaction demos (e.g. "press a button to quit") actually
    /// fired, even though the rendered frame is otherwise unchanged. Read via
    /// [`App::headless_stop_requested`].
    headless_stop_requested: bool,
    /// A focus request (`AppFocus { widget_id }`) whose target exists but was
    /// not yet displayed when the message routed — deferred so it lands after
    /// the same-frame display/layout resolution. See [`App::retry_pending_focus`].
    /// Holds the LAST such request (last-writer wins) and is cleared on
    /// resolution (success or give-up) so it can never leak into a later frame.
    pending_focus: Option<String>,
    hit_test: HitTestMap,
    debug_layout: DebugLayout,
    action_map: ActionMap,
    quit_keys: Vec<KeyBind>,
    custom_binding_hints: Vec<BindingHintEntry>,
    command_palette_hint: Option<BindingHintEntry>,
    theme: Theme,
    dark_mode: bool,
    /// Name of the active named theme (default `textual-dark`).
    theme_name: String,
    /// Optional cycle list used by `action_cycle_theme` / `cycle_theme`.
    theme_cycle: Vec<String>,
    theme_cycle_index: usize,
    default_stylesheet: StyleSheet,
    stylesheet: StyleSheet,
    /// Source text of the app stylesheet (when set from CSS), kept so the app
    /// stylesheet can be re-parsed against the active design tokens on a theme
    /// switch. Color tokens (`$primary`/`$panel`/…) are resolved to concrete
    /// colours at parse time, so a theme change must re-parse to re-resolve.
    stylesheet_source: Option<String>,
    stylesheet_watch: Option<StylesheetWatcher>,
    running: bool,
    hovered: Option<NodeId>,
    tooltip_cooldown_until: Option<Instant>,
    click_tracker: ClickTracker,
    last_render_at: Instant,
    resized_since_last_render: bool,
    clear_on_next_render: bool,
    last_resize_at: Option<Instant>,
    resize_burst: u64,
    sync_output: bool,
    pointer_shape: PointerShape,
    app_active: bool,
    app_inline: bool,
    /// Explicit native-ANSI override (Python `App.ansi_color`).
    ///
    /// `None` follows the active theme's `ansi` flag; `Some(true)` keeps ANSI
    /// colors native (truecolor filter off, `:ansi` matches); `Some(false)`
    /// converts ANSI colors to truecolor even on an ANSI theme. Resolved by
    /// [`App::native_ansi_color`].
    ansi_color: Option<bool>,
    /// Cached `ansi` flag of the active named theme (Python
    /// `App.current_theme.ansi`), refreshed on every theme switch.
    theme_ansi: bool,
    /// Python `App.no_color`: `NO_COLOR` was set at startup (any value).
    /// Drives the `:nocolor` pseudo and the `NoColor`/`Monochrome` line
    /// filter. `TEXTUAL_APP_NOCOLOR=1` is an older Rust-only alias.
    app_nocolor: bool,
    /// Focused widget snapshot captured when app loses terminal focus.
    ///
    /// Mirrors Python Textual app-level blur/refocus behavior: on blur we clear
    /// widget focus and remember the node, then restore it (if still valid)
    /// when focus returns.
    last_focused_on_app_blur: Option<NodeId>,
    last_binding_hints: Vec<BindingHint>,
    last_binding_hint_sources: Vec<NodeId>,
    last_focused_help_source: Option<NodeId>,
    last_focused_help_markup: Option<String>,
    animator: Animator,
    animation_level: crate::event::AnimationLevel,
    notifications: Vec<AppNotification>,
    /// Monotonic id source for notifications (mirrors Python `Notification.identity`).
    notification_id_counter: u64,
    /// Set when `notifications` changes (a `notify`/expiry/dismiss); consumed by
    /// the event loop to re-sync the docked `ToastRack` node from the store.
    notifications_dirty: bool,
    clipboard: Option<String>,
    active_selection_owner: Option<NodeId>,
    selection_anchor_start: Option<WidgetSelectionAnchor>,
    selection_anchor_end: Option<WidgetSelectionAnchor>,
    selection_drag_active: bool,
    selection_click_state: Option<SelectionClickState>,
    async_tasks: AsyncTaskRuntime,
    timers: TimerRuntime,
    /// App-level timer callbacks (`set_interval` / `set_timer`), keyed by the
    /// timer id registered in [`TimerRuntime`]. When the runtime delivers a
    /// `TimerFired` for one of these ids, the callback is invoked with `&mut App`
    /// and a fresh `EventCtx`. Mirrors Python's `TimerCallback`.
    timer_callbacks: HashMap<u64, TimerCallback>,
    /// Monotonic source of timer ids for app-level `set_interval`/`set_timer`.
    next_timer_id: u64,
    /// App-level timer ids whose deadline elapsed this drain but whose callback
    /// has not yet run. Drained by [`App::run_due_timer_callbacks`] (invoked from
    /// the adapter's `on_app_timer` hook) so callbacks run in the app's context.
    pending_timer_fires: Vec<u64>,
    /// Widget-owned interval callbacks (`WidgetCtx::set_interval`), keyed by the
    /// timer id and carrying the owning node. Fired against the node's widget with
    /// a fresh `WidgetCtx` by [`App::run_due_widget_timer_callbacks`].
    widget_timer_callbacks: HashMap<u64, commands::WidgetTimerEntry>,
    /// Widget-owned timer ids whose deadline elapsed this drain but whose callback
    /// has not yet run (parallel to `pending_timer_fires`).
    pending_widget_timer_fires: Vec<u64>,
    /// Messages posted from an `update_via` / timer / `on_mount_ctx` closure
    /// (their sender is the closure's node). The shared flush bubbles them from
    /// that node after its rounds converge (WidgetCtx `PostUp`).
    pending_widget_posts: Vec<MessageEvent>,
    /// Type-erased handle to the user app struct (`Arc<Mutex<T>>`), set by the
    /// `TextualApp` adapter at mount time. Lets timer callbacks re-enter the app
    /// struct via [`App::with_app_struct`] to mutate reactive fields (e.g.
    /// `self.time = now`), mirroring Python timer callbacks that set `self.<attr>`.
    app_struct: Option<Arc<Mutex<dyn Any + Send>>>,
    devtools: Option<devtools::DevtoolsRuntime>,
    /// Last resolved CSS style per node, used for automatic style-transition
    /// dispatch (P2-36).
    style_snapshot_cache: HashMap<NodeId, crate::style::Style>,
    /// Pending refresh targets requested via `DomQueryMut::refresh()`.
    pending_query_refresh_nodes: Vec<NodeId>,
    /// Pending subtree recomposition targets requested by widgets via `EventCtx`.
    pending_recompose_nodes: Vec<NodeId>,
    /// Force a full relayout + repaint on the next loop iteration. Set by
    /// runtime-driven structural mutations (dynamic mount/remove) that change
    /// the tree outside the normal dispatch-outcome invalidation flow.
    pending_force_relayout: bool,
    /// App-scoped typed values used by `data_bind`.
    data_values: HashMap<String, Arc<dyn Any + Send + Sync>>,
    /// Declarative data-binding registrations.
    data_bindings: Vec<DataBinding>,
    /// Dynamic reactive watchers registered via [`App::watch_reactive`].
    ///
    /// Mirrors Python `DOMNode.watch(obj, attribute, callback)`: each entry fires
    /// when the named reactive field on `target` changes. Invoked by the runtime
    /// reactive phase after a widget's `reactive_dispatch`.
    dynamic_watchers: Vec<DynamicWatcher>,
    /// Runtime hook used by `action_suspend_process()` (injectable in tests).
    suspend_process_impl: SuspendProcessFn,
    /// Pending highlight clear: (node_id, clear_at_instant).
    /// Set by HIGHLIGHT devtools command, cleared after timeout.
    pending_highlight_clear: Option<(NodeId, std::time::Instant)>,
    /// Callback for `check_action` — set by `TextualAppAdapter` to forward calls
    /// to the app's `TextualApp::check_action()` method. Used by
    /// `dispatch_binding_hints_changed` to set enabled/disabled state on each
    /// binding hint.
    #[allow(clippy::type_complexity)]
    check_action_fn:
        Option<Arc<dyn Fn(&str, &[crate::action::ActionArgument]) -> Option<bool> + Send + Sync>>,
    /// The App keymap (Python `App._keymap`): binding-id -> key-list overrides
    /// applied to every consumer of `Widget::bindings()` (the dispatch chain
    /// flattens through `BindingsMap::apply_keymap`; the hint collectors use a
    /// shape-preserving key substitution). Values are normalized at store time
    /// via `keys::normalize_key_list`.
    keymap: crate::bindings::Keymap,
    /// Callback for keymap-induced binding clashes — set by `TextualAppAdapter`
    /// to forward to `TextualApp::handle_bindings_clash()`. Invoked by the
    /// key-dispatch callers of `match_binding_chain` after the tree borrow
    /// ends (once per clashing keypress; the hint pass never produces
    /// clashes), mirroring Python calling `handle_bindings_clash` per chain
    /// build.
    #[allow(clippy::type_complexity)]
    bindings_clash_fn: Option<Arc<dyn Fn(&[routing::BindingClash]) + Send + Sync>>,
    /// Reactive context for app-level reactive fields.
    ///
    /// `TextualApp` hooks call `app.reactive_ctx()` to record field changes via
    /// reactive setters generated by `#[derive(Reactive)]`. After each hook the
    /// adapter drains pending changes and dispatches them to the app's
    /// `ReactiveWidget` impl via `reactive_widget_mut()`.
    app_reactive_ctx: crate::reactive::ReactiveCtx,
    /// App-level title (mirrors Python `App.title`).
    ///
    /// Setting via `App::set_title()` enqueues a `ScreenTitleChanged` broadcast
    /// so the `Header` widget reflects the new value on the next event pass.
    app_title: String,
    /// App-level sub-title (mirrors Python `App.sub_title`).
    ///
    /// Setting via `App::set_sub_title()` / `App::clear_sub_title()` enqueues a
    /// `ScreenTitleChanged` broadcast, matching Python's reactive `sub_title`.
    app_sub_title: Option<String>,
    /// Messages enqueued by `App::set_title()` / `App::set_sub_title()` to be
    /// dispatched on the next event loop pass.
    ///
    /// Drained in `dispatch_background_runtime_messages()`.
    pending_app_messages: Vec<MessageEvent>,
    /// Arena-based widget tree built from `compose()` declarations.
    ///
    /// Populated during app startup by `build_widget_tree()`. Runtime dispatch,
    /// focus, and layout/render behavior are tree-driven.
    widget_tree: Option<WidgetTree>,
    /// Stack of screens. Each screen owns an independent widget tree and
    /// optional stylesheet. The topmost screen is the active one.
    screen_stack: ScreenStack,
    /// Mode registry: maps mode names to screen factory functions.
    ///
    /// The first `switch_mode()` to a mode creates its base screen from the
    /// named factory; later switches resume the mode's kept stack. This
    /// follows the Python Textual MODES pattern.
    modes: HashMap<String, Box<dyn Fn() -> Box<dyn crate::screen::Screen> + Send + Sync>>,
    /// The name of the currently active mode, if any.
    current_mode: Option<String>,
    /// Parked screen stacks of the modes that are not current, keyed by mode
    /// name (`DEFAULT_MODE` for the default mode while a named mode is
    /// current). The current mode's stack is `screen_stack`. Python
    /// `App._screen_stacks`.
    mode_stacks: HashMap<String, ScreenStack>,
    /// App-level signals (theme/suspend/resume/mode/screen changes).
    signals: signals::AppSignals,
    /// Count of suspend-process requests observed while headless.
    ///
    /// The live `action_suspend_process` sends a real `SIGTSTP` to the current
    /// process; under the headless [`Pilot`] harness that would suspend the test
    /// runner itself. So `run_test` installs a no-op suspend impl (see
    /// `headless_startup`), and `action_suspend_process` bumps this counter when
    /// headless instead of suspending — giving exit/suspend-on-interaction demos
    /// an observable signal via [`App::headless_suspend_count`].
    headless_suspend_count: u32,
    /// Monotonic tick counter delivered to `root.on_tick(tick)` by the headless
    /// [`Pilot::advance_ticks`]. The live loop keeps this counter loop-local; the
    /// headless harness keeps it on the `App` so successive `advance_ticks` /
    /// `advance_clock` calls deliver strictly-increasing tick values (mirroring
    /// the live loop's `tick += 1` per frame), which on-tick-driven animations
    /// (LoadingIndicator, button flash, …) rely on to progress.
    headless_tick: u64,
    /// Whether the headless pump has registered this thread as the UI thread.
    ///
    /// Done lazily — only when the first worker is spawned headless — so that the
    /// (process-global) `call_from_thread` bridge is left untouched by worker-free
    /// `run_test` runs, which would otherwise contend with other tests sharing
    /// the singleton. Unregistered in `headless_finish`.
    headless_ui_thread_registered: bool,
    /// Opt-in: deliver the per-frame widget tick (`Widget::on_tick`) to
    /// inactive screens too: the app-root tree under a pushed screen stack
    /// plus every stacked screen below the top. Off by default (active-screen
    /// ticking only). Python Textual keeps widget timers running on suspended
    /// screens; this flag brings the Rust frame tick to the same availability
    /// for background animation/refresh, without changing the default.
    /// Initialized from `TEXTUAL_TICK_INACTIVE_SCREENS`, settable via
    /// [`App::set_tick_inactive_screens`].
    tick_inactive_screens: bool,
    /// Worker registry used by the headless [`Pilot`] pump.
    ///
    /// The live event loop (`run_with`) owns a function-local [`WorkerRegistry`]
    /// and calls `process_worker_requests` each pass; the headless pump has no
    /// such loop-local state, so it keeps its registry here (created lazily on
    /// first use). When set, [`App::headless_pump`] drains accumulated worker
    /// requests into it, spawns/awaits their (bounded) completion deterministically,
    /// and routes the resulting `WorkerStateChanged` messages — mirroring the
    /// live loop's worker phase so worker-driven demos are probeable headlessly.
    headless_worker_registry: Option<crate::worker::WorkerRegistry>,
}

impl App {
    pub fn new() -> Result<Self> {
        let options = DriverOptions {
            // Preserve textual-rs behavior: mouse capture enabled by default.
            enable_mouse: true,
            // Enable xterm focus change reporting so widgets can react to window focus.
            enable_focus_change: true,
            // Default to Auto so supported terminals can enable richer key reporting,
            // while still allowing TEXTUAL_KEYBOARD_PROTOCOL overrides.
            keyboard_protocol: KeyboardProtocol::Auto,
            ..DriverOptions::default()
        };
        let driver = TerminalDriver::new(options)?;
        let console = Console::new();
        let mut options = console.options().clone();
        let size = driver.size();
        apply_size(&mut options, size);
        let frame = FrameBuffer::new(size.width as usize, size.height as usize, None);
        let sync_output = std::env::var("TEXTUAL_SYNC_OUTPUT")
            .ok()
            .map(|s| s != "0" && s.to_lowercase() != "false")
            .unwrap_or(true);
        let app = Self {
            driver,
            console,
            options,
            frame,
            headless: false,
            headless_size: (80, 24),
            headless_stop_requested: false,
            pending_focus: None,
            hit_test: HitTestMap::default(),
            debug_layout: DebugLayout::default(),
            action_map: default_action_map(),
            quit_keys: vec![KeyBind::new(KeyCode::Char('q'), KeyModifiers::CONTROL)],
            custom_binding_hints: Vec::new(),
            command_palette_hint: Some(BindingHintEntry {
                key: KeyBind::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                hint: BindingHint::new("ctrl+p", "palette")
                    .with_key_display("^p")
                    .with_tooltip("Open command palette")
                    .with_namespace("app")
                    .with_group("command_palette")
                    .with_priority(false),
            }),
            theme: Theme::default(),
            dark_mode: true,
            theme_name: "textual-dark".to_string(),
            theme_cycle: Vec::new(),
            theme_cycle_index: 0,
            default_stylesheet: default_widget_stylesheet(),
            stylesheet: StyleSheet::default(),
            stylesheet_source: None,
            stylesheet_watch: None,
            running: true,
            hovered: None,
            tooltip_cooldown_until: None,
            click_tracker: ClickTracker::new(),
            last_render_at: Instant::now(),
            resized_since_last_render: false,
            clear_on_next_render: false,
            last_resize_at: None,
            resize_burst: 0,
            sync_output,
            pointer_shape: PointerShape::Default,
            app_active: true,
            app_inline: false,
            ansi_color: ansi_color_from_env(std::env::var("TEXTUAL_APP_ANSI").ok().as_deref()),
            theme_ansi: false,
            app_nocolor: no_color_from_env(
                std::env::var_os("NO_COLOR").is_some(),
                std::env::var("TEXTUAL_APP_NOCOLOR").ok().as_deref(),
            ),
            last_focused_on_app_blur: None,
            last_binding_hints: Vec::new(),
            last_binding_hint_sources: Vec::new(),
            last_focused_help_source: None,
            last_focused_help_markup: None,
            animator: Animator::new(60),
            animation_level: animation_level_from_env(),
            notifications: Vec::new(),
            notification_id_counter: 0,
            notifications_dirty: false,
            clipboard: None,
            active_selection_owner: None,
            selection_anchor_start: None,
            selection_anchor_end: None,
            selection_drag_active: false,
            selection_click_state: None,
            async_tasks: AsyncTaskRuntime::default(),
            timers: TimerRuntime::default(),
            timer_callbacks: HashMap::new(),
            // App-level timer ids start high to avoid colliding with
            // widget-scheduled message-only timer ids (which start at 0).
            next_timer_id: 1 << 32,
            pending_timer_fires: Vec::new(),
            widget_timer_callbacks: HashMap::new(),
            pending_widget_timer_fires: Vec::new(),
            pending_widget_posts: Vec::new(),
            app_struct: None,
            devtools: devtools::DevtoolsRuntime::from_env().ok().flatten(),
            style_snapshot_cache: HashMap::new(),
            pending_query_refresh_nodes: Vec::new(),
            pending_recompose_nodes: Vec::new(),
            pending_force_relayout: false,
            data_values: HashMap::new(),
            data_bindings: Vec::new(),
            dynamic_watchers: Vec::new(),
            suspend_process_impl: suspend_process_default,
            headless_suspend_count: 0,
            headless_tick: 0,
            headless_ui_thread_registered: false,
            tick_inactive_screens: env_flag("TEXTUAL_TICK_INACTIVE_SCREENS"),
            headless_worker_registry: None,
            pending_highlight_clear: None,
            widget_tree: None,
            screen_stack: ScreenStack::new(),
            modes: HashMap::new(),
            current_mode: None,
            mode_stacks: HashMap::new(),
            signals: signals::AppSignals::default(),
            check_action_fn: None,
            keymap: crate::bindings::Keymap::new(),
            bindings_clash_fn: None,
            app_reactive_ctx: crate::reactive::ReactiveCtx::new(NodeId::default()),
            app_title: String::new(),
            app_sub_title: None,
            pending_app_messages: Vec::new(),
        };
        Ok(app)
    }

    /// Reactive context for app-level `#[derive(Reactive)]` fields.
    ///
    /// `TextualApp` hooks receive `&mut App` and can call `app.reactive_ctx()`
    /// to get a context for reactive setters:
    /// ```ignore
    /// fn on_key_with_app(&mut self, app: &mut App, key: &KeyEventData, ctx: &mut EventCtx) {
    ///     self.set_count(self.count + 1, app.reactive_ctx());
    /// }
    /// ```
    /// After each hook call the `TextualAppAdapter` drains pending changes and
    /// dispatches them to `reactive_widget_mut()`.
    pub fn reactive_ctx(&mut self) -> &mut crate::reactive::ReactiveCtx {
        &mut self.app_reactive_ctx
    }

    // ── Timer API (Python `MessagePump.set_interval` / `set_timer`) ─────────
    //
    // App-level timers run a Rust callback on a fixed wall-clock cadence,
    // scheduled against the event loop's timeout. Returns a [`TimerHandle`] for
    // pause/resume/reset/stop. A deterministic `advance` path exists for tests
    // (see `crate::runtime::App::advance_timers`).

    /// Call `callback` at periodic `interval`s — Python `set_interval`.
    ///
    /// `repeat = None` repeats forever; `Some(n)` fires at most `n` times. With
    /// `pause = true` the timer starts paused (resume it via the returned
    /// [`TimerHandle`]).
    pub fn set_interval(
        &mut self,
        interval: Duration,
        repeat: Option<u64>,
        pause: bool,
        callback: TimerCallback,
    ) -> TimerHandle {
        self.set_interval_named(interval, repeat, pause, None, callback)
    }

    /// Named variant of [`App::set_interval`] (Python `name` argument).
    pub fn set_interval_named(
        &mut self,
        interval: Duration,
        repeat: Option<u64>,
        pause: bool,
        name: Option<String>,
        callback: TimerCallback,
    ) -> TimerHandle {
        let timer_id = self.alloc_timer_id();
        let _ = name; // Python `name` arg accepted but not stored (TimerRuntime is name-free).
        self.timers
            .schedule_interval(timer_id, self.runtime_node_id(), interval, repeat, pause);
        self.timer_callbacks.insert(timer_id, callback);
        TimerHandle(timer_id)
    }

    /// Call `callback` once after `delay` — Python `set_timer`.
    pub fn set_timer(&mut self, delay: Duration, callback: TimerCallback) -> TimerHandle {
        let timer_id = self.alloc_timer_id();
        self.timers
            .schedule(timer_id, self.runtime_node_id(), delay);
        self.timer_callbacks.insert(timer_id, callback);
        TimerHandle(timer_id)
    }

    /// Stop and forget a timer (Python `Timer.stop`).
    pub fn stop_timer(&mut self, handle: TimerHandle) {
        self.timers.cancel(handle.0);
        self.timer_callbacks.remove(&handle.0);
    }

    /// Pause a timer (Python `Timer.pause`).
    pub fn pause_timer(&mut self, handle: TimerHandle) {
        self.timers.pause(handle.0);
    }

    /// Resume a paused timer (Python `Timer.resume`).
    pub fn resume_timer(&mut self, handle: TimerHandle) {
        self.timers.resume(handle.0);
    }

    /// Reset a timer's schedule to start from now (Python `Timer.reset`).
    pub fn reset_timer(&mut self, handle: TimerHandle) {
        self.timers.reset(handle.0);
    }

    /// True while the timer is still registered (not yet fired-out or stopped).
    pub fn timer_is_active(&self, handle: TimerHandle) -> bool {
        self.timers.contains(handle.0)
    }

    fn alloc_timer_id(&mut self) -> u64 {
        let id = self.next_timer_id;
        self.next_timer_id += 1;
        id
    }

    /// Register the type-erased user app struct so timer callbacks (and other
    /// runtime callbacks) can re-enter it via [`App::with_app_struct`]. Called by
    /// the `TextualApp` adapter at mount time.
    pub fn set_app_struct(&mut self, app_struct: Arc<Mutex<dyn Any + Send>>) {
        self.app_struct = Some(app_struct);
    }

    /// Run `f` with mutable access to the user app struct `T` and the runtime
    /// [`App`]. Returns `None` if no app struct is registered or the downcast to
    /// `T` fails.
    ///
    /// This is the bridge that lets a timer callback mutate the app struct's
    /// reactive fields (Python `self.time = now`): the app struct's `Arc` is
    /// cloned out first, then locked while `&mut App` is still available, so both
    /// borrows coexist. Reactive changes recorded on `app.reactive_ctx()` inside
    /// `f` are dispatched by the surrounding `on_app_timer` hook.
    pub fn with_app_struct<T, R>(
        &mut self,
        f: impl FnOnce(&mut T, &mut App, &mut EventCtx) -> R,
        ctx: &mut EventCtx,
    ) -> Option<R>
    where
        T: 'static,
    {
        let app_struct = self.app_struct.clone()?;
        let mut guard = app_struct.lock().unwrap_or_else(|e| e.into_inner());
        let typed = guard.downcast_mut::<T>()?;
        Some(f(typed, self, ctx))
    }

    /// Node id used as the target/sender for app-level timers (the runtime root).
    fn runtime_node_id(&self) -> NodeId {
        self.widget_tree
            .as_ref()
            .and_then(|tree| tree.root())
            .unwrap_or_default()
    }

    /// Drain all timers whose deadline elapsed. App-level timer ids (those with a
    /// registered callback) are stashed in `pending_timer_fires` for callback
    /// invocation; widget-targeted timers are returned as `TimerFired` messages.
    pub(crate) fn drain_ready_timers(&mut self) -> Vec<MessageEvent> {
        let now = self.timers.now();
        let fired = self.timers.drain_ready(now);
        let mut messages = Vec::with_capacity(fired.len());
        for event in fired {
            let timer_id = event
                .downcast_ref::<crate::message::TimerFired>()
                .map(|m| m.timer_id);
            match timer_id {
                Some(id) if self.timer_callbacks.contains_key(&id) => {
                    self.pending_timer_fires.push(id);
                }
                Some(id) if self.widget_timer_callbacks.contains_key(&id) => {
                    self.pending_widget_timer_fires.push(id);
                }
                _ => messages.push(event),
            }
        }
        messages
    }

    /// True if any widget-owned timer callback is awaiting invocation.
    pub(crate) fn has_pending_widget_timer_fires(&self) -> bool {
        !self.pending_widget_timer_fires.is_empty()
    }

    /// Run the callbacks for every widget-owned timer that fired this turn.
    ///
    /// Mirrors [`App::run_due_timer_callbacks`]'s remove-call-reinsert dance
    /// (TRAP g) so a callback can stop/replace its own timer without aliasing the
    /// registry. Each fire runs the closure against the node's widget with a
    /// fresh `WidgetCtx` (guard + reactive fixpoint via `run_on_node_widget`). If
    /// the node is gone (`get_mut` → `None`), the timer is purged here — the
    /// backstop to the `Unmount`-lifecycle purge (primary).
    pub(crate) fn run_due_widget_timer_callbacks(&mut self, pending: &mut PendingInvalidation) {
        let due = std::mem::take(&mut self.pending_widget_timer_fires);
        for timer_id in due {
            let Some(entry) = self.widget_timer_callbacks.remove(&timer_id) else {
                continue;
            };
            let commands::WidgetTimerEntry {
                node,
                mut callback,
                last_fire,
                fire_count,
            } = entry;
            // Per-fire timing: real clock elapsed since the previous fire, so a
            // time-accumulating callback stays drift-free (and deterministic under
            // the manual clock). `skip`-coalesced backlog fires still advance by the
            // true elapsed time.
            let now = self.timers.now();
            let elapsed = now.saturating_duration_since(last_fire);
            let new_count = fire_count + 1;
            let tick = commands::TimerTick {
                elapsed,
                fire_count: new_count,
            };
            let ran =
                self.run_on_node_widget(node, |w, ctx| callback(w, ctx, tick), pending);
            if !ran {
                // Node unmounted since scheduling: purge (backstop), drop callback.
                self.timers.cancel(timer_id);
                continue;
            }
            // Reinsert only if still scheduled (repeating, not stopped by the
            // callback). One-shot / stopped timers are dropped here.
            if self.timers.contains(timer_id) {
                self.widget_timer_callbacks.insert(
                    timer_id,
                    commands::WidgetTimerEntry {
                        node,
                        callback,
                        last_fire: now,
                        fire_count: new_count,
                    },
                );
            }
        }
    }

    /// Purge all widget-owned timers registered to `node` (primary cleanup, run
    /// from the `Unmount` lifecycle drain).
    pub(crate) fn purge_node_widget_timers(&mut self, node: NodeId) {
        let ids: Vec<u64> = self
            .widget_timer_callbacks
            .iter()
            .filter(|(_, entry)| entry.node == node)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.timers.cancel(id);
            self.widget_timer_callbacks.remove(&id);
        }
    }

    /// Time until the soonest non-paused timer is due, relative to the timer
    /// clock's "now". `None` when no timer is pending. Used by the headless
    /// harness to advance the deterministic clock deadline-by-deadline (mirroring
    /// the real loop waking per timeout) instead of one large jump.
    pub(crate) fn next_timer_timeout(&self) -> Option<Duration> {
        self.timers.next_timeout(self.timers.now())
    }

    /// True if any app-level timer callback is awaiting invocation.
    pub(crate) fn has_pending_timer_fires(&self) -> bool {
        !self.pending_timer_fires.is_empty()
    }

    /// The runtime "now", read from the timer clock so it follows the manual
    /// clock under `run_test` (and the wall clock otherwise).
    ///
    /// The animator is anchored to this — `enqueue_*`/`step*` all use it — so
    /// inside `run_test` animations advance deterministically with
    /// [`Pilot::advance_clock`] / [`Pilot::advance_ticks`] instead of racing
    /// `Instant::now()`.
    pub(crate) fn clock_now(&self) -> Instant {
        self.timers.now()
    }

    /// Run the callbacks for every app-level timer that fired this turn.
    ///
    /// Each callback is temporarily removed from the registry so it can borrow
    /// `&mut App`, then reinserted unless the timer has since been stopped. For
    /// one-shot timers, the `TimerRuntime` already removed the schedule, so the
    /// callback is dropped after running.
    pub(crate) fn run_due_timer_callbacks(&mut self, ctx: &mut EventCtx) {
        let due = std::mem::take(&mut self.pending_timer_fires);
        for timer_id in due {
            let Some(mut callback) = self.timer_callbacks.remove(&timer_id) else {
                continue;
            };
            callback(self, ctx);
            // Reinsert only if the timer is still scheduled (repeating, not
            // stopped by the callback). One-shot timers are no longer in the
            // runtime, so the callback is dropped here.
            if self.timers.contains(timer_id) {
                self.timer_callbacks.insert(timer_id, callback);
            }
        }
    }

    /// Deterministic driver: advance the timer clock by `delta`. Only affects a
    /// manual clock (the headless [`Pilot`] harness installs one; see
    /// [`App::enable_manual_timer_clock`]). No-op on the wall clock.
    pub(crate) fn advance_timers(&mut self, delta: Duration) {
        self.timers.advance(delta);
    }

    /// Replace the timer runtime with a fresh deterministic manual clock,
    /// discarding any scheduled timers (tests only — see `tick_timers`).
    #[cfg(test)]
    pub(crate) fn use_manual_timer_clock(&mut self) {
        self.timers = TimerRuntime::manual();
    }

    /// Switch the timer subsystem to a deterministic manual clock **in place**,
    /// preserving timers already scheduled during startup.
    ///
    /// This is the headless-harness seam: [`App::run_test`] / [`Pilot`] call it
    /// so time-driven demos become deterministic under test, advanced explicitly
    /// via [`Pilot::advance_clock`]. Idempotent.
    pub(crate) fn enable_manual_timer_clock(&mut self) {
        self.timers.switch_to_manual();
    }

    /// True when the timer subsystem is driven by a deterministic manual clock
    /// (i.e. inside a headless [`Pilot`] test).
    pub(crate) fn timer_clock_is_manual(&self) -> bool {
        self.timers.clock_is_manual()
    }

    // -----------------------------------------------------------------
    // App-level title / sub-title (mirrors Python App.title / App.sub_title)
    // -----------------------------------------------------------------

    /// Set the app-level title displayed in the `Header` widget.
    ///
    /// Mirrors Python `self.title = value`. Enqueues a `ScreenTitleChanged`
    /// broadcast that reaches the `Header` on the next event loop pass.
    ///
    /// # Example
    /// ```ignore
    /// fn on_mount_with_app(&mut self, app: &mut App, _ctx: &mut crate::event::WidgetCtx) {
    ///     app.set_title("Code Browser");
    /// }
    /// ```
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.app_title = title.into();
        self.enqueue_screen_title_changed();
    }

    /// Set the app-level sub-title displayed in the `Header` widget.
    ///
    /// Mirrors Python `self.sub_title = value`. Enqueues a `ScreenTitleChanged`
    /// broadcast that reaches the `Header` on the next event loop pass.
    pub fn set_sub_title(&mut self, sub_title: impl Into<String>) {
        self.app_sub_title = Some(sub_title.into());
        self.enqueue_screen_title_changed();
    }

    /// Clear the app-level sub-title (revert to the Header's default).
    ///
    /// Mirrors Python `self.sub_title = ""`. Enqueues a `ScreenTitleChanged`
    /// broadcast so the Header reverts to its default subtitle.
    pub fn clear_sub_title(&mut self) {
        self.app_sub_title = None;
        self.enqueue_screen_title_changed();
    }

    /// Current app-level title (as last set via `set_title()`).
    pub fn title(&self) -> &str {
        &self.app_title
    }

    /// Current app-level sub-title (as last set via `set_sub_title()`).
    pub fn sub_title(&self) -> Option<&str> {
        self.app_sub_title.as_deref()
    }

    fn enqueue_screen_title_changed(&mut self) {
        use crate::message::ScreenTitleChanged;
        let title = if self.app_title.is_empty() {
            None
        } else {
            Some(self.app_title.clone())
        };
        self.pending_app_messages.push(MessageEvent::new(
            NodeId::default(),
            ScreenTitleChanged {
                title,
                sub_title: self.app_sub_title.clone(),
            },
        ));
    }

    /// Drain messages enqueued by `set_title()` / `set_sub_title()`.
    ///
    /// Called at the start of each background-message pass in the event loop.
    pub(super) fn drain_pending_app_messages(&mut self) -> Vec<MessageEvent> {
        // Apply any screen dismissal staged by the active screen's handler
        // (`ctx.dismiss(..)`) before draining queued app messages. This keeps
        // screen teardown on the single runtime control path: the screen
        // handler stages a result, and the runtime pops + invokes the callback
        // here on the next loop pass.
        self.drain_screen_dismissals();
        std::mem::take(&mut self.pending_app_messages)
    }

    /// Dismiss every screen whose handler staged a dismissal via
    /// `ScreenMessageCtx::dismiss(..)`. The staged [`ScreenResult`] becomes the
    /// pending result so the screen's callback receives the handler's value.
    ///
    /// Python 8.0.0 parity: a screen that is not the active top (below it, or
    /// in an inactive mode's stack) is dismissed too, rather than ignored
    /// (see [`App::dismiss_screen_on`]).
    pub(super) fn drain_screen_dismissals(&mut self) {
        while let Some((tree_id, result)) = self.take_staged_dismissal() {
            // Sets the pending result, removes the screen, and invokes the
            // registered callback with the value.
            if self.dismiss_screen_in_tree(tree_id, result) {
                // The stacks changed; force a relayout + full repaint so the
                // screen below is re-rendered on this frame.
                self.pending_force_relayout = true;
            }
        }
    }

    /// Configure runtime pseudo-class state used by CSS selectors.
    ///
    /// This controls `:inline`, `:ansi`, and `:nocolor` matching during style
    /// resolution. Defaults are `inline=false`, `nocolor` from `NO_COLOR`
    /// (or `TEXTUAL_APP_NOCOLOR=1`) at startup, and `ansi` following
    /// [`App::native_ansi_color`].
    ///
    /// The `ansi` argument is an explicit override: it is equivalent to
    /// `set_ansi_color(Some(ansi))` (Python `App.ansi_color = ansi`), so it
    /// also wins over the active theme's `ansi` flag. Use
    /// [`App::set_ansi_color`] with `None` to follow the theme again.
    pub fn set_css_runtime_pseudos(&mut self, inline: bool, ansi: bool, nocolor: bool) {
        self.app_inline = inline;
        if self.app_nocolor != nocolor {
            self.app_nocolor = nocolor;
            // `:nocolor` rules may (un)match and the `NO_COLOR` line filter
            // flips, so every line must be restyled and re-filtered.
            self.invalidate_for_native_ansi_change();
        }
        self.set_ansi_color(Some(ansi));
    }

    /// Return current runtime pseudo-class flags (`inline`, `ansi`, `nocolor`).
    ///
    /// `ansi` is the resolved [`App::native_ansi_color`].
    pub fn css_runtime_pseudos(&self) -> (bool, bool, bool) {
        (self.app_inline, self.native_ansi_color(), self.app_nocolor)
    }

    /// The explicit native-ANSI override (Python `App.ansi_color`).
    ///
    /// `None` (the default) means "follow the active theme's `ansi` flag".
    /// Seeded from `TEXTUAL_APP_ANSI` at startup (`1` -> `Some(true)`,
    /// `0` -> `Some(false)`).
    pub fn ansi_color(&self) -> Option<bool> {
        self.ansi_color
    }

    /// Set the native-ANSI override (Python `App.ansi_color = value`).
    ///
    /// - `Some(true)`: allow native ANSI colors (the ANSI-to-truecolor filter
    ///   is disabled and the `:ansi` pseudo-class matches),
    /// - `Some(false)`: convert ANSI colors to truecolor, even on an ANSI theme,
    /// - `None`: use the active theme's `ansi` flag (`ansi-dark`/`ansi-light`).
    ///
    /// When the resolved [`App::native_ansi_color`] changes, the whole UI is
    /// restyled and repainted on the next frame.
    pub fn set_ansi_color(&mut self, ansi_color: Option<bool>) {
        let before = self.native_ansi_color();
        self.ansi_color = ansi_color;
        if self.native_ansi_color() != before {
            self.invalidate_for_native_ansi_change();
        }
    }

    /// Whether the app renders with native ANSI colors (Python
    /// `App.native_ansi_color`).
    ///
    /// Returns [`App::ansi_color`] when it is set, otherwise the active
    /// theme's `ansi` flag. This single value drives the `:ansi` pseudo-class,
    /// the ANSI-to-truecolor segment filter, the frame `dim` pre-blend, and the
    /// native-ANSI `text-opacity` rule.
    pub fn native_ansi_color(&self) -> bool {
        self.ansi_color.unwrap_or(self.theme_ansi)
    }

    /// Native-ANSI state flipped: every `:ansi` rule may now (un)match and every
    /// rendered line must be re-filtered, so force a full restyle + repaint.
    /// The computed-style cache is keyed on the selector states (which carry
    /// `ansi`), so the forced relayout re-resolves against the new state.
    fn invalidate_for_native_ansi_change(&mut self) {
        self.pending_force_relayout = true;
    }

    fn validate_selector(selector: &str) -> std::result::Result<(), QueryError> {
        if crate::css::parse_selector_list(selector).is_empty() {
            Err(QueryError::ParseError(format!(
                "invalid selector: {selector}"
            )))
        } else {
            Ok(())
        }
    }

    /// Opt in to (or back out of) frame ticks for inactive screens.
    ///
    /// By default the per-frame widget tick (`Widget::on_tick`) reaches only
    /// the active screen's tree. When enabled, background trees receive the
    /// same tick: the app-root tree under a pushed screen stack plus every
    /// stacked screen below the top, so background animation/refresh keeps
    /// advancing while a screen is suspended. (Python Textual keeps widget
    /// timers running on suspended screens; this exposes the equivalent
    /// control for the Rust frame tick.) Also settable at launch via the
    /// `TEXTUAL_TICK_INACTIVE_SCREENS` env flag.
    pub fn set_tick_inactive_screens(&mut self, enabled: bool) {
        self.tick_inactive_screens = enabled;
    }

    /// Whether inactive screens currently receive the per-frame widget tick.
    /// See [`App::set_tick_inactive_screens`].
    pub fn tick_inactive_screens(&self) -> bool {
        self.tick_inactive_screens
    }

    /// Return the active widget tree (top screen tree when a screen is pushed,
    /// otherwise the app root tree).
    pub(super) fn active_widget_tree(&self) -> Option<&WidgetTree> {
        self.screen_stack
            .top()
            .map(|entry| &entry.widget_tree)
            .or(self.widget_tree.as_ref())
    }

    /// Mutable variant of [`Self::active_widget_tree`].
    pub(super) fn active_widget_tree_mut(&mut self) -> Option<&mut WidgetTree> {
        if let Some(entry) = self.screen_stack.top_mut() {
            return Some(&mut entry.widget_tree);
        }
        self.widget_tree.as_mut()
    }

    /// Find a widget tree by its process-unique [`WidgetTree::tree_id`], over
    /// the screen stack (top-down), the inactive modes' stacks, plus the
    /// app-root tree. `None` when no live tree carries that id (e.g. its
    /// screen was popped).
    pub fn tree_by_id(&self, tree_id: u64) -> Option<&WidgetTree> {
        for index in (0..self.screen_stack.len()).rev() {
            if let Some(entry) = self.screen_stack.get(index)
                && entry.widget_tree.tree_id() == tree_id
            {
                return Some(&entry.widget_tree);
            }
        }
        if let Some(tree) = self
            .mode_stacks
            .values()
            .find_map(|stack| stack.tree_by_id(tree_id))
        {
            return Some(tree);
        }
        self.widget_tree
            .as_ref()
            .filter(|tree| tree.tree_id() == tree_id)
    }

    /// Mutable variant of [`Self::tree_by_id`].
    pub fn tree_by_id_mut(&mut self, tree_id: u64) -> Option<&mut WidgetTree> {
        let index = (0..self.screen_stack.len()).rev().find(|&i| {
            self.screen_stack
                .get(i)
                .is_some_and(|entry| entry.widget_tree.tree_id() == tree_id)
        });
        if let Some(i) = index {
            return self
                .screen_stack
                .get_mut(i)
                .map(|entry| &mut entry.widget_tree);
        }
        if let Some(tree) = self
            .mode_stacks
            .values_mut()
            .find_map(|stack| stack.tree_by_id_mut(tree_id))
        {
            return Some(tree);
        }
        self.widget_tree
            .as_mut()
            .filter(|tree| tree.tree_id() == tree_id)
    }

    /// Resolve an optional tree id to a tree: `None` means "the active tree"
    /// (top screen, else app root), `Some(id)` the exact live tree. Shared by
    /// the scoped node-update path (`run_on_node_widget_r_in`) and the
    /// cross-screen surface.
    pub(crate) fn scoped_tree(&self, tree: Option<u64>) -> Option<&WidgetTree> {
        match tree {
            None => self.active_widget_tree(),
            Some(id) => self.tree_by_id(id),
        }
    }

    /// Mutable variant of [`Self::scoped_tree`].
    pub(crate) fn scoped_tree_mut(&mut self, tree: Option<u64>) -> Option<&mut WidgetTree> {
        match tree {
            None => self.active_widget_tree_mut(),
            Some(id) => self.tree_by_id_mut(id),
        }
    }

    /// Return active screen stylesheet override, when a screen is pushed.
    pub(super) fn active_screen_stylesheet(&self) -> Option<&StyleSheet> {
        self.screen_stack
            .top()
            .and_then(|entry| entry.stylesheet.as_ref())
    }

    /// Query nodes in the active arena tree using a CSS selector.
    ///
    /// Returns a snapshot query object in tree traversal order.
    pub fn query(&self, selector: &str) -> std::result::Result<DomQuery, QueryError> {
        match self.active_widget_tree() {
            Some(tree) => tree.query(selector).map(DomQuery::from_nodes),
            None => {
                Self::validate_selector(selector)?;
                Ok(DomQuery::from_nodes(Vec::new()))
            }
        }
    }

    /// Query first matching node (Python `query_one` semantics).
    pub fn query_one(&self, selector: &str) -> std::result::Result<NodeId, QueryError> {
        self.query(selector)?.first()
    }

    /// Query exactly one node; fails when more than one match exists.
    pub fn query_exactly_one(&self, selector: &str) -> std::result::Result<NodeId, QueryError> {
        self.query(selector)?.only_one()
    }

    /// Query one node optionally.
    pub fn query_one_optional(
        &self,
        selector: &str,
    ) -> std::result::Result<Option<NodeId>, QueryError> {
        match self.query(selector)?.first() {
            Ok(id) => Ok(Some(id)),
            Err(QueryError::NoMatch) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Query immediate children of the tree root.
    pub fn query_children(&self, selector: &str) -> std::result::Result<DomQuery, QueryError> {
        match self.active_widget_tree() {
            Some(tree) => match tree.root() {
                Some(root) => tree
                    .query_children(root, selector)
                    .map(DomQuery::from_nodes),
                None => Ok(DomQuery::from_nodes(Vec::new())),
            },
            None => {
                Self::validate_selector(selector)?;
                Ok(DomQuery::from_nodes(Vec::new()))
            }
        }
    }

    /// Query closest ancestor of a node matching a selector.
    pub fn query_ancestor(
        &self,
        node_id: NodeId,
        selector: &str,
    ) -> std::result::Result<NodeId, QueryError> {
        let Some(tree) = self.active_widget_tree() else {
            Self::validate_selector(selector)?;
            return Err(QueryError::NoMatch);
        };
        if !tree.contains(node_id) {
            return Err(QueryError::NoMatch);
        }
        let matched: HashSet<NodeId> = self.query(selector)?.into_ids().into_iter().collect();
        for ancestor in tree.ancestors(node_id) {
            if matched.contains(&ancestor) {
                return Ok(ancestor);
            }
        }
        Err(QueryError::NoMatch)
    }

    /// Find first descendant by CSS id (selector `#id`).
    pub fn get_widget_by_id(&self, id: &str) -> std::result::Result<NodeId, QueryError> {
        self.query_one(&format!("#{id}"))
    }

    /// Find immediate child of the tree root by CSS id.
    pub fn get_child_by_id(&self, id: &str) -> std::result::Result<NodeId, QueryError> {
        self.query_children(&format!("#{id}"))?.first()
    }

    /// Find immediate child of the tree root by widget type.
    pub fn get_child_by_type<T: Widget + 'static>(
        &self,
    ) -> std::result::Result<NodeId, QueryError> {
        let Some(tree) = self.active_widget_tree() else {
            return Err(QueryError::NoMatch);
        };
        let Some(root) = tree.root() else {
            return Err(QueryError::NoMatch);
        };
        for child in tree.children(root) {
            let Some(node) = tree.get(*child) else {
                continue;
            };
            let any_widget = node.widget.as_ref() as &dyn Any;
            if any_widget.is::<T>() {
                return Ok(*child);
            }
        }
        Err(QueryError::NoMatch)
    }

    /// Run multiple tree updates and request a single repaint at the end.
    pub fn batch_update<R>(&mut self, update: impl FnOnce(&mut Self) -> R) -> R {
        let out = update(self);
        self.clear_on_next_render = true;
        out
    }

    /// Mount a widget onto the active screen.
    pub fn mount(
        &mut self,
        widget: impl Widget + 'static,
    ) -> std::result::Result<NodeId, QueryError> {
        self.mount_boxed(Box::new(widget))
    }

    /// The default parent for app-level dynamic mounts: the active screen body.
    ///
    /// Python parity: `App.mount` defaults to mounting onto `self.screen` (the
    /// current screen), not the bare app root. In the arena tree, the active
    /// tree's root is either the screen body itself (when a `Screen` is pushed)
    /// or the runtime adapter wrapper (`WelcomeApp>`) whose child is the base
    /// `AppRoot`/`Screen`. Mounting onto the wrapper would make the new widget a
    /// *sibling* of the full-height screen, pushing it offscreen (rendered but at
    /// y == viewport height). So resolve to the nearest `Screen`-typed node: the
    /// root if it is a screen, else its first `Screen` child.
    fn default_mount_parent(tree: &WidgetTree) -> Option<NodeId> {
        let root = tree.root()?;
        let is_screen = |id: NodeId| -> bool {
            tree.get(id).is_some_and(|node| {
                let w = node.widget.as_ref();
                w.style_type() == "Screen" || w.style_type_aliases().contains(&"Screen")
            })
        };
        if is_screen(root) {
            return Some(root);
        }
        tree.children(root)
            .iter()
            .copied()
            .find(|&child| is_screen(child))
            .or(Some(root))
    }

    /// Mount a boxed widget onto the active screen body.
    ///
    /// Routes through the canonical compose-aware mount path
    /// ([`mount_extracted_recursive`](Self::mount_extracted_recursive)) so the
    /// widget's composed children (e.g. `Welcome`'s `#close` button) are built,
    /// laid out, and painted — matching the compose-time build and Python's
    /// `Widget.mount`, which composes + refreshes the new subtree. A raw
    /// `tree.mount` insert (the previous behavior) left composed children absent
    /// and the widget unpainted; it also targeted the bare tree root, mounting
    /// the widget offscreen (see [`Self::default_mount_parent`]).
    pub fn mount_boxed(
        &mut self,
        widget: Box<dyn Widget>,
    ) -> std::result::Result<NodeId, QueryError> {
        let parent = {
            let Some(tree) = self.active_widget_tree() else {
                return Err(QueryError::NoMatch);
            };
            Self::default_mount_parent(tree).ok_or(QueryError::NoMatch)?
        };
        let id = {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::NoMatch)?;
            Self::mount_extracted_recursive(tree, parent, widget)
        };
        self.after_structural_mutation(parent);
        Ok(id)
    }

    /// Mount multiple widgets onto the active screen body.
    ///
    /// Each widget is mounted through the same compose-aware path as
    /// [`mount_boxed`](Self::mount_boxed) so composed children build and paint.
    pub fn mount_all(
        &mut self,
        widgets: Vec<Box<dyn Widget>>,
    ) -> std::result::Result<(), QueryError> {
        let parent = {
            let Some(tree) = self.active_widget_tree() else {
                return Err(QueryError::NoMatch);
            };
            Self::default_mount_parent(tree).ok_or(QueryError::NoMatch)?
        };
        {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::NoMatch)?;
            for widget in widgets {
                Self::mount_extracted_recursive(tree, parent, widget);
            }
        }
        self.after_structural_mutation(parent);
        Ok(())
    }

    // -- Dynamic mount/remove under a live parent (#stopwatch06) -------------
    //
    // Python parity: `Widget.mount` / `Widget.mount_all` / `Widget.remove`
    // (`../textual/src/textual/widget.py`). These let an already-mounted app
    // insert or remove widgets at runtime (for example
    // `action_add_stopwatch` / `action_remove_stopwatch`).
    //
    // All mounts reuse the canonical arena path
    // ([`mount_extracted_recursive`], src/runtime/mod.rs) so composed
    // children, child-decl metadata (#44), and child handle-sinks fire exactly
    // as on initial build. The freshly inserted `Mount` lifecycle events are
    // drained by the main event loop (src/runtime/event_loop.rs), which then
    // dispatches `Mount` events and routes mount-time messages (#51) via
    // [`Self::drain_pending_mount_messages`]. A relayout + repaint is requested
    // through [`Self::request_query_refresh`] (the same path `Handle::update`
    // uses), so the new subtree lays out and paints.

    /// Mount a widget as the last child of the parent matched by `selector`.
    ///
    /// `selector` is a CSS selector resolved with [`query_one`](Self::query_one)
    /// (e.g. `"#timers"`, `"VerticalScroll"`). Returns the new node's `NodeId`.
    pub fn mount_under(
        &mut self,
        selector: &str,
        widget: impl Widget + 'static,
    ) -> std::result::Result<NodeId, QueryError> {
        let parent = self.query_one(selector)?;
        self.mount_under_node_boxed(parent, Box::new(widget))
    }

    /// Mount a boxed widget as the last child of `parent` (a live `NodeId`).
    pub fn mount_under_node(
        &mut self,
        parent: NodeId,
        widget: impl Widget + 'static,
    ) -> std::result::Result<NodeId, QueryError> {
        self.mount_under_node_boxed(parent, Box::new(widget))
    }

    /// Boxed twin of [`mount_under_node`](Self::mount_under_node).
    pub fn mount_under_node_boxed(
        &mut self,
        parent: NodeId,
        widget: Box<dyn Widget>,
    ) -> std::result::Result<NodeId, QueryError> {
        {
            let Some(tree) = self.active_widget_tree_mut() else {
                return Err(QueryError::NoMatch);
            };
            if !tree.contains(parent) {
                return Err(QueryError::Unmounted);
            }
        }
        let id = {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::NoMatch)?;
            Self::mount_extracted_recursive(tree, parent, widget)
        };
        self.after_structural_mutation(parent);
        Ok(id)
    }

    /// Mount a widget immediately before the sibling matched by `selector`.
    ///
    /// Python parity: `mount(widget, before=...)`. The new node becomes a child
    /// of the sibling's parent, inserted at the sibling's index.
    pub fn mount_before(
        &mut self,
        selector: &str,
        widget: impl Widget + 'static,
    ) -> std::result::Result<NodeId, QueryError> {
        let sibling = self.query_one(selector)?;
        self.mount_relative_to(sibling, widget, false)
    }

    /// Mount a widget immediately after the sibling matched by `selector`.
    ///
    /// Python parity: `mount(widget, after=...)`.
    pub fn mount_after(
        &mut self,
        selector: &str,
        widget: impl Widget + 'static,
    ) -> std::result::Result<NodeId, QueryError> {
        let sibling = self.query_one(selector)?;
        self.mount_relative_to(sibling, widget, true)
    }

    fn mount_relative_to(
        &mut self,
        sibling: NodeId,
        widget: impl Widget + 'static,
        after: bool,
    ) -> std::result::Result<NodeId, QueryError> {
        let (parent, mut index) = {
            let tree = self.active_widget_tree().ok_or(QueryError::NoMatch)?;
            let parent = tree.parent(sibling).ok_or(QueryError::Unmounted)?;
            let index = tree.child_index(parent, sibling).ok_or(QueryError::Unmounted)?;
            (parent, index)
        };
        if after {
            index += 1;
        }
        // Mount at the end via the canonical recursive path (so composed
        // children + decl-meta + sinks fire), then reposition to `index`.
        let id = {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::NoMatch)?;
            let new_id = Self::mount_extracted_recursive(tree, parent, Box::new(widget));
            tree.reorder_child(new_id, index);
            new_id
        };
        self.after_structural_mutation(parent);
        Ok(id)
    }

    /// Remove the node matched by `selector` (and its whole subtree).
    ///
    /// Python parity: `Widget.remove` / `query(...).remove()`. Returns
    /// `Err(QueryError::NoMatch)` if nothing matches, or
    /// `Err(QueryError::TooManyMatches)` if the selector is ambiguous; use
    /// [`remove_node`](Self::remove_node) to remove a specific `NodeId`.
    pub fn remove(&mut self, selector: &str) -> std::result::Result<(), QueryError> {
        let node_id = self.query_one(selector)?;
        self.remove_node(node_id)
    }

    /// Remove a specific node (and its subtree) by `NodeId`.
    ///
    /// Clears focus from any removed node, tears down the subtree (emitting
    /// `Unmount` lifecycle events drained by the event loop), and requests a
    /// relayout + repaint of the former parent.
    pub fn remove_node(&mut self, node_id: NodeId) -> std::result::Result<(), QueryError> {
        let parent = {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::NoMatch)?;
            if !tree.contains(node_id) {
                return Err(QueryError::Unmounted);
            }
            let parent = tree.parent(node_id);
            // Drop focus from the subtree before removal so the loop's
            // focus-transition pass re-derives a valid focus target.
            for id in tree.walk_depth_first(node_id) {
                tree.set_focus_state(id, false);
            }
            tree.remove(node_id);
            parent
        };
        if let Some(parent) = parent {
            self.after_structural_mutation(parent);
        } else {
            self.clear_on_next_render = true;
        }
        Ok(())
    }

    /// Shared post-mount/remove bookkeeping: force a clear + relayout/repaint
    /// of the affected parent subtree. The structural mutation already queued
    /// the `Mount`/`Unmount` lifecycle events that the event loop drains.
    fn after_structural_mutation(&mut self, parent: NodeId) {
        // A structural change (new/removed subtree) can resize auto-sized
        // ancestors, so request a full relayout + full-content repaint on the
        // next loop iteration. `request_query_refresh` alone only dirties
        // content rects (no layout flag), which is insufficient for auto-height
        // parents that grow/shrink with the child count.
        //
        // NOTE: deliberately *not* setting `clear_on_next_render`. A terminal
        // clear diffs the new frame against the *previous* (stale) framebuffer,
        // so unchanged siblings (already painted) would be wiped by the clear
        // but not re-emitted by the diff. A full-content relayout without the
        // clear re-lays everything and the normal diff repaints exactly the
        // moved/added/removed cells while leaving correct cells on screen.
        self.pending_force_relayout = true;
        // Also queue the parent for content refresh so single-frame loops that
        // only consult query-refresh state still observe the change.
        self.request_query_refresh(&[parent]);
    }

    /// Whether a runtime-driven structural mutation requested a full relayout.
    /// Consumed by the event loop after draining query refreshes.
    pub(super) fn take_pending_force_relayout(&mut self) -> bool {
        std::mem::replace(&mut self.pending_force_relayout, false)
    }

    /// Mutable query handle for chainable bulk mutations.
    pub fn query_mut(
        &mut self,
        selector: &str,
    ) -> std::result::Result<DomQueryMut<'_>, QueryError> {
        let nodes = self.query(selector)?.into_ids();
        Ok(DomQueryMut::new(self, nodes))
    }

    /// Store an app-scoped typed value.
    ///
    /// Any registered `data_bind` callbacks for this key are re-applied
    /// immediately after update.
    pub fn set_data<T>(&mut self, key: impl Into<String>, value: T)
    where
        T: Any + Send + Sync + 'static,
    {
        let key = key.into();
        self.data_values.insert(key.clone(), Arc::new(value));
        self.apply_data_bindings_for_key(&key);
    }

    /// Read an app-scoped typed value by key.
    pub fn get_data<T>(&self, key: &str) -> Option<T>
    where
        T: Any + Clone + Send + Sync + 'static,
    {
        self.data_values
            .get(key)
            .and_then(|value| value.as_ref().downcast_ref::<T>())
            .cloned()
    }

    /// Bind a data key to widgets matched by `selector`.
    ///
    /// Whenever `set_data(key, ...)` is called, the binder runs for each
    /// matched widget with the latest typed value.
    pub fn data_bind<T>(
        &mut self,
        key: impl Into<String>,
        selector: impl Into<String>,
        apply: impl Fn(&mut dyn Widget, &T) -> bool + Send + Sync + 'static,
    ) -> std::result::Result<(), QueryError>
    where
        T: Any + Send + Sync + 'static,
    {
        let key = key.into();
        let selector = selector.into();
        Self::validate_selector(&selector)?;
        let wrapped: Arc<DataBindApplyFn> = Arc::new(move |widget, value| {
            value
                .downcast_ref::<T>()
                .map(|typed| apply(widget, typed))
                .unwrap_or(false)
        });
        self.data_bindings.push(DataBinding {
            key: key.clone(),
            selector,
            apply: wrapped,
        });
        self.apply_data_bindings_for_key(&key);
        Ok(())
    }

    /// Run a string action (`"namespace.name(args)"`) against the live tree.
    ///
    /// Mirrors Python `App.run_action`: the action is resolved against the
    /// `focused-widget → screen → app` namespace chain (with `check_action`
    /// gating) and dispatched to the matching `action_<name>` handler.  The call
    /// is queued onto the runtime message bus and processed on the next event
    /// loop pass (so effects compose with the normal dispatch/repaint cycle).
    ///
    /// This is the app-level convenience wrapper; widget handlers should prefer
    /// [`EventCtx::run_action`](crate::event::EventCtx::run_action), which routes
    /// with the handler's widget as the default namespace.
    pub fn run_action(&mut self, action: impl Into<String>) {
        let sender = Self::runtime_message_sender();
        self.pending_app_messages.push(MessageEvent::new(
            sender,
            crate::message::ActionDispatchRequested {
                action: action.into(),
            },
        ));
    }

    /// Apply `add_class` to all nodes matching `selector`.
    ///
    /// Returns the number of matched nodes.
    pub fn action_add_class(
        &mut self,
        selector: &str,
        class_name: &str,
    ) -> std::result::Result<usize, QueryError> {
        let query = self.query_mut(selector)?;
        let matched = query.len();
        query.add_class(class_name);
        Ok(matched)
    }

    /// Apply `remove_class` to all nodes matching `selector`.
    ///
    /// Returns the number of matched nodes.
    pub fn action_remove_class(
        &mut self,
        selector: &str,
        class_name: &str,
    ) -> std::result::Result<usize, QueryError> {
        let query = self.query_mut(selector)?;
        let matched = query.len();
        query.remove_class(class_name);
        Ok(matched)
    }

    /// Apply `toggle_class` to all nodes matching `selector`.
    ///
    /// Returns the number of matched nodes.
    pub fn action_toggle_class(
        &mut self,
        selector: &str,
        class_name: &str,
    ) -> std::result::Result<usize, QueryError> {
        let query = self.query_mut(selector)?;
        let matched = query.len();
        query.toggle_class(class_name);
        Ok(matched)
    }

    fn set_focus_node(&mut self, node_id: NodeId) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        if !tree.contains(node_id) || !tree.is_displayed(node_id) {
            return false;
        }
        let current = routing::focused_node_id_tree(tree);
        if current == Some(node_id) {
            return false;
        }
        if let Some(current) = current {
            tree.set_focus_state(current, false);
        }
        if tree.contains(node_id) {
            tree.set_focus_state(node_id, true);
            return true;
        }
        false
    }

    fn focus_first_in_active_tree(&mut self) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        let mut focus_chain = collect_focus_chain_tree(tree);
        if focus_chain.is_empty()
            && let Some(root) = tree.root()
        {
            focus_chain = tree
                .walk_depth_first(root)
                .into_iter()
                .filter(|&id| {
                    tree.get(id)
                        .map(|node| node.widget.focusable())
                        .unwrap_or(false)
                })
                .collect();
        }
        let Some(&first) = focus_chain.first() else {
            return false;
        };
        let current = focused_node_id_tree(tree);
        if let Some(current) = current
            && current != first
        {
            tree.set_focus_state(current, false);
        }
        if tree.contains(first) {
            let was_focused = tree.node_state(first).focused;
            tree.set_focus_state(first, true);
            return !was_focused;
        }
        false
    }

    pub fn action_focus(&mut self, widget_id: &str) -> std::result::Result<bool, QueryError> {
        let selector = format!("#{widget_id}");
        let target = match self.query_one(&selector) {
            Ok(id) => id,
            Err(QueryError::NoMatch) => return Ok(false),
            Err(err) => return Err(err),
        };
        Ok(self.set_focus_node(target))
    }

    pub fn action_focus_next(&mut self) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        let focus_chain = collect_focus_chain_tree(tree);
        if focus_chain.is_empty() {
            return false;
        }
        let current = routing::focused_node_id_tree(tree);
        let current_index =
            current.and_then(|id| focus_chain.iter().position(|candidate| *candidate == id));
        let next_index = match current_index {
            Some(idx) => (idx + 1) % focus_chain.len(),
            None => 0,
        };
        self.set_focus_node(focus_chain[next_index])
    }

    pub fn action_focus_previous(&mut self) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        let focus_chain = collect_focus_chain_tree(tree);
        if focus_chain.is_empty() {
            return false;
        }
        let current = routing::focused_node_id_tree(tree);
        let current_index =
            current.and_then(|id| focus_chain.iter().position(|candidate| *candidate == id));
        let next_index = match current_index {
            Some(0) | None => focus_chain.len() - 1,
            Some(idx) => idx - 1,
        };
        self.set_focus_node(focus_chain[next_index])
    }

    pub fn action_help_quit(&mut self) {
        self.notify_help_quit();
    }

    pub fn action_copy_selected_text(&mut self) -> Option<String> {
        self.validate_active_selection_owner();
        self.selected_text()
    }

    pub fn action_notify(&mut self, message: &str, title: &str, severity: &str) {
        let severity = match severity.to_ascii_lowercase().as_str() {
            "warning" => ToastSeverity::Warning,
            "error" => ToastSeverity::Error,
            _ => ToastSeverity::Information,
        };
        self.notify(message.to_string(), title.to_string(), severity, None);
    }

    pub(super) fn selected_text(&mut self) -> Option<String> {
        if let Some(owner) = self.active_selection_owner {
            let selected = self.with_widget_mut(owner, |widget| widget.get_selection())?;
            let selected = selected?;
            if !selected.trim().is_empty() {
                return Some(selected);
            }
        }

        let focused = self.active_widget_tree().and_then(focused_node_id_tree)?;
        let selected = self
            .with_widget_mut(focused, |widget| widget.get_selection())
            .flatten()?;
        if selected.trim().is_empty() {
            None
        } else {
            Some(selected)
        }
    }

    pub(super) fn clear_active_selection(&mut self) -> bool {
        self.selection_drag_active = false;
        self.selection_anchor_start = None;
        self.selection_anchor_end = None;
        let Some(owner) = self.active_selection_owner.take() else {
            return false;
        };
        self.with_widget_mut(owner, |widget| widget.clear_selection())
            .unwrap_or(false)
    }

    pub(super) fn begin_selection_drag(&mut self, target: NodeId, x: u16, y: u16) -> Option<bool> {
        let anchor = self.with_widget_mut(target, |widget| {
            if !widget.allow_select() {
                return None;
            }
            widget.selection_at(x, y)
        })??;

        let _ = self.clear_active_selection();
        self.active_selection_owner = Some(target);
        self.selection_drag_active = true;
        self.selection_anchor_start = Some(anchor);
        self.selection_anchor_end = Some(anchor);

        self.with_widget_mut(target, |widget| {
            let changed = widget.update_selection(anchor, anchor);
            if changed {
                let mut selection_ctx = EventCtx::default();
                selection_ctx.set_node_id(target);
                let mut __wctx = crate::event::WidgetCtx::__from_dispatch(target, &mut selection_ctx);
                widget.selection_updated(&mut __wctx);
                __wctx.__enqueue_reactive_if_dirty();
            }
            changed
        })
    }

    pub(super) fn update_selection_drag(&mut self, target: NodeId, x: u16, y: u16) -> Option<bool> {
        let owner = self.active_selection_owner?;
        if owner != target || !self.selection_drag_active {
            return None;
        }
        let from = self.selection_anchor_start?;
        let anchor = self
            .with_widget_mut(target, |widget| widget.selection_at(x, y))
            .flatten()?;
        self.selection_anchor_end = Some(anchor);
        self.with_widget_mut(target, |widget| {
            let changed = widget.update_selection(from, anchor);
            if changed {
                let mut selection_ctx = EventCtx::default();
                selection_ctx.set_node_id(target);
                let mut __wctx = crate::event::WidgetCtx::__from_dispatch(target, &mut selection_ctx);
                widget.selection_updated(&mut __wctx);
                __wctx.__enqueue_reactive_if_dirty();
            }
            changed
        })
    }

    pub(super) fn end_selection_drag(&mut self) {
        self.selection_drag_active = false;
    }

    pub(super) fn validate_active_selection_owner(&mut self) {
        let Some(owner) = self.active_selection_owner else {
            return;
        };
        let still_valid = self
            .active_widget_tree()
            .and_then(|tree| tree.get(owner))
            .is_some_and(|node| {
                node.display && node.visibility == Visibility::Visible && node.widget.allow_select()
            });
        if !still_valid {
            self.active_selection_owner = None;
            self.selection_anchor_start = None;
            self.selection_anchor_end = None;
            self.selection_drag_active = false;
        }
    }

    pub(super) fn register_selection_click(
        &mut self,
        target: NodeId,
        button: u8,
        screen_x: u16,
        screen_y: u16,
    ) -> u8 {
        const MULTI_CLICK_MAX_DELAY: Duration = Duration::from_millis(500);
        const MULTI_CLICK_MAX_DISTANCE: u16 = 1;

        let now = Instant::now();
        let mut next_count = 1u8;
        if let Some(prev) = self.selection_click_state
            && prev.target == target
            && prev.button == button
            && now.saturating_duration_since(prev.at) <= MULTI_CLICK_MAX_DELAY
            && prev.screen_x.abs_diff(screen_x) <= MULTI_CLICK_MAX_DISTANCE
            && prev.screen_y.abs_diff(screen_y) <= MULTI_CLICK_MAX_DISTANCE
        {
            next_count = prev.count.saturating_add(1).min(3);
        }
        self.selection_click_state = Some(SelectionClickState {
            target,
            button,
            screen_x,
            screen_y,
            at: now,
            count: next_count,
        });
        next_count
    }

    pub(super) fn clear_selection_click_streak(&mut self) {
        self.selection_click_state = None;
    }

    pub(super) fn select_word_at(&mut self, target: NodeId, x: u16, y: u16) -> Option<bool> {
        let (from, to) =
            self.with_widget_mut(target, |widget| widget.selection_word_range_at(x, y))??;
        let _ = self.clear_active_selection();
        self.active_selection_owner = Some(target);
        self.selection_anchor_start = Some(from);
        self.selection_anchor_end = Some(to);
        self.selection_drag_active = false;
        self.with_widget_mut(target, |widget| {
            let changed = widget.update_selection(from, to);
            if changed {
                let mut selection_ctx = EventCtx::default();
                selection_ctx.set_node_id(target);
                let mut __wctx = crate::event::WidgetCtx::__from_dispatch(target, &mut selection_ctx);
                widget.selection_updated(&mut __wctx);
                __wctx.__enqueue_reactive_if_dirty();
            }
            changed
        })
    }

    pub(super) fn select_all_at_target(&mut self, target: NodeId) -> Option<bool> {
        let (from, to) = self.with_widget_mut(target, |widget| widget.selection_all_range())??;
        let _ = self.clear_active_selection();
        self.active_selection_owner = Some(target);
        self.selection_anchor_start = Some(from);
        self.selection_anchor_end = Some(to);
        self.selection_drag_active = false;
        self.with_widget_mut(target, |widget| {
            let changed = widget.update_selection(from, to);
            if changed {
                let mut selection_ctx = EventCtx::default();
                selection_ctx.set_node_id(target);
                let mut __wctx = crate::event::WidgetCtx::__from_dispatch(target, &mut selection_ctx);
                widget.selection_updated(&mut __wctx);
                __wctx.__enqueue_reactive_if_dirty();
            }
            changed
        })
    }

    pub fn action_back(&mut self) -> bool {
        self.pop_screen().is_some()
    }

    pub fn action_push_screen(&mut self, screen: &str) -> bool {
        let Some(factory) = self.modes.get(screen) else {
            return false;
        };
        self.push_screen(factory());
        true
    }

    pub fn action_pop_screen(&mut self) -> bool {
        self.pop_screen().is_some()
    }

    pub fn action_switch_screen(&mut self, screen: &str) -> bool {
        let Some(factory) = self.modes.get(screen) else {
            return false;
        };
        let screen = factory();
        // Python `switch_screen` replaces the top and publishes
        // `screen_change_signal` once, for the new top.
        let left_mode = self
            .pop_screen_active()
            .is_some_and(|(_result, left_mode)| left_mode);
        self.push_screen_active(screen, None);
        if left_mode {
            self.publish_signal(|s| &mut s.mode_change, DEFAULT_MODE.to_string());
        }
        self.publish_active_screen_change();
        true
    }

    pub fn action_hide_help_panel(&mut self) -> std::result::Result<bool, QueryError> {
        let ids = self.query("HelpPanel")?.into_ids();
        if ids.is_empty() {
            return Ok(false);
        }
        if let Some(tree) = self.active_widget_tree_mut() {
            for id in ids {
                tree.remove(id);
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub fn action_show_help_panel(&mut self) -> std::result::Result<bool, QueryError> {
        if !self.query("HelpPanel")?.is_empty() {
            return Ok(false);
        }
        let mount_parent = match self.active_widget_tree().and_then(|tree| tree.root()) {
            Some(root) => root,
            None => return Ok(false),
        };

        if let Some(tree) = self.active_widget_tree_mut() {
            tree.mount(mount_parent, Box::new(HelpPanel::new()));
            // A newly mounted HelpPanel needs a fresh broadcast of binding hints and
            // focused-help payload, even when those values are unchanged.
            self.last_binding_hints.clear();
            self.last_binding_hint_sources.clear();
            self.last_focused_help_source = None;
            self.last_focused_help_markup = None;
            return Ok(true);
        }
        Ok(false)
    }

    /// Toggle the theme between `textual-light` and `textual-dark`.
    ///
    /// Faithful port of Python `App.action_toggle_dark`:
    ///
    /// ```python
    /// self.theme = (
    ///     "textual-dark" if self.theme == "textual-light" else "textual-light"
    /// )
    /// ```
    ///
    /// Switching the *registered* theme swaps the active design-token map
    /// (`$primary`/`$background`/`$panel`/…), so every `$`-token-styled surface
    /// re-resolves to the new theme's colours on the next render. This is the
    /// real dark-mode toggle, not a flat `theme.base` bg/fg swap — Header,
    /// Footer, Screen and any token-styled widget recolour together.
    pub fn action_toggle_dark(&mut self) -> bool {
        let next = if self.theme_name == "textual-light" {
            "textual-dark"
        } else {
            "textual-light"
        };
        self.set_theme_by_name(next)
    }

    pub fn action_change_theme(&mut self) -> bool {
        self.action_toggle_dark()
    }

    pub fn action_bell(&mut self) -> bool {
        self.console.write_str("\x07").is_ok()
    }

    pub fn action_suspend_process(&mut self) -> bool {
        // Headless (run_test): never SIGTSTP the test runner. Record the request
        // so suspend-on-interaction demos are observable via
        // `headless_suspend_count`, and return without touching the driver.
        if self.headless {
            self.headless_suspend_count = self.headless_suspend_count.saturating_add(1);
            return true;
        }
        // Python `action_suspend_process`: publish the suspend signal while
        // still in application mode, before the terminal is released.
        self.publish_signal(|s| &mut s.app_suspend, ());
        let resumed = self.suspend_process_and_restore();
        // Python publishes `app_resume_signal` when the driver reports the
        // process is back (`Driver.SignalResume`). Here the suspend call
        // returns once the process continues, so publish after the terminal
        // restore (also when suspending failed, keeping the pair balanced).
        self.publish_signal(|s| &mut s.app_resume, ());
        resumed
    }

    /// Release the terminal, suspend the process, then restore the terminal.
    /// The body of [`Self::action_suspend_process`] between its signals.
    fn suspend_process_and_restore(&mut self) -> bool {
        let was_started = self.driver.started();
        if was_started && self.driver.stop().is_err() {
            self.action_notify(
                "Failed to suspend process: could not stop terminal driver cleanly",
                "Suspend process",
                "error",
            );
            return true;
        }

        let suspend = (self.suspend_process_impl)();

        if was_started {
            if let Err(err) = self.driver.start() {
                self.action_notify(
                    &format!("Failed to resume terminal after suspend: {err}"),
                    "Suspend process",
                    "error",
                );
                return true;
            }
            if let Err(err) = self.refresh_size() {
                self.action_notify(
                    &format!("Failed to refresh terminal size after resume: {err}"),
                    "Suspend process",
                    "error",
                );
                return true;
            }
            let _ = self.set_pointer_shape(PointerShape::Default);
            self.clear_on_next_render = true;
        }

        match suspend {
            Ok(()) => true,
            Err(err) => {
                let severity = if err.kind() == io::ErrorKind::Unsupported {
                    "warning"
                } else {
                    "error"
                };
                self.action_notify(
                    &format!("Process suspend is unavailable: {err}"),
                    "Suspend process",
                    severity,
                );
                true
            }
        }
    }

    pub fn action_screenshot(&mut self, filename: Option<&str>, path: Option<&str>) -> bool {
        let file_name = filename
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("screenshot.svg");
        let output = if let Some(path) = path {
            PathBuf::from(path).join(file_name)
        } else {
            PathBuf::from(file_name)
        };
        let result = self.console.save_svg(
            output.to_string_lossy().as_ref(),
            "textual-rs screenshot",
            None,
            true,
            0.61,
            None,
        );
        match result {
            Ok(()) => {
                self.action_notify(
                    &format!("Saved screenshot to {}", output.display()),
                    "Screenshot",
                    "information",
                );
                true
            }
            Err(err) => {
                self.action_notify(
                    &format!("Failed to save screenshot: {err}"),
                    "Screenshot",
                    "error",
                );
                true
            }
        }
    }

    fn apply_data_bindings_for_key(&mut self, key: &str) {
        let Some(value) = self.data_values.get(key).cloned() else {
            return;
        };
        let bindings: Vec<DataBinding> = self
            .data_bindings
            .iter()
            .filter(|binding| binding.key == key)
            .cloned()
            .collect();
        if bindings.is_empty() {
            return;
        }

        let mut refresh_nodes: HashSet<NodeId> = HashSet::new();
        for binding in bindings {
            let node_ids = match self.query(&binding.selector) {
                Ok(query) => query.into_ids(),
                Err(_) => continue,
            };
            for node_id in node_ids {
                let changed = self
                    .with_widget_mut(node_id, |widget| (binding.apply)(widget, value.as_ref()))
                    .unwrap_or(false);
                if changed {
                    refresh_nodes.insert(node_id);
                }
            }
        }

        if !refresh_nodes.is_empty() {
            let refresh_nodes = refresh_nodes.into_iter().collect::<Vec<_>>();
            self.request_query_refresh(&refresh_nodes);
        }
    }

    pub(crate) fn request_query_refresh(&mut self, nodes: &[NodeId]) {
        let queued: Vec<NodeId> = {
            let Some(tree) = self.active_widget_tree() else {
                self.clear_on_next_render = true;
                return;
            };

            let mut queued = Vec::new();
            for &id in nodes {
                if !tree.contains(id) {
                    continue;
                }
                queued.extend(tree.walk_depth_first(id));
            }
            queued
        };

        if queued.is_empty() {
            self.clear_on_next_render = true;
            return;
        }

        for id in queued {
            if !self.pending_query_refresh_nodes.contains(&id) {
                self.pending_query_refresh_nodes.push(id);
            }
        }
    }

    pub(super) fn take_pending_query_refresh_nodes(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.pending_query_refresh_nodes)
    }

    pub(super) fn request_widget_recompose_nodes(&mut self, nodes: &[NodeId]) {
        let queued: Vec<NodeId> = {
            let Some(tree) = self.active_widget_tree() else {
                self.clear_on_next_render = true;
                return;
            };
            nodes
                .iter()
                .copied()
                .filter(|node_id| tree.contains(*node_id))
                .collect()
        };
        if queued.is_empty() {
            self.clear_on_next_render = true;
            return;
        }
        for node_id in queued {
            if !self.pending_recompose_nodes.contains(&node_id) {
                self.pending_recompose_nodes.push(node_id);
            }
        }
    }

    pub(super) fn take_pending_recompose_nodes(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.pending_recompose_nodes)
    }

    /// Recompose the application root from a freshly composed [`AppRoot`].
    ///
    /// Mirrors Python Textual's `reactive(recompose=True)` at the `App`/`Screen`
    /// level (e.g. `recompose01.py`, `set_reactive03.py`): when an app-level
    /// reactive changes, `compose()` is re-invoked and the screen's children are
    /// rebuilt. The `TextualAppAdapter` produces the fresh `AppRoot` (by calling
    /// the app's `compose()`), and this method swaps it into the app-content node
    /// and remounts its subtree.
    ///
    /// The app-content node is the first child of the adapter root. Its widget is
    /// replaced with the new `AppRoot` (children intact), then the standard
    /// subtree-recompose path runs — which removes the old children (including
    /// scrollbars) and remounts from the fresh widget, exactly as on first mount.
    ///
    /// Returns `true` if the recompose was applied.
    pub fn recompose_app(&mut self, fresh_root: crate::widgets::AppRoot) -> bool {
        let app_content_id = match self.app_content_node_id() {
            Some(id) => id,
            None => return false,
        };
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        let Some(node) = tree.get_mut(app_content_id) else {
            return false;
        };
        node.widget = Box::new(fresh_root);
        crate::runtime::event_loop::recompose_node_subtree(tree, app_content_id);
        true
    }

    /// The node id of the app-content root (the `AppRoot` mounted as the first
    /// child of the runtime adapter root). Returns `None` if the tree is not
    /// built or has no children.
    pub(crate) fn app_content_node_id(&self) -> Option<NodeId> {
        let tree = self.active_widget_tree()?;
        let root = tree.root()?;
        tree.children(root).first().copied()
    }

    /// Register a dynamic watcher on a reactive field of another node.
    ///
    /// Mirrors Python `DOMNode.watch(obj, attribute, callback)`: `callback` is
    /// invoked with the new value each time the `field` reactive on `target`
    /// changes (during the runtime reactive phase, after the target's
    /// `reactive_dispatch`). The callback receives `&mut App`, so it can query and
    /// mutate other widgets — matching Python watchers that call `self.query_one`.
    ///
    /// The value passed to `callback` is type-erased; downcast it to the field's
    /// type with `value.downcast_ref::<T>()`.
    pub fn watch_reactive<F>(&mut self, target: NodeId, field: impl Into<String>, callback: F)
    where
        F: Fn(&mut App, &(dyn Any + Send)) + Send + Sync + 'static,
    {
        self.dynamic_watchers.push(DynamicWatcher {
            target,
            field: field.into(),
            callback: Arc::new(callback),
        });
    }

    /// Whether any dynamic watcher is registered for `target`+`field`.
    pub(crate) fn has_dynamic_watcher(&self, target: NodeId, field: &str) -> bool {
        self.dynamic_watchers
            .iter()
            .any(|w| w.target == target && w.field == field)
    }

    /// Fire all dynamic watchers registered for `target`+`field` with `value`.
    ///
    /// Callbacks are cloned out (Arc clone) before invocation so the borrow on
    /// `self.dynamic_watchers` is released while `&mut self` is handed to each
    /// callback (same pattern as `data_bind`).
    pub(crate) fn notify_dynamic_watchers(
        &mut self,
        target: NodeId,
        field: &str,
        value: &(dyn Any + Send),
    ) {
        let callbacks: Vec<Arc<DynamicWatcherFn>> = self
            .dynamic_watchers
            .iter()
            .filter(|w| w.target == target && w.field == field)
            .map(|w| Arc::clone(&w.callback))
            .collect();
        for callback in callbacks {
            callback(self, value);
        }
    }

    /// Sentinel `NodeId` identifying the **app** as a reactive watcher source.
    ///
    /// App-level reactive fields (declared on the `TextualApp` definition) have
    /// no widget-tree node; they are stored on a singleton context keyed by the
    /// default (null) `NodeId`. Field-to-field data bindings registered against
    /// an app reactive use this sentinel as their watcher target, mirroring
    /// Python where the compose-parent of `child.data_bind(App.time)` is the
    /// singleton `App`/`Screen`.
    pub fn app_reactive_source() -> NodeId {
        NodeId::default()
    }

    /// Bind a parent reactive **field** to a child widget's reactive **field**
    /// (Python `child.data_bind(Parent.field)` / `child.data_bind(child=Parent.field)`).
    ///
    /// This is the faithful field-to-field data-binding primitive: whenever the
    /// `source_field` reactive on `source` changes, every widget matched by
    /// `target_selector` has its own reactive updated via `set_child` and its
    /// `watch_*` fired — exactly as Python propagates a parent reactive into each
    /// bound child and runs the child's watcher.
    ///
    /// Mechanism (mirrors Python `DOMNode._initialize_data_bind`):
    ///   - the binding is a [dynamic watcher](Self::watch_reactive) on
    ///     `source` + `source_field`;
    ///   - on fire, the new value is downcast to `T`, then for each matched
    ///     child the caller-supplied `set_child` runs the child's generated
    ///     reactive setter into a fresh [`ReactiveCtx`] (an *unconditional* set,
    ///     like Python wrapping the value in `_Mutated`);
    ///   - any recorded change is enqueued as a
    ///     [`RuntimeReactiveEntry`](crate::reactive::RuntimeReactiveEntry) so the
    ///     child's `watch_*` runs through the normal runtime reactive phase.
    ///
    /// For app-level source reactives pass [`App::app_reactive_source`] as
    /// `source`.
    pub fn data_bind_reactive<W, T>(
        &mut self,
        source: NodeId,
        source_field: impl Into<String>,
        target_selector: impl Into<String>,
        set_child: impl Fn(&mut W, &T, &mut crate::reactive::ReactiveCtx) + Send + Sync + 'static,
    ) where
        W: Widget + 'static,
        T: Clone + Send + Sync + 'static,
    {
        let target_selector = target_selector.into();
        let set_child = Arc::new(set_child);
        self.watch_reactive(source, source_field, move |app, value| {
            let Some(typed) = value.downcast_ref::<T>() else {
                return;
            };
            let value = typed.clone();
            let node_ids = app
                .query(&target_selector)
                .map(|q| q.into_ids())
                .unwrap_or_default();
            for node_id in node_ids {
                let value_ref = &value;
                let set_child = Arc::clone(&set_child);
                // Take the child out of the tree so the watcher (which receives
                // `&mut App` and may `query_one`/mutate sibling/descendant nodes)
                // can run without a tree borrow held. Inside: run the child's
                // reactive setter (records the change) then dispatch its `watch_*`
                // with app access, iterating chained changes.
                app.with_widget_taken_as::<W, _>(node_id, |child, app| {
                    let mut rctx = crate::reactive::ReactiveCtx::new(node_id);
                    set_child(child, value_ref, &mut rctx);
                    let result = crate::reactive::run_reactive_phase_with_dispatch(
                        &mut rctx,
                        |changes, ctx| {
                            if let Some(rw) = child.reactive_widget() {
                                rw.reactive_dispatch_with_app(app, changes, ctx);
                            }
                        },
                    );
                    // Bubble watcher-posted messages from the child node in the
                    // shared flush's PostUp step (same routing as
                    // `process_reactive_entries_for_node`).
                    if !result.messages.is_empty() {
                        app.pending_widget_posts.extend(result.messages);
                    }
                });
            }
        });
    }

    /// Temporarily remove a widget from the tree, run `f` with `(&mut W, &mut App)`,
    /// then restore the widget into its node.
    ///
    /// The node's children, styles, and identity (`NodeId`) are preserved — only
    /// the widget box is swapped out for a lightweight placeholder while `f` runs,
    /// so `f` may freely borrow `&mut App` (e.g. to `query_one`/mutate other
    /// nodes) without a borrow conflict on the taken widget. Used by
    /// [`data_bind_reactive`](Self::data_bind_reactive) so a child's
    /// `reactive_dispatch_with_app` (`watch_with_app`) can run during fan-out.
    ///
    /// Returns `None` if the node is absent or its widget is not a `W`.
    pub fn with_widget_taken_as<W, R>(
        &mut self,
        node_id: NodeId,
        f: impl FnOnce(&mut W, &mut App) -> R,
    ) -> Option<R>
    where
        W: Widget + 'static,
    {
        // Confirm the node exists and holds a `W` before swapping anything out.
        {
            let tree = self.active_widget_tree_mut()?;
            let node = tree.get_mut(node_id)?;
            (node.widget.as_mut() as &mut dyn Any).downcast_mut::<W>()?;
        }
        // Swap the widget box out for a placeholder.
        let mut taken: Box<dyn Widget> = {
            let tree = self.active_widget_tree_mut()?;
            let node = tree.get_mut(node_id)?;
            std::mem::replace(&mut node.widget, Box::new(crate::widgets::Spacer::new(0)))
        };
        let result = {
            let widget = (taken.as_mut() as &mut dyn Any)
                .downcast_mut::<W>()
                .expect("widget type re-checked after swap");
            f(widget, self)
        };
        // Restore the original widget (drop the placeholder).
        if let Some(tree) = self.active_widget_tree_mut() {
            if let Some(node) = tree.get_mut(node_id) {
                node.widget = taken;
            }
        }
        Some(result)
    }

    /// Type-erased sibling of [`with_widget_taken_as`](Self::with_widget_taken_as):
    /// swap the node's widget box out for a placeholder, run `f` with the boxed
    /// widget and `&mut App` (so the closure may `query_one`/mutate other nodes
    /// without a borrow conflict on the taken widget), then restore it.
    ///
    /// Used by the runtime reactive phase so a widget's `reactive_dispatch_with_app`
    /// (`watch_with_app` watchers, which receive `&mut App`) can run for entries
    /// enqueued via `enqueue_runtime_reactive_entry`, mirroring the `data_bind`
    /// fan-out path. Returns `None` if the node is absent.
    pub(crate) fn with_node_widget_taken_dyn<R>(
        &mut self,
        node_id: NodeId,
        f: impl FnOnce(&mut dyn Widget, &mut App) -> R,
    ) -> Option<R> {
        let mut taken: Box<dyn Widget> = {
            let tree = self.active_widget_tree_mut()?;
            let node = tree.get_mut(node_id)?;
            std::mem::replace(&mut node.widget, Box::new(crate::widgets::Spacer::new(0)))
        };
        let result = f(taken.as_mut(), self);
        if let Some(tree) = self.active_widget_tree_mut() {
            if let Some(node) = tree.get_mut(node_id) {
                node.widget = taken;
            }
        }
        Some(result)
    }

    #[cfg(test)]
    pub(crate) fn set_suspend_process_impl_for_test(&mut self, f: SuspendProcessFn) {
        self.suspend_process_impl = f;
    }

    /// Borrow a widget mutably by node id for a scoped update.
    ///
    /// Runs `f` against the widget through the shared [`run_on_node_widget_r`]
    /// path (dispatch-recipient guard + reactive-fixpoint / EventCtx absorption),
    /// so it converges identically to the other node-scoped mutation entry points.
    /// Returns `None` when the node is absent (the `Option<R>` contract). The
    /// closure is ctx-less, so post-mount side effects (class changes,
    /// inline-style writes, composed-widget self-recompose) that need a ctx go
    /// through `Handle::update` (`ctx.set_class` / `ctx.update_styles` /
    /// `ctx.request_recompose`) instead — `with_widget_mut` runs no drain hook.
    pub fn with_widget_mut<R>(
        &mut self,
        node_id: NodeId,
        f: impl FnOnce(&mut dyn Widget) -> R,
    ) -> Option<R> {
        let mut pending = crate::runtime::types::PendingInvalidation::default();
        let result = self.run_on_node_widget_r(
            node_id,
            |widget, ctx| {
                // The closure is ctx-less, so it cannot request a relayout
                // itself. Python content updates refresh with `layout=True`
                // when they change the widget's intrinsic size (e.g.
                // `Pretty.update()` growing by a line); mirror that: if the
                // mutation changed the intrinsic content size, the current
                // layout is stale and must be recomputed. The `auto_content_*`
                // probes matter for `width: auto`/`height: auto` widgets whose
                // fill-default hints are `None` (e.g. `Label::set_text` on an
                // auto-width label reports only through `auto_content_width`).
                let probe = |w: &dyn Widget| {
                    (
                        w.layout_height(),
                        w.content_width(),
                        w.auto_content_width(),
                        w.auto_content_height(),
                    )
                };
                let before = probe(widget);
                let out = f(widget);
                if probe(widget) != before {
                    ctx.request_layout();
                }
                out
            },
            &mut pending,
        );
        // This entry point has no live frame `pending` to merge into (unlike
        // dispatch paths); a layout/style invalidation absorbed above would be
        // silently dropped with the local. Promote it to the loop-level force
        // flag so the next iteration relayouts.
        if pending.flags.layout || pending.flags.style {
            self.pending_force_relayout = true;
        }
        result
    }

    /// Borrow a widget mutably by node id and downcast to `T`.
    pub fn with_widget_mut_as<T: Widget + 'static, R>(
        &mut self,
        node_id: NodeId,
        f: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        self.with_widget_mut(node_id, |widget| {
            let any_widget = widget as &mut dyn Any;
            any_widget.downcast_mut::<T>().map(f)
        })
        .flatten()
    }

    /// Query one widget by selector and borrow it mutably for a scoped update.
    ///
    /// Escape hatch; prefer `query_one_typed` + `Handle` for typed single-widget access.
    pub fn with_query_one_mut<R>(
        &mut self,
        selector: &str,
        f: impl FnOnce(&mut dyn Widget) -> R,
    ) -> std::result::Result<R, QueryError> {
        let node_id = self.query_one(selector)?;
        self.with_widget_mut(node_id, f).ok_or(QueryError::NoMatch)
    }

    /// Query one widget by selector and mutably downcast it to `T`.
    ///
    /// Escape hatch; prefer `query_one_typed` + `Handle` for typed single-widget access.
    pub fn with_query_one_mut_as<T: Widget + 'static, R>(
        &mut self,
        selector: &str,
        f: impl FnOnce(&mut T) -> R,
    ) -> std::result::Result<R, QueryError> {
        let node_id = self.query_one(selector)?;
        self.with_widget_mut_as(node_id, f)
            .ok_or(QueryError::NoMatch)
    }

    /// Scroll the nearest scrollable ancestor of `node_id` so that the widget
    /// is visible — mirrors Python `Widget.scroll_visible()`.
    ///
    /// Walks the ancestor chain (nearest first) looking for the first widget
    /// whose `scroll_viewport_size()` is `Some`.  Computes the widget's
    /// position in the scroll container's virtual coordinate space (screen
    /// position + current scroll offset − container screen origin), then
    /// applies the minimum scroll delta required to bring the whole widget
    /// into the visible viewport.
    ///
    /// Scrolling is applied on both axes when the scroll container supports
    /// both (e.g. `ScrollView`); `HorizontalScroll` will only move on X.
    ///
    /// Returns `true` if any scroll offset changed.
    pub fn scroll_visible(&mut self, node_id: NodeId) -> bool {
        // --- Read phase (immutable borrow) ---

        // Gather (ancestor_id, widget_rect, ancestor_rect, scroll_offset, viewport_size)
        // for the first scrollable ancestor.
        let scroll_info = {
            let tree = match self.active_widget_tree() {
                Some(t) => t,
                None => return false,
            };
            let node = match tree.get(node_id) {
                Some(n) => n,
                None => return false,
            };
            let widget_rect = node.layout_rect;

            // Walk ancestors to find the first scrollable one.
            let mut found = None;
            for anc_id in tree.ancestors(node_id) {
                let anc_node = match tree.get(anc_id) {
                    Some(n) => n,
                    None => continue,
                };
                if let Some(vp) = anc_node.widget.scroll_viewport_size() {
                    let scroll_off = anc_node.widget.scroll_offset();
                    // Virtual child positions originate at the host's CONTENT
                    // box (resolve_layout lays flow children from
                    // `content_rect`), not its outer layout rect.
                    let anc_rect = anc_node.content_rect;
                    found = Some((anc_id, widget_rect, anc_rect, scroll_off, vp));
                    break;
                }
            }
            found
        };

        let (anc_id, widget_rect, anc_rect, (offset_x, offset_y), (vp_w, vp_h)) = match scroll_info {
            Some(info) => info,
            None => return false,
        };

        // --- Compute target offsets ---

        // Widget position in the virtual content coordinate space of the
        // scroll container. Tree `layout_rect`s are VIRTUAL (the layout pass
        // never subtracts the host's scroll offset; the render walk translates
        // at paint time), so the virtual position is simply
        // `widget_rect − container_content_origin`. Adding the current scroll
        // offset here would count it twice and over-scroll by exactly the
        // current offset on every call after the first (Python parity:
        // `Widget.virtual_region` is likewise scroll-independent).
        let virt_x = (widget_rect.x0 as i64)
            .saturating_sub(anc_rect.x0 as i64)
            .max(0) as usize;
        let virt_y = (widget_rect.y0 as i64)
            .saturating_sub(anc_rect.y0 as i64)
            .max(0) as usize;
        let widget_w = widget_rect.x1.saturating_sub(widget_rect.x0) as usize;
        let widget_h = widget_rect.y1.saturating_sub(widget_rect.y0) as usize;

        // Minimum delta to make [virt_x, virt_x + widget_w) fit in [offset_x, offset_x + vp_w).
        fn min_scroll_delta(pos: usize, size: usize, current: usize, viewport: usize) -> i32 {
            if size >= viewport {
                // Widget larger than viewport: align top-left.
                pos as i32 - current as i32
            } else if pos < current {
                // Widget is above/left of current view.
                pos as i32 - current as i32
            } else if pos + size > current + viewport {
                // Widget extends below/right of current view.
                (pos + size) as i32 - (current + viewport) as i32
            } else {
                0
            }
        }

        let delta_x = min_scroll_delta(virt_x, widget_w, offset_x, vp_w);
        let delta_y = min_scroll_delta(virt_y, widget_h, offset_y, vp_h);

        if delta_x == 0 && delta_y == 0 {
            return false;
        }

        // --- Write phase: apply scroll ---
        // Try the concrete types that expose scroll_by / scroll_by_x.
        // `HorizontalScroll` wraps `ScrollableContainer` which wraps `ScrollView`;
        // all three delegate `scroll_viewport_size()` so any may be the ancestor.
        let mut scrolled = false;
        let _ = self.with_widget_mut(anc_id, |widget| {
            use crate::widgets::{
                HorizontalScroll, ScrollView, ScrollableContainer, VerticalScroll,
            };
            let any = widget as &mut dyn std::any::Any;
            if let Some(sv) = any.downcast_mut::<ScrollView>() {
                if delta_x != 0 { sv.scroll_by_x(delta_x); scrolled = true; }
                if delta_y != 0 { sv.scroll_by(delta_y); scrolled = true; }
            } else if let Some(sc) = any.downcast_mut::<ScrollableContainer>() {
                if delta_x != 0 { sc.scroll_by_x(delta_x); scrolled = true; }
                if delta_y != 0 { sc.scroll_by(delta_y); scrolled = true; }
            } else if let Some(hs) = any.downcast_mut::<HorizontalScroll>() {
                if delta_x != 0 { hs.scroll_by_x(delta_x); scrolled = true; }
            } else if let Some(vs) = any.downcast_mut::<VerticalScroll>() {
                if delta_y != 0 { vs.scroll_by(delta_y); scrolled = true; }
            }
        });
        scrolled
    }

    /// Run a callable on the UI/event-loop thread from a worker thread, and
    /// return its result.
    ///
    /// This is the Rust equivalent of Python Textual
    /// [`App.call_from_thread`](https://textual.textualize.io/api/app/#textual.app.App.call_from_thread).
    /// Textual apps are not thread-safe: mutating widgets or app state from a
    /// background thread is undefined. `call_from_thread` posts `callback` onto
    /// the app's event loop, where it runs with exclusive `&mut App` access, and
    /// blocks the calling (worker) thread until the callback returns — handing
    /// back its return value.
    ///
    /// Unlike Python this is an *associated function* (no `&self`): a worker
    /// thread does not — and must not — hold an `App` reference. The app is
    /// instead supplied to `callback` on the UI thread. Typical usage from
    /// inside a `request_worker_task` / `request_exclusive_worker_task` closure:
    ///
    /// ```ignore
    /// App::call_from_thread(move |app| {
    ///     let _ = app.with_query_one_mut_as::<Static, _>("#weather", |w| w.update(weather));
    /// })?;
    /// ```
    ///
    /// # Errors
    ///
    /// - [`CallFromThreadError::NotRunning`] if no event loop is running.
    /// - [`CallFromThreadError::SameThread`] if called on the UI thread itself
    ///   (this would deadlock); mirrors Python's `RuntimeError`.
    /// - [`CallFromThreadError::Disconnected`] if the app shut down before the
    ///   callback could run.
    ///
    /// # Panics
    ///
    /// Does not panic; a callable that panics on the UI thread will propagate on
    /// the UI thread, not here.
    pub fn call_from_thread<F, R>(callback: F) -> std::result::Result<R, CallFromThreadError>
    where
        F: FnOnce(&mut App) -> R + Send + 'static,
        R: Send + 'static,
    {
        tasks::call_from_thread(callback)
    }

    /// `true` when the calling thread is the active UI/event-loop thread.
    ///
    /// Mirrors the guard Python uses (`self._thread_id == threading.get_ident()`)
    /// to reject `call_from_thread` from the app thread. Exposed for workers that
    /// want to branch instead of receiving [`CallFromThreadError::SameThread`].
    pub fn is_ui_thread() -> bool {
        tasks::is_ui_thread()
    }

    /// Push a screen from a worker thread and suspend the worker until the
    /// screen is dismissed, returning the dismiss [`crate::screen::ScreenResult`].
    ///
    /// This is the Rust equivalent of Python Textual
    /// [`App.push_screen_wait`](https://textual.textualize.io/api/app/#textual.app.App.push_screen_wait):
    ///
    /// ```python
    /// result = await self.push_screen_wait(QuestionScreen("Do you like Textual?"))
    /// ```
    ///
    /// In Python this is awaited from inside a `@work` worker; the worker
    /// suspends on the screen-result future and resumes with the dismiss value.
    /// Here it is called from a threaded worker job (the `request_worker_task` /
    /// `request_exclusive_worker_task` subsystem): the push is marshalled onto
    /// the UI thread via the same bridge as [`App::call_from_thread`], and the
    /// calling (worker) thread blocks until the screen dismisses with a result.
    ///
    /// Like Python this is an *associated function* (no `&self`): a worker
    /// thread must not hold an `App` reference. The app is supplied to the push
    /// on the UI thread. Typical usage:
    ///
    /// ```ignore
    /// // Inside `ctx.request_worker_task(...)`:
    /// match App::push_screen_wait(Box::new(QuestionScreen::new("Do you like Textual?"))) {
    ///     Ok(ScreenResult::Value(v)) if *v.downcast::<bool>().unwrap() => {
    ///         App::call_from_thread(|app| app.notify("Good answer!", "", ToastSeverity::Information, None))?;
    ///     }
    ///     _ => { /* dismissed / "no" */ }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`PushScreenWaitError::NotRunning`] if no event loop is running.
    /// - [`PushScreenWaitError::NoActiveWorker`] if called on the UI thread
    ///   itself (would deadlock the loop it waits on); mirrors Python's
    ///   `NoActiveWorker`.
    /// - [`PushScreenWaitError::Disconnected`] if the app shut down before the
    ///   screen was dismissed.
    pub fn push_screen_wait(
        screen: Box<dyn crate::screen::Screen>,
    ) -> std::result::Result<crate::screen::ScreenResult, PushScreenWaitError> {
        tasks::push_screen_wait(screen)
    }

    /// [`push_screen_wait`](Self::push_screen_wait) onto the stack of `mode`
    /// (Python `push_screen_wait(screen, mode=mode)`); see
    /// [`push_screen_to_mode`](Self::push_screen_to_mode). Pushing to an
    /// inactive mode does not show the screen until the app switches to it.
    ///
    /// # Errors
    ///
    /// As [`push_screen_wait`](Self::push_screen_wait), plus
    /// [`PushScreenWaitError::UnknownMode`] when `mode` has no screen stack.
    pub fn push_screen_wait_to_mode(
        mode: &str,
        screen: Box<dyn crate::screen::Screen>,
    ) -> std::result::Result<crate::screen::ScreenResult, PushScreenWaitError> {
        tasks::push_screen_wait_in(screen, Some(mode.to_string()))
    }

    /// Typed `query_one` upgrade: selector must match exactly one node whose
    /// concrete type is `W`.
    ///
    /// Typed wrapper over the same arena access as `with_widget_mut_as`;
    /// for imperative widget APIs. Application state belongs in reactive
    /// fields/signals (RA-3).
    pub fn query_one_typed<W: Widget>(&self, selector: &str) -> std::result::Result<crate::handle::Handle<W>, QueryError> {
        let node_id = self.query_one(selector)?;
        self.typed_handle::<W>(node_id)
    }

    /// Checked typed upgrade of a NodeId in the active tree.
    ///
    /// Typed wrapper over the same arena access as `with_widget_mut_as`;
    /// for one-off access to a `NodeId` from a message (e.g. `MessageEvent.sender`).
    pub fn typed_handle<W: Widget>(&self, node_id: NodeId) -> std::result::Result<crate::handle::Handle<W>, QueryError> {
        let tree = self.active_widget_tree().ok_or(QueryError::Unmounted)?;
        crate::handle::Handle::<W>::resolve(tree, node_id)
    }

    /// Mount a widget as a direct child of the active tree root and return a
    /// typed handle to it (typed twin of `App::mount`, src/runtime/mod.rs:882).
    pub fn mount_typed<W: Widget>(&mut self, widget: W) -> std::result::Result<crate::handle::Handle<W>, QueryError> {
        let node_id = self.mount(widget).map_err(|_| QueryError::Unmounted)?;
        let tree = self.active_widget_tree().ok_or(QueryError::Unmounted)?;
        Ok(crate::handle::Handle::new(node_id, tree.tree_id()))
    }

    /// Plumbing for `Handle::read` (active_widget_tree is pub(super)).
    pub(crate) fn handle_read<W: Widget, R>(
        &self,
        handle: crate::handle::Handle<W>,
        f: impl FnOnce(&W) -> R,
    ) -> std::result::Result<R, QueryError> {
        let tree = self.active_widget_tree().ok_or(QueryError::Unmounted)?;
        handle.read_in(tree, f)
    }

    /// Plumbing for `Handle::update`: tree-level update (enqueues the reactive
    /// entry) + automatic subtree repaint via the same path as
    /// `DomQueryMut::refresh` (src/runtime/mod.rs:415).
    ///
    /// Class changes the closure records through its `ReactiveCtx`
    /// (`ctx.set_class(..)`) are drained with the enqueued reactive entry by the
    /// shared flush (`process_reactive_entries_for_node`), so no separate class-op
    /// drain is needed here (the former widget-staged class-op hook is retired).
    pub(crate) fn handle_update<W: Widget, R>(
        &mut self,
        handle: crate::handle::Handle<W>,
        f: impl FnOnce(&mut W, &mut crate::reactive::ReactiveCtx) -> R,
    ) -> std::result::Result<R, QueryError> {
        let out = {
            let tree = self.active_widget_tree_mut().ok_or(QueryError::Unmounted)?;
            handle.update_in(tree, f)?
        };
        self.request_query_refresh(&[handle.node_id()]);
        Ok(out)
    }

    /// Plumbing for `Handle::is_mounted`.
    pub(crate) fn handle_is_mounted<W: Widget>(&self, handle: crate::handle::Handle<W>) -> bool {
        self.active_widget_tree()
            .map(|tree| handle.is_mounted_in(tree))
            .unwrap_or(false)
    }

    /// Build the arena-based widget tree by extracting children from the root widget.
    ///
    /// Uses `compose()` to recursively move children out of
    /// containers and into the arena tree. After building, the tree is stored
    /// in `self.widget_tree` and tree mode becomes active.
    ///
    /// Also processes `compose()` declarations for any widget that provides them.
    pub(crate) fn build_widget_tree(&mut self, root: &mut dyn Widget) {
        // A rebuilt tree reissues NodeIds from scratch; surfaces captured for a
        // previous tree's like-numbered nodes must not leak into this one.
        render::clear_frozen_ancestor_bg_cache();
        let mut tree = WidgetTree::new();

        // Mount a synthetic root node that mirrors the real root widget.
        // We don't move the root widget into the tree — it stays as the
        // `&mut dyn Widget` parameter. The tree tracks structure only.
        let root_node_id = tree.set_root(Box::new(TreeStubWidget::from_widget(root)));

        // Materialize the root's children through the single ChildDecl mount
        // path (RA2.1): the root composes its children; each child's own subtree
        // recurses inside `mount_declarations` → `mount_child_decl`.
        let declarations = root.compose();
        Self::mount_declarations(&mut tree, root_node_id, declarations);

        Self::mount_system_tooltip(&mut tree, root_node_id);
        Self::mount_system_toast_rack(&mut tree, root_node_id);

        // Fire `on_mount()` on every freshly-mounted tree node (children that
        // were composed out of their parent widget into the arena tree). The
        // real root's `on_mount()` is driven separately by the caller, so the
        // synthetic root stub is skipped.
        tree.fire_mount_callbacks(root_node_id);
        self.widget_tree = Some(tree);
    }

    /// Recursively mount an already-extracted child widget and its descendants.
    /// Returns the `NodeId` of the newly mounted node.
    ///
    /// Thin wrapper over the unified [`mount_child_decl`](Self::mount_child_decl)
    /// recursion: a bare boxed widget is just a [`ChildDecl`] with no declared
    /// id/classes/handle-sink of its own.
    pub(crate) fn mount_extracted_recursive(
        tree: &mut WidgetTree,
        parent: NodeId,
        widget: Box<dyn Widget>,
    ) -> NodeId {
        Self::mount_child_decl(tree, parent, ChildDecl::new(widget))
    }

    /// The single arena mount recursion (RA2.1).
    ///
    /// Every child that enters the tree — whether it arrived as a `ChildDecl`
    /// from `compose()`, an explicit `with_compose(..)` declaration, or a boxed
    /// widget drained through the migration-period `compose()`
    /// bridge — flows through here. This is the single point where a widget's
    /// declared children become arena nodes. Returns the mounted node's id (the
    /// inner id when a transparent wrapper collapses out).
    ///
    /// # Recompose invariant (RA2.1 trap 1)
    ///
    /// A node that requests recompose (`ctx.request_recompose()`) MUST have a
    /// generative, state-pure `compose()` that rebuilds its whole subtree from
    /// scratch on every call. Plain containers must NEVER self-request recompose:
    /// their children are drained once at initial mount and thereafter live in
    /// the arena, so a re-drain would yield nothing and silently delete them.
    /// [`recompose_node_subtree`](crate::runtime::event_loop::recompose_node_subtree)
    /// enforces this with a debug diagnostic (a node whose recompose produced no
    /// children while it still had some is the vanish bug).
    fn mount_child_decl(tree: &mut WidgetTree, parent: NodeId, decl: ChildDecl) -> NodeId {
        let ChildDecl {
            builder,
            children: decl_children,
            id,
            classes,
            handle_sink,
        } = decl;
        let WidgetBuilder::Ready(mut widget) = builder;
        // Propagate a `ChildDecl::with_id(..)` id into the widget's OWN seed
        // before mount, so widgets that cache it for id-bearing messages
        // (e.g. `Button` → `ButtonPressed.button_id`) resolve the id. The
        // node-record id is still applied below (covers all widgets). This
        // mirrors Python `Button(id="x")` where the widget owns its id.
        if id.is_some() {
            widget.set_seed_css_id(id.clone());
        }
        if !classes.is_empty() {
            widget.set_seed_classes(classes.clone());
        }
        // (The transparent-wrapper elision pass was removed with `Node`: identity
        // now always rides the widget's OWN seed — `Widget::id()/.class()` — so
        // there is no wrapper node to collapse. This is the "always-fold" end
        // state: a classed leaf like `Static::new(..).class("box")` carries the
        // class on its own node, never a separate wrapper.)

        // A widget's own children come solely from `compose(&mut self)` (RA2.1).
        let child_compose = widget.compose();

        let node_id = tree.mount(parent, widget);
        // Fire the decl's handle sink if one was set via HandleSlot::bind.
        if let Some(sink) = handle_sink {
            sink(node_id, tree.tree_id());
        }
        // Apply CSS id/classes from the declaration via the tree after mount.
        if let Some(id_str) = &id {
            tree.set_css_id(node_id, Some(id_str.clone()));
        }
        for class in &classes {
            tree.add_class(node_id, class);
        }
        // Explicit child declarations carried on this decl first, then the
        // widget's own composed subtree.
        if !decl_children.is_empty() {
            Self::mount_declarations(tree, node_id, decl_children);
        }
        if !child_compose.is_empty() {
            Self::mount_declarations(tree, node_id, child_compose);
        }

        node_id
    }

    /// Recursively mount `ChildDecl` declarations into the tree under `parent`.
    /// Fires handle sinks recorded on declarations via `HandleSlot::bind`.
    ///
    /// Thin loop over the unified [`mount_child_decl`](Self::mount_child_decl)
    /// recursion.
    pub(crate) fn mount_declarations(
        tree: &mut WidgetTree,
        parent: NodeId,
        declarations: Vec<ChildDecl>,
    ) {
        for decl in declarations {
            Self::mount_child_decl(tree, parent, decl);
        }
    }

    pub(crate) fn mount_system_tooltip(tree: &mut WidgetTree, root: NodeId) -> NodeId {
        let tooltip = Tooltip::system();
        let tooltip_id = tree.mount(root, Box::new(tooltip));
        tree.set_css_id(tooltip_id, Some(SYSTEM_TOOLTIP_STYLE_ID.to_string()));
        tree.set_runtime_display(tooltip_id, false);
        tooltip_id
    }

    /// Mount the per-screen system `ToastRack` as a direct child of `root`.
    ///
    /// Python mounts a `ToastRack(id="textual-toastrack")` on EVERY screen
    /// (`Screen._extend_compose`, `screen.py:1164`), so notifications always
    /// show on the current (top) screen. The Rust runtime mirrors that: this is
    /// called for the base app tree (`build_widget_tree`) and for every pushed
    /// screen tree (`ScreenStack::push_inner`). The rack starts `display: none`
    /// (its default CSS) on the `_toastrack` layer; `App::notify` →
    /// `refresh_toast_rack` syncs the store into the ACTIVE tree's rack, which
    /// toggles itself visible and mounts real `Toast` children.
    pub(crate) fn mount_system_toast_rack(tree: &mut WidgetTree, root: NodeId) -> NodeId {
        let rack = crate::widgets::ToastRack::new();
        let rack_id = tree.mount(root, Box::new(rack));
        tree.set_css_id(rack_id, Some(SYSTEM_TOAST_RACK_ID.to_string()));
        rack_id
    }

    pub(super) fn clipboard_message_sender() -> NodeId {
        Self::runtime_message_sender()
    }

    pub(super) fn runtime_message_sender() -> NodeId {
        // Runtime/system-synthesized messages use node id 0.
        node_id_from_ffi(0)
    }

    pub(super) fn clipboard_message_event(target: NodeId, text: String) -> MessageEvent {
        let sender = Self::clipboard_message_sender();
        MessageEvent::new(
            sender,
            crate::message::TextEditClipboardPaste { target, text },
        )
        .with_control(sender)
    }

    pub fn driver(&self) -> &TerminalDriver {
        &self.driver
    }

    pub fn set_debug_layout(&mut self, debug: DebugLayout) {
        self.debug_layout = debug;
    }

    pub fn enable_debug_layout(&mut self, enabled: bool) {
        self.debug_layout.enabled = enabled;
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Register (or replace) a named theme in the global catalog.
    ///
    /// Mirrors Python `App.register_theme`.
    ///
    /// Replacing the definition of the ACTIVE theme regenerates the live token
    /// map (the active palette changes), so it publishes
    /// [`App::theme_changed_signal`]. Registering any other theme does not.
    pub fn register_theme(&mut self, theme: crate::theme::NamedTheme) {
        let replaces_active = theme.name == self.theme_name;
        // Re-registering the ACTIVE theme may change its `ansi` flag; Python's
        // `native_ansi_color` reads `current_theme.ansi` live.
        if replaces_active && theme.ansi != self.theme_ansi {
            let native_before = self.native_ansi_color();
            self.theme_ansi = theme.ansi;
            if self.native_ansi_color() != native_before {
                self.invalidate_for_native_ansi_change();
            }
        }
        crate::theme::register_theme(theme);
        if replaces_active {
            self.publish_theme_changed();
        }
    }

    /// Names of all registered themes, sorted (Python `App.available_themes`).
    pub fn available_themes(&self) -> Vec<String> {
        crate::theme::available_theme_names()
    }

    /// The currently active theme name.
    pub fn theme_name(&self) -> &str {
        &self.theme_name
    }

    /// Whether the app is currently in dark mode (Python `App.dark`).
    ///
    /// Flipped by [`App::action_toggle_dark`] / `action_change_theme`. Exposed
    /// publicly so headless `Pilot` tests can assert a `toggle_dark` actually
    /// flipped the state, even when the rendered frame (e.g. a blank screen with
    /// default-styled chrome) shows no per-cell color change.
    pub fn is_dark(&self) -> bool {
        self.dark_mode
    }

    /// How many times a suspend-process action has been observed while headless.
    ///
    /// Under the `Pilot` harness `action_suspend_process` records the request
    /// (instead of sending a real `SIGTSTP`) so suspend-on-interaction demos can
    /// assert the trigger fired without suspending the test runner.
    pub fn headless_suspend_count(&self) -> u32 {
        self.headless_suspend_count
    }

    /// Activate a named theme by name (Python `App.theme = name`).
    ///
    /// Re-colors the UI by swapping the active design-token map and rebuilding
    /// the base surface Style. Returns `false` if no such theme is registered.
    pub fn set_theme_by_name(&mut self, name: &str) -> bool {
        if !crate::theme::set_active_theme(name) {
            return false;
        }
        let native_before = self.native_ansi_color();
        let named = crate::theme::get_theme(name);
        // Python publishes `theme_changed_signal` from the `theme` reactive's
        // watcher, which only fires when the value actually changes.
        let changed = self.theme_name != name;
        self.theme_name = name.to_string();
        self.dark_mode = named.as_ref().map(|t| t.dark).unwrap_or(true);
        // Python `native_ansi_color` reads `current_theme.ansi`, and
        // `_watch_theme` -> `_refresh_truecolor_filter` re-derives the
        // ANSI-to-truecolor filter from it on every theme switch.
        self.theme_ansi = named.map(|t| t.ansi).unwrap_or(false);
        if self.native_ansi_color() != native_before {
            self.invalidate_for_native_ansi_change();
        }
        self.rebuild_base_from_active_theme();
        self.refresh_css_for_theme();
        if changed {
            self.publish_theme_changed();
        }
        true
    }

    /// Re-resolve token-bearing stylesheets against the now-active theme.
    ///
    /// Color tokens (`$primary`/`$panel`/…) are resolved to concrete colours at
    /// CSS *parse* time, so the cached default + app stylesheets still hold the
    /// previous theme's colours after a switch. Re-parsing them re-resolves
    /// every token against the new active theme — the Rust analogue of Python
    /// `App.refresh_css` re-applying the design tokens (`_watch_theme`).
    fn refresh_css_for_theme(&mut self) {
        self.default_stylesheet = default_widget_stylesheet();
        if let Some(source) = self.stylesheet_source.clone() {
            self.stylesheet = StyleSheet::parse(&source);
        }
    }

    /// Rebuild the runtime base Style (`$background`/`$foreground`) from the
    /// active theme's tokens.
    fn rebuild_base_from_active_theme(&mut self) {
        let mut base = crate::style::Style::new();
        if let Some(bg) = crate::style::parse_color_like("$background") {
            base = base.bg(bg);
        }
        if let Some(fg) = crate::style::parse_color_like("$foreground") {
            base = base.fg(fg);
        }
        self.theme = Theme::new().base(base);
    }

    /// Set the ordered list of theme names cycled by `action_cycle_theme`.
    ///
    /// Mirrors the Python pattern `THEMES = cycle([...])` + `action_cycle_theme`.
    pub fn set_theme_cycle<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.theme_cycle = names.into_iter().map(Into::into).collect();
        self.theme_cycle_index = 0;
    }

    /// Advance to the next theme in the configured cycle (Python
    /// `action_cycle_theme` over `cycle([...])`). Returns `true` if the theme
    /// changed.
    pub fn cycle_theme(&mut self) -> bool {
        if self.theme_cycle.is_empty() {
            return false;
        }
        let name = self.theme_cycle[self.theme_cycle_index % self.theme_cycle.len()].clone();
        self.theme_cycle_index = (self.theme_cycle_index + 1) % self.theme_cycle.len();
        self.set_theme_by_name(&name)
    }

    /// Action handler bound to e.g. `ctrl+t` for theme cycling.
    pub fn action_cycle_theme(&mut self) -> bool {
        self.cycle_theme()
    }

    pub fn binding_hints(&self) -> Vec<BindingHint> {
        let mut out = Vec::new();
        for quit in &self.quit_keys {
            out.push(
                BindingHint::new(quit.display_key(), "Quit application")
                    .hidden(true)
                    .with_namespace("app")
                    .with_priority(true)
                    .with_system(true),
            );
        }
        for (bind, action) in self.action_map.entries() {
            out.push(
                BindingHint::new(bind.display_key(), action.description())
                    .hidden(true)
                    .with_namespace("screen")
                    .with_system(true),
            );
        }
        out.extend(
            self.custom_binding_hints
                .iter()
                .map(|entry| entry.hint.clone()),
        );
        if let Some(entry) = &self.command_palette_hint {
            out.push(entry.hint.clone());
        }

        self.normalize_binding_hints(out)
    }

    pub(super) fn normalize_binding_hints(&self, out: Vec<BindingHint>) -> Vec<BindingHint> {
        let mut unique = BTreeSet::new();
        let mut deduped = Vec::new();
        for entry in out {
            let key = (
                entry.key.clone(),
                entry.description.clone(),
                entry.tooltip.clone(),
                entry.namespace.clone(),
                entry.show,
                entry.key_display.clone(),
                entry.group.clone(),
                entry.priority,
                entry.system,
                entry.action_name.clone(),
                entry.action_parameters.clone(),
                entry.enabled,
            );
            if unique.insert(key) {
                deduped.push(entry);
            }
        }

        deduped
    }

    pub fn set_command_palette_hint(&mut self, enabled: bool) {
        if enabled {
            if self.command_palette_hint.is_none() {
                self.command_palette_hint = Some(BindingHintEntry {
                    key: KeyBind::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                    hint: BindingHint::new("ctrl+p", "palette")
                        .with_key_display("^p")
                        .with_tooltip("Open command palette")
                        .with_namespace("app")
                        .with_group("command_palette")
                        .with_priority(false),
                });
            }
        } else {
            self.command_palette_hint = None;
        }
    }

    pub fn set_command_palette_binding(
        &mut self,
        key: KeyBind,
        key_display: impl Into<String>,
        description: impl Into<String>,
    ) {
        self.command_palette_hint = Some(BindingHintEntry {
            key,
            hint: BindingHint::new(key.display_key(), description.into())
                .with_key_display(key_display.into())
                .with_namespace("app")
                .with_group("command_palette")
                .with_priority(false),
        });
    }

    pub fn add_binding_hint(&mut self, key: KeyBind, description: impl Into<String>) {
        self.add_binding_hint_with_options(key, BindingHint::new(key.display_key(), description));
    }

    pub fn add_binding_hint_with_options(&mut self, key: KeyBind, mut hint: BindingHint) {
        if hint.key.is_empty() {
            hint.key = key.display_key();
        }
        self.custom_binding_hints.retain(|existing| {
            !(existing.key == key && existing.hint.description == hint.description)
        });
        self.custom_binding_hints
            .push(BindingHintEntry { key, hint });
    }

    pub fn add_hidden_binding_hint(&mut self, key: KeyBind, description: impl Into<String>) {
        self.add_binding_hint_with_options(
            key,
            BindingHint::new(key.display_key(), description).hidden(true),
        );
    }

    pub fn clear_binding_hints(&mut self) {
        self.custom_binding_hints.clear();
    }

    pub fn remove_binding_hint(&mut self, key: KeyBind, description: &str) -> bool {
        let before = self.custom_binding_hints.len();
        self.custom_binding_hints
            .retain(|entry| !(entry.key == key && entry.hint.description == description));
        self.custom_binding_hints.len() != before
    }

    pub fn visible_binding_hints(&self) -> Vec<BindingHint> {
        self.binding_hints()
            .into_iter()
            .filter(|hint| hint.show)
            .collect()
    }

    /// Register the `check_action` callback. Called by `TextualAppAdapter` during
    /// initialization to forward `check_action` calls to the app's trait method.
    #[allow(clippy::type_complexity)]
    pub fn set_check_action_fn(
        &mut self,
        f: Arc<dyn Fn(&str, &[crate::action::ActionArgument]) -> Option<bool> + Send + Sync>,
    ) {
        self.check_action_fn = Some(f);
    }

    /// Force re-evaluation of `check_action` for all current bindings.
    ///
    /// Clears the cached binding hints so the next `dispatch_binding_hints_changed()`
    /// call detects a change and re-broadcasts to the Footer. Mirrors Python
    /// Textual's `App.refresh_bindings()`.
    pub fn refresh_bindings(&mut self) {
        self.last_binding_hints.clear();
        self.last_binding_hint_sources.clear();
    }

    /// Set the keymap, a mapping of binding IDs to key strings (Python
    /// `App.set_keymap`).
    ///
    /// Bindings in the keymap are used to override default key bindings: a
    /// binding whose [`BindingDecl::id`](crate::widgets::BindingDecl) is
    /// present in the keymap has its key string replaced with the keymap
    /// value. Values are normalized at store time (`"?,space"` is stored as
    /// `"question_mark,space"`), and the binding hints are refreshed so the
    /// Footer/help surfaces rebroadcast.
    pub fn set_keymap<K, V>(&mut self, keymap: impl IntoIterator<Item = (K, V)>)
    where
        K: Into<String>,
        V: AsRef<str>,
    {
        self.keymap = keymap
            .into_iter()
            .map(|(id, keys)| (id.into(), crate::keys::normalize_key_list(keys.as_ref())))
            .collect();
        self.refresh_bindings();
    }

    /// Update the keymap, merging with the existing one (Python
    /// `App.update_keymap`). If a binding ID exists in both, the argument
    /// takes precedence. Values are normalized like [`App::set_keymap`].
    pub fn update_keymap<K, V>(&mut self, keymap: impl IntoIterator<Item = (K, V)>)
    where
        K: Into<String>,
        V: AsRef<str>,
    {
        for (id, keys) in keymap {
            self.keymap
                .insert(id.into(), crate::keys::normalize_key_list(keys.as_ref()));
        }
        self.refresh_bindings();
    }

    /// The current keymap (normalized values), for introspection and tests.
    pub fn keymap(&self) -> &crate::bindings::Keymap {
        &self.keymap
    }

    /// Register the bindings-clash callback (mirrors [`App::set_check_action_fn`]).
    /// Called by `TextualAppAdapter` during initialization to forward keymap
    /// clash reports to the app's `TextualApp::handle_bindings_clash` method.
    #[allow(clippy::type_complexity)]
    pub fn set_bindings_clash_fn(
        &mut self,
        f: Arc<dyn Fn(&[routing::BindingClash]) + Send + Sync>,
    ) {
        self.bindings_clash_fn = Some(f);
    }

    /// Deliver keymap clash reports collected by a key-dispatch chain walk to
    /// the registered callback, if any. Called AFTER the tree borrow of the
    /// walk ends (the callback re-enters user code, which must never run under
    /// a live tree borrow). No-op when `clashes` is empty.
    pub(super) fn deliver_binding_clashes(&self, clashes: &[routing::BindingClash]) {
        if clashes.is_empty() {
            return;
        }
        if let Some(clash_fn) = &self.bindings_clash_fn {
            clash_fn(clashes);
        }
    }

    /// Apply `check_action` results to a set of binding hints.
    ///
    /// For each hint with an `action` field, calls the registered `check_action_fn`
    /// and updates the `enabled` field accordingly.
    pub(super) fn apply_check_action(&self, hints: &mut [BindingHint]) {
        let Some(check_fn) = &self.check_action_fn else {
            return;
        };
        for hint in hints.iter_mut() {
            if let Some(action_name) = &hint.action_name {
                hint.enabled = check_fn(action_name, &hint.action_parameters);
            } else if let Some(action) = &hint.action {
                hint.enabled = check_fn(action, &[]);
            }
        }
    }

    pub fn set_quit_keys(&mut self, quit_keys: Vec<KeyBind>) {
        self.quit_keys = quit_keys;
    }

    pub fn clear_quit_keys(&mut self) {
        self.quit_keys.clear();
    }

    pub fn notify(
        &mut self,
        message: impl Into<String>,
        title: impl Into<String>,
        severity: ToastSeverity,
        timeout: Option<Duration>,
    ) {
        let timeout = timeout.unwrap_or(DEFAULT_NOTIFICATION_TIMEOUT);
        self.notification_id_counter += 1;
        let id = self.notification_id_counter;
        self.notifications
            .push(AppNotification::new(id, title, message, severity, timeout));
        self.notifications_dirty = true;
    }

    /// Remove the notification with the given id from the store (Python
    /// `App._unnotify`). Invoked by the runtime when it intercepts a
    /// [`NotificationExpired`](crate::message::NotificationExpired) message posted
    /// by an elapsed rack timer or a toast click. Marks the store dirty so the
    /// event loop re-syncs the rack (unmounting the toast node).
    pub(crate) fn remove_notification(&mut self, id: u64) {
        let before = self.notifications.len();
        self.notifications.retain(|note| note.id != id);
        if self.notifications.len() != before {
            self.notifications_dirty = true;
        }
    }

    /// Push the current notification store into the docked `ToastRack` node and
    /// let it reconcile (register/stop auto-dismiss timers + recompose its toast
    /// children). No-op when there is no rack yet (e.g. `notify` called before the
    /// tree is built — the rack seeds itself on the next dirty sweep once mounted)
    /// or when the store is not dirty.
    ///
    /// Targets the ACTIVE tree's rack (Python `App._refresh_notifications`
    /// resolving `self.screen`'s rack, `app.py:4596-4612`): every screen tree
    /// carries its own system rack (`mount_system_toast_rack`), so a toast
    /// posted while a modal/pushed screen is up mounts on THAT screen's rack and
    /// renders above it. Screen transitions mark the store dirty
    /// (`mark_notifications_for_resync`) so the newly-active rack re-syncs, the
    /// way Python re-shows notifications on `ScreenResume`.
    ///
    /// Returns `true` when a sync actually ran (rack found + store consumed), so
    /// the headless pump can count it as progress. Returns `false` (leaving the
    /// dirty flag set) when there is no rack yet, so a later sweep retries once
    /// the rack mounts.
    pub(crate) fn refresh_toast_rack(&mut self) -> bool {
        if !self.notifications_dirty {
            return false;
        }
        let Some(rack_id) = self.active_toast_rack_node() else {
            // No rack mounted yet — keep the store dirty so a later sweep (after
            // the rack mounts) picks the notifications up.
            return false;
        };
        self.notifications_dirty = false;

        let snapshot: Vec<crate::widgets::NotificationSnapshot> = self
            .notifications
            .iter()
            .map(|note| crate::widgets::NotificationSnapshot {
                id: note.id,
                title: note.title.clone(),
                message: note.message.clone(),
                severity: note.severity,
                timeout: note.timeout,
            })
            .collect();

        let mut pending = crate::runtime::types::PendingInvalidation::default();
        self.run_on_node_widget_r(
            rack_id,
            |widget, ctx| {
                if let Some(rack) =
                    (widget as &mut dyn std::any::Any).downcast_mut::<crate::widgets::ToastRack>()
                {
                    rack.sync(snapshot, ctx);
                }
            },
            &mut pending,
        );
        true
    }

    /// The node id of the ACTIVE tree's system `ToastRack` (top screen tree when
    /// a screen is pushed, otherwise the base app tree — every tree mounts one
    /// via [`Self::mount_system_toast_rack`]). This is the rack `refresh_toast_rack`
    /// syncs, so toasts always land on the current (top) screen, matching Python's
    /// `App._refresh_notifications` → `self.screen.get_child_by_type(ToastRack)`.
    fn active_toast_rack_node(&self) -> Option<NodeId> {
        let tree = self.active_widget_tree()?;
        let root = tree.root()?;
        tree.walk_depth_first(root).into_iter().find(|&id| {
            tree.get(id)
                .map(|node| node.widget.style_type() == "ToastRack")
                .unwrap_or(false)
        })
    }

    /// Mark the notification store dirty after a screen-stack transition so the
    /// event loop re-syncs the newly-active tree's `ToastRack` (Python re-shows
    /// notifications on `ScreenResume` via `App._refresh_notifications`,
    /// `screen.py:1465-1472`). No-op when there are no live notifications.
    fn mark_notifications_for_resync(&mut self) {
        if !self.notifications.is_empty() {
            self.notifications_dirty = true;
        }
    }

    fn notify_help_quit(&mut self) {
        let key = self
            .quit_keys
            .iter()
            .find(|bind| {
                bind.modifiers.contains(KeyModifiers::CONTROL)
                    || bind.modifiers.contains(KeyModifiers::SUPER)
            })
            .or_else(|| self.quit_keys.first())
            .map(|bind| bind.key_name())
            .unwrap_or_else(|| "ctrl+q".to_string());
        self.notify(
            format!("Press [b]{key}[/b] to quit the app"),
            "Do you want to quit?",
            ToastSeverity::Information,
            Some(DEFAULT_NOTIFICATION_TIMEOUT),
        );
    }

    fn dispatch_screen_lifecycle_event(&mut self, event: Event) {
        // App-level lifecycle messages target the runtime root tree.
        // ScreenStack handles per-screen suspend/resume through Screen hooks.
        let Some(tree) = self.widget_tree.as_mut() else {
            return;
        };
        if tree.root().is_none() {
            return;
        }
        let focused = routing::focused_node_id_tree(tree);
        let _ = routing::dispatch_event_tree(tree, focused, &event);
    }

    pub fn set_stylesheet(&mut self, stylesheet: StyleSheet) {
        self.stylesheet = stylesheet;
        // A pre-parsed sheet has no source to re-resolve tokens from on a theme
        // switch; clear any stale source so we don't re-parse the wrong CSS.
        self.stylesheet_source = None;
    }

    pub fn stylesheet_mut(&mut self) -> &mut StyleSheet {
        // Direct mutation bypasses the source cache; drop it to stay consistent.
        self.stylesheet_source = None;
        &mut self.stylesheet
    }

    pub fn load_stylesheet(&mut self, css: &str) {
        self.stylesheet = StyleSheet::parse(css);
        self.stylesheet_source = Some(css.to_string());
    }

    pub fn load_stylesheet_file(&mut self, path: impl Into<PathBuf>) -> Result<()> {
        let path = path.into();
        let css = fs::read_to_string(&path)?;
        self.stylesheet = StyleSheet::parse(&css);
        self.stylesheet_source = Some(css);
        Ok(())
    }

    pub fn watch_stylesheet(&mut self, path: impl Into<PathBuf>, interval: Duration) -> Result<()> {
        let path = path.into();
        let css = fs::read_to_string(&path)?;
        self.stylesheet = StyleSheet::parse(&css);
        self.stylesheet_source = Some(css.clone());
        let last_modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        self.stylesheet_watch = Some(StylesheetWatcher {
            path,
            last_modified,
            last_css: css,
            interval: interval.max(Duration::from_millis(50)),
            last_checked: Instant::now(),
        });
        Ok(())
    }

    pub fn bind_key(&mut self, key: KeyBind, action: crate::event::Action) {
        self.action_map.bind(key, action);
    }

    pub fn start(&mut self) -> Result<()> {
        self.last_focused_on_app_blur = None;
        self.last_binding_hints.clear();
        self.last_binding_hint_sources.clear();
        self.last_focused_help_source = None;
        self.last_focused_help_markup = None;
        if self.headless {
            // Headless: no real terminal lifecycle. Pin the virtual size and
            // size the in-memory frame buffer so the loop can render.
            self.refresh_size()?;
            return Ok(());
        }
        self.driver.start()?;
        self.refresh_size()?;
        debug_render(&format!("[app] sync_output={}", self.sync_output));
        debug_render(&format!(
            "[app] pointer_shapes_enabled={}",
            self.driver.options().enable_pointer_shapes
        ));
        // Ensure we start in a known state.
        self.set_pointer_shape(PointerShape::Default)?;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        if self.headless {
            return Ok(());
        }
        Ok(self.driver.stop()?)
    }

    pub fn stop(&mut self) {
        self.running = false;
    }

    /// Push a screen onto the screen stack.
    ///
    /// Suspends the currently active screen (if any) and mounts the new one.
    /// To push onto an inactive mode's stack, use
    /// [`push_screen_to_mode`](Self::push_screen_to_mode).
    pub fn push_screen(&mut self, screen: Box<dyn crate::screen::Screen>) {
        self.push_screen_active(screen, None);
        self.publish_active_screen_change();
    }

    /// Push onto the active stack without publishing `screen_change_signal`
    /// (shared by `push_screen`, `push_screen_with_callback` and the
    /// single-publish `action_switch_screen`).
    pub(super) fn push_screen_active(
        &mut self,
        screen: Box<dyn crate::screen::Screen>,
        callback: Option<crate::screen::ScreenResultCallback>,
    ) {
        self.dispatch_screen_lifecycle_event(Event::ScreenSuspend);
        match callback {
            Some(callback) => self.screen_stack.push_with_callback(screen, callback),
            None => self.screen_stack.push(screen),
        }
        self.honor_screen_auto_focus();
        // The active tree changed; force a relayout + full repaint, and re-sync
        // live notifications onto the new screen's own ToastRack.
        self.pending_force_relayout = true;
        self.mark_notifications_for_resync();
    }

    /// Push a system modal screen (e.g. the command palette) from the
    /// action/message path.
    ///
    /// The runtime owns the screen stack, so a system-initiated push of an
    /// arbitrary boxed screen is a small internal hook rather than a new public
    /// command class (mirrors Python `App.action_command_palette` pushing
    /// `CommandPalette()`, `app.py:4703-4706`). Guarded against re-entrancy: a
    /// second push of a screen whose `name()` already sits on top is a no-op, so
    /// a repeated `ctrl+p` does not stack duplicate palettes (Python
    /// `command.py:736-746`). A *different* system modal (e.g. a dialog opened
    /// from within a screen) still stacks normally.
    ///
    /// Returns `true` if a screen was pushed, `false` if the guard suppressed it.
    //
    // The live `ctrl+p` consumer (constructing and pushing the real
    // `CommandPaletteScreen`) lands with the Wave 1 palette rebuild; this Wave 0
    // hook is exercised by the pilot regression test today.
    #[allow(dead_code)]
    pub(crate) fn push_system_modal_screen(
        &mut self,
        screen: Box<dyn crate::screen::Screen>,
    ) -> bool {
        if self.screen_stack.top_screen_name().as_deref() == Some(screen.name()) {
            return false;
        }
        self.push_screen(screen);
        true
    }

    /// Focus the node targeted by the active screen's `auto_focus()` selector,
    /// falling back to the first focusable node.
    ///
    /// Mirrors Python `Screen.AUTO_FOCUS`: a screen may name a specific widget
    /// (e.g. the command palette's `CommandInput`) to receive focus on push;
    /// when it names nothing (the `"*"` default) or the selector matches no
    /// node, the runtime focuses the first focusable node in the screen tree.
    fn honor_screen_auto_focus(&mut self) {
        if let Some(selector) = self
            .screen_stack
            .active_auto_focus()
            .filter(|s| !s.is_empty())
            && let Ok(target) = self.query_one(&selector)
            && self.focus_specific_node_in_active_tree(target)
        {
            return;
        }
        let _ = self.focus_first_in_active_tree();
    }

    /// Focus a specific focusable node in the active screen tree, mirroring
    /// [`Self::focus_first_in_active_tree`]'s direct focus-state handling (no
    /// `is_displayed` gate, which is not yet resolved at push time before the
    /// first layout pass). Returns `false` if the node is missing or not
    /// focusable so the caller can fall back to first-focus.
    fn focus_specific_node_in_active_tree(&mut self, target: NodeId) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        if !tree.contains(target) {
            return false;
        }
        let focusable = tree
            .get(target)
            .map(|node| node.widget.focusable())
            .unwrap_or(false);
        if !focusable {
            return false;
        }
        let current = focused_node_id_tree(tree);
        if current == Some(target) {
            return true;
        }
        if let Some(current) = current {
            tree.set_focus_state(current, false);
        }
        tree.set_focus_state(target, true);
        true
    }

    /// Push a screen onto the screen stack with a result callback.
    ///
    /// The callback is invoked with the `ScreenResult` when the screen is
    /// popped (either via `pop_screen()` or via `dismiss_screen()`).
    pub fn push_screen_with_callback(
        &mut self,
        screen: Box<dyn crate::screen::Screen>,
        callback: crate::screen::ScreenResultCallback,
    ) {
        self.push_screen_active(screen, Some(callback));
        self.publish_active_screen_change();
    }

    /// Dismiss the topmost screen with an optional result value.
    ///
    /// Sets the pending result and then pops the screen. If the screen was
    /// pushed with a callback, the callback is invoked with the result.
    /// If the popped screen was a mode's base screen, the app returns to the
    /// default mode. To dismiss a screen that is not the active top (below the
    /// top, or in an inactive mode), use
    /// [`dismiss_screen_on`](Self::dismiss_screen_on).
    pub fn dismiss_screen(&mut self, result: crate::screen::ScreenResult) -> bool {
        if !self.screen_stack.dismiss(result) {
            return false;
        }
        if let Some((_screen, _result, mode_name)) = self.screen_stack.pop() {
            self.after_active_pop(mode_name.is_some());
        }
        true
    }

    /// Pop the topmost screen from the screen stack.
    ///
    /// Unmounts the popped screen and resumes the one below (if any).
    /// If the popped screen was a mode's base screen, the app returns to the
    /// default mode. Returns `None` if the stack is empty.
    pub fn pop_screen(&mut self) -> Option<crate::screen::ScreenResult> {
        let (result, left_mode) = self.pop_screen_active()?;
        self.publish_after_active_pop(left_mode);
        Some(result)
    }

    /// Pop the active stack's top without publishing signals (shared by
    /// `pop_screen` and the single-publish `action_switch_screen`). The flag
    /// reports whether popping a mode's base screen returned the app to the
    /// default mode.
    pub(super) fn pop_screen_active(&mut self) -> Option<(crate::screen::ScreenResult, bool)> {
        let (_screen, result, mode_name) = self.screen_stack.pop()?;
        let left_mode = mode_name.is_some();
        self.after_active_pop_quiet(left_mode);
        Some((result, left_mode))
    }

    /// Shared tail of an active-stack pop: return to the default mode when a
    /// mode's base screen was popped, resume, and publish the changes.
    fn after_active_pop(&mut self, popped_mode_base: bool) {
        self.after_active_pop_quiet(popped_mode_base);
        self.publish_after_active_pop(popped_mode_base);
    }

    fn after_active_pop_quiet(&mut self, popped_mode_base: bool) {
        if popped_mode_base {
            // The mode's stack is now empty: fall back to the default mode's
            // (parked) stack, so the app shows its own compose tree again.
            self.return_to_default_mode();
        }
        self.dispatch_screen_lifecycle_event(Event::ScreenResume);
        // The active tree changed; force a relayout + full repaint, and re-sync
        // live notifications onto the resumed tree's ToastRack.
        self.pending_force_relayout = true;
        self.mark_notifications_for_resync();
    }

    /// Publish the signals of an active-stack pop (Python `pop_screen`
    /// publishes `screen_change_signal`; leaving a mode also changes it).
    pub(super) fn publish_after_active_pop(&mut self, left_mode: bool) {
        if left_mode {
            self.publish_signal(|s| &mut s.mode_change, DEFAULT_MODE.to_string());
        }
        self.publish_active_screen_change();
    }

    /// Number of screens on the stack.
    pub fn screen_count(&self) -> usize {
        self.screen_stack.len()
    }

    /// Get the title from the active screen (if it defines one).
    pub fn active_screen_title(&self) -> Option<String> {
        self.screen_stack.active_title()
    }

    /// Get the sub-title from the active screen (if it defines one).
    pub fn active_screen_sub_title(&self) -> Option<String> {
        self.screen_stack.active_sub_title()
    }

    // -----------------------------------------------------------------
    // Mode system
    // -----------------------------------------------------------------

    /// Register a named mode with a screen factory function.
    ///
    /// The first `switch_mode(name)` calls the factory to create the mode's
    /// base screen and starts the mode's own screen stack. This follows the
    /// Python Textual MODES pattern where each mode maps to a screen factory.
    ///
    /// # Example
    /// ```ignore
    /// app.add_mode("help", || Box::new(HelpScreen::new()));
    /// app.add_mode("settings", || Box::new(SettingsScreen::new()));
    /// ```
    pub fn add_mode(
        &mut self,
        name: impl Into<String>,
        factory: impl Fn() -> Box<dyn crate::screen::Screen> + Send + Sync + 'static,
    ) {
        self.modes.insert(name.into(), Box::new(factory));
    }

    /// Switch to a named mode.
    ///
    /// Python parity (`App.switch_mode`): every mode owns its own screen
    /// stack. The current mode's stack (with any screens pushed on it) is
    /// suspended and kept; the target mode's stack is resumed if it was
    /// visited before, otherwise it is created with the mode's base screen
    /// from its factory. Publishes `mode_change_signal` then
    /// `screen_change_signal`.
    ///
    /// Returns `true` if the mode was switched, `false` if the mode name is
    /// not registered or is already the current mode.
    pub fn switch_mode(&mut self, name: &str) -> bool {
        // No-op if already in the requested mode.
        if self.current_mode.as_deref() == Some(name) {
            return false;
        }

        // Verify the mode is registered.
        let Some(factory) = self.modes.get(name) else {
            return false;
        };

        // Create a first-visit base screen before parking the current stack,
        // so that if the factory panics the current mode is still intact.
        let new_screen = (!self.mode_stacks.contains_key(name)).then(factory);

        self.dispatch_screen_lifecycle_event(Event::ScreenSuspend);

        // Park the current mode's stack.
        let previous_mode = self.current_mode_name().to_string();
        let mut previous = std::mem::take(&mut self.screen_stack);
        previous.suspend_top();
        self.mode_stacks.insert(previous_mode, previous);

        // Resume the target mode's stack, or start it with its base screen.
        match new_screen {
            Some(screen) => self.screen_stack.push_mode(screen, name.to_string()),
            None => {
                self.screen_stack = self.mode_stacks.remove(name).unwrap_or_default();
                self.screen_stack.resume_top();
            }
        }
        self.current_mode = Some(name.to_string());
        if self
            .active_widget_tree()
            .is_some_and(|tree| focused_node_id_tree(tree).is_none())
        {
            self.honor_screen_auto_focus();
        }
        self.dispatch_screen_lifecycle_event(Event::ScreenResume);
        // The active tree changed; force a relayout + full repaint, and re-sync
        // live notifications onto the new mode screen's ToastRack.
        self.pending_force_relayout = true;
        self.mark_notifications_for_resync();
        self.publish_signal(|s| &mut s.mode_change, name.to_string());
        self.publish_active_screen_change();
        true
    }

    /// The name of the currently active mode, if any (`None` in the default
    /// mode).
    pub fn current_mode(&self) -> Option<&str> {
        self.current_mode.as_deref()
    }

    /// Returns the list of registered mode names.
    pub fn mode_names(&self) -> Vec<&str> {
        self.modes.keys().map(|s| s.as_str()).collect()
    }

    /// Remove a registered mode by name.
    ///
    /// The mode's screen stack is discarded (its screens are unmounted
    /// without invoking their result callbacks, as Python `remove_mode`
    /// removes them). If the removed mode is the current mode the app returns
    /// to the default mode (Python raises `ActiveModeError` instead; the
    /// pre-existing Rust behavior is kept).
    ///
    /// Returns `true` if the mode existed and was removed.
    pub fn remove_mode(&mut self, name: &str) -> bool {
        if self.modes.remove(name).is_none() {
            return false;
        }
        if self.current_mode.as_deref() == Some(name) {
            std::mem::take(&mut self.screen_stack).discard_all();
            self.return_to_default_mode();
            self.dispatch_screen_lifecycle_event(Event::ScreenResume);
            self.pending_force_relayout = true;
            // Re-sync live notifications onto the resumed tree's ToastRack.
            self.mark_notifications_for_resync();
            self.publish_signal(|s| &mut s.mode_change, DEFAULT_MODE.to_string());
            self.publish_active_screen_change();
        } else if let Some(stack) = self.mode_stacks.remove(name) {
            stack.discard_all();
        }
        true
    }

    /// Run the CSS-layout pass on the arena tree (if present).
    ///
    pub async fn run(&mut self) -> Result<()> {
        if !self.running {
            return Err(Error::RuntimeStopped);
        }
        // Placeholder event loop; real driver + frame diff will live here.
        self.start()?;
        Ok(())
    }

    fn update_hover_from_frame(&mut self, x: u16, y: u16, root: &mut dyn Widget) -> bool {
        let x = x as usize;
        let y = y as usize;
        if x >= self.frame.width || y >= self.frame.height {
            return false;
        }
        let hovered = self.widget_at_auto(x as u16, y as u16);

        let hovered_changed = hovered != self.hovered;
        if hovered_changed {
            debug_input(&format!(
                "[hover] screen=({}, {}) hovered {:?} -> {:?}",
                x,
                y,
                self.hovered.map(node_id_to_ffi),
                hovered.map(node_id_to_ffi)
            ));
            // Update hover state through the tree.
            if let Some(old_id) = self.hovered {
                if let Some(tree) = self.active_widget_tree_mut() {
                    tree.set_hover_state(old_id, false);
                }
            }
            if let Some(new_id) = hovered {
                if let Some(tree) = self.active_widget_tree_mut() {
                    tree.set_hover_state(new_id, true);
                }
            }
            self.hovered = hovered;
            let shape = self.pointer_shape_for_hover_auto(root, self.hovered);
            let _ = self.set_pointer_shape(shape);
        }

        // Forward updated coordinates so widgets can track intra-widget mouse position.
        let moved_changed = if let Some(id) = self.hovered {
            let (lx, ly) = self.content_local_coords_auto(id, x as u16, y as u16);
            self.call_on_mouse_move_auto(root, id, lx, ly, false)
        } else {
            // No hover target: forward through the real root widget so app
            // wrappers can still observe pointer movement outside widget hits.
            debug_input(&format!(
                "[hover] fallback root-move via real-root screen=({}, {})",
                x, y
            ));
            root.on_mouse_move(x as u16, y as u16)
        };

        hovered_changed || moved_changed
    }

    fn system_tooltip_node_id(&self) -> Option<NodeId> {
        let tree = self.active_widget_tree()?;
        let root = tree.root()?;
        tree.walk_depth_first(root).into_iter().find(|node_id| {
            tree.css_id(*node_id)
                .is_some_and(|id| id == SYSTEM_TOOLTIP_STYLE_ID)
        })
    }

    fn set_runtime_display_for_node(&mut self, node_id: NodeId, visible: bool) -> bool {
        let Some(tree) = self.active_widget_tree_mut() else {
            return false;
        };
        let before = tree.get(node_id).map(|node| node.runtime_display);
        if before == Some(visible) {
            return false;
        }
        tree.set_runtime_display(node_id, visible);
        true
    }

    fn hover_tooltip_owner_candidates(&self) -> Vec<NodeId> {
        let Some(hovered) = self.hovered else {
            return Vec::new();
        };
        let Some(tree) = self.active_widget_tree() else {
            return Vec::new();
        };
        if !tree.contains(hovered) {
            return Vec::new();
        }
        let mut owners = vec![hovered];
        owners.extend(tree.ancestors(hovered));
        owners
    }

    fn tooltip_anchor_for_owner(
        &mut self,
        owner: NodeId,
        screen_x: u16,
        screen_y: u16,
    ) -> Option<(u16, u16)> {
        if let Some((anchor_local_x, anchor_local_y)) = self
            .with_widget_mut(owner, |widget| widget.tooltip_anchor())
            .flatten()
        {
            let (cursor_local_x, cursor_local_y) =
                self.content_local_coords_auto(owner, screen_x, screen_y);
            let origin_x = i32::from(screen_x) - i32::from(cursor_local_x);
            let origin_y = i32::from(screen_y) - i32::from(cursor_local_y);
            let anchor_x =
                (origin_x + i32::from(anchor_local_x)).clamp(0, i32::from(u16::MAX)) as u16;
            let anchor_y =
                (origin_y + i32::from(anchor_local_y)).clamp(0, i32::from(u16::MAX)) as u16;
            return Some((anchor_x, anchor_y));
        }

        let tree = self.active_widget_tree()?;
        let node = tree.get(owner)?;
        let rect = node.layout_rect;
        let width = i32::from(rect.width().max(1));
        let height = i32::from(rect.height().max(1));
        // Anchor is a screen position; clamp the (possibly off-viewport) center
        // back into the non-negative screen coordinate space.
        Some((
            (rect.x0 + width / 2).clamp(0, i32::from(u16::MAX)) as u16,
            (rect.y0 + height / 2).clamp(0, i32::from(u16::MAX)) as u16,
        ))
    }

    pub(super) fn update_hover_tooltip(&mut self, screen_x: u16, screen_y: u16) -> bool {
        let Some(tooltip_id) = self.system_tooltip_node_id() else {
            return false;
        };
        if self.hover_tooltips_suppressed() {
            return self.clear_hover_tooltip();
        }

        let owners = self.hover_tooltip_owner_candidates();
        let mut next: Option<(NodeId, String)> = None;
        for owner in owners {
            let text = self
                .with_widget_mut(owner, |widget| widget.tooltip())
                .flatten()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty());
            if let Some(text) = text {
                next = Some((owner, text));
                break;
            }
        }

        let mut changed = false;
        match next {
            Some((owner, text)) => {
                // Keep the anchor stable while the pointer stays over the same
                // owner (Python re-anchors only when the hover timer re-fires on
                // a new owner); re-anchor when the owner changes or the bubble
                // was hidden.
                let reanchor = self
                    .with_widget_mut_as::<Tooltip, _>(tooltip_id, |tooltip| {
                        !(tooltip.is_visible() && tooltip.system_owner() == Some(owner))
                    })
                    .unwrap_or(true);
                changed |= self
                    .with_widget_mut_as::<Tooltip, _>(tooltip_id, |tooltip| {
                        tooltip.apply_system_state(owner, text)
                    })
                    .unwrap_or(false);
                if reanchor {
                    // The anchor is the mouse-relative screen point to center the
                    // bubble on (Python `screen.absolute_offset = mouse_position`).
                    // It is stored as the node's `absolute_offset`; CSS
                    // `offset-x: -50%` + `margin` then position it and the
                    // `overlay: screen` paint pass constrains it into the frame.
                    let (anchor_x, anchor_y) = self
                        .tooltip_anchor_for_owner(owner, screen_x, screen_y)
                        .unwrap_or((0, 0));
                    if let Some(tree) = self.active_widget_tree_mut() {
                        changed |= tree.set_absolute_offset(
                            tooltip_id,
                            Some((i32::from(anchor_x), i32::from(anchor_y))),
                        );
                    }
                }
                changed |= self.set_runtime_display_for_node(tooltip_id, true);
            }
            None => {
                changed |= self
                    .with_widget_mut_as::<Tooltip, _>(tooltip_id, Tooltip::hide_system)
                    .unwrap_or(false);
                if let Some(tree) = self.active_widget_tree_mut() {
                    changed |= tree.set_absolute_offset(tooltip_id, None);
                }
                changed |= self.set_runtime_display_for_node(tooltip_id, false);
            }
        }

        changed
    }

    pub(super) fn clear_hover_tooltip(&mut self) -> bool {
        let Some(tooltip_id) = self.system_tooltip_node_id() else {
            return false;
        };
        let mut changed = false;
        changed |= self
            .with_widget_mut_as::<Tooltip, _>(tooltip_id, Tooltip::hide_system)
            .unwrap_or(false);
        if let Some(tree) = self.active_widget_tree_mut() {
            changed |= tree.set_absolute_offset(tooltip_id, None);
        }
        changed |= self.set_runtime_display_for_node(tooltip_id, false);
        changed
    }

    fn hover_tooltips_suppressed(&mut self) -> bool {
        match self.tooltip_cooldown_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                self.tooltip_cooldown_until = None;
                false
            }
            None => false,
        }
    }

    pub(super) fn suppress_hover_tooltips_for(&mut self, duration: Duration) -> bool {
        self.tooltip_cooldown_until = Some(Instant::now() + duration);
        self.clear_hover_tooltip()
    }

    pub(super) fn start_command_palette_tooltip_cooldown(&mut self) -> bool {
        self.suppress_hover_tooltips_for(COMMAND_PALETTE_TOOLTIP_COOLDOWN)
    }

    fn set_pointer_shape(&mut self, shape: PointerShape) -> Result<()> {
        if shape == self.pointer_shape {
            return Ok(());
        }
        self.pointer_shape = shape;
        if self.driver.options().enable_pointer_shapes {
            // Write via `Console` so it shares the same output writer as the render pipeline.
            // This avoids interleaving issues that can cause OSC sequences to be dropped.
            let seq = format!("\x1b]22;{}\x07", shape.as_kitty_name());
            debug_render(&format!("[app] pointer_shape={}", shape.as_kitty_name()));
            self.console.write_str(&seq)?;
        }
        Ok(())
    }

    fn widget_at(&self, x: u16, y: u16) -> Option<NodeId> {
        let x = x as usize;
        let y = y as usize;
        if x >= self.frame.width || y >= self.frame.height {
            return None;
        }
        let cell = self.frame.get(x, y);
        let target = cell
            .meta
            .as_ref()
            .and_then(|m| m.meta.as_ref())
            .and_then(|map| map.get("textual:widget_id"))
            .and_then(|value| match value {
                MetaValue::Int(n) if *n >= 0 => Some(node_id_from_ffi(*n as u64)),
                _ => None,
            });

        let target = target?;

        if target == NodeId::default() {
            return None;
        }

        if let Some(tree) = self.active_widget_tree() {
            if !tree.contains(target) {
                return None;
            }
            if tree
                .css_id(target)
                .is_some_and(|id| id == SYSTEM_TOOLTIP_STYLE_ID)
            {
                return None;
            }
        }

        Some(target)
    }

    /// Read the `@click` action string stamped into the rendered cell at a
    /// screen coordinate, if any.
    ///
    /// Mirrors Python's `App._broker_event` path: a click first consults the
    /// style meta at the clicked cell (`get_style_at`) and, if a `@click`
    /// handler is present in that meta, dispatches the named action.  Here the
    /// action string was baked into the cell's `StyleMeta` by the content
    /// renderer (`content::attach_span_meta`) at render time, so any widget that
    /// renders `[@click=...]` markup participates without per-widget wiring.
    pub(crate) fn click_action_at(&self, x: u16, y: u16) -> Option<String> {
        let x = x as usize;
        let y = y as usize;
        if x >= self.frame.width || y >= self.frame.height {
            return None;
        }
        let cell = self.frame.get(x, y);
        cell.meta
            .as_ref()
            .and_then(|m| m.meta.as_ref())
            .and_then(|map| map.get("@click"))
            .and_then(|value| match value {
                MetaValue::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
    }

    fn widget_at_auto(&self, x: u16, y: u16) -> Option<NodeId> {
        let frame_target = self.widget_at(x, y);
        if let Some(tree) = self.active_widget_tree() {
            let tree_target = widget_at_tree_layout(tree, x, y);
            let chosen_raw = choose_deeper_target(tree, frame_target, tree_target);
            // Guard tree-only fallback with frame geometry presence to avoid
            // startup false positives from coarse layout-only hits.
            let chosen = match (frame_target, chosen_raw) {
                (None, Some(tree_hit))
                    if !hit_test_contains_point(&self.hit_test, tree_hit, x, y) =>
                {
                    None
                }
                _ => chosen_raw,
            };
            if frame_target != tree_target {
                debug_input(&format!(
                    "[hover] widget_at mismatch x={} y={} frame={} tree={} chosen={}",
                    x,
                    y,
                    debug_target_label(tree, frame_target),
                    debug_target_label(tree, tree_target),
                    debug_target_label(tree, chosen)
                ));
            } else if let Some(target) = chosen {
                debug_input(&format!(
                    "[hover] widget_at source=frame+tree x={} y={} target={}",
                    x,
                    y,
                    node_id_to_ffi(target)
                ));
            } else {
                debug_input(&format!(
                    "[hover] widget_at source=frame+tree x={} y={} target=None",
                    x, y
                ));
            }
            chosen
        } else {
            if let Some(target) = frame_target {
                debug_input(&format!(
                    "[hover] widget_at source=frame x={} y={} target={}",
                    x,
                    y,
                    node_id_to_ffi(target)
                ));
                Some(target)
            } else {
                debug_input(&format!(
                    "[hover] widget_at source=none x={} y={} target=None (tree-missing)",
                    x, y
                ));
                None
            }
        }
    }

    fn content_local_coords_auto(
        &self,
        target: NodeId,
        screen_x: u16,
        screen_y: u16,
    ) -> (u16, u16) {
        if let Some(tree) = self.active_widget_tree() {
            if tree.contains(target) {
                let coords = tree_content_local_coords(tree, target, screen_x, screen_y);
                debug_input(&format!(
                    "[hover] local source=tree target={} screen=({}, {}) local=({}, {})",
                    node_id_to_ffi(target),
                    screen_x,
                    screen_y,
                    coords.0,
                    coords.1
                ));
                return coords;
            }
        }
        let coords = self
            .hit_test
            .content_local_coords(target, screen_x, screen_y);
        debug_input(&format!(
            "[hover] local source=frame target={} screen=({}, {}) local=({}, {})",
            node_id_to_ffi(target),
            screen_x,
            screen_y,
            coords.0,
            coords.1
        ));
        coords
    }

    fn refresh_size(&mut self) -> Result<()> {
        let size = if self.headless {
            crate::driver::Size {
                width: self.headless_size.0,
                height: self.headless_size.1,
            }
        } else {
            self.driver.refresh_size()?
        };
        apply_size(&mut self.options, size);
        if self.frame.width != size.width as usize || self.frame.height != size.height as usize {
            let now = Instant::now();
            let dt_ms = self
                .last_resize_at
                .map(|t| now.duration_since(t).as_millis())
                .unwrap_or(0);
            self.last_resize_at = Some(now);
            self.resize_burst = self.resize_burst.saturating_add(1);
            debug_render(&format!(
                "[app] resize: burst={} dt={}ms frame {}x{} -> {}x{} (reset framebuffer to blanks; clear on next render)",
                self.resize_burst,
                dt_ms,
                self.frame.width,
                self.frame.height,
                size.width,
                size.height
            ));
            if let Err(error) = self.driver.reassert_runtime_modes() {
                debug_render(&format!("[app] resize: mode reassert failed: {error}"));
            }
            self.frame = FrameBuffer::new(size.width as usize, size.height as usize, None);
            self.resized_since_last_render = true;
            self.clear_on_next_render = true;
        }
        Ok(())
    }

    fn poll_stylesheet(&mut self) -> Option<StylesheetReload> {
        let Some(watch) = &mut self.stylesheet_watch else {
            return None;
        };
        if watch.last_checked.elapsed() < watch.interval {
            return None;
        }
        watch.last_checked = Instant::now();
        let Ok(meta) = fs::metadata(&watch.path) else {
            return None;
        };
        let Ok(modified) = meta.modified() else {
            return None;
        };
        let changed = watch
            .last_modified
            .map(|prev| modified > prev)
            .unwrap_or(true);
        if !changed {
            return None;
        }
        let Ok(css) = fs::read_to_string(&watch.path) else {
            return None;
        };
        if css == watch.last_css {
            watch.last_modified = Some(modified);
            return None;
        }
        let previous = self.stylesheet.clone();
        let next = StyleSheet::parse(&css);
        let changed_rules = changed_rules_between(&previous, &next);
        let layout_affected = changed_rules
            .iter()
            .any(|rule| style_affects_layout(&rule.style()));
        self.stylesheet = next.clone();
        self.stylesheet_source = Some(css.clone());
        watch.last_css = css;
        watch.last_modified = Some(modified);
        Some(StylesheetReload {
            previous,
            next,
            changed_rules,
            layout_affected,
        })
    }
}

fn is_ancestor_or_self(tree: &WidgetTree, ancestor: NodeId, node: NodeId) -> bool {
    let mut cursor = Some(node);
    while let Some(id) = cursor {
        if id == ancestor {
            return true;
        }
        cursor = tree.parent(id);
    }
    false
}

fn choose_deeper_target(
    tree: &WidgetTree,
    frame_target: Option<NodeId>,
    tree_target: Option<NodeId>,
) -> Option<NodeId> {
    match (frame_target, tree_target) {
        (Some(frame), Some(tree_hit)) if frame != tree_hit => {
            if is_ancestor_or_self(tree, frame, tree_hit) {
                Some(tree_hit)
            } else if is_ancestor_or_self(tree, tree_hit, frame) {
                Some(frame)
            } else {
                // If frame/tree disagree and neither is ancestor of the other,
                // trust the frame hit: it reflects actual painted cell metadata.
                Some(frame)
            }
        }
        (Some(frame), Some(_)) => Some(frame),
        (Some(frame), None) => Some(frame),
        (None, Some(tree_hit)) => Some(tree_hit),
        (None, None) => None,
    }
}

fn hit_test_contains_point(hit_test: &HitTestMap, target: NodeId, x: u16, y: u16) -> bool {
    hit_test
        .rect(target)
        .is_some_and(|r| x >= r.x0 && x <= r.x1 && y >= r.y0 && y <= r.y1)
}

fn debug_target_label(tree: &WidgetTree, id: Option<NodeId>) -> String {
    match id {
        Some(node_id) => {
            if let Some(node) = tree.get(node_id) {
                let parent = tree.parent(node_id).map(node_id_to_ffi).unwrap_or(0);
                format!(
                    "Some(id={},type={},parent={},children={})",
                    node_id_to_ffi(node_id),
                    node.widget.style_type(),
                    parent,
                    node.children.len()
                )
            } else {
                format!("Some(id={},missing)", node_id_to_ffi(node_id))
            }
        }
        None => "None".to_string(),
    }
}

fn changed_rules_between(previous: &StyleSheet, next: &StyleSheet) -> Vec<crate::css::StyleRule> {
    let old_rules = previous.rules();
    let new_rules = next.rules();
    let limit = old_rules.len().max(new_rules.len());
    let mut changed = Vec::new();
    for idx in 0..limit {
        let old = old_rules.get(idx);
        let new = new_rules.get(idx);
        if old == new {
            continue;
        }
        if let Some(rule) = old {
            changed.push(rule.clone());
        }
        if let Some(rule) = new {
            changed.push(rule.clone());
        }
    }
    changed
}

fn style_affects_layout(style: &crate::style::Style) -> bool {
    style.margin.is_some()
        || style.padding.is_some()
        || style.border_top != crate::style::BorderEdge::Unset
        || style.border_right != crate::style::BorderEdge::Unset
        || style.border_bottom != crate::style::BorderEdge::Unset
        || style.border_left != crate::style::BorderEdge::Unset
        || style.width.is_some()
        || style.height.is_some()
        || style.min_width.is_some()
        || style.max_width.is_some()
        || style.min_height.is_some()
        || style.max_height.is_some()
        || style.layout.is_some()
        || style.display.is_some()
        || style.visibility.is_some()
        || style.dock.is_some()
}

// ---------------------------------------------------------------------------
// Standalone tree-builder for integration tests
// ---------------------------------------------------------------------------

/// Build an arena-based [`WidgetTree`] from a root widget without requiring
/// a full [`App`] instance.
///
/// Replicates the extraction logic of [`App::build_widget_tree()`] for
/// user-declared children (excluding runtime-injected system widgets):
/// 1. Creates a `TreeStubWidget` root node.
/// 2. Recursively extracts children via `compose()`.
/// 3. Processes `compose()` declarations.
/// 4. Returns `None` if the root has no children (no tree to build).
pub fn build_widget_tree_from_root(root: &mut dyn Widget) -> Option<WidgetTree> {
    let mut tree = WidgetTree::new();
    let root_node_id = tree.set_root(Box::new(TreeStubWidget::from_widget(root)));

    // Propagate the real root widget's CSS identity (id/classes) to the tree
    // root node so node_selector_meta() and CSS combinator rules (`.panel > ...`)
    // see the correct ancestor metadata during layout and rendering.
    //
    // This MUST be a non-destructive READ of the root's identity: the root widget
    // is only a `TreeStubWidget` slot here (it is never moved into the tree /
    // consumed through `make_node_from_seed`, unlike a mounted CHILD). It stays
    // owned by the caller and is rendered directly, so its own `style()` / layout
    // readers — which read `self.seed` on seed-based widgets — must remain intact.
    // Consuming the seed (via `take_node_seed`) would blank a `Styled`/`Container`
    // root's inline style. Identity therefore rides `style_classes()`/`style_id()`,
    // which seed-based widgets expose from their seed via
    // `seed_style_identity_methods!` (and class-list widgets like Button/Input own
    // directly). The root's INLINE styles do not need to reach the node: root
    // inheritance reads the root widget's `style()`, not the root node's styles.
    {
        let root_classes: Vec<String> = root.style_classes().to_vec();
        let root_css_id: Option<String> = root.style_id().map(|s| s.to_string());
        for class in &root_classes {
            tree.add_class(root_node_id, class);
        }
        tree.set_css_id(root_node_id, root_css_id);
    }

    let declarations = root.compose();
    App::mount_declarations(&mut tree, root_node_id, declarations);

    if tree.len() <= 1 {
        return None;
    }

    // Fire `on_mount()` on every freshly-mounted tree node so widgets that
    // populate their content in `on_mount` render correctly. The synthetic
    // root stub is skipped (its `on_mount` is a no-op; the real root is
    // handled by the caller).
    tree.fire_mount_callbacks(root_node_id);

    // Propagate the real root widget's initial focused state to the tree so
    // that CSS `:focus` rules and `node.state.focused` are correct from the
    // very first render pass (mirrors how `is_initially_disabled` works for
    // `:disabled`).
    //
    // If the root is directly focusable, focus it. If the root is not
    // focusable (e.g. TabbedContent delegates focus to a ContentTabs child),
    // focus the first focusable descendant instead — mirroring what the real
    // runtime does when navigating focus to a non-focusable container.
    if root.is_initially_focused() {
        if root.focusable() {
            tree.set_focus_state(root_node_id, true);
        } else {
            let first_focusable = crate::runtime::helpers::collect_focus_chain_tree(&tree)
                .into_iter()
                .next();
            if let Some(focus_id) = first_focusable {
                tree.set_focus_state(focus_id, true);
            }
        }
    }

    Some(tree)
}

// ---------------------------------------------------------------------------
// TreeStubWidget — lightweight root-slot placeholder for the arena tree
// ---------------------------------------------------------------------------

/// Minimal widget used as the root slot in the arena-based `WidgetTree`.
///
/// The real root widget is owned by the caller (`run_widget_tree` parameter).
/// This stub mirrors its identity metadata so tree-based dispatch and CSS
/// queries can locate the root position. No rendering, events, or focus
/// are handled — those are forwarded to the real root widget.
struct TreeStubWidget {
    type_name: &'static str,
    bindings: Vec<BindingDecl>,
    binding_hints: Vec<BindingHint>,
}

impl TreeStubWidget {
    fn from_widget(w: &dyn Widget) -> Self {
        Self {
            type_name: w.style_type(),
            bindings: w.bindings(),
            binding_hints: w.binding_hints(),
        }
    }
}

impl Widget for TreeStubWidget {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> rich_rs::Segments {
        rich_rs::Segments::new()
    }

    fn style_type(&self) -> &'static str {
        self.type_name
    }

    fn bindings(&self) -> Vec<BindingDecl> {
        self.bindings.clone()
    }

    fn binding_hints(&self) -> Vec<BindingHint> {
        self.binding_hints.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::BindingHint;
    use crate::widget_tree::QueryError;
    use crate::widgets::{AppRoot, BindingDecl, Button, Label};
    use rich_rs::Segments;
    use rich_rs::{Console, ConsoleOptions};
    use std::sync::Arc;
    use std::time::Duration;

    struct StatusProbe {
        text: String,
    }

    impl StatusProbe {
        fn new() -> Self {
            Self {
                text: String::new(),
            }
        }
    }

    impl Widget for StatusProbe {
        fn style_type(&self) -> &'static str {
            "StatusLine"
        }

        fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
            Segments::new()
        }
    }

    struct TooltipProbe {
        text: String,
        anchor: Option<(u16, u16)>,
    }

    impl TooltipProbe {
        fn new(text: &str) -> Self {
            Self {
                text: text.to_string(),
                anchor: None,
            }
        }

        fn with_anchor(mut self, x: u16, y: u16) -> Self {
            self.anchor = Some((x, y));
            self
        }
    }

    impl Widget for TooltipProbe {
        fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
            Segments::new()
        }

        fn tooltip(&self) -> Option<String> {
            Some(self.text.clone())
        }

        fn tooltip_anchor(&self) -> Option<(u16, u16)> {
            self.anchor
        }
    }

    #[derive(Default)]
    struct RootBindingsProbe {
        extracted: bool,
    }

    impl Widget for RootBindingsProbe {
        fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
            Segments::new()
        }

        fn bindings(&self) -> Vec<BindingDecl> {
            vec![BindingDecl::new("l", "show_tab('leto')", "Leto")]
        }

        fn binding_hints(&self) -> Vec<BindingHint> {
            vec![BindingHint::new("x", "extra").with_key_display("x")]
        }

        fn compose(&mut self) -> crate::compose::ComposeResult {
            if self.extracted {
                Vec::new()
            } else {
                self.extracted = true;
                vec![crate::compose::ChildDecl::new(Box::new(Label::new("child")))]
            }
        }
    }

    #[test]
    fn choose_deeper_target_prefers_tree_descendant_over_frame_ancestor() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let frame_target = tree.mount(root, Box::new(Label::new("row")));
        let tree_target = tree.mount(frame_target, Box::new(Label::new("button")));

        let chosen = choose_deeper_target(&tree, Some(frame_target), Some(tree_target));
        assert_eq!(chosen, Some(tree_target));
    }

    #[test]
    fn choose_deeper_target_keeps_frame_when_tree_hit_is_ancestor() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let tree_target = tree.mount(root, Box::new(Label::new("row")));
        let frame_target = tree.mount(tree_target, Box::new(Label::new("button")));

        let chosen = choose_deeper_target(&tree, Some(frame_target), Some(tree_target));
        assert_eq!(chosen, Some(frame_target));
    }

    #[test]
    fn choose_deeper_target_prefers_frame_when_targets_are_unrelated() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let frame_target = tree.mount(root, Box::new(Label::new("left")));
        let tree_target = tree.mount(root, Box::new(Label::new("right")));

        let chosen = choose_deeper_target(&tree, Some(frame_target), Some(tree_target));
        assert_eq!(chosen, Some(frame_target));
    }

    #[test]
    fn hit_test_contains_point_requires_frame_rect_for_tree_fallback() {
        let mut hit_test = HitTestMap::default();
        let target = node_id_from_ffi(42);

        assert!(!hit_test_contains_point(&hit_test, target, 5, 5));

        hit_test.bounds.insert(
            target,
            crate::runtime::types::Rect {
                x0: 4,
                y0: 4,
                x1: 10,
                y1: 10,
            },
        );

        assert!(hit_test_contains_point(&hit_test, target, 5, 5));
        assert!(!hit_test_contains_point(&hit_test, target, 11, 5));
    }

    #[test]
    fn app_query_and_query_one_delegate_to_tree_selectors() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let primary = tree.mount(root, Box::new(Button::new("primary")));
        let secondary = tree.mount(root, Box::new(Button::new("secondary")));
        tree.add_class(primary, "primary");

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let all_buttons = app.query("Button").expect("selector should parse");
        assert_eq!(all_buttons.len(), 2);
        let selected = app.query_one(".primary").expect("selector match");
        assert_eq!(selected, primary);

        let first_button = app.query_one("Button").expect("first match should exist");
        assert_eq!(
            first_button, primary,
            "query_one should return first match in traversal order"
        );
        let strict = app.query_exactly_one("Button");
        assert_eq!(strict, Err(QueryError::TooManyMatches(2)));
        let first_via_last = app.query("Button").expect("selector should parse").last();
        assert_eq!(first_via_last, Ok(secondary));
    }

    #[test]
    fn app_query_methods_validate_selectors_without_tree() {
        let app = App::new().expect("app should initialize");

        assert!(matches!(app.query(""), Err(QueryError::ParseError(_))));
        assert!(matches!(app.query_one(""), Err(QueryError::ParseError(_))));
        assert!(matches!(
            app.query_exactly_one(""),
            Err(QueryError::ParseError(_))
        ));
        assert!(matches!(
            app.query_one_optional(""),
            Err(QueryError::ParseError(_))
        ));
        assert!(matches!(app.query_one("Button"), Err(QueryError::NoMatch)));
        assert_eq!(app.query_one_optional("Button"), Ok(None));
    }

    #[test]
    fn tree_stub_preserves_root_bindings_and_binding_hints() {
        let mut app = App::new().expect("app should initialize");
        let mut root = RootBindingsProbe::default();
        app.build_widget_tree(&mut root);

        let tree = app.widget_tree.as_ref().expect("tree should be built");
        let root_id = tree.root().expect("root node should exist");
        let root_node = tree.get(root_id).expect("root node should exist");
        let bindings = root_node.widget.bindings();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].key, "l");
        assert_eq!(bindings[0].description, "Leto");

        let hints = root_node.widget.binding_hints();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].description, "extra");
        assert_eq!(hints[0].key_display.as_deref(), Some("x"));
    }

    #[test]
    fn build_widget_tree_mounts_hidden_system_tooltip() {
        let mut app = App::new().expect("app should initialize");
        let mut root = RootBindingsProbe::default();
        app.build_widget_tree(&mut root);

        let tooltip_id = app
            .get_widget_by_id(SYSTEM_TOOLTIP_STYLE_ID)
            .expect("system tooltip should be mounted");
        let hidden = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .map(|node| !node.runtime_display)
            .unwrap_or(false);
        assert!(hidden, "system tooltip should start hidden");
    }

    #[test]
    fn app_with_query_one_mut_updates_widget_state() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let target = tree.mount(root, Box::new(Button::new("focus me")));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.query_mut("Button")
            .expect("query should succeed")
            .set_focus(true);

        if let Some(tree) = app.widget_tree.as_mut() {
            tree.set_hover_state(target, true);
        }

        let (focused, hovered) = app
            .widget_tree
            .as_ref()
            .map(|tree| {
                (
                    tree.node_state(target).focused,
                    tree.node_state(target).hovered,
                )
            })
            .unwrap_or((false, false));
        assert!(focused);
        assert!(hovered);
    }

    #[test]
    fn recompose_app_rebuilds_app_content_subtree() {
        // Simulate the runtime shape: adapter root with the AppRoot mounted as
        // its first child (children[0]). `recompose_app` swaps in a freshly
        // composed AppRoot and remounts the subtree, mirroring Python
        // `reactive(recompose=True)` at the App level.
        let mut tree = WidgetTree::new();
        // Adapter-like root wrapper.
        let adapter_root = tree.set_root(Box::new(AppRoot::new()));
        // App-content AppRoot mounted as first child, carrying one initial Label.
        let initial = AppRoot::new().with_child(Label::new("before"));
        let app_content = App::mount_extracted_recursive(&mut tree, adapter_root, Box::new(initial));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        // Sanity: app_content_node_id resolves to the first child of the root.
        assert_eq!(app.app_content_node_id(), Some(app_content));

        // Before: exactly one Label with text "before".
        let before_labels = app
            .query("Label")
            .map(|q| q.into_ids())
            .unwrap_or_default();
        assert_eq!(before_labels.len(), 1, "expected one Label before recompose");

        // Recompose with a fresh AppRoot carrying two different Labels.
        let fresh = AppRoot::new()
            .with_child(Label::new("after-1"))
            .with_child(Label::new("after-2"));
        assert!(app.recompose_app(fresh), "recompose_app should apply");

        // The app-content node is preserved (same id), but its subtree is rebuilt.
        assert_eq!(
            app.app_content_node_id(),
            Some(app_content),
            "app-content node id is stable across recompose"
        );
        let after_labels = app
            .query("Label")
            .map(|q| q.into_ids())
            .unwrap_or_default();
        assert_eq!(after_labels.len(), 2, "expected two Labels after recompose");
        assert!(
            after_labels.iter().all(|id| !before_labels.contains(id)),
            "old child nodes should be replaced, not reused"
        );
    }

    #[test]
    fn recompose_app_without_tree_is_noop() {
        let mut app = App::new().expect("app should initialize");
        // No widget tree built yet.
        assert!(
            !app.recompose_app(AppRoot::new()),
            "recompose_app should return false with no tree"
        );
    }

    #[test]
    fn dynamic_watcher_fires_with_value_and_app() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let mut app = App::new().expect("app should initialize");
        let target = node_id_from_ffi(7);

        // No watcher yet.
        assert!(!app.has_dynamic_watcher(target, "counter"));

        let seen = Arc::new(AtomicI64::new(-1));
        let seen_cb = Arc::clone(&seen);
        app.watch_reactive(target, "counter", move |_app, value| {
            if let Some(v) = value.downcast_ref::<i64>() {
                seen_cb.store(*v, Ordering::SeqCst);
            }
        });
        assert!(app.has_dynamic_watcher(target, "counter"));
        // A different field on the same node has no watcher.
        assert!(!app.has_dynamic_watcher(target, "other"));

        // Fire it.
        let value: i64 = 42;
        app.notify_dynamic_watchers(target, "counter", &value);
        assert_eq!(seen.load(Ordering::SeqCst), 42, "watcher saw the new value");
    }

    #[test]
    fn dynamic_watcher_scoped_to_target_and_field() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut app = App::new().expect("app should initialize");
        let target_a = node_id_from_ffi(1);
        let target_b = node_id_from_ffi(2);

        let fires = Arc::new(AtomicUsize::new(0));
        let fires_cb = Arc::clone(&fires);
        app.watch_reactive(target_a, "counter", move |_app, _value| {
            fires_cb.fetch_add(1, Ordering::SeqCst);
        });

        let v: i64 = 1;
        // Wrong target → no fire.
        app.notify_dynamic_watchers(target_b, "counter", &v);
        assert_eq!(fires.load(Ordering::SeqCst), 0);
        // Wrong field → no fire.
        app.notify_dynamic_watchers(target_a, "other", &v);
        assert_eq!(fires.load(Ordering::SeqCst), 0);
        // Right target + field → fire.
        app.notify_dynamic_watchers(target_a, "counter", &v);
        assert_eq!(fires.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn recompose_app_preserves_child_decl_ids() {
        // `with_compose` children carry CSS-id decl metadata that must survive
        // the recompose remount (so `#id` selectors keep resolving after a
        // recompose, as in set_reactive03-style dynamic lists).
        use crate::compose::ChildDecl;

        let mut tree = WidgetTree::new();
        let adapter_root = tree.set_root(Box::new(AppRoot::new()));
        let initial = AppRoot::new().with_compose(vec![
            ChildDecl::from(Label::new("first")).with_id("row-0"),
        ]);
        let app_content =
            App::mount_extracted_recursive(&mut tree, adapter_root, Box::new(initial));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        assert_eq!(app.app_content_node_id(), Some(app_content));

        // Recompose with two id-bearing rows.
        let fresh = AppRoot::new().with_compose(vec![
            ChildDecl::from(Label::new("a")).with_id("row-0"),
            ChildDecl::from(Label::new("b")).with_id("row-1"),
        ]);
        assert!(app.recompose_app(fresh));

        // Both id selectors must resolve after recompose.
        assert!(
            app.query_one("#row-0").is_ok(),
            "#row-0 should resolve after recompose"
        );
        assert!(
            app.query_one("#row-1").is_ok(),
            "#row-1 should resolve after recompose"
        );
    }

    #[test]
    fn native_seed_id_on_root_direct_child_resolves_via_query_one() {
        // F2 contract lock. A widget's OWN seed id — set via the widget's native
        // `.id()` builder (here `Label::new(..).id(..)`), NOT via a `ChildDecl`
        // `.with_id(..)` — must survive as a DIRECT child of the app-content root
        // and resolve through `query_one`. `ChildDecl::from(w)` deliberately leaves
        // the decl's own id `None`; the id travels inside the widget's `NodeSeed`
        // and is harvested at mount by `take_node_seed` (widget_tree.rs), exactly
        // like every other mount path (app root and pushed-screen root share the
        // `mount_declarations` recursion). The cold-app "id vanishes at a screen
        // root" report was the F1 headless-modal-reachability artifact (the pushed
        // modal tree was not queryable in the test flow), NOT a seed drop.
        use crate::compose::ChildDecl;

        // The `From` conversion carries no decl-channel id (the id is in the seed).
        let probe = ChildDecl::from(Label::new("x").id("seed-id"));
        assert!(
            probe.id().is_none(),
            "ChildDecl::from leaves the decl id None; the id lives in the widget seed"
        );

        let mut tree = WidgetTree::new();
        let adapter_root = tree.set_root(Box::new(AppRoot::new()));
        let initial = AppRoot::new().with_compose(vec![ChildDecl::from(
            Label::new("body").id("native-seed-id"),
        )]);
        let _content = App::mount_extracted_recursive(&mut tree, adapter_root, Box::new(initial));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        assert!(
            app.query_one("#native-seed-id").is_ok(),
            "a native .id() seed on a root's direct child must resolve via query_one"
        );
    }

    #[test]
    fn classed_leaf_folds_onto_its_own_node_no_wrapper() {
        // Always-fold regression (Node removal): a classed leaf
        // `Static::new(..).class("box").id("s")` mounts as a SINGLE node — the
        // Static itself carries the id AND the class. Historically `.class()`
        // wrapped the leaf in a transparent `Node`, splitting id/class/type across
        // two nodes; the height-chrome keystone made the seed-based class resolve
        // its own chrome, so `Node` (and the wrapper-keeping elision) is gone.
        use crate::compose::ChildDecl;

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        App::mount_declarations(
            &mut tree,
            root,
            vec![ChildDecl::new(Box::new(
                crate::widgets::Static::new("hi").class("box").id("s"),
            ))],
        );

        // Exactly one node was mounted under the root (no interposed wrapper).
        let children = tree.children(root).to_vec();
        assert_eq!(children.len(), 1, "a classed leaf must not create a wrapper node");
        let leaf = children[0];
        let node = tree.get(leaf).expect("leaf node");
        // The id, the class, AND the widget type all live on the SAME node.
        assert_eq!(node.css_id.as_deref(), Some("s"));
        assert!(node.classes.contains("box"), "class must be on the leaf's own node");
        assert_eq!(node.widget.style_type(), "Static", "the node IS the Static, not a wrapper");
    }

    #[test]
    fn selection_click_streak_counts_double_and_triple_clicks() {
        let mut app = App::new().expect("app should initialize");
        let target = node_id_from_ffi(42);
        assert_eq!(app.register_selection_click(target, 0, 10, 10), 1);
        assert_eq!(app.register_selection_click(target, 0, 10, 10), 2);
        assert_eq!(app.register_selection_click(target, 0, 10, 10), 3);
    }

    #[test]
    fn selection_click_streak_resets_when_target_or_button_changes() {
        let mut app = App::new().expect("app should initialize");
        let a = node_id_from_ffi(1);
        let b = node_id_from_ffi(2);
        assert_eq!(app.register_selection_click(a, 0, 5, 5), 1);
        assert_eq!(app.register_selection_click(a, 0, 5, 5), 2);
        assert_eq!(app.register_selection_click(b, 0, 5, 5), 1);
        assert_eq!(app.register_selection_click(a, 2, 5, 5), 1);
    }

    #[test]
    fn app_with_query_one_mut_as_updates_typed_widget_by_selector() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        tree.mount(root, Box::new(StatusProbe::new()));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let value = app
            .with_query_one_mut_as::<StatusProbe, _>("StatusLine", |status| {
                status.text = "updated".to_string();
                status.text.clone()
            })
            .expect("typed selector mutation should succeed");
        assert_eq!(value, "updated");
    }

    #[test]
    fn app_with_query_one_mut_as_returns_no_match_for_type_mismatch() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        tree.mount(root, Box::new(StatusProbe::new()));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let result = app.with_query_one_mut_as::<Button, _>("StatusLine", |_| ());
        assert_eq!(result, Err(QueryError::NoMatch));
    }

    #[test]
    fn update_hover_tooltip_updates_shared_system_widget_and_keeps_anchor_stable() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe = tree.mount(
            root,
            Box::new(TooltipProbe::new("Open the command palette")),
        );
        App::mount_system_tooltip(&mut tree, root);
        if let Some(node) = tree.get_mut(probe) {
            node.layout_rect = crate::widget_tree::Rect {
                x0: 0,
                y0: 0,
                x1: 8,
                y1: 1,
            };
        }

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.hovered = Some(probe);

        assert!(app.update_hover_tooltip(2, 0));
        let tooltip_id = app
            .get_widget_by_id(SYSTEM_TOOLTIP_STYLE_ID)
            .expect("system tooltip should exist");
        let first_offset = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .and_then(|node| node.absolute_offset)
            .expect("tooltip anchor (absolute_offset) should be set");
        let first_text = app
            .with_widget_mut_as::<Tooltip, _>(tooltip_id, |tooltip| tooltip.text().to_string())
            .expect("tooltip widget should downcast");
        assert_eq!(first_text, "Open the command palette");
        let first_visible = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .map(|node| node.runtime_display)
            .unwrap_or(false);
        assert!(first_visible);
        // Hovering the SAME owner keeps the anchor stable (no re-anchor) and is a
        // no-op overall.
        assert!(!app.update_hover_tooltip(6, 0));
        let second_offset = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .and_then(|node| node.absolute_offset)
            .expect("tooltip anchor should remain set");
        assert_eq!(first_offset, second_offset);
    }

    #[test]
    fn update_hover_tooltip_reanchors_when_owner_changes_even_with_same_text() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(
            root,
            Box::new(TooltipProbe::new("Open the command palette")),
        );
        let second = tree.mount(
            root,
            Box::new(TooltipProbe::new("Open the command palette")),
        );
        App::mount_system_tooltip(&mut tree, root);
        if let Some(node) = tree.get_mut(first) {
            node.layout_rect = crate::widget_tree::Rect {
                x0: 0,
                y0: 0,
                x1: 8,
                y1: 1,
            };
        }
        if let Some(node) = tree.get_mut(second) {
            node.layout_rect = crate::widget_tree::Rect {
                x0: 60,
                y0: 0,
                x1: 68,
                y1: 1,
            };
        }

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        let tooltip_id = app
            .get_widget_by_id(SYSTEM_TOOLTIP_STYLE_ID)
            .expect("system tooltip should exist");

        app.hovered = Some(first);
        assert!(app.update_hover_tooltip(2, 0));
        let first_offset = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .and_then(|node| node.absolute_offset)
            .expect("first tooltip anchor");

        app.hovered = Some(second);
        assert!(app.update_hover_tooltip(68, 0));
        let second_offset = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .and_then(|node| node.absolute_offset)
            .expect("second tooltip anchor");
        assert_ne!(first_offset, second_offset);
    }

    #[test]
    fn update_hover_tooltip_prefers_widget_tooltip_anchor_over_owner_center() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe = tree.mount(
            root,
            Box::new(TooltipProbe::new("Open command palette").with_anchor(0, 0)),
        );
        App::mount_system_tooltip(&mut tree, root);
        if let Some(node) = tree.get_mut(probe) {
            node.layout_rect = crate::widget_tree::Rect {
                x0: 40,
                y0: 5,
                x1: 50,
                y1: 6,
            };
            node.content_rect = node.layout_rect;
        }

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.hovered = Some(probe);
        app.options.size = (200, 40);
        app.options.max_width = 200;
        app.options.max_height = 40;

        assert!(app.update_hover_tooltip(44, 5));
        let tooltip_id = app
            .get_widget_by_id(SYSTEM_TOOLTIP_STYLE_ID)
            .expect("system tooltip should exist");
        let anchor = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .and_then(|node| node.absolute_offset)
            .expect("tooltip anchor should be set");
        // The anchor is the RAW screen point derived from the widget-provided
        // `tooltip_anchor` (content-local (0,0) of a probe whose content box
        // starts at screen (40,5)). CSS `offset-x: -50%` applies the centering at
        // layout time, so the stored anchor is uncentered — proving the anchor
        // comes from the widget override, not the owner centre.
        assert_eq!(
            anchor,
            (40, 5),
            "tooltip anchor should be the widget-provided anchor, not the owner centre"
        );
    }

    #[test]
    fn update_hover_tooltip_remains_hidden_while_cooldown_active() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe = tree.mount(root, Box::new(TooltipProbe::new("Open command palette")));
        App::mount_system_tooltip(&mut tree, root);
        if let Some(node) = tree.get_mut(probe) {
            node.layout_rect = crate::widget_tree::Rect {
                x0: 0,
                y0: 0,
                x1: 8,
                y1: 1,
            };
            node.content_rect = node.layout_rect;
        }

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.hovered = Some(probe);
        app.options.size = (80, 24);
        app.options.max_width = 80;
        app.options.max_height = 24;
        assert!(app.update_hover_tooltip(1, 0));
        assert!(app.suppress_hover_tooltips_for(Duration::from_secs(1)));
        assert!(
            !app.update_hover_tooltip(1, 0),
            "suppressed tooltips should stay hidden until cooldown expires"
        );

        let tooltip_id = app
            .get_widget_by_id(SYSTEM_TOOLTIP_STYLE_ID)
            .expect("system tooltip should exist");
        let visible = app
            .active_widget_tree()
            .and_then(|tree| tree.get(tooltip_id))
            .map(|node| node.runtime_display)
            .unwrap_or(true);
        assert!(!visible, "tooltip should remain hidden during cooldown");
    }

    #[test]
    fn app_query_children_and_id_helpers_follow_root_children_scope() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(Button::new("first")));
        let second = tree.mount(root, Box::new(Button::new("second")));
        let nested_parent = tree.mount(root, Box::new(Label::new("parent")));
        let nested = tree.mount(nested_parent, Box::new(Button::new("nested")));
        app_assign_style_id(&mut tree, first, "first");
        app_assign_style_id(&mut tree, second, "second");
        app_assign_style_id(&mut tree, nested, "nested");

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let root_children = app.query_children("Button").expect("selector parses");
        assert_eq!(root_children.len(), 2);
        assert_eq!(app.get_child_by_id("first"), Ok(first));
        assert_eq!(app.get_widget_by_id("nested"), Ok(nested));
    }

    #[test]
    fn app_convenience_mount_mount_all_and_get_child_by_type_work() {
        struct TypeProbe;

        impl Widget for TypeProbe {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let _existing = tree.mount(root, Box::new(Label::new("existing")));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let mounted = app.mount(TypeProbe).expect("mount should work");
        app.mount_all(vec![
            Box::new(Button::new("one")),
            Box::new(Button::new("two")),
        ])
        .expect("mount_all should work");

        // A structural mutation requests a full relayout (not a terminal clear);
        // `mount`/`mount_all` route through `after_structural_mutation`, which
        // deliberately avoids `clear_on_next_render` (see its doc comment) so the
        // normal diff repaints only changed cells.
        assert!(app.take_pending_force_relayout());
        let by_type = app
            .get_child_by_type::<TypeProbe>()
            .expect("child by type should resolve");
        assert_eq!(mounted, by_type);
        let button_children = app.query_children("Button").expect("selector parses");
        assert_eq!(button_children.len(), 2);
    }

    // ── Field-to-field reactive data binding (Python `child.data_bind(App.field)`) ──

    /// A child widget with a reactive `v` field whose `watch_with_app`-style
    /// watcher records the value it observed into a shared cell. Mirrors a
    /// `#[derive(Reactive)]` widget's generated setter + `reactive_dispatch_with_app`.
    struct BindProbe {
        v: i32,
        observed: Arc<std::sync::atomic::AtomicI32>,
    }

    impl BindProbe {
        fn set_v(&mut self, value: i32, ctx: &mut crate::reactive::ReactiveCtx) {
            // Unconditional set (Python `_Mutated`): always record so the watcher
            // fires even when the value is unchanged.
            let old = self.v;
            self.v = value;
            ctx.record_change(
                "v",
                crate::reactive::ReactiveFlags::reactive(),
                Box::new(old),
                Box::new(value),
            );
        }
    }

    impl Widget for BindProbe {
        fn style_type(&self) -> &'static str {
            "BindProbe"
        }
        fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
            Segments::new()
        }
        fn reactive_widget(&mut self) -> Option<&mut dyn crate::reactive::ReactiveWidget> {
            Some(self)
        }
    }

    impl crate::reactive::ReactiveWidget for BindProbe {
        fn reactive_dispatch(
            &mut self,
            _changes: &[crate::reactive::ReactiveChange],
            _ctx: &mut crate::reactive::ReactiveCtx,
        ) {
            // No plain watchers; the app-watch override carries the behaviour.
        }
        fn reactive_dispatch_with_app(
            &mut self,
            _app: &mut App,
            changes: &[crate::reactive::ReactiveChange],
            _ctx: &mut crate::reactive::ReactiveCtx,
        ) {
            for change in changes {
                if change.field_name == "v" {
                    if let Some(new) = change.new_value.downcast_ref::<i32>() {
                        self.observed
                            .store(*new, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }
    }

    #[test]
    fn data_bind_reactive_propagates_app_field_to_child_watch() {
        use std::sync::atomic::{AtomicI32, Ordering};

        let observed_a = Arc::new(AtomicI32::new(-1));
        let observed_b = Arc::new(AtomicI32::new(-1));

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        tree.mount(
            root,
            Box::new(BindProbe {
                v: 0,
                observed: Arc::clone(&observed_a),
            }),
        );
        tree.mount(
            root,
            Box::new(BindProbe {
                v: 0,
                observed: Arc::clone(&observed_b),
            }),
        );

        let mut app = App::new().expect("app init");
        app.widget_tree = Some(tree);

        // Bind app source field "time" -> each BindProbe's "v" reactive.
        app.data_bind_reactive::<BindProbe, i32>(
            App::app_reactive_source(),
            "time",
            "BindProbe",
            |probe, value, ctx| {
                probe.set_v(*value, ctx);
            },
        );

        // Simulate an app reactive change firing the bound watchers.
        let value: i32 = 42;
        app.notify_dynamic_watchers(App::app_reactive_source(), "time", &value);

        // Both bound children observed the propagated value via their watcher.
        assert_eq!(
            observed_a.load(Ordering::SeqCst),
            42,
            "first bound child's watch fired with propagated value"
        );
        assert_eq!(observed_b.load(Ordering::SeqCst), 42);

        // And each child's own reactive `v` now holds the value.
        let mut v_values = Vec::new();
        for node_id in app.query("BindProbe").unwrap().into_ids() {
            app.with_widget_mut_as::<BindProbe, _>(node_id, |p| v_values.push(p.v));
        }
        assert_eq!(v_values, vec![42, 42]);
    }

    #[test]
    fn with_widget_taken_as_restores_widget_and_preserves_children() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe = tree.mount(
            root,
            Box::new(BindProbe {
                v: 7,
                observed: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            }),
        );
        // Child of the probe, to confirm children survive the swap.
        let child = tree.mount(probe, Box::new(Label::new("child")));

        let mut app = App::new().expect("app init");
        app.widget_tree = Some(tree);

        let got = app
            .with_widget_taken_as::<BindProbe, _>(probe, |p, app| {
                // The probe's child is still queryable while the probe is taken.
                let child_present = app
                    .active_widget_tree()
                    .and_then(|t| t.get(child))
                    .is_some();
                p.v += 1;
                (p.v, child_present)
            })
            .expect("probe taken");
        assert_eq!(got, (8, true));

        // Widget restored: the mutation persisted and the node still holds a BindProbe.
        let restored_v = app
            .with_widget_mut_as::<BindProbe, _>(probe, |p| p.v)
            .expect("probe restored");
        assert_eq!(restored_v, 8);
        // Child node still present.
        assert!(app.active_widget_tree().unwrap().get(child).is_some());
    }

    #[test]
    fn app_batch_update_marks_repaint_once() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let _ = tree.mount(root, Box::new(Label::new("root")));
        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.clear_on_next_render = false;

        app.batch_update(|app| {
            let _ = app.mount(Label::new("first"));
            let _ = app.mount(Label::new("second"));
        });
        assert!(app.clear_on_next_render);
        let labels = app.query_children("Label").expect("selector parses");
        assert_eq!(labels.len(), 3);
    }

    #[test]
    fn app_data_bind_applies_latest_typed_value_to_query_matches() {
        #[derive(Default)]
        struct DataBindProbe {
            value: i32,
        }

        impl Widget for DataBindProbe {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe_id = tree.mount(root, Box::new(DataBindProbe::default()));
        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.set_data("counter", 10_i32);
        app.data_bind::<i32>("counter", "DataBindProbe", |widget, value| {
            let Some(probe) = (widget as &mut dyn Any).downcast_mut::<DataBindProbe>() else {
                return false;
            };
            let changed = probe.value != *value;
            probe.value = *value;
            changed
        })
        .expect("binding should register");

        let tree = app.widget_tree.as_ref().expect("tree exists");
        let probe = tree.get(probe_id).expect("probe exists").widget.as_ref() as &dyn Any;
        let probe = probe.downcast_ref::<DataBindProbe>().expect("typed probe");
        assert_eq!(probe.value, 10);

        app.pending_query_refresh_nodes.clear();
        app.set_data("counter", 33_i32);
        let tree = app.widget_tree.as_ref().expect("tree exists");
        let probe = tree.get(probe_id).expect("probe exists").widget.as_ref() as &dyn Any;
        let probe = probe.downcast_ref::<DataBindProbe>().expect("typed probe");
        assert_eq!(probe.value, 33);
        assert_eq!(app.get_data::<i32>("counter"), Some(33));
        assert!(app.pending_query_refresh_nodes.contains(&probe_id));
    }

    #[test]
    fn app_query_ancestor_finds_closest_match() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let container = tree.mount(root, Box::new(Label::new("container")));
        let button = tree.mount(container, Box::new(Button::new("child")));
        tree.add_class(container, "panel");

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let ancestor = app
            .query_ancestor(button, ".panel")
            .expect("ancestor exists");
        assert_eq!(ancestor, container);
    }

    #[test]
    fn dom_query_filter_exclude_and_bulk_class_mutation_are_centralized() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(Button::new("first")));
        let second = tree.mount(root, Box::new(Button::new("second")));
        tree.add_class(first, "left");
        tree.add_class(second, "right");

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let left = app
            .query("Button")
            .expect("query")
            .filter(&app, ".left")
            .expect("filter");
        assert_eq!(left.len(), 1);
        assert_eq!(left.first(), Ok(first));
        let not_left = app
            .query("Button")
            .expect("query")
            .exclude(&app, ".left")
            .expect("exclude");
        assert_eq!(not_left.first(), Ok(second));
        if let Some(tree) = app.widget_tree.as_mut() {
            tree.set_focus_state(second, true);
        }
        // After RA-2: focus state lives in the tree node record, not the widget.
        // results_where with has_focus() would always return false for migrated widgets.
        // Instead, check the tree node_state directly.
        {
            let button_query = app.query("Button").expect("query");
            let button_ids: Vec<NodeId> = button_query.ids().to_vec();
            let focused: Vec<NodeId> = button_ids
                .into_iter()
                .filter(|&id| {
                    app.widget_tree
                        .as_ref()
                        .is_some_and(|t| t.node_state(id).focused)
                })
                .collect();
            assert_eq!(focused.len(), 1);
            assert_eq!(focused[0], second);
        }

        app.query_mut("Button")
            .expect("query mut")
            .add_class("all")
            .remove_class("left")
            .toggle_class("toggled")
            .set_classes(&["normalized"]);
        let all_normalized = app.query(".normalized").expect("selector");
        assert_eq!(all_normalized.len(), 2);
    }

    #[test]
    fn dom_query_mut_supports_state_style_and_refresh_helpers() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(Button::new("first")));
        let second = tree.mount(root, Box::new(Button::new("second")));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.query_mut("Button")
            .expect("query mut")
            .set_styles(|styles| {
                styles.set_bold(true);
                styles.set_min_width(9);
            })
            .focus()
            .set(Some(false), Some(false), None, None)
            .refresh();

        let tree = app.widget_tree.as_ref().expect("tree should exist");
        assert!(
            tree.styles(first)
                .is_some_and(|styles| styles.style.bold == Some(true))
        );
        assert!(
            tree.styles(second)
                .is_some_and(|styles| styles.style.bold == Some(true))
        );
        assert!(!tree.is_displayed(first));
        assert!(!tree.is_displayed(second));
        assert_eq!(tree.visibility(first), Visibility::Hidden);
        assert_eq!(tree.visibility(second), Visibility::Hidden);
        assert!(tree.node_state(first).focused);
        assert!(!tree.node_state(second).focused);
        assert!(!app.clear_on_next_render);
        assert_eq!(app.pending_query_refresh_nodes.len(), 2);
        assert!(app.pending_query_refresh_nodes.contains(&first));
        assert!(app.pending_query_refresh_nodes.contains(&second));
    }

    #[test]
    fn dom_query_refresh_targets_subtrees_and_falls_back_without_tree() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let parent = tree.mount(root, Box::new(Label::new("parent")));
        let child = tree.mount(parent, Box::new(Button::new("child")));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.query_mut("Label").expect("query mut").refresh();
        assert!(!app.clear_on_next_render);
        assert!(app.pending_query_refresh_nodes.contains(&parent));
        assert!(app.pending_query_refresh_nodes.contains(&child));

        let mut no_tree = App::new().expect("app should initialize");
        DomQueryMut::new(&mut no_tree, vec![node_id_from_ffi(1)]).refresh();
        assert!(no_tree.clear_on_next_render);
    }

    #[test]
    fn action_suspend_process_uses_runtime_hook_and_reports_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SUSPEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn suspend_ok() -> io::Result<()> {
            SUSPEND_CALLS.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn suspend_unsupported() -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported in test",
            ))
        }

        let mut app = App::new().expect("app should initialize");
        app.set_suspend_process_impl_for_test(suspend_ok);
        assert!(app.action_suspend_process());
        assert_eq!(SUSPEND_CALLS.load(Ordering::Relaxed), 1);
        assert!(app.notifications.is_empty());

        app.set_suspend_process_impl_for_test(suspend_unsupported);
        assert!(app.action_suspend_process());
        let last = app.notifications.last().expect("warning notification");
        assert_eq!(last.title, "Suspend process");
        assert_eq!(last.severity, ToastSeverity::Warning);
    }

    // -- Dynamic mount/remove under a live parent (#stopwatch06) -------------

    /// Leaf widget that stages a message at mount time (#51) and reports it as
    /// a composed child so the canonical mount path is exercised.
    #[derive(Debug, Clone)]
    struct MountPing;
    crate::impl_message!(MountPing);

    struct MountProbe;
    impl MountProbe {
        fn new() -> Self {
            Self
        }
    }
    impl Widget for MountProbe {
        fn style_type(&self) -> &'static str {
            "MountProbe"
        }
        fn render(&self, _c: &Console, _o: &ConsoleOptions) -> Segments {
            Segments::new()
        }
        fn focusable(&self) -> bool {
            true
        }
        fn on_mount(&mut self, ctx: &mut crate::event::WidgetCtx) {
            ctx.post_message(MountPing);
        }
    }

    fn app_with_root() -> (App, NodeId) {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let parent = tree.mount(root, Box::new(crate::widgets::Vertical::new()));
        tree.set_css_id(parent, Some("timers".to_string()));
        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        (app, parent)
    }

    #[test]
    fn mount_under_inserts_child_via_arena_path() {
        let (mut app, parent) = app_with_root();
        let id = app
            .mount_under("#timers", Button::new("dynamic"))
            .expect("mount_under should succeed");

        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(tree.contains(id));
        assert_eq!(tree.parent(id), Some(parent));
        assert_eq!(tree.children(parent), &[id]);
        // Mount lifecycle event was queued for the event loop to drain.
        assert!(tree.has_pending_lifecycle());
        // Structural mutation requested a full relayout + repaint (without the
        // terminal clear, which would diff against a stale frame).
        assert!(app.pending_force_relayout);
    }

    #[test]
    fn mount_under_runs_composed_children_and_decl_meta() {
        let (mut app, _parent) = app_with_root();
        // A Container declared via with_compose carries a child with id/class
        // metadata (#44) folded into its ChildDecl; mounting it dynamically must
        // apply that metadata through the same arena path the initial build uses.
        let container = crate::widgets::Container::new().with_compose(vec![
            ChildDecl::from(Button::new("inner")).with_id("inner-btn"),
        ]);
        let cid = app
            .mount_under("#timers", container)
            .expect("mount container");

        let tree = app.widget_tree.as_ref().expect("tree exists");
        let kids = tree.children(cid);
        assert_eq!(kids.len(), 1, "composed child should have been extracted");
        // Decl-meta id landed on the dynamically mounted grandchild.
        assert_eq!(tree.css_id(kids[0]), Some("inner-btn"));
    }

    #[test]
    fn mount_under_posts_mount_message_via_on_mount() {
        let (mut app, _parent) = app_with_root();
        let id = app
            .mount_under("#timers", MountProbe::new())
            .expect("mount probe");
        // RA2.3: the mount-time message (#51) is posted by the widget's `on_mount`
        // (which the shared lifecycle drain runs), not staged for a dedicated
        // drain hook. Drive `on_mount` directly with a synthesized ctx and assert
        // the message it posts.
        let mut pending = crate::runtime::types::PendingInvalidation::default();
        let mut posted = false;
        app.run_on_node_widget(
            id,
            |w, ctx| {
                w.on_mount(ctx);
            },
            &mut pending,
        );
        // The post bubbled into the pending widget-post queue (PostUp path).
        posted |= app
            .pending_widget_posts
            .iter()
            .any(|m| m.is::<MountPing>());
        assert!(posted, "on_mount should post a MountPing");
    }

    #[test]
    fn mount_before_and_after_position_siblings() {
        let (mut app, parent) = app_with_root();
        let _a = app.mount_under("#timers", Button::new("a")).unwrap();
        let b = app.mount_under("#timers", Button::new("b")).unwrap();

        // Insert "before-b" before b, and "after-a" after a.
        let before = app.mount_before("#timers > Button", Button::new("first")).unwrap();
        let after_id = app.mount_after("#timers > Button", Button::new("second")).unwrap();

        let tree = app.widget_tree.as_ref().expect("tree exists");
        let kids: Vec<NodeId> = tree.children(parent).to_vec();
        // "before" must sit at index 0 (before the first existing Button).
        assert_eq!(kids[0], before);
        // "after" sits right after that first sibling (index 1).
        assert_eq!(kids[1], after_id);
        assert!(kids.contains(&b));
    }

    #[test]
    fn remove_node_tears_down_subtree_and_relayouts() {
        let (mut app, parent) = app_with_root();
        let container = crate::widgets::Vertical::new()
            .with_compose(vec![ChildDecl::from(Button::new("inner"))]);
        let cid = app.mount_under("#timers", container).unwrap();
        let inner = app.widget_tree.as_ref().unwrap().children(cid)[0];

        app.pending_force_relayout = false;
        app.remove_node(cid).expect("remove should succeed");

        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(!tree.contains(cid), "removed node gone");
        assert!(!tree.contains(inner), "subtree torn down");
        assert!(tree.children(parent).is_empty());
        assert!(app.pending_force_relayout);
    }

    #[test]
    fn query_class_ops_invalidate_layout_only_on_real_change() {
        let (mut app, _parent) = app_with_root();
        app.pending_force_relayout = false;

        // A real class change must raise the same signal an explicit
        // request_layout() does (a class rule can flip display/visibility or
        // any other layout-affecting property).
        app.query_mut("#timers").unwrap().add_class("visible");
        assert!(
            app.pending_force_relayout,
            "add_class that changes the class set must force a relayout"
        );

        // Re-adding a present class is a no-op and must not re-invalidate.
        app.pending_force_relayout = false;
        app.query_mut("#timers").unwrap().add_class("visible");
        assert!(
            !app.pending_force_relayout,
            "no-op add_class (class already present) must not force a relayout"
        );

        // Removing an absent class is a no-op too.
        app.query_mut("#timers").unwrap().remove_class("absent");
        assert!(
            !app.pending_force_relayout,
            "no-op remove_class (class absent) must not force a relayout"
        );

        // toggle_class always changes the class set.
        app.query_mut("#timers").unwrap().toggle_class("visible");
        assert!(
            app.pending_force_relayout,
            "toggle_class must force a relayout"
        );

        // set_classes to the identical set is a no-op ("visible" was toggled
        // off above, so the node's class set is empty here).
        app.pending_force_relayout = false;
        app.query_mut("#timers").unwrap().set_classes(&[]);
        assert!(
            !app.pending_force_relayout,
            "set_classes to an identical set must not force a relayout"
        );
        app.query_mut("#timers").unwrap().set_classes(&["a", "b"]);
        assert!(
            app.pending_force_relayout,
            "set_classes that changes the class set must force a relayout"
        );
    }

    /// Python `DOMNode.update_classes` (8.2.4): one atomic batch, one style
    /// update, and none when the class set is unchanged.
    #[test]
    fn query_update_classes_is_atomic_with_a_single_restyle() {
        let (mut app, _parent) = app_with_root();
        let node = app.query_one("#timers").unwrap();
        app.query_mut("#timers").unwrap().add_class("old");
        app.pending_force_relayout = false;
        let _ = app.take_pending_query_refresh_nodes();

        app.query_mut("#timers")
            .unwrap()
            .update_classes([("a", true), ("b", true), ("old", false)]);
        {
            let tree = app.widget_tree.as_ref().unwrap();
            assert!(tree.has_class(node, "a") && tree.has_class(node, "b"));
            assert!(!tree.has_class(node, "old"));
        }
        assert!(app.pending_force_relayout, "a real change must restyle");
        let refreshed = app.take_pending_query_refresh_nodes();
        assert_eq!(
            refreshed.iter().filter(|&&id| id == node).count(),
            1,
            "the batch queues the node for ONE refresh, not one per class"
        );

        // Re-applying the same batch changes nothing: no restyle requested.
        app.pending_force_relayout = false;
        app.query_mut("#timers")
            .unwrap()
            .update_classes([("a", true), ("b", true), ("old", false)]);
        assert!(!app.pending_force_relayout, "no-op batch must not restyle");
        assert!(app.take_pending_query_refresh_nodes().is_empty());
    }

    #[test]
    fn remove_selector_resolves_and_removes() {
        let (mut app, parent) = app_with_root();
        app.mount_under("#timers", Button::new("only")).unwrap();
        app.remove("#timers > Button").expect("remove by selector");
        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(tree.children(parent).is_empty());
    }

    #[test]
    fn mount_under_missing_parent_errors() {
        let (mut app, _parent) = app_with_root();
        let err = app.mount_under("#nope", Button::new("x")).unwrap_err();
        assert_eq!(err, QueryError::NoMatch);
    }

    #[test]
    fn dom_query_mut_supports_remove_and_multi_class_ops() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(Button::new("first")));
        let second = tree.mount(root, Box::new(Button::new("second")));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.query_mut("Button")
            .expect("query mut")
            .add_classes(&["alpha", "beta"])
            .remove_classes(&["alpha"])
            .toggle_classes(&["beta", "gamma"]);

        let gamma = app.query(".gamma").expect("selector should parse");
        assert_eq!(gamma.len(), 2);
        let beta = app.query(".beta").expect("selector should parse");
        assert!(beta.is_empty());

        app.query_mut("Button").expect("query mut").remove();
        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(!tree.contains(first));
        assert!(!tree.contains(second));
    }

    #[test]
    fn dom_query_mut_set_supports_disabled_and_loading() {
        #[derive(Default)]
        struct StateProbe;

        impl Widget for StateProbe {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let probe = tree.mount(root, Box::new(StateProbe::default()));
        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.query_mut("StateProbe")
            .expect("query mut")
            .set(None, None, Some(true), Some(true));

        let tree = app.widget_tree.as_ref().expect("tree exists");
        let state = tree.node_state(probe);
        assert!(state.disabled);
        assert!(state.loading);
    }

    #[test]
    fn dom_query_focus_and_blur_follow_first_match_semantics() {
        struct FocusProbe;

        impl Widget for FocusProbe {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }

            fn focusable(&self) -> bool {
                true
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(FocusProbe));
        let second = tree.mount(root, Box::new(FocusProbe));
        tree.set_focus_state(second, true);
        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        app.query_mut("FocusProbe").expect("query").focus();
        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(tree.node_state(first).focused);
        assert!(!tree.node_state(second).focused);
        app.query_mut("FocusProbe").expect("query").blur();
        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(!tree.node_state(first).focused);
        assert!(!tree.node_state(second).focused);
    }

    #[test]
    fn app_selector_class_actions_mutate_matching_nodes() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let _first = tree.mount(root, Box::new(Button::new("first")));
        let second = tree.mount(root, Box::new(Button::new("second")));
        tree.add_class(second, "selected");

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        let added = app
            .action_add_class("Button", "bulk")
            .expect("selector should parse");
        assert_eq!(added, 2);
        let removed = app
            .action_remove_class(".selected", "selected")
            .expect("selector should parse");
        assert_eq!(removed, 1);
        let toggled = app
            .action_toggle_class("#missing", "ignored")
            .expect("selector should parse");
        assert_eq!(toggled, 0);

        let bulk = app.query(".bulk").expect("selector should parse");
        assert_eq!(bulk.len(), 2);
        let selected = app.query(".selected").expect("selector should parse");
        assert!(selected.is_empty());
    }

    #[test]
    fn app_action_helpers_cover_representative_direct_paths() {
        struct FocusProbe;

        impl Widget for FocusProbe {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }

            fn focusable(&self) -> bool {
                true
            }
        }

        struct RuntimeModeScreen;
        impl crate::screen::Screen for RuntimeModeScreen {
            fn compose(&self) -> Box<dyn Widget> {
                Box::new(AppRoot::new())
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        let first = tree.mount(root, Box::new(FocusProbe));
        let second = tree.mount(root, Box::new(FocusProbe));
        tree.set_css_id(first, Some("first".to_string()));
        tree.set_css_id(second, Some("second".to_string()));
        tree.set_focus_state(first, true);

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);

        assert_eq!(app.action_add_class("FocusProbe", "hot"), Ok(2));
        assert_eq!(app.action_remove_class("#missing", "hot"), Ok(0));
        assert_eq!(app.action_toggle_class("#first", "flip"), Ok(1));
        assert_eq!(app.query(".flip").expect("selector").len(), 1);
        assert_eq!(app.action_focus("second"), Ok(true));
        assert!(app.action_focus_next());
        assert!(app.action_focus_previous());
        app.action_notify("hello", "title", "information");
        assert!(!app.notifications.is_empty());
        assert_eq!(app.action_show_help_panel(), Ok(true));
        assert_eq!(app.action_hide_help_panel(), Ok(true));
        assert!(app.action_change_theme());
        assert!(app.action_toggle_dark());
        let screenshot_filename = format!(
            "textual-rs-test-{}.svg",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        );
        let screenshot_dir = std::env::temp_dir();
        let screenshot_path = screenshot_dir.join(&screenshot_filename);
        let screenshot_dir_str = screenshot_dir.to_string_lossy().to_string();
        assert!(app.action_screenshot(Some(&screenshot_filename), Some(&screenshot_dir_str)));
        assert!(screenshot_path.exists());
        let _ = std::fs::remove_file(&screenshot_path);

        app.add_mode("one", || Box::new(RuntimeModeScreen));
        app.add_mode("two", || Box::new(RuntimeModeScreen));
        assert!(app.action_push_screen("one"));
        assert!(app.switch_mode("two"));
        assert!(app.action_switch_screen("one"));
        assert!(app.action_back());
        assert!(app.action_pop_screen() || app.action_pop_screen());

        let tree = app.widget_tree.as_ref().expect("tree exists");
        assert!(tree.node_state(second).focused);
    }

    #[test]
    fn action_show_help_panel_invalidates_binding_and_help_caches() {
        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        tree.mount(root, Box::new(AppRoot::new()));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.last_binding_hints = vec![BindingHint::new("x", "stale")];
        app.last_binding_hint_sources = vec![node_id_from_ffi(42)];
        app.last_focused_help_source = Some(node_id_from_ffi(99));
        app.last_focused_help_markup = Some("stale help".to_string());

        assert_eq!(app.action_show_help_panel(), Ok(true));
        assert!(app.last_binding_hints.is_empty());
        assert!(app.last_binding_hint_sources.is_empty());
        assert_eq!(app.last_focused_help_source, None);
        assert_eq!(app.last_focused_help_markup, None);
    }

    #[test]
    fn apply_check_action_uses_parsed_action_name_and_parameters() {
        let mut app = App::new().expect("app should initialize");
        app.set_check_action_fn(Arc::new(|action, parameters| {
            if action == "push_screen"
                && parameters == [crate::action::ActionArgument::Str("settings".to_string())]
            {
                Some(false)
            } else {
                Some(true)
            }
        }));

        let mut hints = vec![
            BindingHint::new("s", "Settings").with_action("app.push_screen('settings')"),
            BindingHint::new("q", "Quit").with_action("app.quit"),
        ];
        app.apply_check_action(&mut hints);

        assert_eq!(hints[0].action_name.as_deref(), Some("push_screen"));
        assert_eq!(
            hints[0].action_parameters,
            vec![crate::action::ActionArgument::Str("settings".to_string())]
        );
        assert_eq!(hints[0].enabled, Some(false));
        assert_eq!(hints[1].enabled, Some(true));
    }

    #[test]
    fn screen_suspend_resume_are_dispatched_for_push_pop_and_switch_mode() {
        use std::sync::{Arc, Mutex};

        struct EventLogRoot {
            log: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Widget for EventLogRoot {
            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }

            fn on_event(&mut self, event: &Event, _ctx: &mut crate::event::WidgetCtx) {
                let mut log = self.log.lock().expect("log lock");
                match event {
                    Event::ScreenSuspend => log.push("suspend"),
                    Event::ScreenResume => log.push("resume"),
                    _ => {}
                }
            }
        }

        struct RuntimeModeScreen;
        impl crate::screen::Screen for RuntimeModeScreen {
            fn compose(&self) -> Box<dyn Widget> {
                Box::new(AppRoot::new())
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut tree = WidgetTree::new();
        tree.set_root(Box::new(EventLogRoot {
            log: Arc::clone(&log),
        }));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.add_mode("mode-a", || Box::new(RuntimeModeScreen));
        app.add_mode("mode-b", || Box::new(RuntimeModeScreen));

        app.push_screen(Box::new(RuntimeModeScreen));
        app.pop_screen();
        assert_eq!(
            log.lock().expect("log lock").as_slice(),
            &["suspend", "resume"]
        );

        log.lock().expect("log lock").clear();
        assert!(app.switch_mode("mode-a"));
        log.lock().expect("log lock").clear();
        assert!(app.switch_mode("mode-b"));
        assert_eq!(
            log.lock().expect("log lock").as_slice(),
            &["suspend", "resume"]
        );
    }

    #[test]
    fn queries_resolve_against_active_screen_tree_when_screen_is_pushed() {
        struct BaseMarker;
        impl Widget for BaseMarker {
            fn style_type(&self) -> &'static str {
                "BaseMarker"
            }

            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }
        }

        struct ScreenMarker;
        impl Widget for ScreenMarker {
            fn style_type(&self) -> &'static str {
                "ScreenMarker"
            }

            fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
                Segments::new()
            }
        }

        struct QueryScreen;
        impl crate::screen::Screen for QueryScreen {
            fn compose(&self) -> Box<dyn Widget> {
                Box::new(AppRoot::new().with_child(ScreenMarker))
            }
        }

        let mut tree = WidgetTree::new();
        let root = tree.set_root(Box::new(AppRoot::new()));
        tree.mount(root, Box::new(BaseMarker));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.add_mode("overlay", || Box::new(QueryScreen));

        assert!(app.query_one("BaseMarker").is_ok());
        assert!(matches!(
            app.query_one("ScreenMarker"),
            Err(QueryError::NoMatch)
        ));

        assert!(app.action_push_screen("overlay"));
        assert!(app.query_one("ScreenMarker").is_ok());
        assert!(matches!(
            app.query_one("BaseMarker"),
            Err(QueryError::NoMatch)
        ));

        assert!(app.action_pop_screen());
        assert!(app.query_one("BaseMarker").is_ok());
        assert!(matches!(
            app.query_one("ScreenMarker"),
            Err(QueryError::NoMatch)
        ));
    }

    #[test]
    fn push_screen_focuses_first_focusable_widget_in_screen_tree() {
        struct FocusScreen;
        impl crate::screen::Screen for FocusScreen {
            fn compose(&self) -> Box<dyn Widget> {
                Box::new(
                    AppRoot::new()
                        .with_child(Button::new("First").id("first"))
                        .with_child(Button::new("Second").id("second")),
                )
            }
        }

        let mut tree = WidgetTree::new();
        tree.set_root(Box::new(AppRoot::new()));

        let mut app = App::new().expect("app should initialize");
        app.widget_tree = Some(tree);
        app.add_mode("focus", || Box::new(FocusScreen));

        assert!(app.action_push_screen("focus"));

        let buttons = app.query("Button").expect("button query should resolve");
        assert_eq!(buttons.len(), 2);
        let first = buttons.ids()[0];
        let second = buttons.ids()[1];
        assert_eq!(
            app.active_widget_tree()
                .map(|t| t.node_state(first).focused),
            Some(true)
        );
        assert_eq!(
            app.active_widget_tree()
                .map(|t| t.node_state(second).focused),
            Some(false)
        );
    }

    // -----------------------------------------------------------------------
    // App title / sub-title API tests (DG-02)
    // -----------------------------------------------------------------------

    #[test]
    fn set_title_stores_title_and_enqueues_message() {
        let mut app = App::new().expect("app should initialize");
        assert_eq!(app.title(), "");
        app.set_title("Code Browser");
        assert_eq!(app.title(), "Code Browser");
        assert_eq!(app.pending_app_messages.len(), 1);
    }

    #[test]
    fn set_sub_title_stores_sub_title_and_enqueues_message() {
        let mut app = App::new().expect("app should initialize");
        assert_eq!(app.sub_title(), None);
        app.set_sub_title("/path/to/file.rs");
        assert_eq!(app.sub_title(), Some("/path/to/file.rs"));
        assert_eq!(app.pending_app_messages.len(), 1);
    }

    #[test]
    fn clear_sub_title_removes_sub_title_and_enqueues_message() {
        let mut app = App::new().expect("app should initialize");
        app.set_sub_title("some/path");
        app.clear_sub_title();
        assert_eq!(app.sub_title(), None);
        // Two messages queued (one for set, one for clear).
        assert_eq!(app.pending_app_messages.len(), 2);
    }

    #[test]
    fn drain_pending_app_messages_clears_queue() {
        let mut app = App::new().expect("app should initialize");
        app.set_title("Hello");
        app.set_sub_title("World");
        let drained = app.drain_pending_app_messages();
        assert_eq!(drained.len(), 2);
        assert!(app.pending_app_messages.is_empty());
    }

    // Wave-1 selection-path spike: prove the load-bearing link that a
    // `push_screen_with_callback` callback (running while the screen is popped
    // mid-drain) can defer an app message onto the existing runtime
    // `WidgetCommand::PostMessage` FIFO, so a command-palette selection
    // dismiss(value) becomes a `CommandPaletteCommandSelected` bound for the
    // app-root tree.
    //
    // The other links are already proven elsewhere: dismiss(value) -> callback
    // (screen.rs `dismiss_with_value_invokes_callback_with_value`); the runtime
    // command flush routes `PostMessage` to `pending_widget_posts` ->
    // `dispatch_message_queue_with_runtime` -> `root.on_app_message`
    // (`run_event_loop_reactive_phase`, drained same iteration after
    // `dispatch_background_runtime_messages`); and an app-queue message reaches
    // the adapter `on_app_message`
    // (event_loop.rs `dispatch_message_queue_auto_calls_app_message_when_root_message_unhandled`).
    #[test]
    fn screen_callback_defers_app_message_via_widget_command_on_dismiss() {
        use crate::message::CommandPaletteCommandSelected;
        use crate::runtime::commands::{take_widget_commands, WidgetCommand};
        use crate::screen::{Screen, ScreenMessageCtx, ScreenResult};
        use crate::widgets::Widget;

        // The dismiss-result value carried from the palette screen to the callback.
        #[derive(Clone)]
        struct SelectedCommandId {
            id: String,
            title: String,
        }

        // A stub palette screen that dismisses with the selected command id when
        // it observes any key (standing in for a CommandList `OptionSelected`).
        struct StubScreen;
        impl Screen for StubScreen {
            fn name(&self) -> &str {
                "CommandPaletteScreen"
            }
            fn compose(&self) -> Box<dyn Widget> {
                struct Empty;
                impl Widget for Empty {
                    fn render(
                        &self,
                        _c: &rich_rs::Console,
                        _o: &rich_rs::ConsoleOptions,
                    ) -> rich_rs::Segments {
                        rich_rs::Segments::new()
                    }
                }
                Box::new(Empty)
            }
            fn on_event(&mut self, event: &Event, ctx: &mut ScreenMessageCtx) {
                if let Event::Key(_) = event {
                    ctx.dismiss(SelectedCommandId {
                        id: "quit".to_string(),
                        title: "Quit".to_string(),
                    });
                }
            }
        }

        let mut app = App::new().expect("app should initialize");
        // The selection callback defers the command via the runtime WidgetCommand
        // FIFO (exactly what the adapter's command-palette open path will do at
        // push time) — no captured state, stays `Send`, main-thread only.
        app.push_screen_with_callback(
            Box::new(StubScreen),
            Box::new(move |result| {
                if let ScreenResult::Value(v) = result {
                    if let Ok(sel) = v.downcast::<SelectedCommandId>() {
                        crate::runtime::commands::enqueue_widget_command(
                            WidgetCommand::PostMessage(MessageEvent::new(
                                NodeId::default(),
                                CommandPaletteCommandSelected {
                                    id: sel.id,
                                    title: sel.title,
                                },
                            )),
                        );
                    }
                }
            }),
        );

        // Drive a key into the active screen tree so the screen's `on_event`
        // handler stages the dismissal (writes the dismiss slot), mirroring a
        // real selection gesture.
        {
            let esc = crate::keys::KeyEventData::from_crossterm(
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Enter,
                    crossterm::event::KeyModifiers::NONE,
                ),
            );
            let tree = app.active_widget_tree_mut().expect("screen tree active");
            let _ = crate::runtime::dispatch_event_tree(tree, None, &Event::Key(esc));
        }

        // A single background drain: pops the screen (invoking the callback,
        // which defers the message onto the WidgetCommand FIFO).
        let _ = app.drain_pending_app_messages();
        // The screen was popped by the dismissal drain.
        assert!(app.screen_stack.is_empty());

        // The callback deferred the command onto the runtime FIFO; the shared
        // reactive/command flush (`run_event_loop_reactive_phase`) applies it and
        // routes it to the (now-active) app-root tree.
        let commands = take_widget_commands();
        let selected = commands
            .iter()
            .find_map(|cmd| match cmd {
                WidgetCommand::PostMessage(m) => m.downcast_ref::<CommandPaletteCommandSelected>(),
                _ => None,
            })
            .expect("selection callback should defer a CommandPaletteCommandSelected PostMessage");
        assert_eq!(selected.id, "quit");
        assert_eq!(selected.title, "Quit");
    }

    #[test]
    fn enqueued_message_is_screen_title_changed() {
        use crate::message::ScreenTitleChanged;
        let mut app = App::new().expect("app should initialize");
        app.set_title("My App");
        app.set_sub_title("some/path");
        let msgs = app.drain_pending_app_messages();
        // Second message carries both title and subtitle.
        let m = msgs[1]
            .downcast_ref::<ScreenTitleChanged>()
            .expect("expected ScreenTitleChanged message");
        assert_eq!(m.title.as_deref(), Some("My App"));
        assert_eq!(m.sub_title.as_deref(), Some("some/path"));
    }

    fn app_assign_style_id(tree: &mut WidgetTree, node: NodeId, id: &str) {
        // CSS id is stored in the node record only; no wrapper struct needed.
        tree.set_css_id(node, Some(id.to_string()));
    }

    // ── App-level timer (set_interval / set_timer) deterministic tests ──────
    //
    // These drive the manual clock and drain+run the callback path directly,
    // asserting exactly how many times a callback fired after N advances —
    // no wall-clock sleeping, no time-dependent goldens.

    use std::sync::atomic::{AtomicU64, Ordering};

    /// Advance the manual clock and run any due app-timer callbacks, returning
    /// how many callbacks the runtime invoked this step.
    fn tick_timers(app: &mut App, delta: Duration) -> usize {
        app.advance_timers(delta);
        // Drain ready timers: app-callback ids land in `pending_timer_fires`.
        let _widget_msgs = app.drain_ready_timers();
        let before = app.pending_timer_fires.len();
        let mut ctx = crate::event::EventCtx::default();
        app.run_due_timer_callbacks(&mut ctx);
        before
    }

    #[test]
    fn set_interval_callback_fires_once_per_advance() {
        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let count = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&count);
        app.set_interval(
            Duration::from_secs(1),
            None,
            false,
            Box::new(move |_app, _ctx| {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );

        for _ in 0..5 {
            tick_timers(&mut app, Duration::from_secs(1));
        }
        assert_eq!(count.load(Ordering::SeqCst), 5, "callback fires 5 times");
    }

    #[test]
    fn set_timer_callback_fires_exactly_once() {
        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let count = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&count);
        let handle = app.set_timer(
            Duration::from_secs(2),
            Box::new(move |_app, _ctx| {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );

        // Before the deadline: no fire.
        tick_timers(&mut app, Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        // Crossing the deadline: exactly one fire, timer auto-removed.
        tick_timers(&mut app, Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(!app.timer_is_active(handle), "one-shot timer is removed");
        // Further advances never fire again.
        tick_timers(&mut app, Duration::from_secs(10));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stop_timer_prevents_further_callbacks() {
        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let count = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&count);
        let handle = app.set_interval(
            Duration::from_secs(1),
            None,
            false,
            Box::new(move |_app, _ctx| {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );

        tick_timers(&mut app, Duration::from_secs(1));
        tick_timers(&mut app, Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        app.stop_timer(handle);
        tick_timers(&mut app, Duration::from_secs(5));
        assert_eq!(count.load(Ordering::SeqCst), 2, "stopped timer is silent");
    }

    #[test]
    fn pause_and_resume_gate_callbacks() {
        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let count = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&count);
        let handle = app.set_interval(
            Duration::from_secs(1),
            None,
            false,
            Box::new(move |_app, _ctx| {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );

        tick_timers(&mut app, Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        app.pause_timer(handle);
        tick_timers(&mut app, Duration::from_secs(10));
        assert_eq!(count.load(Ordering::SeqCst), 1, "paused: no fires");
        app.resume_timer(handle);
        tick_timers(&mut app, Duration::from_secs(1));
        assert_eq!(count.load(Ordering::SeqCst), 2, "resumed: fires again");
    }

    #[test]
    fn bounded_interval_fires_repeat_times_then_stops() {
        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let count = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&count);
        let handle = app.set_interval(
            Duration::from_secs(1),
            Some(3),
            false,
            Box::new(move |_app, _ctx| {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );

        for _ in 0..6 {
            tick_timers(&mut app, Duration::from_secs(1));
        }
        assert_eq!(count.load(Ordering::SeqCst), 3, "fires exactly repeat=3");
        assert!(!app.timer_is_active(handle));
    }

    #[test]
    fn timer_callback_can_mutate_app_struct_via_with_app_struct() {
        // A callback that reads `&mut T` (the app struct) and bumps a field,
        // exercising the `with_app_struct` bridge used by reactive-fanout demos.
        struct FakeAppStruct {
            value: u64,
        }

        let mut app = App::new().expect("app");
        app.use_manual_timer_clock();
        let app_struct: Arc<Mutex<dyn Any + Send>> =
            Arc::new(Mutex::new(FakeAppStruct { value: 0 }));
        let observe = Arc::clone(&app_struct);
        app.set_app_struct(Arc::clone(&app_struct));

        app.set_interval(
            Duration::from_secs(1),
            None,
            false,
            Box::new(|app, ctx| {
                app.with_app_struct::<FakeAppStruct, _>(
                    |state, _app, _ctx| {
                        state.value += 1;
                    },
                    ctx,
                );
            }),
        );

        for _ in 0..4 {
            tick_timers(&mut app, Duration::from_secs(1));
        }
        let guard = observe.lock().unwrap();
        let typed = guard.downcast_ref::<FakeAppStruct>().unwrap();
        assert_eq!(typed.value, 4, "app-struct field bumped once per fire");
    }

    #[test]
    fn ansi_color_env_seed_maps_to_explicit_override() {
        assert_eq!(ansi_color_from_env(Some("1")), Some(true));
        assert_eq!(ansi_color_from_env(Some("0")), Some(false));
        assert_eq!(ansi_color_from_env(Some("")), None);
        assert_eq!(ansi_color_from_env(Some("yes")), None);
        assert_eq!(ansi_color_from_env(None), None);
    }

    #[test]
    fn no_color_env_matches_python_presence_check() {
        // Python: `environ.pop("NO_COLOR", None) is not None`, so any value
        // (even empty) enables it.
        assert!(no_color_from_env(true, None));
        assert!(!no_color_from_env(false, None));
        // The older Rust-only switch still works.
        assert!(no_color_from_env(false, Some("1")));
        assert!(!no_color_from_env(false, Some("0")));
    }

    #[test]
    fn native_ansi_color_prefers_override_then_theme_flag() {
        // Python `native_ansi_color`:
        // `current_theme.ansi if ansi_color is None else ansi_color`.
        let mut app = App::new().expect("app should initialize");
        app.ansi_color = None;
        app.theme_ansi = false;
        app.pending_force_relayout = false;
        assert!(!app.native_ansi_color());

        // An ANSI theme flips native mode when there is no override.
        app.theme_ansi = true;
        assert!(app.native_ansi_color());

        // Explicit `Some(false)` wins over the theme and requests a restyle.
        app.set_ansi_color(Some(false));
        assert_eq!(app.ansi_color(), Some(false));
        assert!(!app.native_ansi_color());
        assert!(!app.css_runtime_pseudos().1);
        assert!(app.take_pending_force_relayout());

        // Setting the same resolved value again does not invalidate.
        app.set_ansi_color(Some(false));
        assert!(!app.take_pending_force_relayout());

        // `None` follows the theme again.
        app.set_ansi_color(None);
        assert!(app.native_ansi_color());
        assert!(app.take_pending_force_relayout());
    }
}
