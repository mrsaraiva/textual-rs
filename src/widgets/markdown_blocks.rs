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
//! [`MarkdownBlocks`] ports that, plus the bookkeeping the Rust widget needs:
//! per-widget height measurements (so `Markdown::layout_height` stays cheap)
//! and the child widgets staged for the arena tree.
//!
//! # Re-parse window: the last TWO blocks
//!
//! Step 2's premise ("only the last block can still change") is false for
//! fragments that end mid-line. With GFM tables, a partial row `|` parses as a
//! paragraph of its own after the table; once the row continues (`| a`) it
//! parses as part of the table. Python would by then have moved
//! `_last_parsed_line` past the table to that paragraph, so the finished
//! rows render as a stray paragraph instead of table rows. The same happens
//! with a partial `<di` that later becomes a raw HTML block.
//!
//! So an append re-parses from the start of the *second-to-last* top-level
//! block (`resume_line`). Every existing block starting at or after that line
//! is superseded by the re-parse, except a leading run the re-parse reproduced
//! with the same start line and byte range, which is kept as is (usually the
//! second-to-last block itself, so it is not remounted). When only the last
//! block changed, this is exactly Python's "same start line means update"
//! rule. Blocks that build no widget (raw HTML) are tracked as empty groups so
//! they too supersede what a partial parse built at their line.
//!
//! # Complexity
//!
//! An append parses only the tail (the last two blocks plus the new text),
//! builds and measures only the changed widgets, and updates the cumulative
//! height in O(1) per changed widget. The arena tree receives a single
//! `SpliceChildren` command replacing just the changed tail. A stream of small
//! appends therefore costs O(total source + sum of last-two-block sizes),
//! which is linear in the document size whenever blocks are bounded. One
//! unbounded block (for example a single huge paragraph or code fence streamed
//! character by character) is re-parsed on each append, as in Python.
//!
//! # Divergences from Python
//!
//! - The re-parse window covers the last two top-level blocks, not one (see
//!   above), so streaming in arbitrary fragments (down to single characters)
//!   always renders the same as `set_markup` of the whole text.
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
    /// Per-widget measurements, flattened over `groups`. Only taken inside
    /// the layout pass (where CSS resolves against the app stylesheet), so it
    /// may cover just a prefix of the widgets: the blocks an append or reset
    /// added since are measured by the next `measure_pending`.
    measures: Vec<BlockMeasure>,
    /// `cumulative[i]`: stacked height of widgets `0..=i`, including the
    /// collapsed margins between them and the first top margin, excluding the
    /// last widget's bottom margin.
    cumulative: Vec<usize>,
    /// Python `_last_parsed_line`: the first line of the last top-level block.
    last_parsed_line: usize,
    /// Where the next append re-parses from: the first line of the
    /// second-to-last top-level block (see the module docs for why not the
    /// last one), and its byte offset in the document.
    resume_line: usize,
    resume_byte: usize,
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
    pub(super) fn reset(&mut self, markup: &str) {
        self.groups.clear();
        self.measures.clear();
        self.cumulative.clear();
        self.staged.clear();
        self.retain = 0;
        self.last_parsed_line = 0;
        self.resume_line = 0;
        self.resume_byte = 0;
        self.parse_tail(markup);
    }

    /// Incorporate text appended to `markup` since the last parse (Python
    /// `Markdown.append`). `markup` is the full, already-extended document.
    pub(super) fn append(&mut self, markup: &str) {
        self.parse_tail(markup);
    }

    /// Re-parse `markup` from `resume_byte` and replace every block at or
    /// after `resume_line` with the result, keeping (not rebuilding) a leading
    /// run of blocks the re-parse reproduced unchanged.
    fn parse_tail(&mut self, markup: &str) {
        let base_byte = self.resume_byte.min(markup.len());
        let base_line = self.resume_line;
        let tail = &markup[base_byte..];
        self.work.bytes_parsed += tail.len();

        // Every top-level block of the tail, with its absolute position. Blocks
        // that build no widget (raw HTML) are kept as empty groups so they
        // supersede whatever an earlier, partial parse built at that line.
        let mut parsed = Vec::new();
        let mut line = base_line;
        let mut scanned = 0usize;
        for top in top_level_blocks(tail) {
            let line_start = tail[..top.range.start].rfind('\n').map_or(0, |i| i + 1);
            line += count_newlines(&tail[scanned..line_start]);
            scanned = line_start;
            parsed.push((
                base_byte + line_start,
                BlockGroup {
                    start_line: line,
                    range: base_byte + top.range.start..base_byte + top.range.end,
                    blockquote: top.blockquote,
                    widget_count: 0,
                },
            ));
        }

        // Move the resume point to the second-to-last block and
        // `_last_parsed_line` to the last one.
        if let Some((byte, group)) = parsed.len().checked_sub(2).map(|i| &parsed[i]) {
            self.resume_byte = *byte;
            self.resume_line = group.start_line;
        } else if let Some((byte, group)) = parsed.first() {
            self.resume_byte = *byte;
            self.resume_line = group.start_line;
        }
        if let Some((_, group)) = parsed.last() {
            self.last_parsed_line = group.start_line;
        }

        // Blocks starting before the resume line are final. Of the rest, keep
        // the leading run the re-parse reproduced byte for byte (built from
        // the same slice, its widgets are identical) and replace the others.
        // When only the last block changed this is Python's "same start line
        // means update" rule (upstream fix 74e334d11).
        let first_superseded = self.groups.partition_point(|g| g.start_line < base_line);
        let unchanged = self.groups[first_superseded..]
            .iter()
            .zip(&parsed)
            .take_while(|(old, (_, new))| {
                old.start_line == new.start_line
                    && old.range == new.range
                    && old.blockquote == new.blockquote
            })
            .count();
        let keep_groups = first_superseded + unchanged;
        let keep_widgets = self.groups[..keep_groups]
            .iter()
            .map(|g| g.widget_count)
            .sum();
        self.groups.truncate(keep_groups);
        self.truncate_widgets(keep_widgets);

        for (_, mut group) in parsed.into_iter().skip(unchanged) {
            let slice = markup.get(group.range.clone()).unwrap_or("");
            let widgets = build_block_widgets(slice, group.blockquote);
            self.work.widgets_built += widgets.len();
            group.widget_count = widgets.len();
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
        self.measure_pending(markup, width);
    }

    /// Measure the blocks added since the last measurement (the trailing
    /// groups whose widgets have no measure yet). Truncation always happens on
    /// a group boundary, so the measured prefix ends on one too.
    pub(super) fn measure_pending(&mut self, markup: &str, width: u16) {
        let mut measured = 0usize;
        let first_pending = self
            .groups
            .iter()
            .position(|group| {
                let done = measured >= self.measures.len();
                measured += group.widget_count;
                done
            })
            .unwrap_or(self.groups.len());
        let groups = std::mem::take(&mut self.groups);
        for group in &groups[first_pending..] {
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
            let mut rebuilt = Vec::with_capacity(self.tree_len);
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
    /// staged widgets itself). The widget's own height changed with its
    /// blocks, so its layout is invalidated too (Python: mounting and removing
    /// children refreshes the parent's layout).
    pub(super) fn flush(&mut self, ctx: &mut WidgetCtx) {
        if !self.has_pending_children() {
            return;
        }
        let widgets = std::mem::take(&mut self.staged);
        let mounted = widgets.len();
        ctx.splice_children(self.retain, self.tree_len, widgets);
        self.tree_len = self.retain + mounted;
        self.retain = self.tree_len;
        ctx.request_layout_invalidation();
        ctx.request_repaint();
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

    /// Where the next [`append`](Self::append) re-parses from: `(byte, line)`
    /// of a top-level block start. Everything before it is final, so callers
    /// can update document-wide derived data (the heading list) from the
    /// re-parsed tail only.
    pub(super) fn resume_point(&self) -> (usize, usize) {
        (self.resume_byte, self.resume_line)
    }

    #[cfg(test)]
    pub(super) fn last_parsed_line(&self) -> usize {
        self.last_parsed_line
    }

    #[cfg(test)]
    pub(super) fn widget_count(&self) -> usize {
        self.groups.iter().map(|group| group.widget_count).sum()
    }

    /// `(retain, tree_len, staged)`: the splice the next flush would issue.
    #[cfg(test)]
    pub(super) fn pending_splice(&self) -> (usize, usize, usize) {
        (self.retain, self.tree_len, self.staged.len())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Markdown;
    use crate::widgets::Widget;
    use rich_rs::Console;

    const WIDTH: u16 = 48;

    /// Python `test_markdown_append` (tests/snapshot_tests/test_snapshots.py).
    const PY_APPEND: [&str; 3] = [
        "# Title\n",
        "\n",
        "1. List item 1\n2. List item 2\n\n> There can be only one\n",
    ];

    /// Python `test_markdown_stream_switch_theme` (issue #6518: a streamed
    /// code fence went missing).
    const PY_STREAM_FENCE: &str = "# Some Python code\n\n```python\ndef generate_fibonacci(n: int):\n    sequence = [0, 1]\n    while len(sequence) < n:\n        next_number = sequence[-1] + sequence[-2]\n        sequence.append(next_number)\n    return sequence[:n]\n```\n\nHow's that?\n";

    /// Every block kind, plus constructs whose meaning changes as text
    /// arrives: a setext underline turning a paragraph into a heading, a lazy
    /// blockquote continuation, a list turning loose, a table growing rows, an
    /// unterminated fence, raw HTML (a block that builds no widget).
    const MIXED: &str = "# Heading\n\nA paragraph that\nspans lines with *emphasis* and `code`.\n\nSetext title\n============\n\n- one\n- two\n\n- three, now loose\n  continued\n\n1. first\n2. second\n\n| Name | Value |\n|------|-------|\n| a    | 1     |\n| b    | 2     |\n\n> quoted\nlazy continuation\n> > nested\n\n<div>raw html</div>\n\n---\n\nTrailing paragraph\n\n```rust\nfn main() {}\n";

    type Snapshot = (Vec<usize>, usize, Option<usize>, Vec<(String, String)>);

    /// Block start lines, widget count, measured height, and each block
    /// widget's type and rendered text.
    fn snapshot(markdown: &mut Markdown) -> Snapshot {
        let markup = markdown.source().to_string();
        // A layout pass measures any blocks added since the last one.
        markdown.on_layout(WIDTH, 24);
        let total = markdown.layout_height();
        let blocks = markdown.blocks_mut();
        let starts = blocks.start_lines();
        let count = blocks.widget_count();
        let console = Console::new();
        let mut options = console.options().clone();
        options.size = (WIDTH as usize, 1);
        options.max_width = WIDTH as usize;
        let rendered = blocks
            .take_for_compose(&markup)
            .into_iter()
            .map(|mut widget| {
                widget.on_layout(WIDTH, 1);
                let text: String = widget
                    .render(&console, &options)
                    .iter()
                    .map(|s| s.text.as_ref())
                    .collect();
                (widget.style_type().to_string(), text)
            })
            .collect();
        (starts, count, total, rendered)
    }

    fn whole(text: &str) -> Markdown {
        let mut markdown = Markdown::new("");
        markdown.on_layout(WIDTH, 24);
        markdown.set_markup(text);
        markdown
    }

    fn appended<'a>(pieces: impl IntoIterator<Item = &'a str>) -> Markdown {
        let mut markdown = Markdown::new("");
        markdown.on_layout(WIDTH, 24);
        for piece in pieces {
            markdown.append(piece);
            // One layout pass per append, as when each lands in its own frame.
            markdown.on_layout(WIDTH, 24);
        }
        markdown
    }

    /// Split `text` into pieces of `size` chars (char boundaries respected).
    fn chunks(text: &str, size: usize) -> Vec<&str> {
        let bounds: Vec<usize> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect();
        bounds
            .iter()
            .step_by(size)
            .zip(bounds.iter().step_by(size).skip(1).chain([&text.len()]))
            .map(|(&a, &b)| &text[a..b])
            .filter(|piece| !piece.is_empty())
            .collect()
    }

    fn assert_append_matches_whole(text: &str) {
        let expected = snapshot(&mut whole(text));
        let strategies: [(&str, Vec<&str>); 4] = [
            ("lines", text.split_inclusive('\n').collect()),
            ("chars", chunks(text, 1)),
            ("chunks of 3", chunks(text, 3)),
            ("chunks of 11", chunks(text, 11)),
        ];
        for (name, pieces) in strategies {
            assert_eq!(pieces.concat(), text, "{name}: bad split");
            let mut markdown = appended(pieces.iter().copied());
            assert_eq!(markdown.source(), text, "{name}: source");
            assert_eq!(
                snapshot(&mut markdown),
                expected,
                "{name}: appended blocks differ from set_markup"
            );
        }
    }

    #[test]
    fn append_python_snapshot_document_matches_set_markup() {
        assert_append_matches_whole(&PY_APPEND.concat());
        let mut markdown = appended(PY_APPEND);
        let (starts, _, _, rendered) = snapshot(&mut markdown);
        assert_eq!(starts, vec![0, 2, 5]);
        let types: Vec<&str> = rendered.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            types,
            vec!["MarkdownH1", "MarkdownOrderedList", "MarkdownBlockQuote"]
        );
        assert!(rendered[2].1.contains("There can be only one"));
    }

    #[test]
    fn append_streamed_code_fence_matches_set_markup() {
        // Python issue #6518: the fence went missing while streaming.
        assert_append_matches_whole(PY_STREAM_FENCE);
        let mut markdown = appended(PY_STREAM_FENCE.split_inclusive('\n'));
        let (_, _, _, rendered) = snapshot(&mut markdown);
        let fence = rendered
            .iter()
            .find(|(t, _)| t == "MarkdownFence")
            .expect("streamed fence must be rendered");
        assert!(fence.1.contains("def generate_fibonacci"));
        assert!(fence.1.contains("return sequence[:n]"));
        assert!(rendered.last().unwrap().1.contains("How's that?"));
    }

    /// A partial row parses as a paragraph after the table, then rejoins the
    /// table once the row continues: the re-parse must reach back past the
    /// last block (Python's window of one block leaves a stray paragraph).
    #[test]
    fn partial_table_row_rejoins_table() {
        let mut markdown = appended(["| N | V |\n|---|---|\n", "|", " a | 1 |\n"]);
        let (starts, count, _, rendered) = snapshot(&mut markdown);
        assert_eq!((starts, count), (vec![0], 1));
        assert_eq!(rendered[0].0, "MarkdownTable");
    }

    /// A partial `<di` builds a paragraph; once it becomes a raw HTML block
    /// (which builds no widget) the paragraph must go away.
    #[test]
    fn partial_html_block_drops_stale_paragraph() {
        let mut markdown = appended(["# T\n\n<di", "v>raw</div>\n"]);
        let (_, count, _, rendered) = snapshot(&mut markdown);
        assert_eq!(count, 1);
        assert_eq!(rendered[0].0, "MarkdownH1");
    }

    #[test]
    fn append_mixed_document_matches_set_markup() {
        assert_append_matches_whole(MIXED);
    }

    #[test]
    fn append_crlf_document_matches_set_markup() {
        assert_append_matches_whole(&MIXED.replace('\n', "\r\n"));
    }

    /// Python `test_append_with_initial_document`: the appended text joins
    /// the paragraph on the document's last line instead of becoming a new
    /// block.
    #[test]
    fn append_to_initial_document_extends_last_paragraph() {
        let mut markdown = Markdown::new("### Header\n**Hello**");
        markdown.on_layout(WIDTH, 24);
        assert_eq!(markdown.blocks_mut().last_parsed_line(), 1);
        markdown.append(" *World*");
        assert_eq!(markdown.source(), "### Header\n**Hello** *World*");
        let (starts, count, _, rendered) = snapshot(&mut markdown);
        assert_eq!((starts, count), (vec![0, 1], 2));
        assert_eq!(rendered[1].0, "MarkdownParagraph");
        assert!(rendered[1].1.contains("Hello World"), "{:?}", rendered[1].1);
    }

    /// Divergence from Python `update`: a document ending inside a multi-line
    /// paragraph resumes parsing at the paragraph's first line, not its last,
    /// so an append never duplicates the paragraph's earlier lines.
    #[test]
    fn last_parsed_line_is_start_of_last_block() {
        let mut markdown = Markdown::new("# T\n\nline one\nline two");
        assert_eq!(markdown.blocks_mut().last_parsed_line(), 2);
        markdown.append("\nline three\n");
        let (starts, count, _, rendered) = snapshot(&mut markdown);
        assert_eq!((starts, count), (vec![0, 2], 2));
        assert_eq!(rendered[1].1.matches("line one").count(), 1);
        assert!(rendered[1].1.contains("line three"));
    }

    #[test]
    fn empty_append_is_a_no_op() {
        let mut markdown = Markdown::new("# T\n");
        let before = markdown.blocks_mut().work();
        markdown.append("");
        assert_eq!(markdown.blocks_mut().work(), before);
        assert_eq!(markdown.source(), "# T\n");
    }

    /// Streaming a long document line by line re-parses only the last block
    /// plus the new text per append: total parse work stays linear in the
    /// document size (a full re-parse per append would be quadratic).
    #[test]
    fn streaming_parse_work_is_linear() {
        fn stream(paragraphs: usize) -> (usize, super::ParseWork) {
            let lines: Vec<String> = (0..paragraphs)
                .flat_map(|i| [format!("Paragraph number {i:05}.\n"), "\n".to_string()])
                .collect();
            let mut markdown = appended(lines.iter().map(String::as_str));
            assert_eq!(markdown.blocks_mut().widget_count(), paragraphs);
            (lines.len(), markdown.blocks_mut().work())
        }
        let (appends, small) = stream(400);
        let (_, large) = stream(800);
        // Doubling the document doubles the work (quadratic would quadruple).
        assert!(
            large.bytes_parsed * 10 <= small.bytes_parsed * 21,
            "bytes parsed: {} for 400 paragraphs, {} for 800",
            small.bytes_parsed,
            large.bytes_parsed
        );
        // Each append re-parses at most the last two paragraphs plus the new
        // line, and builds only the changed one (once to mount, once to
        // measure).
        assert!(small.bytes_parsed <= appends * 3 * 22, "{small:?}");
        assert!(small.widgets_built <= 2 * appends + 2, "{small:?}");
    }

    /// Once composed, an append that grows the last block replaces only that
    /// child and mounts the new blocks after it; earlier children stay.
    #[test]
    fn append_after_compose_splices_only_the_tail() {
        let mut markdown = Markdown::new("# T\n\nfirst\n");
        markdown.on_layout(WIDTH, 24);
        assert_eq!(markdown.compose().len(), 2);
        assert!(!markdown.blocks_mut().has_pending_children());

        markdown.append("more\n\n- item\n\n> quote\n");
        // Keep the heading; replace the paragraph; add the list and quote.
        assert!(markdown.blocks_mut().has_pending_children());
        assert_eq!(markdown.blocks_mut().pending_splice(), (1, 2, 3));

        // A second append before the flush only rewrites the staged tail.
        markdown.append("> more quote\n");
        assert_eq!(markdown.blocks_mut().pending_splice(), (1, 2, 3));
    }

    #[test]
    fn set_markup_after_compose_replaces_every_child() {
        let mut markdown = Markdown::new("# T\n\nfirst\n");
        let _ = markdown.compose();
        markdown.set_markup("other\n");
        assert_eq!(markdown.blocks_mut().pending_splice(), (0, 2, 1));
    }

    /// A width change re-measures from the block sources: the incrementally
    /// built height matches a fresh document at the new width.
    #[test]
    fn remeasure_after_appends_matches_fresh_document() {
        let mut markdown = appended(MIXED.split_inclusive('\n'));
        markdown.on_layout(20, 24);
        let mut fresh = Markdown::new("");
        fresh.on_layout(20, 24);
        fresh.set_markup(MIXED);
        fresh.on_layout(20, 24);
        assert_eq!(markdown.layout_height(), fresh.layout_height());
    }
}
