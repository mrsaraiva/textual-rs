//! Screen-level text selection (Python `Screen` select state).
//!
//! Port of the selection model Python Textual 8.2 runs in `screen.py` /
//! `selection.py`: a press records a [`SelectStart`] (the container under the
//! pointer, plus the content widget and content offset when the press lands on
//! text), each pointer move records a [`SelectEnd`], and the pair is turned
//! into a per-widget [`Selection`] map. A selection that starts and ends on the
//! same content widget is a single range; anything else walks the DOM in
//! selection order and selects every selectable widget inside the selection
//! shape, including content scrolled out of view inside scrollable containers
//! (Python 8.2.0 "selecting over containers").
//!
//! Widgets take part through the [`Selectable`](crate::widgets::Selectable)
//! hooks: `selection_at` maps a content-local cell to a content offset (the
//! analogue of Python's per-segment `offset` meta), `selection_all_range`
//! resolves open ends, and `update_selection` / `clear_selection` /
//! `get_selection` hold and report the widget's part of the selection.

use std::time::Duration;

use crate::message::{MessageEvent, ScrollbarAxis, ScrollbarScrollTo, TextSelected};
use crate::node_id::NodeId;
use crate::selection::{Selection, anchor_key};
use crate::widget_tree::WidgetTree;
use crate::widgets::WidgetSelectionAnchor;

use super::App;
use super::helpers::{node_is_system_widget, tree_render_shift};
use super::types::PendingInvalidation;

// ---------------------------------------------------------------------------
// Geometry (Python `geometry.Region` / `geometry.Shape` subset)
// ---------------------------------------------------------------------------

/// A screen-space rectangle (Python `Region`), signed so off-screen content
/// (scrolled out of view) keeps its real position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Region {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl Region {
    pub(crate) const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub(crate) fn right(self) -> i32 {
        self.x + self.width
    }

    pub(crate) fn bottom(self) -> i32 {
        self.y + self.height
    }

    /// Python `bool(region)`: a region with an area.
    pub(crate) fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub(crate) fn contains_point(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    pub(crate) fn overlaps(self, other: Region) -> bool {
        self.right() > other.x
            && self.x < other.right()
            && self.bottom() > other.y
            && self.y < other.bottom()
    }

    /// Python `Region.intersection`.
    pub(crate) fn intersection(self, other: Region) -> Region {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        Region::new(x1, y1, (x2 - x1).max(0), (y2 - y1).max(0))
    }
}

/// Python `Shape.selection_bounds`: the area a text selection between two
/// screen offsets covers inside `container` (first line from the start
/// column, full middle lines, last line up to the end column).
fn selection_bounds(container: Region, start: (i32, i32), end: (i32, i32)) -> Vec<Region> {
    let (start, end) = if (start.1, start.0) > (end.1, end.0) {
        (end, start)
    } else {
        (start, end)
    };
    let (start_x, start_y) = start;
    let (end_x, end_y) = end;
    if start_x == container.x && end_x == container.right() {
        return vec![Region::new(
            container.x,
            start_y,
            container.width,
            end_y - start_y + 1,
        )];
    }
    if start_y == end_y {
        return vec![Region::new(start_x, start_y, end_x - start_x, 1)];
    }
    let mut regions = vec![Region::new(
        start_x,
        start_y,
        container.right() - start_x,
        1,
    )];
    if end_y - start_y > 1 {
        regions.push(Region::new(
            container.x,
            start_y + 1,
            container.width,
            end_y - start_y - 1,
        ));
    }
    regions.push(Region::new(container.x, end_y, end_x - container.x, 1));
    regions
}

/// Python `split_horizontal`: rows above `cut` and rows from `cut` down.
fn split_horizontal(region: Region, cut: i32) -> (Region, Region) {
    let cut = cut.clamp(0, region.height.max(0));
    (
        Region::new(region.x, region.y, region.width, cut),
        Region::new(region.x, region.y + cut, region.width, region.height - cut),
    )
}

/// Python `_auto_scroll.get_auto_scroll_regions`: the bands at the top and
/// bottom of a scrollable region that auto-scroll while selecting. Each band
/// is `auto_scroll_lines` tall but never more than its half of the region, so
/// the two never overlap.
pub(crate) fn get_auto_scroll_regions(region: Region, auto_scroll_lines: i32) -> (Region, Region) {
    let (top_half, bottom_half) = split_horizontal(region, region.height / 2);
    let up =
        Region::new(region.x, region.y, region.width, auto_scroll_lines).intersection(top_half);
    let down = Region::new(
        region.x,
        region.y + region.height - auto_scroll_lines,
        region.width,
        auto_scroll_lines,
    )
    .intersection(bottom_half);
    (up, down)
}

fn shape_overlaps(shape: &[Region], region: Region) -> bool {
    shape.iter().any(|part| part.overlaps(region))
}

// ---------------------------------------------------------------------------
// Select state (Python `selection.SelectStart` / `SelectEnd` / `SelectState`)
// ---------------------------------------------------------------------------

/// Where a selection started (Python `SelectStart`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectStart {
    /// The container under the pointer.
    pub(crate) container: NodeId,
    /// Pointer position relative to the container's region at press time.
    pub(crate) container_pointer_delta: (i32, i32),
    /// The container's scroll offset at press time.
    pub(crate) container_initial_scroll_offset: (i32, i32),
    /// The content widget under the pointer, if the press landed on content.
    pub(crate) content_widget: Option<NodeId>,
    /// The content offset under the pointer, if any.
    pub(crate) content_offset: Option<WidgetSelectionAnchor>,
}

/// Where a selection currently ends (Python `SelectEnd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectEnd {
    pub(crate) container: NodeId,
    pub(crate) content_widget: Option<NodeId>,
    pub(crate) content_offset: Option<WidgetSelectionAnchor>,
}

/// The in-progress selection (Python `SelectState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectState {
    /// Current pointer position in screen space.
    pub(crate) screen_offset: (i32, i32),
    pub(crate) start: SelectStart,
    pub(crate) end: Option<SelectEnd>,
}

