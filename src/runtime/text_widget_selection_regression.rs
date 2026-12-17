//! Regression: the built-in `Content` text widgets (`Static`, `Label`) take
//! part in screen text selection, as in Python (`Widget.get_selection` /
//! `selection_updated` on a `Content` visual, the `screen--selection`
//! highlight), and the `App.ALLOW_SELECT` / `Screen.ALLOW_SELECT` switches turn
//! selection off.

#![cfg(test)]

use crate::widgets::{AppRoot, Label, Static};
use crate::{App, TextualApp};

fn selected(app: &App) -> Option<String> {
    app.get_selected_text()
}

/// Background colour of every cell on `row`.
fn row_backgrounds(app: &App, row: usize) -> Vec<Option<rich_rs::SimpleColor>> {
    (0..app.frame.width)
        .map(|x| {
            app.frame
                .get(x, row)
                .style
                .as_ref()
                .and_then(|style| style.bgcolor)
        })
        .collect()
}

/// Every cell of the frame (text and style), for byte-identical comparisons.
fn frame_snapshot(app: &App) -> Vec<(String, Option<rich_rs::Style>)> {
    let mut cells = Vec::new();
    for y in 0..app.frame.height {
        for x in 0..app.frame.width {
            let cell = app.frame.get(x, y);
            cells.push((cell.text.clone(), cell.style));
        }
    }
    cells
}

struct TextWidgetsApp {
    allow_screen_select: bool,
}

impl TextWidgetsApp {
    fn new() -> Self {
        Self {
            allow_screen_select: true,
        }
    }
}

impl TextualApp for TextWidgetsApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_allow_select(self.allow_screen_select)
            .with_child(Static::new("Hello [b]world[/b]").id("static"))
            .with_child(Label::new("First label").with_id("first"))
            .with_child(Label::new("Second label").with_id("second"))
            .with_child(Static::new("alpha beta gamma delta").id("wrapped"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        // Rows: 0 #static, 1 #first, 2 #second, 3-5 #wrapped (10 cells wide:
        // "alpha beta" / "gamma" / "delta").
        app.load_stylesheet("Screen { layout: vertical; } #wrapped { width: 10; }");
        Ok(())
    }
}

/// A drag inside one `Static` selects the plain text under it, inclusive of
/// the cell under the pointer (Python same-widget rule), markup stripped.
#[test]
fn drag_over_static_selects_its_plain_text() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        pilot.mouse_down(2, 0)?;
        pilot.move_to(5, 0)?;
        pilot.mouse_up(8, 0)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("llo wor"));
        Ok(())
    })
    .unwrap();
}

/// A drag from one `Label` into the next selects the tail of the first and
/// the head of the second (end exclusive across widgets).
#[test]
fn drag_across_two_labels_selects_from_both() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        pilot.mouse_down(6, 1)?;
        pilot.mouse_up(5, 2)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("label\nSecon"));
        Ok(())
    })
    .unwrap();
}

/// Cells of a wrapped `Static` map back to the logical line through the word
/// wrap, so the extracted text is the source text, not the wrapped rows.
#[test]
fn drag_over_wrapped_static_selects_source_text() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        pilot.mouse_down(6, 3)?;
        pilot.mouse_up(2, 5)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("beta gamma del"));

        // Past the end of a wrapped row selects to the end of that row.
        pilot.mouse_down(0, 3)?;
        pilot.mouse_up(9, 4)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("alpha beta gamma "));
        Ok(())
    })
    .unwrap();
}

/// The `screen--selection` highlight paints exactly the selected cells, and
/// clearing the selection restores a byte-identical frame.
#[test]
fn highlight_covers_only_the_selection_and_clears_cleanly() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        let before = frame_snapshot(pilot.app());
        let row_before = row_backgrounds(pilot.app(), 0);

        pilot.mouse_down(2, 0)?;
        pilot.mouse_up(8, 0)?;
        let row_after = row_backgrounds(pilot.app(), 0);
        for (x, (old, new)) in row_before.iter().zip(&row_after).enumerate() {
            if (2..=8).contains(&x) {
                assert_ne!(old, new, "cell {x} inside the selection is highlighted");
            } else {
                assert_eq!(old, new, "cell {x} outside the selection is unchanged");
            }
        }
        // Text is unchanged under the highlight.
        let after = frame_snapshot(pilot.app());
        let width = pilot.app().frame.width;
        for x in 0..width {
            assert_eq!(before[x].0, after[x].0);
        }
        // Other rows are untouched.
        assert_eq!(before[width..], after[width..]);

        pilot.app_mut().clear_selection();
        pilot.pause()?;
        assert!(
            frame_snapshot(pilot.app()) == before,
            "no selection renders exactly as before"
        );
        Ok(())
    })
    .unwrap();
}

