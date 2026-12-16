//! Incremental block model behind [`Markdown`](super::Markdown).
//!
//! Python Textual's `Markdown` keeps one child widget per top-level block and
//! `Markdown.append` (with the upstream "fix markdown append" change, commit
//! `74e334d11` on `markdown-append`) works like this:
//!
//! 1. append the fragment to the source;
//! 2. re-parse only the source from `_last_parsed_line`, the first line of the
//!    last top-level block, because only that block can still change;
//! 3. move `_last_parsed_line` to the start line of the last top-level block of
//!    that tail parse;
//! 4. if the last existing block and the first new block start on the same
//!    source line, the first new block is an *update* of the last existing one
//!    (it is replaced); every other new block is mounted after it.
//!
//! [`MarkdownBlocks`] ports exactly that, plus the bookkeeping the Rust widget
//! needs: per-widget height measurements (so `Markdown::layout_height` stays
//! cheap) and the child widgets staged for the arena tree.
//!
//! # Complexity
//!
//! An append parses and builds only the tail (the last block plus the new
//! text), measures only the new widgets, and updates the cumulative height in
//! O(1) per changed widget. The arena tree receives a single
//! `SpliceChildren` command replacing just the changed tail. A stream of small
//! appends therefore costs O(total source + sum of last-block sizes), which is
//! linear in the document size whenever blocks are bounded. One unbounded block
//! (for example a single huge paragraph or code fence streamed character by
//! character) is re-parsed on each append, exactly as in Python.
//!
//! # Divergences from Python
//!
//! - `set_markup` (Python `update`) records `_last_parsed_line` as the start of
//!   the last top-level block, using the same rule as `append`. Python's
//!   `update` instead guesses from the trailing line (`len(lines) - 1` when the
//!   last line is non-empty), which re-parses from the wrong line when the
//!   document ends inside a multi-line block (a paragraph or code fence), so
//!   the appended text renders as a separate, duplicated block. With the block
//!   start rule, appending always renders the same as `set_markup` of the whole
//!   text.
//! - Lines are split on `\n` only (markdown-it maps lines on `\n`; Python's
//!   `str.splitlines` also splits on `\r`, `\v`, `\f`, ` ` and others,
//!   which can desynchronize it from the parser's line numbers). A document
//!   using bare `\r` line endings is still rendered correctly, it is just
//!   re-parsed from its start on every append.
//! - An updated last block is replaced by a freshly built widget instead of
//!   being updated in place (Python's `_update_from_block` updates paragraphs,
//!   fences and tables in place and falls back to remove + mount for other
//!   blocks). The rendered result is identical.

use std::ops::Range;

use super::Widget;
use super::text::{build_block_widgets, measure_block_widget, top_level_blocks};
use crate::event::WidgetCtx;

/// Vertical geometry of one block widget at a given width: its margins (which
/// collapse with the neighbouring block's) and its border-box height.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BlockMeasure {
    pub(super) margin_top: usize,
    pub(super) margin_bottom: usize,
    pub(super) height: usize,
}

/// One top-level source block and the number of widgets built from it.
#[derive(Debug, Clone)]
struct BlockGroup {
    /// Absolute source line the block starts on (markdown-it `token.map[0]`,
    /// Python `MarkdownBlock.source_range[0]`).
    start_line: usize,
    /// Absolute byte range of the block's source in the document. Stable under
    /// appends (the document only grows) and rebuilt by `reset`.
    range: Range<usize>,
    blockquote: bool,
    /// Number of child widgets built for this block (usually 1).
    widget_count: usize,
}

/// Work counters, used by tests to pin the incremental complexity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ParseWork {
    /// Total source bytes handed to the parser.
    pub(super) bytes_parsed: usize,
    /// Total block widgets built (for mounting or measuring).
    pub(super) widgets_built: usize,
}

