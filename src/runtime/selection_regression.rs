//! Regression: screen-level text selection (Python 8.2.0 / 8.2.6 selection
//! model).
//!
//! Python `Screen` turns a press / drag / release into a per-widget selection
//! map (`screen.py` `_forward_event`, `_watch__select_state`; `selection.py`
//! `SelectState._walk_selected_widgets`). These tests port the Python
//! `tests/test_selection.py` scenarios that exercise the runtime (selecting
//! into, out of and across a scrollable container, and landing on gaps), plus
//! the 8.2.0 "selecting over containers" and 8.2.6 "select outside of the
//! text" behaviors.
//!
//! The text widget is a synthetic leaf that implements the `Selectable` hooks
//! with [`crate::selection::anchor_in_text`] /
//! [`crate::selection::Selection::extract`], so these tests pin the runtime
//! contract independently of any built-in widget.

#![cfg(test)]

use rich_rs::{Console, ConsoleOptions, Renderable, Segment, Segments};

use crate::selection::{Selection, anchor_in_text};
use crate::widgets::{AppRoot, NodeSeed, VerticalScroll, Widget, WidgetSelectionAnchor};
use crate::{App, TextualApp};

/// A selectable, unwrapped text leaf (one row per line).
pub(super) struct SelText {
    text: String,
    selection: Option<Selection>,
    seed: NodeSeed,
}

impl SelText {
    pub(super) fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            selection: None,
            seed: NodeSeed::default(),
        }
    }

    pub(super) fn id(mut self, id: &str) -> Self {
        self.seed.css_id = Some(id.to_string());
        self
    }

    pub(super) fn class(mut self, class: &str) -> Self {
        self.seed.classes.push(class.to_string());
        self
    }
}

impl Widget for SelText {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        let mut segments = Segments::new();
        for (index, line) in self.text.lines().enumerate() {
            if index > 0 {
                segments.push(Segment::line());
            }
            segments.push(Segment::new(line.to_string()));
        }
        segments
    }
    fn style_type(&self) -> &'static str {
        "SelText"
    }
    fn set_inline_style(&mut self, style: crate::style::Style) {
        self.seed.styles.style = style;
    }
    fn take_node_seed(&mut self) -> NodeSeed {
        std::mem::take(&mut self.seed)
    }
    fn layout_height(&self) -> Option<usize> {
        Some(self.text.lines().count().max(1))
    }
    fn allow_select(&self) -> bool {
        true
    }
    fn selection_at(&self, x: u16, y: u16) -> Option<WidgetSelectionAnchor> {
        anchor_in_text(&self.text, usize::from(x), usize::from(y))
    }
    fn selection_all_range(&self) -> Option<(WidgetSelectionAnchor, WidgetSelectionAnchor)> {
        let lines: Vec<&str> = self.text.lines().collect();
        let last_row = lines.len().saturating_sub(1);
        let last_col = lines
            .last()
            .map(|line| unicode_segmentation::UnicodeSegmentation::graphemes(*line, true).count())
            .unwrap_or(0);
        Some((
            crate::selection::anchor(0, 0),
            crate::selection::anchor(last_col, last_row),
        ))
    }
    fn update_selection(&mut self, from: WidgetSelectionAnchor, to: WidgetSelectionAnchor) -> bool {
        let next = Some(Selection::new(Some(from), Some(to)));
        let changed = self.selection != next;
        self.selection = next;
        changed
    }
    fn clear_selection(&mut self) -> bool {
        self.selection.take().is_some()
    }
    fn get_selection(&self) -> Option<String> {
        self.selection
            .map(|selection| selection.extract(&self.text))
    }
}

impl Renderable for SelText {
    fn render(&self, console: &Console, options: &ConsoleOptions) -> Segments {
        Widget::render(self, console, options)
    }
}

pub(super) fn selected(app: &App) -> String {
    app.get_selected_text().unwrap_or_default()
}

/// Python `_ScrollableSelectApp`: "BEFORE" / scrollable container with 10
/// items / "AFTER".
struct ScrollableSelectApp;

