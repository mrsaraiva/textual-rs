//! Regression tests for the App-level signals (Python
//! `App.theme_changed_signal`, `app_suspend_signal`, `app_resume_signal`,
//! `mode_change_signal`, `screen_change_signal`).
//!
//! A probe widget subscribes from `on_mount` through
//! `WidgetCtx::subscribe_app_signal` (the deferred, Python `immediate=False`
//! form) and records each delivery into a shared log, so the tests pin both
//! the publish points and the deferred delivery path.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rich_rs::{Console, ConsoleOptions, Segments};

use crate::event::WidgetCtx;
use crate::runtime::App;
use crate::signal::SignalResponse;
use crate::widgets::{AppRoot, Widget};

type Log = Arc<Mutex<Vec<String>>>;

/// Records every App-level signal it receives as `"<signal>:<payload>"`.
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
        ctx.subscribe_app_signal(App::theme_changed_signal, |me: &mut Self, _ctx, theme| {
            me.log.lock().unwrap().push(format!("theme:{}", theme.name));
        });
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

struct ProbeApp {
    log: Log,
}

impl crate::TextualApp for ProbeApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(SignalProbe {
            log: Arc::clone(&self.log),
        })
    }
}

fn take(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

#[test]
fn theme_changed_signal_publishes_once_per_change_with_the_new_theme() {
    let log: Log = Arc::default();
    crate::run_test(
        ProbeApp {
            log: Arc::clone(&log),
        },
        |pilot| {
            pilot.pause()?;
            assert!(
                take(&log).is_empty(),
                "nothing is published at startup without a change"
            );

            assert!(pilot.app_mut().set_theme_by_name("nord"));
            pilot.pause()?;
            assert_eq!(take(&log), vec!["theme:nord".to_string()]);

            // Same theme again: the `theme` reactive does not change, so
            // Python's watcher (and the signal) does not fire.
            assert!(pilot.app_mut().set_theme_by_name("nord"));
            pilot.pause()?;
            assert!(take(&log).is_empty(), "re-setting the active theme is a no-op");

            // Replacing the active theme's definition changes the palette.
            let nord = crate::theme::get_theme("nord").expect("nord registered");
            pilot.app_mut().register_theme(nord);
            pilot.pause()?;
            assert_eq!(take(&log), vec!["theme:nord".to_string()]);

            // Registering a different (inactive) theme does not publish.
            let gruvbox = crate::theme::get_theme("gruvbox").expect("gruvbox registered");
            pilot.app_mut().register_theme(gruvbox);
            pilot.pause()?;
            assert!(take(&log).is_empty());

            assert!(pilot.app_mut().set_theme_by_name("textual-dark"));
            pilot.pause()?;
            assert_eq!(take(&log), vec!["theme:textual-dark".to_string()]);
            Ok(())
        },
    )
    .expect("headless run_test must succeed");
}

#[test]
fn signal_subscription_is_dropped_when_the_subscriber_unmounts() {
    let log: Log = Arc::default();
    crate::run_test(
        ProbeApp {
            log: Arc::clone(&log),
        },
        |pilot| {
            pilot.pause()?;
            assert_eq!(pilot.app_mut().theme_changed_signal().subscriber_count(), 1);

            pilot.app_mut().remove("SignalProbe").expect("probe mounted");
            pilot.pause()?;
            assert_eq!(
                pilot.app_mut().theme_changed_signal().subscriber_count(),
                0,
                "unmount drops the subscription"
            );

            assert!(pilot.app_mut().set_theme_by_name("nord"));
            pilot.pause()?;
            assert!(take(&log).is_empty());
            // The theme registry is process-global: restore the default.
            assert!(pilot.app_mut().set_theme_by_name("textual-dark"));
            Ok(())
        },
    )
    .expect("headless run_test must succeed");
}

static SUSPENDS: AtomicUsize = AtomicUsize::new(0);
static RESUMES: AtomicUsize = AtomicUsize::new(0);

#[test]
fn suspend_and_resume_signals_bracket_a_process_suspend() {
    SUSPENDS.store(0, Ordering::SeqCst);
    RESUMES.store(0, Ordering::SeqCst);

    let mut app = App::new().expect("app should initialize");
    // A non-headless app whose process suspend is stubbed: the resume signal
    // must not be published before the suspend happened.
    app.set_suspend_process_impl_for_test(|| {
        assert_eq!(SUSPENDS.load(Ordering::SeqCst), 1, "suspend published first");
        assert_eq!(RESUMES.load(Ordering::SeqCst), 0, "resume not yet published");
        Ok(())
    });
    let node = crate::node_id::NodeId::default();
    app.app_suspend_signal().subscribe(node, |()| {
        SUSPENDS.fetch_add(1, Ordering::SeqCst);
        SignalResponse::Continue
    });
    app.app_resume_signal().subscribe(node, |()| {
        RESUMES.fetch_add(1, Ordering::SeqCst);
        SignalResponse::Continue
    });

    assert!(app.action_suspend_process());
    assert_eq!(SUSPENDS.load(Ordering::SeqCst), 1);
    assert_eq!(RESUMES.load(Ordering::SeqCst), 1);
}