/// Runtime selection state for the active screen (Python `Screen.selections`,
/// `Screen._select_state`, `Screen._selecting`, `Screen._mouse_down_offset`).
#[derive(Debug, Default)]
pub(crate) struct ScreenSelection {
    /// Tree the state belongs to; a screen switch starts from a clean state.
    pub(crate) tree_id: Option<u64>,
    pub(crate) select_state: Option<SelectState>,
    /// True between a press that started a selection and the matching release.
    pub(crate) selecting: bool,
    /// Selected widgets in selection order, with their selected range.
    pub(crate) selections: Vec<(NodeId, Selection)>,
    /// Screen offset of the last press (a release at the same cell is a click).
    pub(crate) mouse_down_offset: Option<(u16, u16)>,
    /// Click chain length of the last press (1 = single, 2 = double, ...).
    pub(crate) down_click_count: u8,
    /// Last pointer position seen, used for pointer deltas.
    pub(crate) last_pointer: Option<(u16, u16)>,
    /// Running select auto-scroll (Python `_auto_select_scroll_timer`).
    pub(crate) auto_scroll: Option<AutoScroll>,
    /// The auto-scroll timer fired (or auto-scroll just started) and a
    /// step is waiting to run.
    pub(crate) auto_scroll_due: bool,
}

/// Python `Screen._start_auto_scroll` state: the timer scrolling a container
/// while a selection drag rests in one of its edge bands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AutoScroll {
    /// Runtime timer driving the steps (one per frame).
    pub(crate) timer_id: u64,
    /// The scroll host being scrolled.
    pub(crate) container: NodeId,
    /// Lines to scroll per step (negative scrolls up; may be fractional).
    pub(crate) lines_per_step: f32,
    /// Fractional scroll target, so slow speeds still advance on integer
    /// scroll hosts.
    pub(crate) target_y: f32,
}

/// Python `constants.MAX_FPS` default: auto-scroll steps once per frame.
const SELECT_AUTO_SCROLL_FPS: f32 = 60.0;

/// Defaults mirroring Python `App.ENABLE_SELECT_AUTO_SCROLL`,
/// `App.SELECT_AUTO_SCROLL_LINES` and `App.SELECT_AUTO_SCROLL_SPEED`.
pub(crate) const DEFAULT_ENABLE_SELECT_AUTO_SCROLL: bool = true;
pub(crate) const DEFAULT_SELECT_AUTO_SCROLL_LINES: usize = 3;
pub(crate) const DEFAULT_SELECT_AUTO_SCROLL_SPEED: f32 = 60.0;

// ---------------------------------------------------------------------------
// Tree geometry queries used by the selection walk
// ---------------------------------------------------------------------------

struct SelectGeometry<'a> {
    tree: &'a WidgetTree,
}

impl<'a> SelectGeometry<'a> {
    fn new(tree: &'a WidgetTree) -> Self {
        Self { tree }
    }

    fn is_root(&self, node: NodeId) -> bool {
        self.tree.root() == Some(node)
    }

    /// Python `Widget.region`: the node's on-screen box (excluding margin).
    fn region(&self, node: NodeId) -> Region {
        let Some(n) = self.tree.get(node) else {
            return Region::default();
        };
        let (sx, sy) = tree_render_shift(self.tree, node);
        let rect = n.layout_rect;
        Region::new(
            rect.x0 + sx,
            rect.y0 + sy,
            i32::from(rect.width()),
            i32::from(rect.height()),
        )
    }

    /// Python `Widget.content_region`: the on-screen box inside the gutter.
    fn content_region(&self, node: NodeId) -> Region {
        let Some(n) = self.tree.get(node) else {
            return Region::default();
        };
        let content = n.content_rect;
        let rect = if content.x1 > content.x0 && content.y1 > content.y0 {
            content
        } else {
            n.layout_rect
        };
        let (sx, sy) = tree_render_shift(self.tree, node);
        Region::new(
            rect.x0 + sx,
            rect.y0 + sy,
            i32::from(rect.width()),
            i32::from(rect.height()),
        )
    }

    fn scroll_offset(&self, node: NodeId) -> (i32, i32) {
        self.tree.get(node).map_or((0, 0), |n| {
            let (x, y) = n.widget.scroll_offset();
            (x as i32, y as i32)
        })
    }

    fn allow_select(&self, node: NodeId) -> bool {
        !node_is_system_widget(self.tree, node)
            && self.tree.get(node).is_some_and(|n| n.widget.allow_select())
    }

    /// The screen node of this tree (Python `widget.screen`): the first node
    /// in tree order whose CSS type is `Screen` (the app's `AppRoot`, or a
    /// pushed screen's root host).
    fn screen_node(&self) -> Option<NodeId> {
        let is_screen = |node: NodeId| {
            self.tree.get(node).is_some_and(|n| {
                n.widget.style_type() == "Screen"
                    || n.widget.style_type_aliases().contains(&"Screen")
            })
        };
        let root = self.tree.root()?;
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some(node) = queue.pop_front() {
            if is_screen(node) {
                return Some(node);
            }
            queue.extend(self.tree.children(node).iter().copied());
        }
        None
    }

    /// Python `Screen.allow_select` for the active screen (`True` when the
    /// tree has no screen node).
    fn screen_allows_select(&self) -> bool {
        self.screen_node()
            .and_then(|node| self.tree.get(node))
            .is_none_or(|n| n.widget.allow_select())
    }

    /// Python `Widget.is_container`: the node has DOM children. Scrollbar
    /// lanes are runtime chrome (not DOM children in Python) and don't count.
    fn is_container(&self, node: NodeId) -> bool {
        self.tree
            .children(node)
            .iter()
            .any(|&child| !node_is_system_widget(self.tree, child))
    }

    /// Python `displayed_and_visible_children`, sorted in selection order
    /// (Python `_selection_order`: region `(y, x)`).
    fn selection_children(&self, node: NodeId) -> Vec<NodeId> {
        let mut children: Vec<(i32, i32, NodeId)> = self
            .tree
            .children(node)
            .iter()
            .copied()
            .filter(|&child| {
                !node_is_system_widget(self.tree, child)
                    && self.tree.get(child).is_some_and(|n| {
                        n.display && n.visibility == crate::style::Visibility::Visible
                    })
            })
            .map(|child| {
                let region = self.region(child);
                (region.y, region.x, child)
            })
            .collect();
        children.sort_by_key(|&(y, x, _)| (y, x));
        children.into_iter().map(|(_, _, child)| child).collect()
    }