impl TextualApp for ScrollableSelectApp {
    fn compose(&mut self) -> AppRoot {
        let mut scroller = VerticalScroll::new().id("scroller");
        for i in 0..10 {
            scroller.push(SelText::new(&format!("item-{i:02}")).class("item"));
        }
        AppRoot::new()
            .with_child(SelText::new("BEFORE").id("before"))
            .with_child(scroller)
            .with_child(SelText::new("AFTER").id("after"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet(
            "Screen { layout: vertical; }
             #before, #after, .item { height: 1; }
             #scroller { height: 5; border: none; padding: 0; }",
        );
        Ok(())
    }
}

fn scroll_scroller_to(pilot: &mut crate::Pilot<'_>, y: usize) -> crate::Result<()> {
    pilot
        .app_mut()
        .with_query_one_mut_as::<VerticalScroll, _>("#scroller", |scroller| scroller.scroll_to(y))
        .expect("scroller");
    pilot.pause()
}

/// Python `test_select_into_scrollable_container`.
#[test]
fn select_into_scrollable_container_picks_up_items_scrolled_above() {
    crate::run_test_sized(ScrollableSelectApp, 20, 10, |pilot| {
        scroll_scroller_to(pilot, 3)?;
        pilot.mouse_down(0, 0)?;
        pilot.mouse_up(7, 5)?;
        let text = selected(pilot.app());
        assert!(text.contains("BEFORE"), "{text:?}");
        for i in 0..7 {
            assert!(
                text.contains(&format!("item-{i:02}")),
                "item-{i:02} missing: {text:?}"
            );
        }
        assert!(!text.contains("AFTER"), "{text:?}");
        Ok(())
    })
    .unwrap();
}

/// Python `test_select_out_of_scrollable_container`.
#[test]
fn select_out_of_scrollable_container_picks_up_items_scrolled_below() {
    crate::run_test_sized(ScrollableSelectApp, 20, 10, |pilot| {
        pilot.mouse_down(0, 1)?;
        pilot.mouse_up(0, 7)?;
        let text = selected(pilot.app());
        for i in 0..10 {
            assert!(
                text.contains(&format!("item-{i:02}")),
                "item-{i:02} missing: {text:?}"
            );
        }
        assert!(text.contains("AFTER"), "{text:?}");
        assert!(!text.contains("BEFORE"), "{text:?}");
        Ok(())
    })
    .unwrap();
}

/// Python `test_select_across_scrollable_container`.
#[test]
fn select_across_scrollable_container_selects_all_of_it() {
    crate::run_test_sized(ScrollableSelectApp, 20, 10, |pilot| {
        scroll_scroller_to(pilot, 2)?;
        pilot.mouse_down(0, 0)?;
        pilot.mouse_up(0, 7)?;
        let text = selected(pilot.app());
        assert!(text.contains("BEFORE"), "{text:?}");
        assert!(text.contains("AFTER"), "{text:?}");
        for i in 0..10 {
            assert!(
                text.contains(&format!("item-{i:02}")),
                "item-{i:02} missing: {text:?}"
            );
        }
        Ok(())
    })
    .unwrap();
}

/// Python `_GappedScrollApp`: items with a one-row gap between them.
struct GappedScrollApp;

impl TextualApp for GappedScrollApp {
    fn compose(&mut self) -> AppRoot {
        let mut scroller = VerticalScroll::new().id("scroller");
        for i in 0..8 {
            scroller.push(SelText::new(&format!("item-{i:02}")).class("item"));
        }
        AppRoot::new()
            .with_child(SelText::new("BEFORE").id("before"))
            .with_child(scroller)
            .with_child(SelText::new("AFTER").id("after"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet(
            "Screen { layout: vertical; }
             #before, #after { height: 1; }
             .item { height: 1; margin-bottom: 1; }
             #scroller { height: 7; border: none; padding: 0; }",
        );
        Ok(())
    }
}

/// Python `test_select_into_scrollable_container_on_gap`: an end on a gap row
/// inside the container extends only to widgets at or above the pointer.
#[test]
fn select_into_scrollable_container_on_gap_stops_at_pointer_row() {
    crate::run_test_sized(GappedScrollApp, 20, 12, |pilot| {
        pilot.mouse_down(0, 0)?;
        pilot.mouse_up(0, 2)?;
        let text = selected(pilot.app());
        assert!(text.contains("BEFORE"), "{text:?}");
        assert!(text.contains("item-00"), "{text:?}");
        for i in 1..8 {
            assert!(
                !text.contains(&format!("item-{i:02}")),
                "item-{i:02} selected: {text:?}"
            );
        }
        Ok(())
    })
    .unwrap();
}

/// Python `test_select_out_of_scrollable_container_on_gap`: a start on a gap
/// row selects only widgets at or below the pointer row.
#[test]
fn select_out_of_scrollable_container_on_gap_starts_at_pointer_row() {
    crate::run_test_sized(GappedScrollApp, 20, 12, |pilot| {
        pilot.mouse_down(0, 2)?;
        pilot.mouse_up(5, 8)?;
        let text = selected(pilot.app());
        assert!(text.contains("AFTER"), "{text:?}");
        assert!(!text.contains("item-00"), "{text:?}");
        for i in 1..8 {
            assert!(
                text.contains(&format!("item-{i:02}")),
                "item-{i:02} missing: {text:?}"
            );
        }
        Ok(())
    })
    .unwrap();
}

/// Two text blocks inside a padded container, so the container has empty
/// space around them.
struct PaddedContainerApp;

impl TextualApp for PaddedContainerApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(
            crate::widgets::Vertical::new()
                .id("box")
                .with_child(SelText::new("Hello world").id("first"))
                .with_child(SelText::new("Second line\nThird").id("second")),
        )
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet(
            "Screen { layout: vertical; }
             #box { height: 8; padding: 1 2; }
             SelText { width: 1fr; height: auto; }
             #second { padding-bottom: 1; }",
        );
        Ok(())
    }
}

/// Python 8.2.0 "selecting over containers": a press in a container's empty
/// space (its padding) starts a selection that picks up the text it is
/// dragged over.
#[test]
fn selection_starting_in_container_space_selects_text() {
    crate::run_test_sized(PaddedContainerApp, 30, 10, |pilot| {
        let boxed = pilot.app().query_one("#box").unwrap();
        // Top padding row of the container: no text widget under (0, 0).
        assert_eq!(pilot.app().widget_and_offset_at(0, 0), (Some(boxed), None));
        pilot.mouse_down(0, 0)?;
        // End inside "Second line", after "Sec".
        pilot.mouse_up(5, 2)?;
        assert_eq!(selected(pilot.app()), "Hello world\nSec");
        Ok(())
    })
    .unwrap();
}

/// Python 8.2.6 "select outside of the text": past the end of a line picks
/// the end of that line, and below the text picks the end of the text.
#[test]
fn selection_past_end_of_line_and_below_text_picks_nearest_text() {
    crate::run_test_sized(PaddedContainerApp, 30, 10, |pilot| {
        let first = pilot.app().query_one("#first").unwrap();
        let second = pilot.app().query_one("#second").unwrap();
        // "Hello world" is 11 cells at x=2..13; column 20 is past its end.
        assert_eq!(
            pilot.app().widget_and_offset_at(20, 1),
            (Some(first), Some(crate::selection::anchor(11, 0)))
        );

        // Same widget: press inside the line, release far to its right.
        pilot.mouse_down(8, 1)?;
        pilot.mouse_up(25, 1)?;
        assert_eq!(selected(pilot.app()), "world");

        // Across widgets: start in the first line past its end, end on the
        // second widget's last row past its end.
        pilot.mouse_down(25, 1)?;
        pilot.mouse_up(25, 3)?;
        // The first widget contributes its (empty) tail and a newline, as in
        // Python's `get_selected_text`.
        assert_eq!(
            selected(pilot.app()),
            "\nSecond line\nThird",
            "a start past the end of a line selects from the end of that line"
        );
        assert_eq!(
            pilot.app().widget_and_offset_at(25, 3),
            (Some(second), Some(crate::selection::anchor(5, 1)))
        );

        // Below the text (the widget's bottom padding row) resolves to the
        // bottom-right of the content, i.e. the end of the last line.
        assert_eq!(
            pilot.app().widget_and_offset_at(10, 4),
            (Some(second), Some(crate::selection::anchor(5, 1)))
        );
        pilot.mouse_down(2, 2)?;
        pilot.mouse_up(10, 4)?;
        assert_eq!(selected(pilot.app()), "Second line\nThird");
        Ok(())
    })
    .unwrap();
}

/// A press and release on the same cell is a click: it clears the selection
/// (Python `Screen._forward_event` `MouseUp`).
#[test]
fn click_clears_selection() {
    crate::run_test_sized(PaddedContainerApp, 30, 10, |pilot| {
        pilot.mouse_down(2, 1)?;
        pilot.mouse_up(7, 1)?;
        assert_eq!(selected(pilot.app()), "Hello ");
        pilot.click_at(4, 2)?;
        assert_eq!(pilot.app().get_selected_text(), None);
        Ok(())
    })
    .unwrap();
}

/// A tall scrollable container for select auto-scroll (Python 8.2.0, PR
/// #6440): "BEFORE" on row 0, a 10-row `#scroller` of 30 items on rows 1-10,
/// "AFTER" on row 11. With the default 3-line bands, rows 1-3 scroll up and
/// rows 8-10 scroll down (row 8 at zero speed).
struct AutoScrollApp;

impl TextualApp for AutoScrollApp {
    fn compose(&mut self) -> AppRoot {
        let mut scroller = VerticalScroll::new().id("scroller");
        for i in 0..30 {
            scroller.push(SelText::new(&format!("item-{i:02}")).class("item"));
        }
        AppRoot::new()
            .with_child(SelText::new("BEFORE").id("before"))
            .with_child(scroller)
            .with_child(SelText::new("AFTER").id("after"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet(
            "Screen { layout: vertical; }
             #before, #after, .item { height: 1; }
             #scroller { height: 10; border: none; padding: 0; }",
        );
        Ok(())
    }
}

fn scroller_offset_y(pilot: &mut crate::Pilot<'_>) -> f32 {
    pilot
        .app_mut()
        .with_query_one_mut_as::<VerticalScroll, _>("#scroller", |scroller| {
            scroller.scroll_offset_f32().1
        })
        .expect("scroller")
}

fn frames(count: u32) -> std::time::Duration {
    std::time::Duration::from_secs_f64(f64::from(count) / 60.0)
}

#[test]
fn select_auto_scroll_settings_default_to_python_values() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        assert!(pilot.app().enable_select_auto_scroll());
        assert_eq!(pilot.app().select_auto_scroll_lines(), 3);
        assert_eq!(pilot.app().select_auto_scroll_speed(), 60.0);
        Ok(())
    })
    .unwrap();
}

/// Dragging into the bottom band keeps scrolling the container while the
/// pointer rests there, and the selection follows the rows scrolled under it.
#[test]
fn drag_into_bottom_band_auto_scrolls_and_extends_selection() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        // x = 7 is past the end of each item, so the row under the pointer
        // is selected in full.
        pilot.mouse_down(0, 2)?;
        pilot.move_to(7, 10)?;
        assert!(scroller_offset_y(pilot) > 0.0, "first step runs right away");
        pilot.advance_clock(frames(12))?;
        let scrolled = scroller_offset_y(pilot);
        assert!(scrolled >= 6.0, "kept scrolling: {scrolled}");
        // Each step extends the selection to the row that was under the
        // pointer in the last rendered frame.
        let text = selected(pilot.app());
        assert!(text.starts_with("item-01\nitem-02"), "{text:?}");
        assert!(text.contains("item-14"), "{text:?}");
        assert!(!text.contains("AFTER"), "{text:?}");

