//! Text selection ranges for screen-level selection.
//!
//! Port of Python Textual's `textual/selection.py` `Selection` value type: a
//! range of content offsets inside one widget, where either end may be open
//! (`None` means "from the start" / "to the end"). The runtime builds one of
//! these per selected widget while the user drags (see `App::get_selected_text`)
//! and hands it to the widget through the [`Selectable`] hooks.
//!
//! Offsets use [`WidgetSelectionAnchor`]: `row` is the logical line (Python
//! `Offset.y`) and `col` the grapheme index within that line (Python
//! `Offset.x`, which counts code points; Rust counts grapheme clusters so a
//! selection never splits a cluster).
//!
//! [`Selectable`]: crate::widgets::Selectable

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::widgets::WidgetSelectionAnchor;

/// A selected range of content (Python `textual.selection.Selection`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    /// Start offset, or `None` for the start of the content.
    pub start: Option<WidgetSelectionAnchor>,
    /// End offset (exclusive column), or `None` for the end of the content.
    pub end: Option<WidgetSelectionAnchor>,
}

/// Select everything (Python `SELECT_ALL`).
pub const SELECT_ALL: Selection = Selection {
    start: None,
    end: None,
};

/// Build an anchor from a Python-style `(x, y)` offset.
pub(crate) fn anchor(col: usize, row: usize) -> WidgetSelectionAnchor {
    WidgetSelectionAnchor {
        row,
        col,
        index: col,
    }
}

/// Sort key used for selection order (Python `Offset.transpose`).
pub(crate) fn anchor_key(anchor: WidgetSelectionAnchor) -> (usize, usize) {
    (anchor.row, anchor.col)
}

impl Selection {
    /// A selection between two (optional) offsets, as given.
    pub fn new(start: Option<WidgetSelectionAnchor>, end: Option<WidgetSelectionAnchor>) -> Self {
        Self { start, end }
    }

    /// Selection from two offsets in either order (Python
    /// `Selection.from_offsets`): the earlier offset becomes the start.
    pub fn from_offsets(offset1: WidgetSelectionAnchor, offset2: WidgetSelectionAnchor) -> Self {
        if anchor_key(offset2) < anchor_key(offset1) {
            Self::new(Some(offset2), Some(offset1))
        } else {
            Self::new(Some(offset1), Some(offset2))
        }
    }

    /// True for the select-all selection (both ends open).
    pub fn is_select_all(&self) -> bool {
        self.start.is_none() && self.end.is_none()
    }

    /// Extract the selected part of `text` (Python `Selection.extract`).
    ///
    /// Lines are split like Python `str.splitlines`; columns count grapheme
    /// clusters. The end column is exclusive.
    pub fn extract(&self, text: &str) -> String {
        let lines: Vec<&str> = text.lines().collect();
        let Some(last) = lines.last() else {
            return String::new();
        };
        let (start_line, start_col) = self.start.map_or((0, 0), |s| (s.row, s.col));
        let (end_line, end_col) = self
            .end
            .map_or((lines.len(), grapheme_len(last)), |e| (e.row, e.col));
        let end_line = end_line.min(lines.len());

        if start_line == end_line {
            return lines
                .get(start_line)
                .map(|line| grapheme_slice(line, start_col, Some(end_col)))
                .unwrap_or_default();
        }

        let selected: Vec<&str> = lines
            .get(start_line..(end_line + 1).min(lines.len()))
            .map(|s| s.to_vec())
            .unwrap_or_default();
        let mut out: Vec<String> = Vec::with_capacity(selected.len());
        match selected.as_slice() {
            [] => {}
            [only] => out.push(grapheme_slice(only, start_col, Some(end_col))),
            [first, middle @ .., last] => {
                out.push(grapheme_slice(first, start_col, None));
                out.extend(middle.iter().map(|line| (*line).to_string()));
                out.push(grapheme_slice(last, 0, Some(end_col)));
            }
        }
        out.join("\n")
    }

    /// The selected column span on line `y` (Python `Selection.get_span`).
    ///
    /// Returns `None` when the line is outside the selection; otherwise the
    /// start column and the exclusive end column (`None` = to the end of the
    /// line, Python's `-1`).
    pub fn get_span(&self, y: usize) -> Option<(usize, Option<usize>)> {
        match (self.start, self.end) {
            (None, None) => Some((0, None)),
            (Some(start), Some(end)) => {
                if y < start.row || y > end.row {
                    None
                } else if y == start.row && start.row == end.row {
                    Some((start.col, Some(end.col)))
                } else if y == end.row {
                    Some((0, Some(end.col)))
                } else if y == start.row {
                    Some((start.col, None))
                } else {
                    Some((0, None))
                }
            }
            (None, Some(end)) => {
                if y == end.row {
                    Some((0, Some(end.col)))
                } else if y > end.row {
                    None
                } else {
                    Some((0, None))
                }
            }
            (Some(start), None) => {
                if y == start.row {
                    Some((start.col, None))
                } else if y > start.row {
                    Some((0, None))
                } else {
                    None
                }
            }
        }
    }
}

