//! CSS/theme `ansi_*` colors under native-ANSI mode (Python `Color.ansi`).
//!
//! Python keeps `ansi_blue` / `ansi_default` as ANSI colors: with
//! `App.ansi_color` (or an ANSI theme) they reach the terminal as SGR
//! 30-37/90-97 (fg), 40-47/100-107 (bg) and 39/49 (default). In truecolor mode
//! Rust keeps emitting the exact RGB values it always did, which the pty and
//! visual parity suites pin byte for byte.
//!
//! The named-theme catalog is process-global, so every test holds
//! `THEME_LOCK` and restores `textual-dark` on exit.

use std::sync::Mutex;

use rich_rs::{ColorSystem, SimpleColor};
use textual::prelude::*;

static THEME_LOCK: Mutex<()> = Mutex::new(());

struct RestoreDefaultTheme;

impl Drop for RestoreDefaultTheme {
    fn drop(&mut self) {
        textual::theme::set_active_theme("textual-dark");
    }
}

const CSS: &str = "
Label { height: 1; }
#blue { background: ansi_blue; color: ansi_bright_red; }
#default { background: ansi_default; color: ansi_default; }
#primary { background: $primary; color: $foreground; }
#half { background: ansi_blue 50%; }
";

const BLUE: usize = 0;
const DEFAULT: usize = 1;
const PRIMARY: usize = 2;
const HALF: usize = 3;

struct ProbeApp {
    theme: &'static str,
    ansi_color: Option<bool>,
}

impl TextualApp for ProbeApp {
    fn configure(&mut self, app: &mut App) -> Result<()> {
        assert!(app.set_theme_by_name(self.theme));
        app.set_ansi_color(self.ansi_color);
        app.load_stylesheet(CSS);
        Ok(())
    }

    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(Label::new("blue").with_id("blue"))
            .with_child(Label::new("default").with_id("default"))
            .with_child(Label::new("primary").with_id("primary"))
            .with_child(Label::new("half").with_id("half"))
    }
}

/// `(fg, bg)` of the first glyph cell on `row`.
fn colors(app: &App, row: usize) -> (Option<SimpleColor>, Option<SimpleColor>) {
    let style = app
        .frame_cell_style(0, row)
        .unwrap_or_else(|| panic!("row {row} has a styled first cell"));
    (style.color, style.bgcolor)
}

/// The SGR sequence the cell's colors encode to.
fn sgr(app: &App, row: usize) -> String {
    let (color, bgcolor) = colors(app, row);
    let mut style = rich_rs::Style::new();
    style.color = color;
    style.bgcolor = bgcolor;
    style.render("x", ColorSystem::TrueColor)
}

const fn rgb(r: u8, g: u8, b: u8) -> Option<SimpleColor> {
    Some(SimpleColor::Rgb { r, g, b })
}

/// The truecolor output these rows had before ANSI tags existed.
fn assert_truecolor_textual_dark(app: &App) {
    assert!(!app.native_ansi_color());
    // Python `ANSIToTruecolor` maps ANSI colors through the dark terminal
    // theme (MONOKAI): bright red #f4005f, blue #9d65ff.
    assert_eq!(colors(app, BLUE), (rgb(244, 0, 95), rgb(157, 101, 255)));
    // `ansi_default` maps to the MONOKAI foreground / background.
    assert_eq!(colors(app, DEFAULT), (rgb(217, 217, 217), rgb(12, 12, 12)));
    assert_eq!(colors(app, PRIMARY), (rgb(224, 224, 224), rgb(1, 120, 212)));
    // Python `multiply_alpha` leaves ANSI blue untouched, so `ansi_blue 50%`
    // is plain MONOKAI blue.
    assert_eq!(colors(app, HALF).1, rgb(157, 101, 255));
}

