//! Regression: clicking in the Screen's padding (Python 8.2.8, PR #6598,
//! issue #6596).
//!
//! With `Screen { padding: 1 1 }` the outer cells belong to the Screen itself;
//! no child renders there. Python crashed in two places for such a press:
//! `Compositor.get_widget_and_offset_at` returned `(None, None)` for a negative
//! content-relative `y`, and the screen's text-selection code asserted the hit
//! widget had a `Widget` parent (the Screen has none). The fix clamps the
//! content offset to `(max(0, x), max(0, y))` and uses the Screen itself as the
//! selection container.
//!
//! Rust clamps content-local coordinates the same way
//! (`tree_content_local_coords`) and its selection is per widget (no parent
//! lookup), so there was no panic to fix. These tests pin that contract: a
//! press in the padding resolves to the `Screen` node with clamped local
//! coordinates, routes through mouse down/up/click and the selection entry
//! points without panicking, and leaves focus and child widgets alone.

#![cfg(test)]

use crate::widgets::{AppRoot, Button, Static};
use crate::{App, TextualApp};

const CSS: &str = "Screen { padding: 1 1; }";

struct PaddedScreenApp;

impl TextualApp for PaddedScreenApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(
                Static::new("Click or drag-select starting at the very left edge (column 0).")
                    .id("sentence"),
            )
            .with_child(Button::new("Go").id("go"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet(CSS);
        Ok(())
    }
}

fn focused_node(app: &App) -> Option<crate::node_id::NodeId> {
    app.active_widget_tree()
        .and_then(super::routing::focused_node_id_tree)
}

#[test]
fn padding_hit_resolves_to_screen_with_clamped_local_coords() {
    crate::run_test(PaddedScreenApp, |pilot| {
        let app = pilot.app_mut();
        let screen = app.query_one("Screen").unwrap();
        let sentence = app.query_one("#sentence").unwrap();

        // Layout precondition: the sentence starts inside the padding gutter.
        let (x0, y0, _, _) = app.node_screen_rect(sentence).unwrap();
        assert_eq!((x0, y0), (1, 1), "Screen padding 1 1 offsets the first child");

        // Column 0 of the sentence's row and the top padding row both belong
        // to the Screen itself.
        // Expected local coords follow Python's per-axis clamp: content
        // origin is (1, 1), so (x - 1, y - 1) with each axis floored at 0.
        for ((x, y), local) in [((0, 1), (0, 0)), ((10, 0), (9, 0)), ((0, 0), (0, 0))] {
            assert_eq!(
                app.widget_at_auto(x, y),
                Some(screen),
                "padding cell ({x}, {y}) must hit the Screen"
            );
            assert_eq!(
                app.content_local_coords_auto(screen, x, y),
                local,
                "content-local coords in the padding clamp to (max(0, x), max(0, y))"
            );
        }

        // Just inside the padding is the child, with sane local coordinates.
        assert_eq!(app.widget_at_auto(1, 1), Some(sentence));
        assert_eq!(app.content_local_coords_auto(sentence, 6, 1), (5, 0));
        Ok(())
    })
    .unwrap();
}

#[test]
fn clicking_and_selecting_in_screen_padding_does_not_panic() {
    crate::run_test(PaddedScreenApp, |pilot| {
        let button = pilot.app().query_one("#go").unwrap();
        pilot.app_mut().action_focus("go").unwrap();
        pilot.pause()?;

        // Python's crash scenarios: press in the left gutter of the first
        // text row, and in the top padding row above the text.
        pilot.click_at(0, 1)?;
        pilot.click_at(10, 0)?;
        pilot.click_at(0, 0)?;
        assert_eq!(
            focused_node(pilot.app()),
            Some(button),
            "a press on the (non-focusable) screen padding must not move focus"
        );

        // The live loop starts a text selection on a left press; drive the
        // same entry points at the padding hit (the headless click does not).
        let app = pilot.app_mut();
        let screen = app.query_one("Screen").unwrap();
        let (x, y) = app.content_local_coords_auto(screen, 0, 1);
        let _ = app.begin_selection_drag(screen, x, y);
        let _ = app.update_selection_drag(screen, 6, 1);
        app.end_selection_drag();
        assert_eq!(
            app.action_copy_selected_text(),
            None,
            "a drag that starts on the screen padding selects nothing"
        );

        // Routing still works normally afterwards: a press on the button
        // still reaches it (and keeps it focused).
        pilot.click("#go")?;
        assert_eq!(focused_node(pilot.app()), Some(button));
        Ok(())
    })
    .unwrap();
}