/// Map a cell position on unwrapped, line-oriented text to a selection anchor.
///
/// This is the per-line offset scan Python's compositor runs in
/// `get_widget_and_offset_at`, for widgets whose rows are the lines of `text`:
/// `x` resolves to the first grapheme starting at or after that cell (so the
/// right half of a wide character selects past it), and an `x` beyond the end
/// of the line resolves to the end of the line (Python 8.2.6, "select outside
/// of text"). Returns `None` for a row with no text line, which Python treats
/// as a gap with no content offset.
pub fn anchor_in_text(text: &str, x: usize, y: usize) -> Option<WidgetSelectionAnchor> {
    let line = text.lines().nth(y)?;
    let mut cells = 0usize;
    let mut col = 0usize;
    for grapheme in line.graphemes(true) {
        if cells >= x {
            break;
        }
        cells += UnicodeWidthStr::width(grapheme);
        col += 1;
    }
    Some(anchor(col, y))
}

fn grapheme_len(line: &str) -> usize {
    line.graphemes(true).count()
}

fn grapheme_slice(line: &str, start: usize, end: Option<usize>) -> String {
    let graphemes = line.graphemes(true);
    match end {
        Some(end) => graphemes
            .skip(start)
            .take(end.saturating_sub(start))
            .collect(),
        None => graphemes.skip(start).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: usize, y: usize) -> Option<WidgetSelectionAnchor> {
        Some(anchor(x, y))
    }

    /// Port of Python `tests/test_selection.py::test_extract`.
    #[test]
    fn extract_matches_python_cases() {
        let cases = [
            ("Hello", Selection::new(None, None), "Hello"),
            ("Hello\nWorld", Selection::new(None, None), "Hello\nWorld"),
            ("Hello\nWorld", Selection::new(at(0, 1), None), "World"),
            ("Hello\nWorld", Selection::new(None, at(5, 0)), "Hello"),
            ("Foo", Selection::new(at(0, 0), at(1, 0)), "F"),
            ("Foo", Selection::new(at(1, 0), at(2, 0)), "o"),
            ("Foo", Selection::new(at(0, 0), at(2, 0)), "Fo"),
            ("Foo", Selection::new(at(0, 0), None), "Foo"),
        ];
        for (text, selection, expected) in cases {
            assert_eq!(selection.extract(text), expected, "{text:?} {selection:?}");
        }
    }

    #[test]
    fn extract_multi_line_partial() {
        let selection = Selection::new(at(2, 0), at(3, 2));
        assert_eq!(selection.extract("abcd\nefgh\nijkl"), "cd\nefgh\nijk");
    }

    #[test]
    fn from_offsets_orders_by_row_then_column() {
        let selection = Selection::from_offsets(anchor(1, 2), anchor(5, 0));
        assert_eq!(selection.start, at(5, 0));
        assert_eq!(selection.end, at(1, 2));
    }

    #[test]
    fn get_span_matches_python() {
        let selection = Selection::new(at(2, 1), at(3, 3));
        assert_eq!(selection.get_span(0), None);
        assert_eq!(selection.get_span(1), Some((2, None)));
        assert_eq!(selection.get_span(2), Some((0, None)));
        assert_eq!(selection.get_span(3), Some((0, Some(3))));
        assert_eq!(selection.get_span(4), None);
        assert_eq!(SELECT_ALL.get_span(9), Some((0, None)));
    }

    #[test]
    fn anchor_in_text_clamps_past_end_of_line() {
        assert_eq!(anchor_in_text("Hello\nab", 2, 0), at(2, 0));
        assert_eq!(anchor_in_text("Hello\nab", 40, 1), at(2, 1));
        assert_eq!(anchor_in_text("Hello\nab", 0, 2), None);
    }

    /// Python `test_double_width`: a cell inside a wide character resolves
    /// past it, and extraction keeps whole graphemes.
    #[test]
    fn anchor_in_text_handles_wide_graphemes() {
        let text = "\u{1F602}ab";
        assert_eq!(anchor_in_text(text, 0, 0), at(0, 0));
        assert_eq!(anchor_in_text(text, 1, 0), at(1, 0));
        assert_eq!(anchor_in_text(text, 2, 0), at(1, 0));
        assert_eq!(anchor_in_text(text, 3, 0), at(2, 0));
        let selection = Selection::new(at(0, 0), at(2, 0));
        assert_eq!(selection.extract(text), "\u{1F602}a");
    }
}