    /// Scroll metrics of a scroll host: `(offset_y, max_scroll_x, max_scroll_y)`.
    fn scroll_metrics(&self, node: NodeId) -> Option<(f32, i32, i32)> {
        let n = self.tree.get(node)?;
        let (viewport_w, viewport_h) = n.widget.scroll_viewport_size()?;
        let (virtual_w, virtual_h) = super::render::host_virtual_content_size(self.tree, node)?;
        let max_x = virtual_w.saturating_sub(viewport_w) as i32;
        let max_y = virtual_h.saturating_sub(viewport_h) as i32;
        Some((n.widget.scroll_offset_f32().1, max_x, max_y))
    }

    /// Python `Widget.allow_vertical_scroll`: a scroll host that can scroll
    /// vertically (it overflows and its `overflow-y` is not `hidden`).
    fn allow_vertical_scroll(&self, node: NodeId) -> bool {
        let Some((_, _, max_y)) = self.scroll_metrics(node) else {
            return false;
        };
        if max_y <= 0 {
            return false;
        }
        let disabled = self.tree.get(node).is_some_and(|n| n.state.disabled);
        let hidden = super::helpers::resolve_style_in_tree(self.tree, node)
            .and_then(|style| style.overflow_y)
            .is_some_and(|overflow| overflow == crate::style::Overflow::Hidden);
        !disabled && !hidden
    }

    /// Python `is_scrollable and (max_scroll_y > 0 or max_scroll_x > 0)`.
    fn has_hidden_content(&self, node: NodeId) -> bool {
        self.scroll_metrics(node)
            .is_some_and(|(_, max_x, max_y)| max_x > 0 || max_y > 0)
    }

    /// The topmost displayed node whose on-screen box contains `(x, y)`,
    /// clipped by every ancestor scroll host's viewport (Python
    /// `Compositor.get_widget_at` over the visible map). Unlike the painted
    /// cell metadata, this also finds containers in their empty space.
    fn widget_at(&self, x: i32, y: i32) -> Option<NodeId> {
        let root = self.tree.root()?;
        let clip = self.region(root);
        self.hit(root, clip, x, y)
    }

    fn hit(&self, node: NodeId, clip: Region, x: i32, y: i32) -> Option<NodeId> {
        let visible = self.region(node).intersection(clip);
        if !visible.contains_point(x, y) {
            return None;
        }
        let clips_children = self.tree.get(node).is_some_and(|n| {
            n.widget.scroll_viewport_size().is_some() || n.widget.clips_descendants_to_content()
        });
        let child_clip = if clips_children {
            self.content_region(node).intersection(clip)
        } else {
            clip
        };
        // Later children paint over earlier ones.
        for &child in self.tree.children(node).iter().rev() {
            let shown = self
                .tree
                .get(child)
                .is_some_and(|n| n.display && n.visibility == crate::style::Visibility::Visible);
            if !shown || node_is_system_widget(self.tree, child) {
                continue;
            }
            if let Some(hit) = self.hit(child, child_clip, x, y) {
                return Some(hit);
            }
        }
        Some(node)
    }

    /// Python `Widget.get_common_ancestor` (strict ancestors).
    fn common_ancestor(&self, a: NodeId, b: NodeId) -> Option<NodeId> {
        let ancestors_b = self.tree.ancestors(b);
        self.tree
            .ancestors(a)
            .into_iter()
            .find(|candidate| ancestors_b.contains(candidate))
    }

    /// Python `SelectStart.pointer_start_offset`: the press position, kept
    /// pinned to the content under it as containers scroll.
    ///
    /// Python adds the container's scroll delta here, which moves the start
    /// the wrong way while auto-scrolling (verified against 8.2.8: the
    /// selection loses its start widget). The start is subtracted instead so
    /// it tracks the content, which is what the docstring ("adjusted for
    /// scroll") describes.
    fn pointer_start_offset(&self, start: &SelectStart) -> (i32, i32) {
        let region = self.region(start.container);
        let (scroll_x, scroll_y) = self.scroll_offset(start.container);
        let (initial_x, initial_y) = start.container_initial_scroll_offset;
        (
            region.x + start.container_pointer_delta.0 - (scroll_x - initial_x),
            region.y + start.container_pointer_delta.1 - (scroll_y - initial_y),
        )
    }
}

fn transpose(offset: (i32, i32)) -> (i32, i32) {
    (offset.1, offset.0)
}

impl SelectState {
    fn is_single_content_widget(&self, end: &SelectEnd) -> bool {
        self.start.content_widget.is_some()
            && self.start.content_widget == end.content_widget
            && self.start.content_offset.is_some()
            && end.content_offset.is_some()
    }

    /// Python `SelectState.select_container`.
    fn select_container(&self, geo: &SelectGeometry<'_>, end: &SelectEnd) -> NodeId {
        let first = self.start.content_widget.unwrap_or(self.start.container);
        let second = end.content_widget.unwrap_or(end.container);
        if geo.is_root(first) {
            return first;
        }
        if geo.is_root(second) {
            return second;
        }
        geo.common_ancestor(first, second).unwrap_or(first)
    }

    /// Python `SelectState._walk_selected_widgets`.
    fn walk_selected_widgets(&self, geo: &SelectGeometry<'_>, end: &SelectEnd) -> Vec<NodeId> {
        let select_container = self.select_container(geo, end);
        let pointer_start = geo.pointer_start_offset(&self.start);
        let bounds = selection_bounds(
            geo.region(select_container),
            pointer_start,
            self.screen_offset,
        );

        let (ordered_start, ordered_end) =
            if transpose(pointer_start) > transpose(self.screen_offset) {
                (self.screen_offset, pointer_start)
            } else {
                (pointer_start, self.screen_offset)
            };
        let start_y = ordered_start.1;
        let end_y = ordered_end.1;

        let (first_content, last_content) =
            if transpose(pointer_start) <= transpose(self.screen_offset) {
                (self.start.content_widget, end.content_widget)
            } else {
                (end.content_widget, self.start.content_widget)
            };

        let mut walker = SelectWalker {
            geo,
            bounds: &bounds,
            start_y,
            end_y,
            first_content,
            last_content,
            selected: Vec::new(),
        };
        walker.visit(select_container);
        walker.selected
    }