/// The incremental block list of a [`Markdown`](super::Markdown) widget.
#[derive(Default)]
pub(super) struct MarkdownBlocks {
    groups: Vec<BlockGroup>,
    /// Per-widget measurements, flattened over `groups`.
    measures: Vec<BlockMeasure>,
    /// `cumulative[i]`: stacked height of widgets `0..=i`, including the
    /// collapsed margins between them and the first top margin, excluding the
    /// last widget's bottom margin.
    cumulative: Vec<usize>,
    /// Python `_last_parsed_line`: the first line of the last top-level block.
    last_parsed_line: usize,
    /// Byte offset of `last_parsed_line` in the document.
    last_parsed_byte: usize,
    /// Widgets not yet in the arena tree: flattened indices `retain..`.
    staged: Vec<Box<dyn Widget>>,
    /// Number of leading arena children that are still valid.
    retain: usize,
    /// Number of arena children once every issued splice has landed.
    tree_len: usize,
    /// Whether `compose` has handed the children to the arena tree.
    composed: bool,
    work: ParseWork,
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

impl MarkdownBlocks {
    /// Rebuild the whole block list from `markup` (Python `Markdown.update`).
    /// Once composed, every arena child is replaced on the next flush.
    pub(super) fn reset(&mut self, markup: &str, width: u16) {
        self.groups.clear();
        self.measures.clear();
        self.cumulative.clear();
        self.staged.clear();
        self.retain = 0;
        self.last_parsed_line = 0;
        self.last_parsed_byte = 0;
        self.parse_tail(markup, width);
    }

    /// Incorporate text appended to `markup` since the last parse (Python
    /// `Markdown.append`). `markup` is the full, already-extended document.
    pub(super) fn append(&mut self, markup: &str, width: u16) {
        self.parse_tail(markup, width);
    }

    /// Re-parse `markup` from `last_parsed_byte` and merge the result into the
    /// block list using the "same start line means update" rule.
    fn parse_tail(&mut self, markup: &str, width: u16) {
        let base_byte = self.last_parsed_byte.min(markup.len());
        let base_line = self.last_parsed_line;
        let tail = &markup[base_byte..];
        self.work.bytes_parsed += tail.len();

        let tops = top_level_blocks(tail);

        // Move `_last_parsed_line` to the start of the last top-level block of
        // this parse (any block, even one that builds no widget, as Python
        // scans every level-0 token with a source map).
        if let Some(last) = tops.last() {
            let line_start = tail[..last.range.start].rfind('\n').map_or(0, |i| i + 1);
            self.last_parsed_line = base_line + count_newlines(&tail[..line_start]);
            self.last_parsed_byte = base_byte + line_start;
        }

        let mut new_groups = Vec::with_capacity(tops.len());
        let mut new_widgets = Vec::with_capacity(tops.len());
        let mut line = base_line;
        let mut scanned = 0usize;
        for top in tops {
            line += count_newlines(&tail[scanned..top.range.start]);
            scanned = top.range.start;
            let widgets = build_block_widgets(&tail[top.range.clone()], top.blockquote);
            if widgets.is_empty() {
                continue;
            }
            self.work.widgets_built += widgets.len();
            new_groups.push(BlockGroup {
                start_line: line,
                range: base_byte + top.range.start..base_byte + top.range.end,
                blockquote: top.blockquote,
                widget_count: widgets.len(),
            });
            new_widgets.push(widgets);
        }

        // If the last existing block starts at the same line as the first new
        // block, then it is an update (upstream fix 74e334d11).
        if let (Some(last), Some(first)) = (self.groups.last(), new_groups.first())
            && last.start_line == first.start_line
        {
            let removed = last.widget_count;
            self.groups.pop();
            self.truncate_widgets(self.measures.len() - removed);
        }

        for (group, widgets) in new_groups.into_iter().zip(new_widgets) {
            self.measure_group(markup, &group, width);
            self.staged.extend(widgets);
            self.groups.push(group);
        }
    }

    /// Measure one block's widgets and append the measurements. Measures fresh
    /// instances rather than the ones staged for mounting, so a mounted widget
    /// never sees a pre-mount `on_layout` (same as the full-document path).
    fn measure_group(&mut self, markup: &str, group: &BlockGroup, width: u16) {
        let slice = markup.get(group.range.clone()).unwrap_or("");
        for mut widget in build_block_widgets(slice, group.blockquote) {
            self.work.widgets_built += 1;
            let measure = measure_block_widget(widget.as_mut(), width);
            self.push_measure(measure);
        }
    }

