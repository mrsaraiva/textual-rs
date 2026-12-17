//! Screen text selection for `Content`-rendered text widgets (`Static`,
//! `Label`).
//!
//! Python makes every widget whose visual is `Text` / `Content` selectable
//! through `Widget.get_selection` (the plain text of the visual, cut with
//! `Selection.extract`) and `Widget.selection_updated` (a refresh). The
//! highlight is applied by `Content._wrap_and_format`, which stylizes each
//! logical line's selected span with the screen's `screen--selection`
//! component style before wrapping, and the compositor maps a cell back to a
//! text position through the per-character `offset` metadata.
//!
//! [`ContentSelection`] is that shared state for Rust widgets: the current
//! selection (in logical line / grapheme coordinates, the units of
//! [`crate::selection::Selection`]) plus the width and alignment of the last
//! render, so a content-local cell can be mapped back through the same
//! word wrap the render used.

use std::sync::Mutex;

use unicode_segmentation::UnicodeSegmentation;

use crate::content::Content;
use crate::selection::{Selection, anchor};
use crate::style::{Color, TextAlign};
use crate::widgets::{Widget, WidgetSelectionAnchor};

/// Width and alignment of the last render (what the wrap depended on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderGeometry {
    width: usize,
    align: TextAlign,
}

/// Selection state shared by the `Content` text widgets.
#[derive(Default)]
pub(crate) struct ContentSelection {
    selection: Option<Selection>,
    geometry: Mutex<Option<RenderGeometry>>,
}

impl Clone for ContentSelection {
    fn clone(&self) -> Self {
        Self {
            selection: self.selection,
            geometry: Mutex::new(self.geometry()),
        }
    }
}

impl std::fmt::Debug for ContentSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentSelection")
            .field("selection", &self.selection)
            .finish()
    }
}

impl ContentSelection {
    fn geometry(&self) -> Option<RenderGeometry> {
        self.geometry.lock().map(|g| *g).unwrap_or(None)
    }

    /// Remember the wrap width and alignment used by a render.
    pub(crate) fn record_render(&self, width: usize, align: TextAlign) {
        if let Ok(mut geometry) = self.geometry.lock() {
            *geometry = Some(RenderGeometry { width, align });
        }
    }

    /// Python `get_widget_and_offset_at` for a `Content` widget: the text
    /// position under content-local cell `(x, y)`, through the word wrap of
    /// the last render. Rows past the last line have no position (`None`).
    pub(crate) fn offset_at(
        &self,
        content: &Content,
        fallback_width: usize,
        x: u16,
        y: u16,
    ) -> Option<WidgetSelectionAnchor> {
        let RenderGeometry { width, align } = self.geometry().unwrap_or(RenderGeometry {
            width: fallback_width.max(1),
            align: TextAlign::Left,
        });
        let sources = content.wrapped_line_sources(width, "fold", false, 0);
        source_offset(content.plain(), &sources, width, align, x, y)
    }

    /// [`offset_at`](Self::offset_at) for text rendered through
    /// `rich_rs::Text` (left aligned), using the rich wrap
    /// ([`crate::content::rich_text_line_sources`]).
    pub(crate) fn offset_at_rich(
        &self,
        plain: &str,
        fallback_width: usize,
        x: u16,
        y: u16,
    ) -> Option<WidgetSelectionAnchor> {
        let width = self
            .geometry()
            .map_or(fallback_width.max(1), |geometry| geometry.width);
        let sources = crate::content::rich_text_line_sources(plain, width);
        source_offset(plain, &sources, width, TextAlign::Left, x, y)
    }

    /// The selected byte range of logical line `row` (whose text is `line`),
    /// if any of it is selected.
    pub(crate) fn line_span(&self, row: usize, line: &str) -> Option<(usize, usize)> {
        let (start, end) = self.selection?.get_span(row)?;
        let start = grapheme_byte(line, start);
        let end = end.map_or(line.len(), |end| grapheme_byte(line, end));
        (end > start).then_some((start, end))
    }

    /// Whether there is a selection.
    pub(crate) fn is_active(&self) -> bool {
        self.selection.is_some()
    }

    /// Selection covering all of `plain`.
    pub(crate) fn all_range(plain: &str) -> (WidgetSelectionAnchor, WidgetSelectionAnchor) {
        let last_row = plain.split('\n').count().saturating_sub(1);
        let last_col = plain
            .split('\n')
            .next_back()
            .map_or(0, |line| line.graphemes(true).count());
        (anchor(0, 0), anchor(last_col, last_row))
    }

