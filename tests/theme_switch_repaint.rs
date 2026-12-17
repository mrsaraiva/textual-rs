//! `App::set_theme_by_name` repaints on its own (Python `App.theme = name` ->
//! `_watch_theme` -> `refresh_css`), even when called outside an event
//! handler, so nothing else requests a repaint.
//!
//! The named-theme catalog is process-global, so the test holds `THEME_LOCK`
//! and restores `textual-dark` on exit.

use std::sync::Mutex;

use rich_rs::SimpleColor;
use textual::prelude::*;

static THEME_LOCK: Mutex<()> = Mutex::new(());

struct RestoreDefaultTheme;

impl Drop for RestoreDefaultTheme {
    fn drop(&mut self) {
        textual::theme::set_active_theme("textual-dark");
    }
}

struct SwatchApp;

impl TextualApp for SwatchApp {
    fn configure(&mut self, app: &mut App) -> Result<()> {
        app.load_stylesheet("Label#swatch { background: $primary; }");
        Ok(())
    }

    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(Label::new("x").with_id("swatch"))
    }
}

#[test]
fn truecolor_theme_switch_repaints_without_a_handler() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    SwatchApp
        .run_test(|pilot| {
            let bg = |app: &App| app.frame_cell_style(0, 0).and_then(|s| s.bgcolor);
            // textual-dark `$primary`.
            assert_eq!(
                bg(pilot.app()),
                Some(SimpleColor::Rgb { r: 1, g: 120, b: 212 })
            );
            assert!(pilot.app_mut().set_theme_by_name("nord"));
            pilot.pause()?;
            // nord `$primary` (#88C0D0).
            assert_eq!(
                bg(pilot.app()),
                Some(SimpleColor::Rgb { r: 136, g: 192, b: 208 })
            );
            Ok(())
        })
        .unwrap();
}
