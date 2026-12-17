//! Regression tests for per-mode screen stacks (Python 8.0.0, PR #6362):
//! `push_screen(mode=...)`, dismissing a non-active screen,
//! `get_screen_stack`, and the `mode_change_signal` / `screen_change_signal`
//! publish points.

use std::sync::{Arc, Mutex};

use rich_rs::{Console, ConsoleOptions, Segments};

use crate::event::WidgetCtx;
use crate::runtime::{App, DEFAULT_MODE, ScreenRef};
use crate::screen::{Screen, ScreenResult};
use crate::widgets::{AppRoot, Static, Widget};

type Log = Arc<Mutex<Vec<String>>>;

/// A screen that shows its name.
struct NamedScreen(&'static str);

impl Screen for NamedScreen {
    fn name(&self) -> &str {
        self.0
    }

    fn compose(&self) -> Box<dyn Widget> {
        Box::new(Static::new(format!("content of {}", self.0)))
    }
}

/// Records `mode_change_signal` / `screen_change_signal` deliveries.
struct SignalProbe {
    log: Log,
}

impl Widget for SignalProbe {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn style_type(&self) -> &'static str {
        "SignalProbe"
    }

    fn on_mount(&mut self, ctx: &mut WidgetCtx) {
        ctx.subscribe_app_signal(App::mode_change_signal, |me: &mut Self, _ctx, mode| {
            me.log.lock().unwrap().push(format!("mode:{mode}"));
        });
        ctx.subscribe_app_signal(App::screen_change_signal, |me: &mut Self, _ctx, info| {
            let name = info.name.as_deref().unwrap_or("<app>");
            me.log
                .lock()
                .unwrap()
                .push(format!("screen:{name}@{}", info.mode));
        });
    }
}

struct ModesApp {
    log: Log,
}

impl crate::TextualApp for ModesApp {
    fn configure(&mut self, app: &mut App) -> crate::Result<()> {
        app.add_mode("alpha", || Box::new(NamedScreen("Alpha")));
        app.add_mode("beta", || Box::new(NamedScreen("Beta")));
        Ok(())
    }

    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(Static::new("base app content"))
            .with_child(SignalProbe {
                log: Arc::clone(&self.log),
            })
    }
}