    /// Store a new selection. Returns whether it changed.
    pub(crate) fn update(
        &mut self,
        from: WidgetSelectionAnchor,
        to: WidgetSelectionAnchor,
    ) -> bool {
        let next = Some(Selection::new(Some(from), Some(to)));
        let changed = self.selection != next;
        self.selection = next;
        changed
    }

    /// Drop the selection. Returns whether there was one.
    pub(crate) fn clear(&mut self) -> bool {
        self.selection.take().is_some()
    }

    /// Python `Widget.get_selection`: the selected part of `plain`.
    pub(crate) fn extract(&self, plain: &str) -> Option<String> {
        self.selection.map(|selection| selection.extract(plain))
    }

    /// Python `Content._wrap_and_format` selection styling: stylize each
    /// logical line's selected span with the screen's `screen--selection`
    /// component style. Without a selection `content` is returned untouched,
    /// so rendering is unchanged.
    pub(crate) fn highlight<W: Widget + ?Sized>(
        &self,
        widget: &W,
        content: Content,
        surface: Color,
    ) -> Content {
        let Some(selection) = self.selection else {
            return content;
        };
        let style = selection_style(widget, surface);
        let spans: Vec<(usize, usize)> = line_byte_spans(content.plain(), &selection);
        spans.into_iter().fold(content, |content, (start, end)| {
            content.stylize(style.clone(), start, end)
        })
    }

    /// The selection highlight for a rich `Text` (char offsets).
    pub(crate) fn highlight_text<W: Widget + ?Sized>(
        &self,
        widget: &W,
        text: &rich_rs::Text,
        surface: Color,
    ) -> Option<rich_rs::Text> {
        let selection = self.selection?;
        let style = selection_style(widget, surface).to_rich()?;
        let plain = text.plain_text();
        let mut text = text.clone();
        for (start, end) in line_byte_spans(plain, &selection) {
            let start = plain[..start].chars().count();
            let end = plain[..end].chars().count();
            text.stylize(start, end, style);
        }
        Some(text)
    }
}

/// The painted surface under the widget being rendered: its own background
/// over the composited ancestor background (what `Static` / `Label` bake into
/// their segments).
pub(crate) fn current_surface() -> Color {
    let parent = crate::css::current_ancestor_composited_background().unwrap_or_else(|| {
        crate::style::parse_color_like("$background").unwrap_or(Color::rgb(0, 0, 0))
    });
    crate::css::current_self_style()
        .and_then(|style| style.bg)
        .map_or(parent, |bg| bg.flatten_over(parent))
}

/// The text position under cell `(x, y)` given the wrapped output lines of
/// `plain`.
fn source_offset(
    plain: &str,
    sources: &[crate::content::WrappedLineSource],
    width: usize,
    align: TextAlign,
    x: u16,
    y: u16,
) -> Option<WidgetSelectionAnchor> {
    let source = sources.get(usize::from(y))?;
    let line = plain.split('\n').nth(source.row)?;
    let byte = source.byte_at(line, usize::from(x), width, align);
    Some(anchor(line[..byte].graphemes(true).count(), source.row))
}

/// The `screen--selection` component style (only the properties the sheet
/// sets, as Python's `Style.from_styles` of the component's styles), with
/// its background composited over `surface`.
fn selection_style<W: Widget + ?Sized>(widget: &W, surface: Color) -> crate::style::Style {
    let mut style = crate::css::resolve_component_style_partial(widget, &["screen--selection"]);
    style.bg = style.bg.map(|bg| bg.flatten_over(surface));
    style
}

/// [`selection_style`] as a rich style, for widgets that paint segments
/// directly.
pub(crate) fn selection_rich_style<W: Widget + ?Sized>(
    widget: &W,
    surface: Color,
) -> Option<rich_rs::Style> {
    selection_style(widget, surface).to_rich()
}