        // Release completes the selection at the row under the pointer and
        // stops the timer.
        pilot.mouse_up(7, 10)?;
        let released = scroller_offset_y(pilot);
        let last_row = 9 + released as usize;
        let text = selected(pilot.app());
        assert!(
            text.ends_with(&format!("item-{last_row:02}")),
            "selection ends at the row under the pointer ({last_row}): {text:?}"
        );
        pilot.advance_clock(frames(12))?;
        assert_eq!(scroller_offset_y(pilot), released);
        Ok(())
    })
    .unwrap();
}

/// Leaving the band stops auto-scroll; dragging into the top band scrolls
/// back up.
#[test]
fn leaving_band_stops_and_top_band_scrolls_up() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        pilot.mouse_down(0, 2)?;
        pilot.move_to(0, 10)?;
        pilot.advance_clock(frames(12))?;
        pilot.move_to(0, 5)?;
        let parked = scroller_offset_y(pilot);
        pilot.advance_clock(frames(12))?;
        assert_eq!(
            scroller_offset_y(pilot),
            parked,
            "middle rows do not scroll"
        );

        pilot.move_to(0, 1)?;
        pilot.advance_clock(frames(12))?;
        assert!(scroller_offset_y(pilot) < parked, "top band scrolls up");
        pilot.mouse_up(0, 1)?;
        Ok(())
    })
    .unwrap();
}

