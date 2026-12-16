//! Native-ANSI theme mode (Python Textual 8.2.5, PR #6513).
//!
//! Python resolves `App.native_ansi_color` as `ansi_color` when set, else the
//! active theme's `ansi` flag. That single value drives the `:ansi`
//! pseudo-class and disables the `ANSIToTruecolor` line filter. These tests
//! pin the Rust equivalent: switching to/from `ansi-dark` at runtime toggles
//! both, and an explicit `ansi_color` override wins over the theme.
//!
//! The named-theme catalog is process-global, so every test that activates a
//! non-default theme holds `THEME_LOCK` and restores `textual-dark` on exit.

use std::sync::Mutex;

use rich_rs::{Console, ConsoleOptions, Segment, Segments, SimpleColor};
use textual::prelude::*;

static THEME_LOCK: Mutex<()> = Mutex::new(());

/// Restores the default theme even if an assertion panics mid-test.
struct RestoreDefaultTheme;

impl Drop for RestoreDefaultTheme {
    fn drop(&mut self) {
        textual::theme::set_active_theme("textual-dark");
    }
}

/// Renders one glyph carrying a native ANSI (indexed) foreground, the way a
/// rich renderable would, so the truecolor filter has something to convert.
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

const PROBE_CSS: &str = "
AnsiSwatch { height: 1; }
Label#probe { background: #00ff00; }
Label#probe:ansi { background: #ff0000; }
";

struct ProbeApp {
    ansi_color: Option<bool>,
}

impl TextualApp for ProbeApp {
    fn configure(&mut self, app: &mut App) -> Result<()> {
        app.set_ansi_color(self.ansi_color);
        app.load_stylesheet(PROBE_CSS);
        Ok(())
    }

    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(AnsiSwatch)
            .with_child(Label::new("probe").with_id("probe"))
    }
}

const GREEN: (u8, u8, u8) = (0, 255, 0);
const RED: (u8, u8, u8) = (255, 0, 0);

fn probe_bg(app: &App) -> (u8, u8, u8) {
    let c = app
        .frame_cell_bg(0, 1)
        .expect("probe cell has a background");
    (c.r, c.g, c.b)
}

fn swatch_fg(app: &App) -> Option<SimpleColor> {
    app.frame_cell_style(0, 0).and_then(|s| s.color)
}

fn assert_native(app: &App, native: bool) {
    assert_eq!(app.native_ansi_color(), native, "native_ansi_color");
    assert_eq!(app.css_runtime_pseudos().1, native, ":ansi runtime pseudo");
    if native {
        assert_eq!(probe_bg(app), RED, ":ansi rule must match in native mode");
        assert_eq!(
            swatch_fg(app),
            Some(SimpleColor::Standard(1)),
            "native mode must keep ANSI colors native (truecolor filter off)"
        );
    } else {
        assert_eq!(probe_bg(app), GREEN, ":ansi rule must not match");
        assert!(
            matches!(swatch_fg(app), Some(SimpleColor::Rgb { .. })),
            "truecolor mode must convert ANSI colors to RGB, got {:?}",
            swatch_fg(app)
        );
    }
}

#[test]
fn default_theme_is_not_native_ansi() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ProbeApp { ansi_color: None }
        .run_test(|pilot| {
            assert_eq!(pilot.app().ansi_color(), None);
            assert_native(pilot.app(), false);
            // Truecolor filter maps ANSI red through the dark (MONOKAI) theme.
            assert_eq!(
                swatch_fg(pilot.app()),
                Some(SimpleColor::Rgb {
                    r: 244,
                    g: 0,
                    b: 95
                })
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn theme_switch_to_ansi_dark_toggles_native_mode_and_back() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp { ansi_color: None }
        .run_test(|pilot| {
            assert_native(pilot.app(), false);

            assert!(pilot.app_mut().set_theme_by_name("ansi-dark"));
            pilot.pause()?;
            assert_native(pilot.app(), true);

            assert!(pilot.app_mut().set_theme_by_name("ansi-light"));
            pilot.pause()?;
            assert_native(pilot.app(), true);

            assert!(pilot.app_mut().set_theme_by_name("textual-dark"));
            pilot.pause()?;
            assert_native(pilot.app(), false);
            Ok(())
        })
        .unwrap();
}

#[test]
fn explicit_ansi_color_false_overrides_ansi_theme() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp {
        ansi_color: Some(false),
    }
    .run_test(|pilot| {
        assert!(pilot.app_mut().set_theme_by_name("ansi-dark"));
        pilot.pause()?;
        assert_eq!(pilot.app().ansi_color(), Some(false));
        assert_native(pilot.app(), false);

        // Clearing the override follows the (ANSI) theme again.
        pilot.app_mut().set_ansi_color(None);
        pilot.pause()?;
        assert_native(pilot.app(), true);
        Ok(())
    })
    .unwrap();
}

#[test]
fn explicit_ansi_color_true_on_truecolor_theme() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ProbeApp {
        ansi_color: Some(true),
    }
    .run_test(|pilot| {
        assert_native(pilot.app(), true);

        // Runtime toggle restyles and repaints without a theme switch.
        pilot.app_mut().set_ansi_color(Some(false));
        pilot.pause()?;
        assert_native(pilot.app(), false);

        pilot.app_mut().set_ansi_color(Some(true));
        pilot.pause()?;
        assert_native(pilot.app(), true);
        Ok(())
    })
    .unwrap();
}

#[test]
fn css_runtime_pseudos_ansi_acts_as_explicit_override() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    ProbeApp { ansi_color: None }
        .run_test(|pilot| {
            assert!(pilot.app_mut().set_theme_by_name("ansi-dark"));
            pilot.pause()?;
            assert_native(pilot.app(), true);

            pilot.app_mut().set_css_runtime_pseudos(false, false, false);
            pilot.pause()?;
            assert_eq!(pilot.app().ansi_color(), Some(false));
            assert_native(pilot.app(), false);
            Ok(())
        })
        .unwrap();
}
