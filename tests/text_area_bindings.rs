//! TextArea key bindings driven through the full headless key cascade
//! (`run_test` + `Pilot::press`), so declarative BINDINGS, the raw key
//! mapper and the action path are all exercised together.
//!
//! Ports of Python `tests/text_area/test_edit_via_bindings.py`
//! (`test_delete_to_start_of_line`,
//! `test_delete_to_start_of_line_deletes_newline`) plus the
//! `"ctrl+z,super+z"` / `"ctrl+y,super+y"` undo/redo chords from Python
//! `TextArea.BINDINGS`.

use textual::document::{Cursor, Selection};
use textual::prelude::*;

struct TextAreaApp {
    text: &'static str,
    read_only: bool,
}

impl TextualApp for TextAreaApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(
            TextArea::code_editor(self.text)
                .with_read_only(self.read_only)
                .id("ta"),
        )
    }
}

fn sel(start: (usize, usize), end: (usize, usize)) -> Selection {
    Selection {
        start: Cursor {
            row: start.0,
            col: start.1,
        },
        end: Cursor {
            row: end.0,
            col: end.1,
        },
    }
}

fn cursor_sel(row: usize, col: usize) -> Selection {
    sel((row, col), (row, col))
}

fn with_text_area<R>(pilot: &mut textual::runtime::Pilot, f: impl FnOnce(&mut TextArea) -> R) -> R {
    let node = pilot.app().query_one("#ta").unwrap();
    pilot
        .app_mut()
        .with_widget_mut_as::<TextArea, R>(node, f)
        .expect("#ta is a TextArea")
}

fn text_of(pilot: &mut textual::runtime::Pilot) -> String {
    with_text_area(pilot, |ta| ta.text())
}

fn run(text: &'static str, body: impl FnOnce(&mut textual::runtime::Pilot) -> Result<()>) {
    run_with(text, false, body);
}

fn run_with(
    text: &'static str,
    read_only: bool,
    body: impl FnOnce(&mut textual::runtime::Pilot) -> Result<()>,
) {
    TextAreaApp { text, read_only }
        .run_test(|pilot| {
            pilot.app_mut().action_focus("ta").unwrap();
            pilot.pause()?;
            body(pilot)
        })
        .unwrap();
}

#[test]
fn super_z_undoes_and_super_y_redoes() {
    run("", |pilot| {
        pilot.press(&["a", "b", "c"])?;
        assert_eq!(text_of(pilot), "abc");

        pilot.press(&["super+z"])?;
        assert_eq!(text_of(pilot), "", "super+z must undo (Python ctrl+z,super+z)");

        pilot.press(&["super+y"])?;
        assert_eq!(text_of(pilot), "abc", "super+y must redo (Python ctrl+y,super+y)");
        Ok(())
    });
}

#[test]
fn ctrl_z_ctrl_y_and_ctrl_shift_z_still_work() {
    run("", |pilot| {
        pilot.press(&["a", "b"])?;
        pilot.press(&["ctrl+z"])?;
        assert_eq!(text_of(pilot), "");
        pilot.press(&["ctrl+y"])?;
        assert_eq!(text_of(pilot), "ab");
        pilot.press(&["ctrl+z"])?;
        pilot.press(&["ctrl+shift+z"])?;
        assert_eq!(text_of(pilot), "ab");
        Ok(())
    });
}

/// Port of Python `test_delete_to_start_of_line` (ctrl+u with cursors and
/// selections on a single line).
#[test]
fn ctrl_u_delete_to_start_of_line_matches_python_table() {
    let cases = [
        // Cursors
        (cursor_sel(0, 0), "0123456789"),
        (cursor_sel(0, 5), "56789"),
        (cursor_sel(0, 9), "9"),
        (cursor_sel(0, 10), ""),
        // Selections
        (sel((0, 0), (0, 9)), "9"),
        (sel((0, 0), (0, 10)), ""),
        (sel((0, 2), (0, 5)), "56789"),
        (sel((0, 5), (0, 2)), "23456789"),
    ];
    for (selection, expected) in cases {
        run("0123456789", |pilot| {
            with_text_area(pilot, |ta| ta.set_selection(selection));
            pilot.press(&["ctrl+u"])?;
            let (text, after) = with_text_area(pilot, |ta| (ta.text(), ta.selection()));
            assert_eq!(text, expected, "selection {selection:?}");
            assert_eq!(after, cursor_sel(0, 0), "selection {selection:?}");
            Ok(())
        });
    }
}