/// Python `_check_auto_scroll`: purely horizontal motion inside a band does
/// not start auto-scroll.
#[test]
fn horizontal_drag_in_band_does_not_auto_scroll() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        pilot.mouse_down(0, 10)?;
        pilot.move_to(5, 10)?;
        pilot.advance_clock(frames(12))?;
        assert_eq!(scroller_offset_y(pilot), 0.0);
        // Same-widget selection includes the cell under the pointer.
        assert_eq!(selected(pilot.app()), "item-0");
        pilot.mouse_up(5, 10)?;
        Ok(())
    })
    .unwrap();
}

/// `App::set_enable_select_auto_scroll(false)` (Python
/// `ENABLE_SELECT_AUTO_SCROLL = False`) turns auto-scroll off.
#[test]
fn disabling_select_auto_scroll_turns_it_off() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        pilot.app_mut().set_enable_select_auto_scroll(false);
        pilot.mouse_down(0, 2)?;
        pilot.move_to(7, 10)?;
        pilot.advance_clock(frames(12))?;
        assert_eq!(scroller_offset_y(pilot), 0.0);
        let text = selected(pilot.app());
        assert!(text.ends_with("item-09"), "{text:?}");
        pilot.mouse_up(7, 10)?;
        Ok(())
    })
    .unwrap();
}

