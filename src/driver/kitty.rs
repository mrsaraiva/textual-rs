//! Kitty keyboard protocol mode resolution.
//!
//! Python Textual (8.2.7+) pushes `CSI > 25 u` (disambiguate escape codes,
//! report all keys as escape codes, report associated text) unless
//! `TEXTUAL_DISABLE_KITTY_KEY=1` is set.
//!
//! crossterm (0.28 and the latest 0.29) cannot parse the "report associated
//! text" field (`KeyboardEnhancementFlags` has no `REPORT_ASSOCIATED_TEXT`,
//! and the CSI-u parser drops the third parameter). Without that field, the
//! "report all keys" mode loses the text of key events whose text is not the
//! (shifted) key itself: AltGr layers, dead keys and compose sequences. So the
//! default here stays at disambiguate-only, and "report all keys" is an
//! explicit opt-in (`TEXTUAL_KEYBOARD_PROTOCOL=all`), paired with
//! `REPORT_ALTERNATE_KEYS` so that shifted keys still carry their shifted
//! character.
//!
//! The resolution is a pure function over the requested
//! [`KeyboardProtocol`] and the two environment variables so it can be unit
//! tested without mutating the process environment.

use crossterm::event::KeyboardEnhancementFlags;

use super::KeyboardProtocol;

/// Environment variable that turns kitty key support off entirely
/// (Python `TEXTUAL_DISABLE_KITTY_KEY`).
pub(crate) const DISABLE_KITTY_KEY_ENV: &str = "TEXTUAL_DISABLE_KITTY_KEY";

/// Environment variable that overrides the keyboard protocol mode
/// (`off`, `on`, `all`).
pub(crate) const KEYBOARD_PROTOCOL_ENV: &str = "TEXTUAL_KEYBOARD_PROTOCOL";

/// Which kitty progressive enhancement level to request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KittyKeyLevel {
    /// `DISAMBIGUATE_ESCAPE_CODES` only.
    Disambiguate,
    /// Disambiguate + report all keys as escape codes + alternate keys.
    ReportAllKeys,
}

impl KittyKeyLevel {
    pub(crate) fn flags(self) -> KeyboardEnhancementFlags {
        match self {
            KittyKeyLevel::Disambiguate => KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
            KittyKeyLevel::ReportAllKeys => {
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            }
        }
    }
}

/// Resolved kitty keyboard plan for driver start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KittyKeyPlan {
    /// Do not push any keyboard enhancement flags.
    Off,
    /// Push `level` at driver start. Like Python, there is no support query:
    /// terminals without the kitty protocol ignore the push, and a blocking
    /// query would stall startup on terminals that never answer it.
    Force(KittyKeyLevel),
}

impl KittyKeyPlan {
    /// Whether this plan may enable the protocol at all (used for the static
    /// capability profile, which must not block on a terminal query).
    pub(crate) fn may_enable(self) -> bool {
        !matches!(self, KittyKeyPlan::Off)
    }
}

fn env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Resolve the kitty keyboard plan from the requested protocol and the raw
/// values of `TEXTUAL_KEYBOARD_PROTOCOL` / `TEXTUAL_DISABLE_KITTY_KEY`.
///
/// Precedence: `TEXTUAL_DISABLE_KITTY_KEY` wins over everything, then
/// `KeyboardProtocol::Off` / `On`, then (for `Auto`) the
/// `TEXTUAL_KEYBOARD_PROTOCOL` override, then the disambiguate default.
pub(crate) fn resolve_kitty_key_plan(
    protocol: KeyboardProtocol,
    protocol_env: Option<&str>,
    disable_env: Option<&str>,
) -> KittyKeyPlan {
    if disable_env.is_some_and(env_truthy) {
        return KittyKeyPlan::Off;
    }
    let env_level = protocol_env.map(|v| v.trim().to_ascii_lowercase());
    match protocol {
        KeyboardProtocol::Off => KittyKeyPlan::Off,
        KeyboardProtocol::On => match env_level.as_deref() {
            Some("all" | "all-keys" | "all_keys" | "report-all") => {
                KittyKeyPlan::Force(KittyKeyLevel::ReportAllKeys)
            }
            _ => KittyKeyPlan::Force(KittyKeyLevel::Disambiguate),
        },
        KeyboardProtocol::Auto => match env_level.as_deref() {
            Some("off" | "0" | "false" | "no") => KittyKeyPlan::Off,
            Some("on" | "1" | "true" | "yes") => KittyKeyPlan::Force(KittyKeyLevel::Disambiguate),
            Some("all" | "all-keys" | "all_keys" | "report-all") => {
                KittyKeyPlan::Force(KittyKeyLevel::ReportAllKeys)
            }
            _ => KittyKeyPlan::Force(KittyKeyLevel::Disambiguate),
        },
    }
}

/// Resolve the plan from the live process environment.
pub(crate) fn kitty_key_plan_from_env(protocol: KeyboardProtocol) -> KittyKeyPlan {
    let protocol_env = std::env::var(KEYBOARD_PROTOCOL_ENV).ok();
    let disable_env = std::env::var(DISABLE_KITTY_KEY_ENV).ok();
    resolve_kitty_key_plan(protocol, protocol_env.as_deref(), disable_env.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disable_env_wins_over_everything() {
        for protocol in [
            KeyboardProtocol::Off,
            KeyboardProtocol::Auto,
            KeyboardProtocol::On,
        ] {
            for env in [None, Some("on"), Some("all")] {
                assert_eq!(
                    resolve_kitty_key_plan(protocol, env, Some("1")),
                    KittyKeyPlan::Off,
                    "{protocol:?} {env:?}"
                );
            }
        }
    }

    #[test]
    fn disable_env_only_counts_truthy_values() {
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, None, Some("0")),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, None, Some("")),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, None, Some("TRUE")),
            KittyKeyPlan::Off
        );
    }

    #[test]
    fn auto_pushes_disambiguate_by_default() {
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, None, None),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
    }

    #[test]
    fn auto_env_overrides() {
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, Some("off"), None),
            KittyKeyPlan::Off
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, Some("On"), None),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, Some("all"), None),
            KittyKeyPlan::Force(KittyKeyLevel::ReportAllKeys)
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Auto, Some("bogus"), None),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
    }

    #[test]
    fn explicit_protocol_off_and_on() {
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::Off, Some("all"), None),
            KittyKeyPlan::Off
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::On, None, None),
            KittyKeyPlan::Force(KittyKeyLevel::Disambiguate)
        );
        assert_eq!(
            resolve_kitty_key_plan(KeyboardProtocol::On, Some("all"), None),
            KittyKeyPlan::Force(KittyKeyLevel::ReportAllKeys)
        );
    }

    #[test]
    fn level_flags() {
        assert_eq!(
            KittyKeyLevel::Disambiguate.flags().bits(),
            0b0001,
            "disambiguate is kitty flag 1"
        );
        // 1 (disambiguate) | 4 (alternate keys) | 8 (report all keys).
        assert_eq!(KittyKeyLevel::ReportAllKeys.flags().bits(), 0b1101);
        assert!(
            !KittyKeyLevel::ReportAllKeys
                .flags()
                .contains(KeyboardEnhancementFlags::REPORT_EVENT_TYPES)
        );
    }
}