fn take(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn frame_shows(app: &App, needle: &str) -> bool {
    app.frame
        .as_plain_lines()
        .iter()
        .any(|line| line.contains(needle))
}

fn stack_names(app: &App, mode: Option<&str>) -> Option<Vec<String>> {
    app.get_screen_stack(mode).map(|screens| {
        screens
            .into_iter()
            .map(|s| s.name.unwrap_or_else(|| "<app>".to_string()))
            .collect()
    })
}

fn modes_app(log: &Log) -> ModesApp {
    ModesApp {
        log: Arc::clone(log),
    }
}

#[test]
fn switch_mode_publishes_mode_then_screen_change_and_keeps_mode_stacks() {
    let log: Log = Arc::default();
    crate::run_test(modes_app(&log), |pilot| {
        pilot.pause()?;
        assert!(take(&log).is_empty(), "nothing published at startup");
        assert_eq!(stack_names(pilot.app(), None), Some(vec!["<app>".into()]));

        assert!(pilot.app_mut().switch_mode("alpha"));
        pilot.pause()?;
        assert_eq!(take(&log), vec!["mode:alpha", "screen:Alpha@alpha"]);
        let alpha_tree = pilot.app().active_screen_info().tree_id;

        // A screen pushed on alpha stays with alpha across mode switches.
        pilot.app_mut().push_screen(Box::new(NamedScreen("Overlay")));
        pilot.pause()?;
        assert_eq!(take(&log), vec!["screen:Overlay@alpha"]);

        assert!(pilot.app_mut().switch_mode("beta"));
        pilot.pause()?;
        assert_eq!(take(&log), vec!["mode:beta", "screen:Beta@beta"]);
        assert!(frame_shows(pilot.app(), "content of Beta"));
        assert_eq!(
            stack_names(pilot.app(), Some("alpha")),
            Some(vec!["Alpha".into(), "Overlay".into()])
        );
        assert_eq!(
            stack_names(pilot.app(), Some(DEFAULT_MODE)),
            Some(vec!["<app>".into()])
        );

        // Back to alpha: the same screens (same trees), Overlay on top.
        assert!(pilot.app_mut().switch_mode("alpha"));
        pilot.pause()?;
        assert_eq!(take(&log), vec!["mode:alpha", "screen:Overlay@alpha"]);
        assert!(frame_shows(pilot.app(), "content of Overlay"));
        assert_eq!(
            pilot.app().get_screen_stack(None).unwrap()[0].tree_id,
            alpha_tree,
            "the mode's base screen is kept, not rebuilt"
        );

        // Popping publishes the new top; popping the base leaves the mode.
        assert!(pilot.app_mut().pop_screen().is_some());
        pilot.pause()?;
        assert_eq!(take(&log), vec!["screen:Alpha@alpha"]);
        assert!(pilot.app_mut().pop_screen().is_some());
        pilot.pause()?;
        assert_eq!(take(&log), vec!["mode:_default", "screen:<app>@_default"]);
        assert_eq!(pilot.app().current_mode(), None);
        assert!(frame_shows(pilot.app(), "base app content"));
        Ok(())
    })
    .expect("headless run_test must succeed");
}

#[test]
fn push_screen_to_inactive_mode_is_shown_when_switching_to_it() {
    let log: Log = Arc::default();
    crate::run_test(modes_app(&log), |pilot| {
        pilot.pause()?;
        // Python raises UnknownModeError for a mode without a stack.
        assert!(
            !pilot
                .app_mut()
                .push_screen_to_mode("alpha", Box::new(NamedScreen("Early"))),
            "alpha was never switched to, so it has no stack yet"
        );
        assert!(
            !pilot
                .app_mut()
                .push_screen_to_mode("nope", Box::new(NamedScreen("Nope")))
        );

        assert!(pilot.app_mut().switch_mode("alpha"));
        assert!(pilot.app_mut().switch_mode("beta"));
        pilot.pause()?;
        take(&log);

        assert!(
            pilot
                .app_mut()
                .push_screen_to_mode("alpha", Box::new(NamedScreen("Pushed")))
        );
        pilot.pause()?;
        assert_eq!(
            take(&log),
            vec!["screen:Pushed@alpha"],
            "the pushed screen is published, tagged with its mode"
        );
        assert_eq!(pilot.app().current_mode(), Some("beta"), "beta stays current");
        assert!(frame_shows(pilot.app(), "content of Beta"));
        assert!(!frame_shows(pilot.app(), "content of Pushed"));
        assert_eq!(
            stack_names(pilot.app(), Some("alpha")),
            Some(vec!["Alpha".into(), "Pushed".into()])
        );

        assert!(pilot.app_mut().switch_mode("alpha"));
        pilot.pause()?;
        assert!(frame_shows(pilot.app(), "content of Pushed"));

        // Pushing to the current mode by name is a plain push.
        assert!(
            pilot
                .app_mut()
                .push_screen_to_mode("alpha", Box::new(NamedScreen("Current")))
        );
        pilot.pause()?;
        assert!(frame_shows(pilot.app(), "content of Current"));

        // The default mode's stack is reachable by DEFAULT_MODE.
        assert!(
            pilot
                .app_mut()
                .push_screen_to_mode(DEFAULT_MODE, Box::new(NamedScreen("OnDefault")))
        );
        assert_eq!(
            stack_names(pilot.app(), Some(DEFAULT_MODE)),
            Some(vec!["<app>".into(), "OnDefault".into()])
        );
        Ok(())
    })
    .expect("headless run_test must succeed");
}

#[test]
fn dismissing_a_screen_in_an_inactive_mode_delivers_its_result() {
    let log: Log = Arc::default();
    let results: Arc<Mutex<Vec<i32>>> = Arc::default();
    let results_cb = Arc::clone(&results);
    crate::run_test(modes_app(&log), move |pilot| {
        assert!(pilot.app_mut().switch_mode("alpha"));
        assert!(pilot.app_mut().switch_mode("beta"));
        let sink = Arc::clone(&results_cb);
        assert!(pilot.app_mut().push_screen_to_mode_with_callback(
            "alpha",
            Box::new(NamedScreen("Question")),
            Box::new(move |result| {
                if let ScreenResult::Value(value) = result {
                    sink.lock().unwrap().push(*value.downcast::<i32>().unwrap());
                }
            }),
        ));
        pilot.pause()?;
        take(&log);

        // Python 8.0.0: dismissing a non-active screen is no longer a no-op.
        assert!(
            pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::Name("Question"), ScreenResult::Value(Box::new(42)))
        );
        pilot.pause()?;
        assert_eq!(*results_cb.lock().unwrap(), vec![42]);
        assert_eq!(
            stack_names(pilot.app(), Some("alpha")),
            Some(vec!["Alpha".into()])
        );
        assert_eq!(take(&log), vec!["screen:Alpha@alpha"]);
        assert_eq!(pilot.app().current_mode(), Some("beta"));
        assert!(frame_shows(pilot.app(), "content of Beta"));

        // The app's compose tree is not a dismissable screen.
        assert!(
            !pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::AppRoot, ScreenResult::Dismissed)
        );
        Ok(())
    })
    .expect("headless run_test must succeed");
    assert_eq!(*results.lock().unwrap(), vec![42]);
}