/// No auto-scroll once the container cannot scroll further that way.
#[test]
fn top_band_without_room_does_not_auto_scroll() {
    crate::run_test_sized(AutoScrollApp, 20, 14, |pilot| {
        pilot.mouse_down(0, 6)?;
        pilot.move_to(0, 1)?;
        pilot.advance_clock(frames(12))?;
        assert_eq!(scroller_offset_y(pilot), 0.0);
        pilot.mouse_up(0, 1)?;
        Ok(())
    })
    .unwrap();
}

/// Counts `TextSelected` deliveries through the typed hook and the generic
/// message hook, and records the selection seen when it arrives.
struct TextSelectedApp {
    hook_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    message_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl TextualApp for TextSelectedApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(SelText::new("Hello world").id("first"))
            .with_child(SelText::new("Second line").id("second"))
    }

    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.load_stylesheet("Screen { layout: vertical; } SelText { height: auto; }");
        Ok(())
    }

    fn on_text_selected(&mut self, _ctx: &mut crate::event::WidgetCtx) {
        self.hook_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn on_message_with_app(
        &mut self,
        app: &mut App,
        message: &crate::message::MessageEvent,
        _ctx: &mut crate::event::WidgetCtx,
    ) {
        if message.is::<crate::message::TextSelected>() {
            self.message_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.seen
                .lock()
                .unwrap()
                .push(app.get_selected_text().unwrap_or_default());
        }
    }
}

/// Python `events.TextSelected` (6.11.0): posted by the screen once per
/// release, after the selection is final, and delivered to the app.
#[test]
fn text_selected_fires_once_per_completed_selection() {
    use std::sync::atomic::Ordering;
    let hook_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let message_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = TextSelectedApp {
        hook_count: hook_count.clone(),
        message_count: message_count.clone(),
        seen: seen.clone(),
    };
    crate::run_test_sized(app, 20, 6, |pilot| {
        pilot.mouse_down(0, 0)?;
        pilot.move_to(3, 1)?;
        pilot.move_to(6, 1)?;
        assert_eq!(
            message_count.load(Ordering::SeqCst),
            0,
            "not while dragging"
        );
        pilot.mouse_up(6, 1)?;
        assert_eq!(hook_count.load(Ordering::SeqCst), 1);
        assert_eq!(message_count.load(Ordering::SeqCst), 1);

        // Python posts it on every release, so a click (which clears the
        // selection) posts it again with an empty selection.
        pilot.click_at(2, 0)?;
        assert_eq!(hook_count.load(Ordering::SeqCst), 2);
        assert_eq!(message_count.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Hello world\nSecond".to_string(), String::new()]
    );
}
