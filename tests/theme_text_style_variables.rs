//! Theme text-style variables (`$button-focus-text-style`,
//! `$input-cursor-text-style`, `$link-style-hover`, ...).
//!
//! Python's `ColorSystem.generate` produces them next to the color tokens:
//! `_generate_ansi` supplies the ANSI theme values, `_generate` the truecolor
//! ones, and each theme's `variables` override both. CSS substitutes the
//! active theme's value, so a theme switch (which re-parses the stylesheets)
//! changes the resolved flags.
//!
//! The named-theme catalog is process-global, so every test holds
//! `THEME_LOCK` and restores `textual-dark` on exit.

use std::sync::Mutex;

use textual::prelude::*;

static THEME_LOCK: Mutex<()> = Mutex::new(());

struct RestoreDefaultTheme;

impl Drop for RestoreDefaultTheme {
    fn drop(&mut self) {
        textual::theme::set_active_theme("textual-dark");
    }
}

/// `(bold, reverse, underline)` of a parsed rule.
type Flags = (Option<bool>, Option<bool>, Option<bool>);

const DECLS: [&str; 5] = [
    "text-style: $button-focus-text-style;",
    "text-style: $input-cursor-text-style;",
    "text-style: $block-cursor-text-style;",
    "text-style: $markdown-h3-text-style;",
    "text-style: $markdown-h6-text-style;",
];

/// `(bold, reverse, underline)` of each `DECLS` entry parsed under `theme`
/// (a declaration that sets nothing yields no rule, hence all `None`), plus
/// the debug form of the parsed `link-style-hover: $link-style-hover`.
fn parse_with_theme(theme: &str) -> (Vec<Flags>, String) {
    assert!(textual::theme::set_active_theme(theme));
    let flags = DECLS
        .iter()
        .map(|decl| {
            let sheet = StyleSheet::parse(&format!("Label {{ {decl} }}"));
            sheet.rules().first().map_or((None, None, None), |rule| {
                let style = rule.style();
                (style.bold, style.reverse, style.underline)
            })
        })
        .collect();
    let sheet = StyleSheet::parse("Label { link-style-hover: $link-style-hover; }");
    let link = sheet.rules().first().and_then(|rule| rule.style().link_style_hover);
    (flags, format!("{link:?}"))
}

#[test]
fn ansi_dark_applies_generate_ansi_text_styles() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    let (flags, link) = parse_with_theme("ansi-dark");
    // `button-focus-text-style: b reverse`.
    assert_eq!(flags[0], (Some(true), Some(true), None));
    // `ansi-dark` variables: `input-cursor-text-style: none`.
    assert_eq!(flags[1], (None, None, None));
    // `block-cursor-text-style: bold`.
    assert_eq!(flags[2], (Some(true), None, None));
    // `markdown-h3-text-style: none` (truecolor: bold).
    assert_eq!(flags[3], (None, None, None));
    // `markdown-h6-text-style: underline`.
    assert_eq!(flags[4], (None, None, Some(true)));
    // `link-style-hover: not underline`: underline explicitly off.
    assert!(link.contains("underline: false"), "{link}");
}

#[test]
fn ansi_light_input_cursor_is_reverse() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    let (flags, _) = parse_with_theme("ansi-light");
    assert_eq!(flags[1], (None, Some(true), None));
}

#[test]
fn truecolor_theme_variables_override_defaults() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;
    // nord: `block-cursor-text-style: none`, `button-focus-text-style: reverse`.
    let (flags, _) = parse_with_theme("nord");
    assert_eq!(flags[0], (None, Some(true), None));
    assert_eq!(flags[2], (None, None, None));

    // Back on the default theme the truecolor defaults apply again.
    let (flags, _) = parse_with_theme("textual-dark");
    assert_eq!(flags[0], (Some(true), Some(true), None));
    assert_eq!(flags[2], (Some(true), None, None));
    assert_eq!(flags[3], (Some(true), None, None));
}

#[test]
fn theme_switch_reparses_text_style_variables() {
    let _lock = THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = RestoreDefaultTheme;

    struct CursorApp;
    impl TextualApp for CursorApp {
        fn configure(&mut self, app: &mut App) -> Result<()> {
            app.load_stylesheet("Label#cursor { text-style: $block-cursor-text-style; }");
            Ok(())
        }
        fn compose(&mut self) -> AppRoot {
            AppRoot::new().with_child(Label::new("x").with_id("cursor"))
        }
    }

    CursorApp
        .run_test(|pilot| {
            let bold = |app: &App| app.frame_cell_style(0, 0).and_then(|s| s.bold);
            assert_eq!(bold(pilot.app()), Some(true));
            // nord sets `block-cursor-text-style: none`.
            assert!(pilot.app_mut().set_theme_by_name("nord"));
            pilot.pause()?;
            assert_ne!(bold(pilot.app()), Some(true));
            Ok(())
        })
        .unwrap();
}