#[test]
fn native_mode_emits_sgr_for_css_ansi_colors() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp {
        theme: "textual-dark",
        ansi_color: Some(true),
    }
    .run_test(|pilot| {
        let app = pilot.app();
        assert!(app.native_ansi_color());
        assert_eq!(
            colors(app, BLUE),
            (
                Some(SimpleColor::Standard(9)),
                Some(SimpleColor::Standard(4))
            )
        );
        assert_eq!(sgr(app, BLUE), "\x1b[91;44mx\x1b[0m");
        assert_eq!(
            colors(app, DEFAULT),
            (Some(SimpleColor::Default), Some(SimpleColor::Default))
        );
        assert_eq!(sgr(app, DEFAULT), "\x1b[39;49mx\x1b[0m");
        // Python `multiply_alpha` leaves an ANSI color untouched, so the
        // translucent form is still plain ANSI blue natively.
        assert_eq!(colors(app, HALF).1, Some(SimpleColor::Standard(4)));
        Ok(())
    })
    .unwrap();
}

#[test]
fn truecolor_mode_maps_css_ansi_colors_through_terminal_theme() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp {
        theme: "textual-dark",
        ansi_color: None,
    }
    .run_test(|pilot| {
        assert_truecolor_textual_dark(pilot.app());
        Ok(())
    })
    .unwrap();
}

#[test]
fn ansi_theme_tokens_are_native_and_theme_switch_round_trips() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp {
        theme: "textual-dark",
        ansi_color: None,
    }
    .run_test(|pilot| {
        assert_truecolor_textual_dark(pilot.app());

        assert!(pilot.app_mut().set_theme_by_name("ansi-dark"));
        pilot.pause()?;
        let app = pilot.app();
        assert!(app.native_ansi_color());
        // Python `_generate_ansi`: `$primary` is ansi_blue, `$foreground`
        // ansi_default.
        assert_eq!(
            colors(app, PRIMARY),
            (Some(SimpleColor::Default), Some(SimpleColor::Standard(4)))
        );
        assert_eq!(
            colors(app, BLUE),
            (
                Some(SimpleColor::Standard(9)),
                Some(SimpleColor::Standard(4))
            )
        );
        // Unstyled cells sit on the terminal default background.
        assert_eq!(colors(app, 5).1, Some(SimpleColor::Default));

        assert!(pilot.app_mut().set_theme_by_name("textual-dark"));
        pilot.pause()?;
        assert_truecolor_textual_dark(pilot.app());
        Ok(())
    })
    .unwrap();
}

#[test]
fn no_color_is_monochrome_in_truecolor_and_default_in_native_mode() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp {
        theme: "textual-dark",
        ansi_color: None,
    }
    .run_test(|pilot| {
        // Python `Monochrome`: gray = round(0.2126 r + 0.7152 g + 0.0722 b).
        pilot.app_mut().set_css_runtime_pseudos(false, false, true);
        pilot.pause()?;
        let app = pilot.app();
        // Monochrome runs after `ANSIToTruecolor`: gray of #f4005f / #9d65ff.
        assert_eq!(colors(app, BLUE), (rgb(59, 59, 59), rgb(124, 124, 124)));
        assert_eq!(
            colors(app, PRIMARY),
            (rgb(224, 224, 224), rgb(101, 101, 101))
        );

        // Python `NoColor` (native mode): terminal default fg and bg.
        pilot.app_mut().set_css_runtime_pseudos(false, true, true);
        pilot.pause()?;
        let app = pilot.app();
        for row in [BLUE, DEFAULT, PRIMARY, HALF] {
            assert_eq!(
                colors(app, row),
                (Some(SimpleColor::Default), Some(SimpleColor::Default)),
                "row {row}"
            );
        }

        // Clearing the flag restores the colors.
        pilot.app_mut().set_css_runtime_pseudos(false, false, false);
        pilot.pause()?;
        assert_truecolor_textual_dark(pilot.app());
        Ok(())
    })
    .unwrap();
}