    /// Python `SelectState._apply_content_selections`: the end widgets get a
    /// partial range from (or to) the pointer's content offset.
    fn apply_content_selections(
        &self,
        geo: &SelectGeometry<'_>,
        end: &SelectEnd,
        selections: &mut Vec<(NodeId, Selection)>,
    ) {
        let mut start_widget = self.start.content_widget;
        let mut start_offset = self.start.content_offset;
        let mut end_widget = end.content_widget;
        let mut end_offset = end.content_offset;
        if transpose(self.screen_offset) < transpose(geo.pointer_start_offset(&self.start)) {
            std::mem::swap(&mut start_widget, &mut end_widget);
            std::mem::swap(&mut start_offset, &mut end_offset);
        }
        if let (Some(widget), Some(offset)) = (start_widget, start_offset) {
            upsert_selection(selections, widget, Selection::new(Some(offset), None));
        }
        if let (Some(widget), Some(offset)) = (end_widget, end_offset) {
            upsert_selection(selections, widget, Selection::new(None, Some(offset)));
        }
    }
}

/// Insert or replace keeping the original position (Python dict semantics).
fn upsert_selection(selections: &mut Vec<(NodeId, Selection)>, node: NodeId, selection: Selection) {
    if let Some(entry) = selections.iter_mut().find(|(id, _)| *id == node) {
        entry.1 = selection;
    } else {
        selections.push((node, selection));
    }
}

struct SelectWalker<'g, 'a> {
    geo: &'g SelectGeometry<'a>,
    bounds: &'g [Region],
    start_y: i32,
    end_y: i32,
    first_content: Option<NodeId>,
    last_content: Option<NodeId>,
    selected: Vec<NodeId>,
}

impl SelectWalker<'_, '_> {
    /// Descendants of `root`, depth first, in selection order.
    fn walk_in_select_order(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<std::vec::IntoIter<NodeId>> =
            vec![self.geo.selection_children(root).into_iter()];
        while let Some(iter) = stack.last_mut() {
            match iter.next() {
                None => {
                    stack.pop();
                }
                Some(widget) => {
                    out.push(widget);
                    let children = self.geo.selection_children(widget);
                    if !children.is_empty() {
                        stack.push(children.into_iter());
                    }
                }
            }
        }
        out
    }

    /// Python `collect_range`.
    fn collect_range(
        &mut self,
        container: NodeId,
        from_widget: Option<NodeId>,
        to_widget: Option<NodeId>,
        from_y: Option<i32>,
        to_y: Option<i32>,
    ) {
        let mut started = from_widget.is_none() && from_y.is_none();
        for descendant in self.walk_in_select_order(container) {
            if self.geo.is_container(descendant) || !self.geo.allow_select(descendant) {
                continue;
            }
            let widget_y = self.geo.content_region(descendant).y;
            if !started {
                if let Some(from) = from_widget {
                    if descendant == from {
                        started = true;
                    } else {
                        continue;
                    }
                } else if from_y.is_some_and(|from_y| widget_y >= from_y) {
                    started = true;
                } else {
                    continue;
                }
            }
            if to_widget.is_none() && to_y.is_some_and(|to_y| widget_y > to_y) {
                return;
            }
            self.selected.push(descendant);
            if to_widget == Some(descendant) {
                return;
            }
        }
    }