    /// Drop every widget at flattened index `len` and beyond.
    fn truncate_widgets(&mut self, len: usize) {
        self.measures.truncate(len);
        self.cumulative.truncate(len);
        if len >= self.retain {
            // Only staged (not yet mounted) widgets are dropped.
            self.staged.truncate(len - self.retain);
        } else {
            // Mounted widgets are dropped: the next splice starts at `len`.
            self.staged.clear();
            self.retain = len;
        }
    }

    fn push_measure(&mut self, measure: BlockMeasure) {
        let (base, gap) = match (self.cumulative.last(), self.measures.last()) {
            (Some(&base), Some(prev)) => (base, prev.margin_bottom.max(measure.margin_top)),
            _ => (0, measure.margin_top),
        };
        self.cumulative.push(base + gap + measure.height);
        self.measures.push(measure);
    }

    /// Re-measure every block at a new width (rebuilds measuring widgets from
    /// each block's own source, the same way they were first built).
    pub(super) fn remeasure(&mut self, markup: &str, width: u16) {
        self.measures.clear();
        self.cumulative.clear();
        let groups = std::mem::take(&mut self.groups);
        for group in &groups {
            self.measure_group(markup, group, width);
        }
        self.groups = groups;
    }

    /// Stacked height of all blocks (Python: the Markdown's auto height). An
    /// empty document still occupies one line.
    pub(super) fn total_height(&self) -> usize {
        match (self.cumulative.last(), self.measures.last()) {
            (Some(&body), Some(last)) => (body + last.margin_bottom).max(1),
            _ => 1,
        }
    }

    /// Hand every block widget to a (re)compose. The runtime replaces all of
    /// the node's children with the result, so when part of the list is
    /// already mounted the full set is rebuilt from the block sources.
    pub(super) fn take_for_compose(&mut self, markup: &str) -> Vec<Box<dyn Widget>> {
        if self.retain > 0 {
            let mut rebuilt = Vec::with_capacity(self.measures.len());
            for group in &self.groups {
                let slice = markup.get(group.range.clone()).unwrap_or("");
                let widgets = build_block_widgets(slice, group.blockquote);
                self.work.widgets_built += widgets.len();
                rebuilt.extend(widgets);
            }
            self.staged = rebuilt;
        }
        let children = std::mem::take(&mut self.staged);
        self.tree_len = children.len();
        self.retain = self.tree_len;
        self.composed = true;
        children
    }

    /// Whether child changes are waiting to be spliced into the arena tree.
    pub(super) fn has_pending_children(&self) -> bool {
        self.composed && (self.retain != self.tree_len || !self.staged.is_empty())
    }

    /// Enqueue the pending child changes as one deferred splice on this
    /// widget's node (a no-op before the first compose, which mounts the
    /// staged widgets itself).
    pub(super) fn flush(&mut self, ctx: &mut WidgetCtx) {
        if !self.has_pending_children() {
            return;
        }
        let widgets = std::mem::take(&mut self.staged);
        let mounted = widgets.len();
        ctx.splice_children(self.retain, self.tree_len, widgets);
        self.tree_len = self.retain + mounted;
        self.retain = self.tree_len;
    }

    #[cfg(test)]
    pub(super) fn work(&self) -> ParseWork {
        self.work
    }

    /// Start lines of the blocks (Python `MarkdownBlock.source_range[0]`).
    #[cfg(test)]
    pub(super) fn start_lines(&self) -> Vec<usize> {
        self.groups.iter().map(|group| group.start_line).collect()
    }

    #[cfg(test)]
    pub(super) fn last_parsed_line(&self) -> usize {
        self.last_parsed_line
    }

    #[cfg(test)]
    pub(super) fn widget_count(&self) -> usize {
        self.measures.len()
    }
}
