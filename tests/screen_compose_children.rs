//! Regression: a screen's own CSS (`layout: grid`, `align`, child combinators)
//! must apply to the children it composes, exactly like Python's
//! `Screen.compose`, without an extra body level in between.
//!
//! Before `Screen::compose_children`, a Rust screen could only mount a single
//! body widget under the screen node. Ports of `guide/screens/questions01`
//! gave that body the screen's CSS type so `QuestionScreen > Label` would
//! match, which made `QuestionScreen { layout: grid; grid-size: 2 2; align:
//! center bottom; }` apply TWICE: the outer screen grid put the whole body in
//! one 60x15 cell and the inner grid then split that cell, so the `width: 1fr`
//! Buttons came out 26 wide instead of filling their 56-cell column.
//!
//! Python reference geometry (120x30, Textual 8.2.8 headless): Label at
//! (1, 9) 118 wide; Buttons 56 wide at x=2 and x=62 on rows 25-27.

use textual::compose;
use textual::prelude::*;

const CSS: &str = "
QuestionScreen {
    layout: grid;
    grid-size: 2 2;
    align: center bottom;
}
QuestionScreen > Label {
    margin: 1;
    text-align: center;
    column-span: 2;
    width: 1fr;
}
QuestionScreen Button {
    margin: 2;
    width: 1fr;
}
";

struct QuestionScreen;

impl Screen for QuestionScreen {
    fn name(&self) -> &str {
        "QuestionScreen"
    }

    fn compose_children(&self) -> ComposeResult {
        compose![
            Label::new("Do you like Textual?"),
            Button::success("Yes").id("yes"),
            Button::new("No").id("no")
        ]
    }

    fn css(&self) -> Option<&str> {
        Some(CSS)
    }
}

struct QuestionsApp;

impl TextualApp for QuestionsApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
    }
}

/// Screen-space rect as `(x, y, width, height)`.
fn rect(pilot: &textual::runtime::Pilot, selector: &str) -> (u16, u16, u16, u16) {
    let node = pilot.app().query_one(selector).expect(selector);
    let (x0, y0, x1, y1) = pilot
        .app()
        .node_screen_rect(node)
        .unwrap_or_else(|| panic!("{selector} has no screen rect"));
    (x0, y0, x1 - x0 + 1, y1 - y0 + 1)
}

#[test]
fn screen_grid_children_fill_their_cells_like_python() {
    run_test_sized(QuestionsApp, 120, 30, |pilot| {
        pilot.app_mut().push_screen(Box::new(QuestionScreen));
        pilot.pause()?;

        assert_eq!(rect(pilot, "Label"), (1, 9, 118, 1), "Label");
        assert_eq!(rect(pilot, "#yes"), (2, 25, 56, 3), "#yes");
        assert_eq!(rect(pilot, "#no"), (62, 25, 56, 3), "#no");
        Ok(())
    })
    .unwrap();
}

#[test]
fn compose_children_mounts_directly_under_the_screen_node() {
    run_test_sized(QuestionsApp, 120, 30, |pilot| {
        pilot.app_mut().push_screen(Box::new(QuestionScreen));
        pilot.pause()?;

        let app = pilot.app();
        // Exactly one node carries the screen type (the screen node itself, no
        // body stand-in), and the composed widgets are its direct children.
        assert_eq!(app.query("QuestionScreen").unwrap().len(), 1);
        for selector in [
            "QuestionScreen > Label",
            "QuestionScreen > #yes",
            "QuestionScreen > #no",
        ] {
            assert!(
                app.query_one(selector).is_ok(),
                "{selector} must match: composed children are the screen node's direct children"
            );
        }
        Ok(())
    })
    .unwrap();
}