    /// Python `visit`.
    fn visit(&mut self, root: NodeId) {
        for child in self.geo.selection_children(root) {
            if self.geo.is_container(child) {
                let child_region = self.geo.region(child);
                if child_region.is_empty() || !shape_overlaps(self.bounds, child_region) {
                    continue;
                }
                if self.geo.has_hidden_content(child) {
                    let extends_above = self.start_y < child_region.y;
                    let extends_below = self.end_y >= child_region.bottom();
                    if extends_above && extends_below {
                        self.collect_range(child, None, None, None, None);
                        continue;
                    }
                    if extends_above {
                        match self.last_content {
                            Some(last) => self.collect_range(child, None, Some(last), None, None),
                            None => self.collect_range(child, None, None, None, Some(self.end_y)),
                        }
                        continue;
                    }
                    if extends_below {
                        match self.first_content {
                            Some(first) => self.collect_range(child, Some(first), None, None, None),
                            None => self.collect_range(child, None, None, Some(self.start_y), None),
                        }
                        continue;
                    }
                }
                self.visit(child);
            } else if self.geo.allow_select(child)
                && shape_overlaps(self.bounds, self.geo.content_region(child))
            {
                self.selected.push(child);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// App integration
// ---------------------------------------------------------------------------

impl App {
    /// Drop selection state that belongs to a different (inactive) screen tree.
    fn sync_selection_tree(&mut self) {
        let tree_id = self.active_widget_tree().map(WidgetTree::tree_id);
        if self.screen_selection.tree_id != tree_id {
            self.stop_auto_scroll();
            self.screen_selection = ScreenSelection {
                tree_id,
                ..ScreenSelection::default()
            };
        }
    }

    /// Python `Compositor.get_widget_and_offset_at`: the widget under a screen
    /// cell and the content offset under it.
    ///
    /// The pointer is mapped into the widget's content box first. Below the
    /// content it resolves to the bottom-right cell, and left of / above the
    /// content it clamps to the first column / row (Python 8.2.6, selecting
    /// outside of the text). The widget's `selection_at` then maps the cell to
    /// a content offset; a cell past the end of a line resolves to the end of
    /// that line, and a row without text has no offset.
    pub(crate) fn widget_and_offset_at(
        &self,
        screen_x: u16,
        screen_y: u16,
    ) -> (Option<NodeId>, Option<WidgetSelectionAnchor>) {
        let Some(tree) = self.active_widget_tree() else {
            return (None, None);
        };
        let geo = SelectGeometry::new(tree);
        // Painted-cell hit first; container space that paints no widget cell
        // falls back to the clipped layout walk (Python hit-tests regions).
        let Some(widget) = self
            .widget_at_auto(screen_x, screen_y)
            .or_else(|| geo.widget_at(i32::from(screen_x), i32::from(screen_y)))
        else {
            return (None, None);
        };
        if !geo.allow_select(widget) {
            return (Some(widget), None);
        }
        let content = geo.content_region(widget);
        let (mut x, mut y) = (
            i32::from(screen_x) - content.x,
            i32::from(screen_y) - content.y,
        );
        if i32::from(screen_y) >= content.bottom() {
            x = content.width - 1;
            y = content.height - 1;
        }
        // Map through `content-align`: the widget rendered its text at the
        // top-left of the block the runtime then aligned in the content box.
        let (align_x, align_y) = crate::widgets::content_align_offset(widget);
        let x = (x - i32::try_from(align_x).unwrap_or(i32::MAX)).max(0);
        let y = (y - i32::try_from(align_y).unwrap_or(i32::MAX)).max(0);
        let offset = tree.get(widget).and_then(|node| {
            node.widget.selection_at(
                x.min(i32::from(u16::MAX)) as u16,
                y.min(i32::from(u16::MAX)) as u16,
            )
        });
        (Some(widget), offset)
    }

    /// Python `Screen._forward_event` (`MouseDown`): start a select state
    /// when the press lands on a widget that allows selection.
    fn begin_select_state(&mut self, screen_x: u16, screen_y: u16) {
        let (widget, offset) = self.widget_and_offset_at(screen_x, screen_y);
        let state = self.active_widget_tree().and_then(|tree| {
            let geo = SelectGeometry::new(tree);
            let widget = widget.filter(|&w| geo.allow_select(w))?;
            let (container, content_widget, content_offset) = match offset {
                Some(offset) => {
                    let container = if geo.is_root(widget) {
                        widget
                    } else {
                        tree.parent(widget).unwrap_or(widget)
                    };
                    (container, Some(widget), Some(offset))
                }
                None => (widget, None, None),
            };
            let region = geo.region(container);
            let pointer = (i32::from(screen_x), i32::from(screen_y));
            Some(SelectState {
                screen_offset: pointer,
                start: SelectStart {
                    container,
                    container_pointer_delta: (pointer.0 - region.x, pointer.1 - region.y),
                    container_initial_scroll_offset: geo.scroll_offset(container),
                    content_widget,
                    content_offset,
                },
                end: None,
            })
        });
        self.screen_selection.select_state = state;
        self.set_selecting(state.is_some());
    }

    /// Resolve the select end under a screen cell (Python's `MouseMove`
    /// branch of `Screen._forward_event`). Returns the widget under the
    /// pointer, or `None` when there is none (the end is left as it was).
    fn update_select_end(&mut self, screen_x: u16, screen_y: u16) -> Option<NodeId> {
        let (widget, offset) = self.widget_and_offset_at(screen_x, screen_y);
        let widget = widget?;
        let end = {
            let tree = self.active_widget_tree()?;
            let geo = SelectGeometry::new(tree);
            match offset {
                Some(offset) => SelectEnd {
                    container: if geo.is_root(widget) {
                        widget
                    } else {
                        tree.parent(widget).unwrap_or(widget)
                    },
                    content_widget: Some(widget),
                    content_offset: Some(offset),
                },
                None => SelectEnd {
                    container: widget,
                    content_widget: None,
                    content_offset: None,
                },
            }
        };
        if let Some(state) = self.screen_selection.select_state.as_mut() {
            state.screen_offset = (i32::from(screen_x), i32::from(screen_y));
            state.end = Some(end);
        }
        Some(widget)
    }

    /// Python `Screen._watch__select_state`: turn the select state into the
    /// per-widget selection map.
    fn apply_select_state(&mut self, pending: &mut PendingInvalidation) {
        let Some(state) = self.screen_selection.select_state else {
            return;
        };
        let Some(end) = state.end else {
            // The pointer hasn't moved yet.
            return;
        };
        let new_selections = {
            let Some(tree) = self.active_widget_tree() else {
                return;
            };
            let attached = tree.contains(state.start.container) && tree.contains(end.container);
            if !attached {
                None
            } else {
                let geo = SelectGeometry::new(tree);
                if state.is_single_content_widget(&end) {
                    let (Some(widget), Some(a), Some(b)) = (
                        state.start.content_widget,
                        state.start.content_offset,
                        end.content_offset,
                    ) else {
                        return;
                    };
                    let (first, mut last) = if anchor_key(b) < anchor_key(a) {
                        (b, a)
                    } else {
                        (a, b)
                    };
                    // Python `end_offset + (1, 0)`: the cell under the pointer
                    // is included.
                    last.col += 1;
                    last.index += 1;
                    Some(vec![(widget, Selection::from_offsets(first, last))])
                } else {
                    let mut selections: Vec<(NodeId, Selection)> = state
                        .walk_selected_widgets(&geo, &end)
                        .into_iter()
                        .map(|node| (node, crate::selection::SELECT_ALL))
                        .collect();
                    state.apply_content_selections(&geo, &end, &mut selections);
                    Some(selections)
                }
            }
        };
        match new_selections {
            Some(selections) => self.set_selections(selections, pending),
            None => {
                // Widgets were removed since the selection started.
                self.screen_selection.select_state = None;
                self.set_selecting(false);
            }
        }
    }

    /// Python `Screen._watch_selections`: push each widget's new range (or a
    /// clear) through the `Selectable` hooks, then record the new map.
    fn set_selections(
        &mut self,
        selections: Vec<(NodeId, Selection)>,
        pending: &mut PendingInvalidation,
    ) {
        let old = std::mem::take(&mut self.screen_selection.selections);
        for (node, _) in &old {
            if selections.iter().any(|(id, _)| id == node) {
                continue;
            }
            let changed = self
                .run_on_node_widget_r(
                    *node,
                    |widget, ctx| {
                        let changed = widget.clear_selection();
                        if changed {
                            widget.selection_updated(ctx);
                        }
                        changed
                    },
                    pending,
                )
                .unwrap_or(false);
            if changed {
                pending.request_widget_rect(&self.hit_test, *node);
            }
        }
        for (node, selection) in &selections {
            if old.iter().any(|(id, prev)| id == node && prev == selection) {
                continue;
            }
            let selection = *selection;
            let changed = self
                .run_on_node_widget_r(
                    *node,
                    |widget, ctx| {
                        let Some((from, to)) = resolve_selection(widget, selection) else {
                            return false;
                        };
                        let changed = widget.update_selection(from, to);
                        if changed {
                            widget.selection_updated(ctx);
                        }
                        changed
                    },
                    pending,
                )
                .unwrap_or(false);
            if changed {
                pending.request_widget_rect(&self.hit_test, *node);
            }
        }
        self.screen_selection.selections = selections;
    }

    /// Clear any selected text (Python `Screen.clear_selection`).
    pub fn clear_selection(&mut self) {
        let mut pending = PendingInvalidation::default();
        self.clear_selection_with(&mut pending);
        if pending.is_dirty() {
            // Outside the event loop there is no pending set to merge into;
            // ask the loop for a full pass on its next iteration.
            self.pending_force_relayout = true;
        }
    }

    pub(super) fn clear_selection_with(&mut self, pending: &mut PendingInvalidation) {
        self.sync_selection_tree();
        self.screen_selection.select_state = None;
        self.set_selecting(false);
        self.set_selections(Vec::new(), pending);
    }

    /// The text currently selected on the active screen (Python
    /// `Screen.get_selected_text`): each selected widget's text in selection
    /// order, each followed by its `selection_ending` (a newline by default),
    /// with trailing newlines removed.
    /// `None` when nothing is selected.
    pub fn get_selected_text(&self) -> Option<String> {
        let tree = self.active_widget_tree()?;
        if self.screen_selection.tree_id != Some(tree.tree_id())
            || self.screen_selection.selections.is_empty()
        {
            return None;
        }
        let mut text = String::new();
        for (node, _) in &self.screen_selection.selections {
            let Some(widget) = tree.get(*node).map(|n| &n.widget) else {
                continue;
            };
            if let Some(selected) = widget.get_selection() {
                text.push_str(&selected);
                text.push_str(widget.selection_ending());
            }
        }
        Some(text.trim_end_matches('\n').to_string())
    }

    /// Press handling for selection (Python `Screen._forward_event`
    /// `MouseDown`), plus Rust's double/triple-click word/all selection.
    ///
    /// `target` is the widget under the pointer (`None` for no widget) and
    /// `button` the crossterm button index (0 = left, 2 = right).
    pub(super) fn selection_on_mouse_down(
        &mut self,
        target: Option<NodeId>,
        button: u8,
        screen_x: u16,
        screen_y: u16,
        pending: &mut PendingInvalidation,
    ) {
        self.sync_selection_tree();
        self.screen_selection.mouse_down_offset = Some((screen_x, screen_y));
        self.screen_selection.last_pointer = Some((screen_x, screen_y));
        let click_count = match target {
            Some(target) => self.register_selection_click(target, button, screen_x, screen_y),
            None => {
                self.clear_selection_click_streak();
                1
            }
        };
        self.screen_selection.down_click_count = click_count;
        if !self.selection_allowed() {
            // Python: no select state (and no double/triple-click select)
            // unless `self.app.ALLOW_SELECT and self.screen.allow_select`.
            return;
        }
        let multi_click_range = match (target, click_count) {
            (Some(target), 2) => {
                let (x, y) = self.content_local_coords_auto(target, screen_x, screen_y);
                self.active_widget_tree()
                    .and_then(|tree| tree.get(target))
                    .and_then(|node| node.widget.selection_word_range_at(x, y))
                    .map(|range| (target, range))
            }
            (Some(target), n) if n >= 3 => self
                .active_widget_tree()
                .and_then(|tree| tree.get(target))
                .and_then(|node| node.widget.selection_all_range())
                .map(|range| (target, range)),
            _ => None,
        };
        match multi_click_range {
            Some((target, (from, to))) => {
                self.screen_selection.select_state = None;
                self.set_selecting(false);
                self.set_selections(vec![(target, Selection::from_offsets(from, to))], pending);
            }
            None => self.begin_select_state(screen_x, screen_y),
        }
    }

    /// Pointer motion for selection (Python `Screen._forward_event`
    /// `MouseMove`): while selecting, move the select end to the pointer and
    /// re-derive the selection.
    pub(super) fn selection_on_mouse_move(
        &mut self,
        screen_x: u16,
        screen_y: u16,
        pending: &mut PendingInvalidation,
    ) {
        self.sync_selection_tree();
        let delta_y = self
            .screen_selection
            .last_pointer
            .map_or(0, |(_, last_y)| i32::from(screen_y) - i32::from(last_y));
        self.screen_selection.last_pointer = Some((screen_x, screen_y));
        if !self.screen_selection.selecting || self.screen_selection.select_state.is_none() {
            return;
        }
        match self.update_select_end(screen_x, screen_y) {
            Some(widget) => {
                self.apply_select_state(pending);
                self.check_auto_scroll(widget, screen_x, screen_y, delta_y);
            }
            None => self.stop_auto_scroll(),
        }
    }

    /// Python `Screen._forward_event` posts `events.TextSelected()` from the
    /// screen on every mouse release. Returns that message, sent from the
    /// active screen root so it bubbles to the app.
    pub(super) fn text_selected_message(&self) -> Option<MessageEvent> {
        let screen = self.active_widget_tree()?.root()?;
        Some(MessageEvent::new(screen, TextSelected))
    }

    /// Python `Screen._selecting` setter + `_watch__selecting`: auto-scroll
    /// only runs while selecting.
    fn set_selecting(&mut self, selecting: bool) {
        self.screen_selection.selecting = selecting;
        if !selecting {
            self.stop_auto_scroll();
        }
    }

    /// Python `Screen._check_auto_scroll`: start, update or stop auto-scroll
    /// for a drag at `(screen_x, screen_y)` over `select_widget`.
    ///
    /// The first scrollable ancestor (or the widget itself) whose top or
    /// bottom edge band contains the pointer, and that still has room to
    /// scroll that way, is scrolled; the closer to the edge, the faster.
    /// Purely horizontal motion does not start auto-scroll.
    fn check_auto_scroll(
        &mut self,
        select_widget: NodeId,
        screen_x: u16,
        screen_y: u16,
        delta_y: i32,
    ) {
        if !self.enable_select_auto_scroll {
            return;
        }
        if self.screen_selection.auto_scroll.is_none() && delta_y.abs() < 1 {
            // Horizontal motion: assume the user doesn't want to scroll.
            return;
        }
        let lines = self.select_auto_scroll_lines.max(1) as i32;
        let (x, y) = (i32::from(screen_x), i32::from(screen_y));
        let start = self.active_widget_tree().and_then(|tree| {
            let geo = SelectGeometry::new(tree);
            std::iter::once(select_widget)
                .chain(tree.ancestors(select_widget))
                .filter(|&ancestor| geo.allow_vertical_scroll(ancestor))
                .find_map(|ancestor| {
                    let (scroll_y, _, max_y) = geo.scroll_metrics(ancestor)?;
                    let (up, down) = get_auto_scroll_regions(geo.content_region(ancestor), lines);
                    if up.contains_point(x, y) {
                        let speed = (lines - (y - up.y)) as f32 / lines as f32;
                        (scroll_y > 0.0 && speed > 0.0).then_some((ancestor, -1.0, speed))
                    } else if down.contains_point(x, y) {
                        let speed = (y - down.y) as f32 / lines as f32;
                        (scroll_y < max_y as f32 && speed > 0.0).then_some((ancestor, 1.0, speed))
                    } else {
                        None
                    }
                })
        });
        match start {
            Some((container, direction, speed)) => {
                self.start_auto_scroll(container, direction, speed)
            }
            None => self.stop_auto_scroll(),
        }
    }

    /// Python `Screen._start_auto_scroll`: (re)start the per-frame timer.
    /// The first step runs right away (Python scrolls once immediately).
    fn start_auto_scroll(&mut self, container: NodeId, direction: f32, speed: f32) {
        self.stop_auto_scroll();
        let lines_per_step =
            direction * (self.select_auto_scroll_speed / SELECT_AUTO_SCROLL_FPS) * speed;
        let target_y = self
            .active_widget_tree()
            .and_then(|tree| tree.get(container))
            .map_or(0.0, |node| node.widget.scroll_offset_f32().1);
        let timer_id = self.alloc_timer_id();
        let runtime_node = self.runtime_node_id();
        self.timers.schedule_interval(
            timer_id,
            runtime_node,
            Duration::from_secs_f32(1.0 / SELECT_AUTO_SCROLL_FPS),
            None,
            false,
        );
        self.screen_selection.auto_scroll = Some(AutoScroll {
            timer_id,
            container,
            lines_per_step,
            target_y,
        });
        self.screen_selection.auto_scroll_due = true;
    }

    /// Python `Screen._stop_auto_scroll`.
    pub(super) fn stop_auto_scroll(&mut self) {
        if let Some(scroll) = self.screen_selection.auto_scroll.take() {
            self.timers.cancel(scroll.timer_id);
        }
        self.screen_selection.auto_scroll_due = false;
    }

    /// True when `timer_id` is the select auto-scroll timer (its fires are
    /// consumed by the runtime, not delivered as `TimerFired`).
    pub(super) fn is_select_auto_scroll_timer(&self, timer_id: u64) -> bool {
        self.screen_selection
            .auto_scroll
            .is_some_and(|scroll| scroll.timer_id == timer_id)
    }

    /// Mark an auto-scroll step as due (its timer fired).
    pub(super) fn mark_select_auto_scroll_due(&mut self) {
        self.screen_selection.auto_scroll_due = true;
    }

    /// Consume the pending auto-scroll step flag.
    pub(super) fn take_select_auto_scroll_due(&mut self) -> bool {
        std::mem::take(&mut self.screen_selection.auto_scroll_due)
    }

    /// One auto-scroll step (Python `_auto_scroll_y`): extend the selection
    /// to whatever is under the resting pointer in the last rendered frame
    /// (so it trails the scroll by one step), then scroll the
    /// container by the step. Returns the scroll request for the container,
    /// to be dispatched on the message bus; `None` stops auto-scroll (no
    /// longer selecting, or no room left to scroll).
    ///
    /// Python only re-derives the selection here; re-resolving the end under
    /// the pointer as well is what lets the drag keep extending while the
    /// mouse rests in the band (Python's stale end leaves a partial range in
    /// the middle of the selection).
    pub(super) fn select_auto_scroll_step(
        &mut self,
        pending: &mut PendingInvalidation,
    ) -> Option<MessageEvent> {
        let scroll = self.screen_selection.auto_scroll?;
        if !self.screen_selection.selecting || self.screen_selection.select_state.is_none() {
            self.stop_auto_scroll();
            return None;
        }
        if let Some((x, y)) = self.screen_selection.last_pointer
            && self.update_select_end(x, y).is_some()
        {
            self.apply_select_state(pending);
        }
        let max_y = self.active_widget_tree().and_then(|tree| {
            SelectGeometry::new(tree)
                .scroll_metrics(scroll.container)
                .map(|(_, _, max_y)| max_y as f32)
        });
        let Some(max_y) = max_y else {
            self.stop_auto_scroll();
            return None;
        };
        let target_y = (scroll.target_y + scroll.lines_per_step).clamp(0.0, max_y);
        if (target_y - scroll.target_y).abs() < f32::EPSILON {
            // Reached the end: nothing left to scroll in this direction.
            self.stop_auto_scroll();
            return None;
        }
        if let Some(state) = self.screen_selection.auto_scroll.as_mut() {
            state.target_y = target_y;
        }
        Some(MessageEvent::new(
            scroll.container,
            ScrollbarScrollTo {
                axis: ScrollbarAxis::Vertical,
                offset: target_y,
                animate: false,
                scroll_duration: None,
            },
        ))
    }

    /// Python `self.app.ALLOW_SELECT and self.screen.allow_select`: whether
    /// text selection may start on the active screen.
    fn selection_allowed(&self) -> bool {
        self.allow_select
            && self
                .active_widget_tree()
                .is_none_or(|tree| SelectGeometry::new(tree).screen_allows_select())
    }

    /// Enable or disable text selection for the whole app (Python
    /// `App.ALLOW_SELECT`, default `true`). When off, presses and drags do not
    /// select text; per-screen and per-widget switches are
    /// [`Screen::allow_select`](crate::screen::Screen::allow_select),
    /// [`AppRoot::with_allow_select`](crate::widgets::AppRoot::with_allow_select)
    /// and [`Selectable::allow_select`](crate::widgets::Selectable::allow_select).
    pub fn set_allow_select(&mut self, allow: bool) {
        self.allow_select = allow;
    }

    /// Whether text selection is enabled for the app. See
    /// [`App::set_allow_select`].
    pub fn allow_select(&self) -> bool {
        self.allow_select
    }

    /// Enable or disable auto-scrolling while drag-selecting near the top or
    /// bottom edge of a scrollable container (Python
    /// `App.ENABLE_SELECT_AUTO_SCROLL`, default `true`).
    pub fn set_enable_select_auto_scroll(&mut self, enabled: bool) {
        self.enable_select_auto_scroll = enabled;
        if !enabled {
            self.stop_auto_scroll();
        }
    }

    /// Whether select auto-scroll is enabled. See
    /// [`App::set_enable_select_auto_scroll`].
    pub fn enable_select_auto_scroll(&self) -> bool {
        self.enable_select_auto_scroll
    }

    /// Height in lines of the auto-scroll bands at the top and bottom of a
    /// scrollable container (Python `App.SELECT_AUTO_SCROLL_LINES`, default
    /// `3`). Each band is capped at half the container's height.
    pub fn set_select_auto_scroll_lines(&mut self, lines: usize) {
        self.select_auto_scroll_lines = lines.max(1);
    }

    /// See [`App::set_select_auto_scroll_lines`].
    pub fn select_auto_scroll_lines(&self) -> usize {
        self.select_auto_scroll_lines
    }

    /// Maximum select auto-scroll speed in lines per second, reached at the
    /// outer edge of a band (Python `App.SELECT_AUTO_SCROLL_SPEED`, default
    /// `60.0`).
    pub fn set_select_auto_scroll_speed(&mut self, lines_per_second: f32) {
        self.select_auto_scroll_speed = lines_per_second.max(0.0);
    }

    /// See [`App::set_select_auto_scroll_speed`].
    pub fn select_auto_scroll_speed(&self) -> f32 {
        self.select_auto_scroll_speed
    }

    /// Release handling for selection (Python `Screen._forward_event`
    /// `MouseUp`): a release on the press cell is a click and clears the
    /// selection (except on system widgets such as scrollbars); any release
    /// ends the drag.
    pub(super) fn selection_on_mouse_up(
        &mut self,
        screen_x: u16,
        screen_y: u16,
        pending: &mut PendingInvalidation,
    ) {
        self.sync_selection_tree();
        let was_click = self.screen_selection.mouse_down_offset == Some((screen_x, screen_y));
        if was_click && self.screen_selection.down_click_count <= 1 {
            let widget = self.widget_at_auto(screen_x, screen_y);
            let system = match (widget, self.active_widget_tree()) {
                (Some(widget), Some(tree)) => node_is_system_widget(tree, widget),
                _ => false,
            };
            if !system {
                self.clear_selection_with(pending);
            }
        } else if self.screen_selection.selecting {
            // The release position is the final drag position.
            self.selection_on_mouse_move(screen_x, screen_y, pending);
        }
        self.screen_selection.mouse_down_offset = None;
        self.set_selecting(false);
    }
}

/// Resolve open ends against the widget's full range.
fn resolve_selection(
    widget: &dyn crate::widgets::Widget,
    selection: Selection,
) -> Option<(WidgetSelectionAnchor, WidgetSelectionAnchor)> {
    if let (Some(start), Some(end)) = (selection.start, selection.end) {
        return Some((start, end));
    }
    let (all_start, all_end) = widget.selection_all_range()?;
    Some((
        selection.start.unwrap_or(all_start),
        selection.end.unwrap_or(all_end),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port of Python `tests/test_auto_scroll.py::test_auto_scroll_regions`.
    #[test]
    fn auto_scroll_regions_match_python() {
        let cases = [
            (
                Region::new(0, 0, 100, 20),
                1,
                (Region::new(0, 0, 100, 1), Region::new(0, 19, 100, 1)),
            ),
            (
                Region::new(0, 0, 100, 20),
                3,
                (Region::new(0, 0, 100, 3), Region::new(0, 17, 100, 3)),
            ),
            (
                Region::new(0, 0, 100, 5),
                3,
                (Region::new(0, 0, 100, 2), Region::new(0, 2, 100, 3)),
            ),
            (
                Region::new(0, 0, 100, 5),
                5,
                (Region::new(0, 0, 100, 2), Region::new(0, 2, 100, 3)),
            ),
        ];
        for (region, lines, expected) in cases {
            assert_eq!(
                get_auto_scroll_regions(region, lines),
                expected,
                "{region:?} {lines}"
            );
        }
    }

    #[test]
    fn selection_bounds_single_line() {
        let container = Region::new(0, 0, 20, 10);
        assert_eq!(
            selection_bounds(container, (2, 3), (7, 3)),
            vec![Region::new(2, 3, 5, 1)]
        );
    }

    #[test]
    fn selection_bounds_multi_line_has_top_middle_bottom() {
        let container = Region::new(0, 0, 20, 10);
        assert_eq!(
            selection_bounds(container, (7, 5), (2, 1)),
            vec![
                Region::new(2, 1, 18, 1),
                Region::new(0, 2, 20, 3),
                Region::new(0, 5, 7, 1),
            ]
        );
    }

    #[test]
    fn selection_bounds_edge_to_edge_is_one_region() {
        let container = Region::new(0, 0, 20, 10);
        assert_eq!(
            selection_bounds(container, (0, 2), (20, 4)),
            vec![Region::new(0, 2, 20, 3)]
        );
    }
}