/// A screen whose handler dismisses it with `7` on any button press.
struct SelfDismissing;

impl Screen for SelfDismissing {
    fn name(&self) -> &str {
        "SelfDismissing"
    }

    fn compose(&self) -> Box<dyn Widget> {
        Box::new(Static::new("content of SelfDismissing"))
    }

    fn on_button_pressed(
        &mut self,
        _pressed: &crate::message::ButtonPressed,
        _control: crate::node_id::NodeId,
        ctx: &mut crate::screen::ScreenMessageCtx,
    ) {
        ctx.dismiss(7i32);
    }
}

#[test]
fn a_handler_dismissal_staged_on_an_inactive_screen_is_applied() {
    let log: Log = Arc::default();
    let results: Arc<Mutex<Vec<i32>>> = Arc::default();
    let sink = Arc::clone(&results);
    crate::run_test(modes_app(&log), move |pilot| {
        assert!(pilot.app_mut().switch_mode("alpha"));
        assert!(pilot.app_mut().switch_mode("beta"));
        assert!(pilot.app_mut().push_screen_to_mode_with_callback(
            "alpha",
            Box::new(SelfDismissing),
            Box::new(move |result| {
                if let ScreenResult::Value(value) = result {
                    sink.lock().unwrap().push(*value.downcast::<i32>().unwrap());
                }
            }),
        ));
        pilot.pause()?;
        let tree_id = pilot
            .app()
            .get_screen_stack(Some("alpha"))
            .and_then(|screens| screens.last().and_then(|s| s.tree_id))
            .expect("pushed screen tree");

        // Run the inactive screen's handler: it stages `ctx.dismiss(7)`.
        let message = crate::message::MessageEvent::new(
            crate::node_id::NodeId::default(),
            crate::message::ButtonPressed {
                description: "ok".into(),
                button_id: Some("ok".into()),
            },
        );
        let tree = pilot.app_mut().tree_by_id_mut(tree_id).expect("live tree");
        let _ = crate::runtime::dispatch_message_queue_tree(tree, vec![message]);
        pilot.pause()?;

        assert_eq!(
            stack_names(pilot.app(), Some("alpha")),
            Some(vec!["Alpha".into()]),
            "the staged dismissal of a non-active screen is applied"
        );
        assert_eq!(pilot.app().current_mode(), Some("beta"));
        Ok(())
    })
    .expect("headless run_test must succeed");
    assert_eq!(*results.lock().unwrap(), vec![7]);
}

#[test]
fn dismissing_a_screen_below_the_active_top_removes_only_that_screen() {
    let log: Log = Arc::default();
    crate::run_test(modes_app(&log), |pilot| {
        pilot.app_mut().push_screen(Box::new(NamedScreen("Lower")));
        pilot.app_mut().push_screen(Box::new(NamedScreen("Upper")));
        pilot.pause()?;
        take(&log);

        assert!(
            pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::Name("Lower"), ScreenResult::Dismissed)
        );
        pilot.pause()?;
        assert_eq!(
            stack_names(pilot.app(), None),
            Some(vec!["<app>".into(), "Upper".into()])
        );
        assert!(frame_shows(pilot.app(), "content of Upper"));
        assert!(take(&log).is_empty(), "the active screen did not change");
        Ok(())
    })
    .expect("headless run_test must succeed");
}

#[test]
fn dismissing_the_last_screen_of_an_inactive_mode_resets_that_mode() {
    let log: Log = Arc::default();
    crate::run_test(modes_app(&log), |pilot| {
        assert!(pilot.app_mut().switch_mode("alpha"));
        pilot.app_mut().push_screen(Box::new(NamedScreen("Overlay")));
        assert!(pilot.app_mut().switch_mode("beta"));
        pilot.pause()?;

        // A mode's base screen cannot be dismissed while screens sit on it.
        assert!(
            !pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::Name("Alpha"), ScreenResult::Dismissed)
        );
        assert!(
            pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::Name("Overlay"), ScreenResult::Dismissed)
        );
        assert!(
            pilot
                .app_mut()
                .dismiss_screen_on(ScreenRef::Name("Alpha"), ScreenResult::Dismissed)
        );
        assert_eq!(pilot.app().get_screen_stack(Some("alpha")), None);

        // The next switch starts alpha over from its factory.
        assert!(pilot.app_mut().switch_mode("alpha"));
        pilot.pause()?;
        assert_eq!(stack_names(pilot.app(), None), Some(vec!["Alpha".into()]));
        assert!(frame_shows(pilot.app(), "content of Alpha"));
        Ok(())
    })
    .expect("headless run_test must succeed");
}