/// A highlight across a wrapped `Static` covers the wrapped rows' text only.
#[test]
fn highlight_follows_the_word_wrap() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        let rows_before: Vec<_> = (3..6).map(|y| row_backgrounds(pilot.app(), y)).collect();
        pilot.mouse_down(6, 3)?;
        pilot.mouse_up(0, 4)?;
        // Same-widget end is inclusive: "beta " + "g".
        assert_eq!(selected(pilot.app()).as_deref(), Some("beta g"));
        let rows_after: Vec<_> = (3..6).map(|y| row_backgrounds(pilot.app(), y)).collect();
        let changed: Vec<(usize, usize)> = rows_before
            .iter()
            .zip(&rows_after)
            .enumerate()
            .flat_map(|(row, (old, new))| {
                old.iter()
                    .zip(new)
                    .enumerate()
                    .filter(|(_, (a, b))| a != b)
                    .map(move |(x, _)| (x, row + 3))
            })
            .collect();
        // "beta" on row 3 (the wrapped-away space is not a cell) and "g" on row 4.
        assert_eq!(changed, vec![(6, 3), (7, 3), (8, 3), (9, 3), (0, 4)]);
        Ok(())
    })
    .unwrap();
}

/// Python `App.ALLOW_SELECT = False`: no selection anywhere.
#[test]
fn app_allow_select_false_disables_selection() {
    crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
        assert!(pilot.app().allow_select());
        pilot.app_mut().set_allow_select(false);
        let before = frame_snapshot(pilot.app());
        pilot.mouse_down(2, 0)?;
        pilot.mouse_up(8, 2)?;
        assert_eq!(selected(pilot.app()), None);
        assert!(frame_snapshot(pilot.app()) == before);

        pilot.app_mut().set_allow_select(true);
        pilot.mouse_down(2, 0)?;
        pilot.mouse_up(8, 0)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("llo wor"));
        Ok(())
    })
    .unwrap();
}

/// Python `Screen.ALLOW_SELECT = False` on the main screen.
#[test]
fn main_screen_allow_select_false_disables_selection() {
    let app = TextWidgetsApp {
        allow_screen_select: false,
    };
    crate::run_test_sized(app, 30, 8, |pilot| {
        pilot.mouse_down(2, 0)?;
        pilot.mouse_up(8, 2)?;
        assert_eq!(selected(pilot.app()), None);
        Ok(())
    })
    .unwrap();
}

struct LabelScreen {
    allow_select: bool,
}

impl crate::screen::Screen for LabelScreen {
    fn compose(&self) -> Box<dyn crate::widgets::Widget> {
        Box::new(Label::new("Screen text").with_id("screen-label"))
    }

    fn is_modal(&self) -> bool {
        false
    }

    fn allow_select(&self) -> bool {
        self.allow_select
    }
}

/// Python `Screen.ALLOW_SELECT` on a pushed screen.
#[test]
fn pushed_screen_allow_select_switch() {
    for allow in [true, false] {
        crate::run_test_sized(TextWidgetsApp::new(), 30, 8, |pilot| {
            pilot.app_mut().push_screen(Box::new(LabelScreen {
                allow_select: allow,
            }));
            pilot.pause()?;
            let label = pilot.app().query_one("#screen-label").expect("label");
            let (x0, y0, _, _) = pilot.app().node_screen_rect(label).expect("rect");
            pilot.mouse_down(x0, y0)?;
            pilot.mouse_up(x0 + 5, y0)?;
            let expected = allow.then(|| "Screen".to_string());
            assert_eq!(selected(pilot.app()), expected, "allow_select={allow}");
            Ok(())
        })
        .unwrap();
    }
}

struct CenteredStaticApp;

impl TextualApp for CenteredStaticApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(Static::new("Centered text").id("centered"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet("#centered { content-align: center middle; width: 30; height: 3; }");
        Ok(())
    }
}

/// `content-align` moves the rendered block inside the content box; pointer
/// positions map back through that offset (Python probe: "Centered text" at
/// (8, 1), a drag from (10, 1) to (14, 1) selects "ntere").
#[test]
fn drag_over_content_aligned_static_maps_through_the_alignment() {
    crate::run_test_sized(CenteredStaticApp, 30, 8, |pilot| {
        pilot.mouse_down(10, 1)?;
        pilot.mouse_up(14, 1)?;
        assert_eq!(selected(pilot.app()).as_deref(), Some("ntere"));
        Ok(())
    })
    .unwrap();
}
