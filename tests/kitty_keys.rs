//! Kitty keyboard protocol "report all keys as escape codes" input, end to end.
//!
//! With `TEXTUAL_KEYBOARD_PROTOCOL=all` the terminal reports every key as a
//! CSI-u sequence, including modifier-only presses, and plain text keys as
//! unshifted codepoints with SHIFT / caps-lock bits. These tests feed the
//! KeyEvents crossterm 0.28 produces for those sequences through the real
//! dispatch path and check that a focused Input receives exactly the typed text.

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, ModifierKeyCode,
};
use rich_rs::{Console, ConsoleOptions, Segments};
use textual::prelude::*;

struct Root;

impl Widget for Root {
    fn style_type(&self) -> &'static str {
        "Root"
    }

    fn compose(&mut self) -> ComposeResult {
        vec![ChildDecl::from(Input::new().id("in"))]
    }

    fn render(&self, _c: &Console, _o: &ConsoleOptions) -> Segments {
        Segments::new()
    }
}

struct KittyApp;

impl TextualApp for KittyApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(Root)
    }
}

fn ev(
    code: KeyCode,
    modifiers: KeyModifiers,
    kind: KeyEventKind,
    state: KeyEventState,
) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind,
        state,
    }
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    ev(code, modifiers, KeyEventKind::Press, KeyEventState::NONE)
}

fn input_value(pilot: &mut Pilot) -> String {
    pilot
        .app_mut()
        .with_query_one_mut_as::<Input, _>("#in", |i| i.value().to_string())
        .expect("input")
}

#[test]
fn report_all_keys_events_type_the_expected_text() {
    run_test(KittyApp, |pilot| {
        pilot.click("#in")?;
        let shift = KeyCode::Modifier(ModifierKeyCode::LeftShift);
        let events = [
            // Shift down (`CSI 57441;2u`), then `a` with shift, no alternate key.
            press(shift, KeyModifiers::SHIFT),
            press(KeyCode::Char('a'), KeyModifiers::SHIFT),
            // Shift+1 with the alternate-keys field (`CSI 49:33;2u`).
            press(shift, KeyModifiers::SHIFT),
            press(KeyCode::Char('!'), KeyModifiers::NONE),
            // Release events (terminals that report event types) are ignored.
            ev(
                KeyCode::Char('z'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
                KeyEventState::NONE,
            ),
            ev(
                shift,
                KeyModifiers::SHIFT,
                KeyEventKind::Release,
                KeyEventState::NONE,
            ),
            // Caps lock on, `b` (`CSI 98;65u`).
            ev(
                KeyCode::Char('b'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
                KeyEventState::CAPS_LOCK,
            ),
            // Right alt and ctrl alone (`CSI 57449;3u`, `CSI 57442;5u`).
            press(
                KeyCode::Modifier(ModifierKeyCode::RightAlt),
                KeyModifiers::ALT,
            ),
            press(
                KeyCode::Modifier(ModifierKeyCode::LeftControl),
                KeyModifiers::CONTROL,
            ),
            // Plain `c` (`CSI 99u`) and shift+space (`CSI 32;2u`).
            press(KeyCode::Char('c'), KeyModifiers::NONE),
            press(KeyCode::Char(' '), KeyModifiers::SHIFT),
            press(KeyCode::Char('d'), KeyModifiers::NONE),
        ];
        for event in events {
            pilot.press_event(event)?;
        }
        assert_eq!(input_value(pilot), "A!Bc d");
        Ok(())
    })
    .unwrap();
}

#[test]
fn report_all_keys_alt_backspace_deletes_word() {
    run_test(KittyApp, |pilot| {
        pilot.click("#in")?;
        pilot.press(&["h", "i", "space", "y", "o"])?;
        assert_eq!(input_value(pilot), "hi yo");
        // `CSI 127;3u`: alt+backspace (the Warp case from Python 8.2.7), with
        // the alt key itself reported first.
        pilot.press_event(press(
            KeyCode::Modifier(ModifierKeyCode::LeftAlt),
            KeyModifiers::ALT,
        ))?;
        pilot.press_event(press(KeyCode::Backspace, KeyModifiers::ALT))?;
        assert_eq!(input_value(pilot), "hi ");
        Ok(())
    })
    .unwrap();
}