/// Port of Python `test_delete_to_start_of_line_deletes_newline` for both
/// hotkeys: at column 0 the newline joining the previous line is removed.
#[test]
fn delete_to_start_of_line_at_column_zero_deletes_newline() {
    for hotkey in ["ctrl+u", "super+backspace"] {
        run("", |pilot| {
            // Python fixture: `text_area.insert("Hello\nWorld")`, leaving
            // the cursor at the end of the text.
            with_text_area(pilot, |ta| {
                ta.insert("Hello\nWorld");
            });
            assert_eq!(text_of(pilot), "Hello\nWorld");

            pilot.press(&[hotkey])?;
            assert_eq!(text_of(pilot), "Hello\n", "{hotkey}: delete the line");

            pilot.press(&[hotkey])?;
            assert_eq!(text_of(pilot), "Hello", "{hotkey}: at start, deletes the \\n");

            pilot.press(&[hotkey])?;
            assert_eq!(text_of(pilot), "", "{hotkey}: delete the line");

            pilot.press(&[hotkey])?;
            assert_eq!(text_of(pilot), "", "{hotkey}: delete on empty is a no-op");
            Ok(())
        });
    }
}

/// At column 0 with a selection, ctrl+u deletes just the selection (Python
/// `_delete_via_keyboard(start, end)`), even when it spans lines.
#[test]
fn ctrl_u_at_column_zero_with_selection_deletes_selection() {
    run("abc\ndef\nghi", |pilot| {
        with_text_area(pilot, |ta| ta.set_selection(sel((0, 1), (2, 0))));
        pilot.press(&["ctrl+u"])?;
        let (text, after) = with_text_area(pilot, |ta| (ta.text(), ta.selection()));
        assert_eq!(text, "aghi");
        assert_eq!(after, cursor_sel(0, 1));
        Ok(())
    });
}

/// Joining at column 0 is a single history-recorded edit: one undo restores
/// the newline and puts the cursor back on the start of the second line.
#[test]
fn ctrl_u_join_at_column_zero_is_undoable() {
    run("ab\ncd", |pilot| {
        with_text_area(pilot, |ta| ta.set_selection(cursor_sel(1, 0)));
        pilot.press(&["ctrl+u"])?;
        let (text, after) = with_text_area(pilot, |ta| (ta.text(), ta.selection()));
        assert_eq!(text, "abcd");
        assert_eq!(after, cursor_sel(0, 2));

        pilot.press(&["ctrl+z"])?;
        let (text, after) = with_text_area(pilot, |ta| (ta.text(), ta.selection()));
        assert_eq!(text, "ab\ncd");
        assert_eq!(after, cursor_sel(1, 0));
        Ok(())
    });
}

/// Grapheme safety: the column-0 join steps over the newline only and a
/// mid-line delete removes whole clusters (ZWJ emoji, combining marks).
#[test]
fn ctrl_u_is_grapheme_safe() {
    let line0 = "e\u{0301}\u{1F469}\u{200D}\u{1F680}";
    let text = "e\u{0301}\u{1F469}\u{200D}\u{1F680}\nx";
    run(text, |pilot| {
        // Join: the cluster at the end of line 0 must survive intact.
        with_text_area(pilot, |ta| ta.set_selection(cursor_sel(1, 0)));
        pilot.press(&["ctrl+u"])?;
        let expected = format!("{line0}x");
        assert_eq!(text_of(pilot), expected);

        // Mid-line: delete from just after "x" back to the line start.
        let end = expected.len();
        with_text_area(pilot, |ta| ta.set_selection(cursor_sel(0, end)));
        pilot.press(&["ctrl+u"])?;
        assert_eq!(text_of(pilot), "");
        Ok(())
    });
}

#[test]
fn ctrl_u_in_read_only_mode_does_nothing() {
    run_with("ab\ncd", true, |pilot| {
        with_text_area(pilot, |ta| ta.set_selection(cursor_sel(1, 0)));
        pilot.press(&["ctrl+u", "super+backspace"])?;
        assert_eq!(text_of(pilot), "ab\ncd");
        Ok(())
    });
}
