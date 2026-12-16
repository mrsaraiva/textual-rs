//! Text opacity under native ANSI (Python Textual 8.2.7, PR #6546).
//!
//! Port of Python's `test_text_opacity_native_ansi` snapshot: eleven labels
//! with `text-opacity` 0%..100% under the `ansi-dark` theme. Without RGB the
//! blend is unknowable, so opacity of 50% or less sets `dim` and higher
//! opacity leaves the text alone; neither may blend the foreground into a new
//! RGB color. Truecolor themes keep the RGB blend.
//!
//! The named-theme catalog is process-global, so tests that activate a
//! non-default theme hold `THEME_LOCK` and restore `textual-dark` on exit.

use std::sync::Mutex;

use rich_rs::{Console, ConsoleOptions, Segment, Segments, SimpleColor};
use textual::prelude::*;

static THEME_LOCK: Mutex<()> = Mutex::new(());

struct RestoreDefaultTheme;

impl Drop for RestoreDefaultTheme {
    fn drop(&mut self) {
        textual::theme::set_active_theme("textual-dark");
    }
}

/// One glyph with a native ANSI (indexed) foreground, as a rich renderable
/// would emit it.
struct AnsiSwatch;

impl Widget for AnsiSwatch {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        let style = rich_rs::Style::new().with_color(SimpleColor::Standard(1));
        vec![Segment::styled("X", style)].into()
    }

    fn style_type(&self) -> &'static str {
        "AnsiSwatch"
    }
}

/// Labels `#o0`..`#o10` at `text-opacity: n*10%` (rows 0..=10), then an
/// `AnsiSwatch` at 30% (row 11).
struct OpacityApp {
    theme: &'static str,
}

const LABEL_FG: SimpleColor = SimpleColor::Rgb {
    r: 0xc0,
    g: 0xc0,
    b: 0xc0,
};
const SWATCH_ROW: usize = 11;

impl TextualApp for OpacityApp {
    fn configure(&mut self, app: &mut App) -> Result<()> {
        assert!(app.set_theme_by_name(self.theme));
        // An explicit foreground makes any RGB blend observable (the ANSI
        // themes' `ansi_default` foreground has no RGB value to blend).
        let mut css = String::from(
            "Label { color: #c0c0c0; }\nAnsiSwatch { height: 1; text-opacity: 30%; }\n",
        );
        for n in 0..=10 {
            css.push_str(&format!("#o{n} {{ text-opacity: {}%; }}\n", n * 10));
        }
        app.load_stylesheet(&css);
        Ok(())
    }

    fn compose(&mut self) -> AppRoot {
        let mut root = AppRoot::new();
        for n in 0..=10 {
            root = root.with_child(
                Label::new(format!("Text Opacity {}%", n * 10)).with_id(format!("o{n}")),
            );
        }
        root.with_child(AnsiSwatch)
    }
}

fn glyph_style(app: &App, row: usize) -> rich_rs::Style {
    app.frame_cell_style(0, row)
        .unwrap_or_else(|| panic!("row {row} has a styled first cell"))
}

#[test]
fn native_ansi_text_opacity_dims_at_or_below_half_and_never_blends() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    OpacityApp { theme: "ansi-dark" }
        .run_test(|pilot| {
            let app = pilot.app();
            assert!(app.native_ansi_color());

            // 0% keeps Python's blank-out branch: no glyph, no foreground.
            let zero = glyph_style(app, 0);
            assert_eq!(zero.color, None, "0% drops the foreground");

            for n in 1..=10 {
                let style = glyph_style(app, n);
                assert_eq!(
                    style.color,
                    Some(LABEL_FG),
                    "{}%: foreground must not be blended into a new RGB color",
                    n * 10
                );
                assert_eq!(
                    style.dim == Some(true),
                    n <= 5,
                    "{}%: dim iff opacity <= 50% (got {:?})",
                    n * 10,
                    style.dim
                );
            }

            // An indexed ANSI foreground stays native: no RGB at all.
            let swatch = glyph_style(app, SWATCH_ROW);
            assert_eq!(swatch.color, Some(SimpleColor::Standard(1)));
            assert_eq!(swatch.dim, Some(true));
            Ok(())
        })
        .unwrap();
}

#[test]
fn truecolor_text_opacity_still_blends_rgb() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    OpacityApp {
        theme: "textual-dark",
    }
    .run_test(|pilot| {
        let app = pilot.app();
        assert!(!app.native_ansi_color());

        assert_eq!(
            glyph_style(app, 10).color,
            Some(LABEL_FG),
            "100% is untouched"
        );
        for n in 1..=9 {
            let style = glyph_style(app, n);
            assert_eq!(style.dim, None, "{}%: truecolor mode never dims", n * 10);
            assert!(
                matches!(style.color, Some(SimpleColor::Rgb { .. })),
                "{}%: blended RGB expected",
                n * 10
            );
            assert_ne!(style.color, Some(LABEL_FG), "{}%: must blend", n * 10);
        }

        // The indexed swatch is converted to truecolor, then blended.
        let swatch = glyph_style(app, SWATCH_ROW);
        assert!(matches!(swatch.color, Some(SimpleColor::Rgb { .. })));
        assert_eq!(swatch.dim, None);
        Ok(())
    })
    .unwrap();
}

#[test]
fn explicit_ansi_color_false_on_ansi_theme_blends_like_truecolor() {
    // `ansi_color = Some(false)` disables native mode even on an ANSI theme,
    // so text opacity takes the RGB-blend path again.
    struct ForcedTruecolor;
    impl TextualApp for ForcedTruecolor {
        fn configure(&mut self, app: &mut App) -> Result<()> {
            OpacityApp { theme: "ansi-dark" }.configure(app)?;
            app.set_ansi_color(Some(false));
            Ok(())
        }
        fn compose(&mut self) -> AppRoot {
            OpacityApp { theme: "ansi-dark" }.compose()
        }
    }

    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ForcedTruecolor
        .run_test(|pilot| {
            let app = pilot.app();
            assert!(!app.native_ansi_color());
            let style = glyph_style(app, 3);
            assert_eq!(style.dim, None);
            assert_ne!(
                style.color,
                Some(LABEL_FG),
                "30% must blend in truecolor mode"
            );
            Ok(())
        })
        .unwrap();
}