/// Split `text` (which starts at byte `offset` of its logical line) around
/// the selected byte range `span` of that line, styling the selected part
/// with `selected(style)`. Returns `(text, style)` pieces in order; without
/// an overlap the input comes back as one piece.
pub(crate) fn split_selected<S: Clone>(
    text: &str,
    offset: usize,
    span: Option<(usize, usize)>,
    style: S,
    selected: impl Fn(&S) -> S,
) -> Vec<(String, S)> {
    let Some((start, end)) = span else {
        return vec![(text.to_string(), style)];
    };
    let len = text.len();
    let lo = start.saturating_sub(offset).min(len);
    let hi = end.saturating_sub(offset).min(len);
    if end <= offset || lo >= hi {
        return vec![(text.to_string(), style)];
    }
    let mut pieces = Vec::with_capacity(3);
    if lo > 0 {
        pieces.push((text[..lo].to_string(), style.clone()));
    }
    pieces.push((text[lo..hi].to_string(), selected(&style)));
    if hi < len {
        pieces.push((text[hi..].to_string(), style));
    }
    pieces
}

/// Byte ranges in `plain` covered by `selection`, one per logical line
/// (Python `Selection.get_span`, with `-1` meaning the end of the line).
fn line_byte_spans(plain: &str, selection: &Selection) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut line_start = 0usize;
    for (row, line) in plain.split('\n').enumerate() {
        if let Some((start, end)) = selection.get_span(row) {
            let start = grapheme_byte(line, start);
            let end = end.map_or(line.len(), |end| grapheme_byte(line, end));
            if end > start {
                spans.push((line_start + start, line_start + end));
            }
        }
        line_start += line.len() + 1;
    }
    spans
}

/// Byte offset of grapheme `index` in `line` (clamped to its end).
fn grapheme_byte(line: &str, index: usize) -> usize {
    line.grapheme_indices(true)
        .nth(index)
        .map_or(line.len(), |(offset, _)| offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(col: usize, row: usize) -> Option<WidgetSelectionAnchor> {
        Some(anchor(col, row))
    }

    #[test]
    fn offset_at_maps_wrapped_cells_back_to_the_logical_line() {
        let state = ContentSelection::default();
        state.record_render(6, TextAlign::Left);
        let content = Content::from_text("hello world\nab");
        // "hello " / "world" / "ab"
        assert_eq!(state.offset_at(&content, 6, 0, 0), at(0, 0));
        assert_eq!(state.offset_at(&content, 6, 2, 1), at(8, 0));
        // Past the end of a wrapped line: end of that piece.
        assert_eq!(state.offset_at(&content, 6, 5, 1), at(11, 0));
        assert_eq!(state.offset_at(&content, 6, 9, 0), at(5, 0));
        assert_eq!(state.offset_at(&content, 6, 1, 2), at(1, 1));
        assert_eq!(state.offset_at(&content, 6, 0, 3), None);
    }

    #[test]
    fn offset_at_accounts_for_alignment_and_wide_graphemes() {
        let state = ContentSelection::default();
        state.record_render(10, TextAlign::Right);
        let content = Content::from_text("a日b");
        // 4 cells, right aligned in 10: text starts at x=6.
        assert_eq!(state.offset_at(&content, 10, 0, 0), at(0, 0));
        assert_eq!(state.offset_at(&content, 10, 7, 0), at(1, 0));
        assert_eq!(state.offset_at(&content, 10, 9, 0), at(2, 0));
        state.record_render(10, TextAlign::Center);
        assert_eq!(state.offset_at(&content, 10, 3, 0), at(0, 0));
        assert_eq!(state.offset_at(&content, 10, 4, 0), at(1, 0));
    }

    #[test]
    fn line_byte_spans_follow_get_span() {
        let selection = Selection::new(at(2, 0), at(1, 2));
        assert_eq!(
            line_byte_spans("abcd\nef\nghij", &selection),
            vec![(2, 4), (5, 7), (8, 9)]
        );
    }

    #[test]
    fn all_range_spans_every_line() {
        assert_eq!(
            ContentSelection::all_range("ab\ncde"),
            (anchor(0, 0), anchor(3, 1))
        );
    }

    #[test]
    fn highlight_without_selection_returns_content_untouched() {
        let state = ContentSelection::default();
        let content = Content::from_markup("[b]x[/b] y");
        struct Dummy;
        impl Widget for Dummy {
            fn render(
                &self,
                _console: &rich_rs::Console,
                _options: &rich_rs::ConsoleOptions,
            ) -> rich_rs::Segments {
                rich_rs::Segments::new()
            }
        }
        let out = state.highlight(&Dummy, content.clone(), Color::rgb(0, 0, 0));
        assert_eq!(out.plain(), content.plain());
        assert_eq!(out.spans(), content.spans());
    }
}
