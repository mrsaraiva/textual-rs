//! Named theme catalog/registry — a faithful port of Python Textual's
//! `textual/theme.py` (`Theme`, `BUILTIN_THEMES`) and the token generation in
//! `textual/design.py` (`ColorSystem.generate`).
//!
//! Python's `App` keeps a registry of named [`NamedTheme`]s and resolves the
//! design tokens (`$primary`, `$text-error`, `$error-muted`, …) from whichever
//! theme is currently active. textual-rs previously hardcoded the `textual-dark`
//! token table as a global static in `style.rs`; this module adds the
//! registry + per-theme token generation so `App::set_theme_by_name` /
//! `cycle_theme` actually re-color the UI exactly like Python.
//!
//! ## Parity-safety
//!
//! The hand-tuned `textual-dark` token table in `style.rs::resolve_textual_dark_token`
//! is preserved as the default resolution path (so the styled/visual goldens that
//! were calibrated against it never regress). When a *non-default* named theme is
//! active, [`active_token`] / [`active_auto_token`] consult the generated map for
//! that theme instead.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::style::{
    Color, blend_channels_trunc, contrast_text, darken_lab, lighten_lab, parse_color_like,
};

const NUMBER_OF_SHADES: i32 = 3;
const DEFAULT_DARK_BACKGROUND: &str = "#121212";
const DEFAULT_DARK_SURFACE: &str = "#1e1e1e";
const DEFAULT_LIGHT_SURFACE: &str = "#f5f5f5";
const DEFAULT_LIGHT_BACKGROUND: &str = "#efefef";

/// A named theme — mirrors Python `textual.theme.Theme`.
#[derive(Debug, Clone)]
pub struct NamedTheme {
    pub name: String,
    pub primary: String,
    pub secondary: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub success: Option<String>,
    pub accent: Option<String>,
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub surface: Option<String>,
    pub panel: Option<String>,
    pub boost: Option<String>,
    pub dark: bool,
    pub luminosity_spread: f32,
    pub text_alpha: f32,
    pub variables: Vec<(String, String)>,
    pub ansi: bool,
}

impl NamedTheme {
    fn builder(name: &str, primary: &str) -> Self {
        NamedTheme {
            name: name.to_string(),
            primary: primary.to_string(),
            secondary: None,
            warning: None,
            error: None,
            success: None,
            accent: None,
            foreground: None,
            background: None,
            surface: None,
            panel: None,
            boost: None,
            dark: true,
            luminosity_spread: 0.15,
            text_alpha: 0.95,
            variables: Vec::new(),
            ansi: false,
        }
    }

    /// Generate the resolved design-token map for this theme.
    ///
    /// Port of `ColorSystem.generate`: `_generate_ansi` for ANSI themes
    /// (`ansi: true`, e.g. `ansi-dark`/`ansi-light`), `_generate` otherwise.
    pub fn generate(&self) -> HashMap<String, Color> {
        if self.ansi {
            generate_ansi_tokens(self)
        } else {
            generate_tokens(self)
        }
    }

    /// Generate the text-style variables for this theme (`$block-cursor-text-style`,
    /// `$button-focus-text-style`, `$link-style`, ...), as style-flag strings.
    ///
    /// Python keeps these in the same `ColorSystem.generate` map as the colors:
    /// `_generate_ansi` for ANSI themes and `_generate` otherwise supply the
    /// defaults, and the theme's `variables` override them (Python `get(name,
    /// default)` / `colors.update(self.variables)`).
    pub fn generate_text_styles(&self) -> HashMap<String, String> {
        let defaults = if self.ansi {
            &ANSI_TEXT_STYLE_DEFAULTS
        } else {
            &TEXT_STYLE_DEFAULTS
        };
        let mut styles: HashMap<String, String> = defaults
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        for (name, value) in &self.variables {
            if styles.contains_key(name) || name.ends_with("-text-style") {
                styles.insert(name.clone(), value.trim().to_string());
            }
        }
        styles
    }
}

// ---------------------------------------------------------------------------
// Text-style variables (the non-color half of ColorSystem.generate)
// ---------------------------------------------------------------------------

/// Text-style defaults of the truecolor generator (`ColorSystem._generate`).
const TEXT_STYLE_DEFAULTS: [(&str, &str); 12] = [
    ("block-cursor-text-style", "bold"),
    ("block-cursor-blurred-text-style", "none"),
    ("link-style", "underline"),
    ("link-style-hover", "bold not underline"),
    ("input-cursor-text-style", "none"),
    ("markdown-h1-text-style", "bold"),
    ("markdown-h2-text-style", "underline"),
    ("markdown-h3-text-style", "bold"),
    ("markdown-h4-text-style", "bold underline"),
    ("markdown-h5-text-style", "bold"),
    ("markdown-h6-text-style", "bold"),
    ("button-focus-text-style", "b reverse"),
];

/// Text-style entries of `ColorSystem._generate_ansi` (ANSI themes).
const ANSI_TEXT_STYLE_DEFAULTS: [(&str, &str); 12] = [
    ("block-cursor-text-style", "bold"),
    ("block-cursor-blurred-text-style", "none"),
    ("link-style", "underline"),
    ("link-style-hover", "not underline"),
    ("input-cursor-text-style", "reverse"),
    ("markdown-h1-text-style", "bold"),
    ("markdown-h2-text-style", "underline"),
    ("markdown-h3-text-style", "none"),
    ("markdown-h4-text-style", "bold"),
    ("markdown-h5-text-style", "none"),
    ("markdown-h6-text-style", "underline"),
    ("button-focus-text-style", "b reverse"),
];

// ---------------------------------------------------------------------------
// ANSI token generation (port of ColorSystem._generate_ansi)
// ---------------------------------------------------------------------------

/// Parse a theme color value, including Python's `<color> <percent>` form
/// (applied with `multiply_alpha`, which keeps an ANSI color's tag).
fn parse_token_value(value: &str) -> Option<Color> {
    let value = value.trim();
    if let Some((color, percent)) = value.rsplit_once(' ') {
        if let Some(p) = percent.strip_suffix('%').and_then(|p| p.parse::<f32>().ok()) {
            let color = parse_color_like(color)?;
            return Some(color.with_alpha(color.a * (p / 100.0)));
        }
    }
    parse_color_like(value)
}

/// Port of `ColorSystem._generate_ansi` (textual/design.py): ANSI themes map
/// their tokens straight onto `ansi_*` colors (no LAB shading), so every
/// token keeps its ANSI tag and native-ANSI mode emits it as an SGR color.
/// Only color tokens are produced; text-style variables are not colors.
fn generate_ansi_tokens(theme: &NamedTheme) -> HashMap<String, Color> {
    let primary = parse(&theme.primary);
    let secondary = theme.secondary.as_deref().map(parse).unwrap_or(primary);
    let warning = theme.warning.as_deref().map(parse).unwrap_or(primary);
    let error = theme.error.as_deref().map(parse).unwrap_or(secondary);
    let success = theme.success.as_deref().map(parse).unwrap_or(secondary);
    let accent = theme.accent.as_deref().map(parse).unwrap_or(primary);
    let background = theme
        .background
        .as_deref()
        .map(parse)
        .unwrap_or(Color::ansi_default());
    let foreground = theme
        .foreground
        .as_deref()
        .map(parse)
        .unwrap_or(Color::ansi_default());

    let transparent = Color::rgba(0, 0, 0, 0);
    let default = Color::ansi_default();
    let ansi = Color::ansi_standard;
    // Python `f"{color.hex} 50%"`, applied with `multiply_alpha`.
    let half = |c: Color| c.with_alpha(c.a * 0.5);

    let entries: [(&str, Color); 76] = [
        ("primary", primary),
        ("secondary", secondary),
        ("warning", warning),
        ("error", error),
        ("success", success),
        ("accent", accent),
        ("background", background),
        ("foreground", foreground),
        ("primary-background", background),
        ("secondary-background", background),
        ("boost", transparent),
        ("surface", transparent),
        ("text", default),
        ("text-muted", half(default)),
        ("text-disabled", half(default)),
        ("text-primary", primary),
        ("text-secondary", secondary),
        ("text-warning", warning),
        ("text-error", error),
        ("text-success", success),
        ("text-accent", accent),
        ("panel", transparent),
        ("primary-muted", half(primary)),
        ("secondary-muted", half(secondary)),
        ("warning-muted", half(warning)),
        ("error-muted", half(error)),
        ("success-muted", half(success)),
        ("accent-muted", half(accent)),
        ("foreground-muted", half(default)),
        ("background-muted", half(default)),
        ("block-cursor-foreground", default),
        ("block-cursor-background", ansi(5)),
        ("block-cursor-blurred-foreground", default),
        ("block-cursor-blurred-background", default),
        ("block-hover-background", default),
        ("border", ansi(5)),
        ("border-blurred", ansi(0)),
        // Python spells this key `surface-actrive`; kept verbatim.
        ("surface-actrive", transparent),
        ("scrollbar", ansi(4)),
        ("scrollbar-hover", ansi(4)),
        ("scrollbar-active", ansi(12)),
        ("scrollbar-background", ansi(0)),
        ("scrollbar-corner-color", default),
        ("scrollbar-background-hover", ansi(0)),
        ("scrollbar-background-active", ansi(0)),
        ("link-background", transparent),
        ("link-background-hover", ansi(12)),
        ("link-color", ansi(4)),
        ("link-color-hover", ansi(15)),
        ("footer-foreground", default),
        ("footer-background", default),
        ("footer-key-foreground", ansi(5)),
        ("footer-key-background", transparent),
        ("footer-description-foreground", default),
        ("footer-description-background", default),
        ("footer-item-background", default),
        ("input-cursor-background", default),
        ("input-cursor-foreground", default),
        ("input-selection-background", ansi(6)),
        ("input-selection-foreground", default),
        ("markdown-h1-color", ansi(5)),
        ("markdown-h1-background", transparent),
        ("markdown-h2-color", ansi(12)),
        ("markdown-h2-background", transparent),
        ("markdown-h3-color", ansi(4)),
        ("markdown-h3-background", transparent),
        ("markdown-h4-color", ansi(6)),
        ("markdown-h4-background", transparent),
        ("markdown-h5-color", ansi(6)),
        ("markdown-h5-background", transparent),
        ("markdown-h6-color", ansi(6)),
        ("markdown-h6-background", transparent),
        ("button-foreground", default),
        ("button-color-foreground", default),
        ("screen-selection-background", ansi(6)),
        ("screen-selection-foreground", ansi(0)),
    ];
    let mut colors: HashMap<String, Color> = entries
        .into_iter()
        .map(|(name, color)| (name.to_string(), color))
        .collect();

    const SHADE_COLORS: [&str; 13] = [
        "primary",
        "secondary",
        "primary-background",
        "secondary-background",
        "background",
        "foreground",
        "panel",
        "boost",
        "surface",
        "warning",
        "error",
        "success",
        "accent",
    ];
    for shade in 1..=NUMBER_OF_SHADES {
        for name in SHADE_COLORS {
            let color = colors[name];
            colors.insert(format!("{name}-lighten-{shade}"), color);
            colors.insert(format!("{name}-darken-{shade}"), color);
        }
    }

    // `colors.update(self.variables)`: color-valued variables override.
    for (name, value) in &theme.variables {
        if let Some(color) = parse_token_value(value) {
            colors.insert(name.clone(), color);
        }
    }
    colors
}

// ---------------------------------------------------------------------------
// Token generation (port of ColorSystem._generate)
// ---------------------------------------------------------------------------

/// Parse a hex/CSS color string into a `Color`, panicking on the builtin
/// values (they are all valid literals).
fn parse(value: &str) -> Color {
    parse_color_like(value).unwrap_or(Color::rgb(0, 0, 0))
}

/// Python `Color.blend(dest, factor, alpha)` with an explicit alpha override.
fn blend_alpha(src: Color, dest: Color, factor: f32, alpha: f32) -> Color {
    let factor = factor.clamp(0.0, 1.0);
    Color::rgba_f(
        blend_channels_trunc(src.r, dest.r, factor),
        blend_channels_trunc(src.g, dest.g, factor),
        blend_channels_trunc(src.b, dest.b, factor),
        alpha,
    )
}

/// Python `Color.blend(dest, factor)` (alpha interpolated).
fn blend_interp(src: Color, dest: Color, factor: f32) -> Color {
    let factor = factor.clamp(0.0, 1.0);
    let alpha = src.a + (dest.a - src.a) * factor;
    Color::rgba_f(
        blend_channels_trunc(src.r, dest.r, factor),
        blend_channels_trunc(src.g, dest.g, factor),
        blend_channels_trunc(src.b, dest.b, factor),
        alpha,
    )
}

/// Python `Color.tint(color)` — combine color and alpha, keeping base alpha.
fn tint(base: Color, over: Color) -> Color {
    Color::rgba_f(
        blend_channels_trunc(base.r, over.r, over.a),
        blend_channels_trunc(base.g, over.g, over.a),
        blend_channels_trunc(base.b, over.b, over.a),
        base.a,
    )
}

/// Python `Color.__add__` (`a + b == a.blend(b, b.a, alpha=1.0)`).
fn add(base: Color, over: Color) -> Color {
    blend_alpha(base, over, over.a, 1.0)
}

fn generate_tokens(theme: &NamedTheme) -> HashMap<String, Color> {
    let mut colors: HashMap<String, Color> = HashMap::new();

    let var: HashMap<&str, &str> = theme
        .variables
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let primary = parse(&theme.primary);
    let secondary = theme.secondary.as_deref().map(parse).unwrap_or(primary);
    let warning = theme.warning.as_deref().map(parse).unwrap_or(primary);
    let error = theme.error.as_deref().map(parse).unwrap_or(secondary);
    let success = theme.success.as_deref().map(parse).unwrap_or(secondary);
    let accent = theme.accent.as_deref().map(parse).unwrap_or(primary);

    let dark = theme.dark;
    let spread = theme.luminosity_spread;

    let background = theme.background.as_deref().map(parse).unwrap_or_else(|| {
        parse(if dark {
            DEFAULT_DARK_BACKGROUND
        } else {
            DEFAULT_LIGHT_BACKGROUND
        })
    });
    let surface = theme.surface.as_deref().map(parse).unwrap_or_else(|| {
        parse(if dark {
            DEFAULT_DARK_SURFACE
        } else {
            DEFAULT_LIGHT_SURFACE
        })
    });
    let foreground = theme
        .foreground
        .as_deref()
        .map(parse)
        .unwrap_or_else(|| background.inverse());

    // Colored text + panel/boost. (Python's `background.ansi` branch does not
    // apply here: ANSI themes go through `generate_ansi_tokens`.)
    let mut boost = Color::rgba_f(0, 0, 0, 0.0); // TRANSPARENT
    let contrast_full = contrast_text(background).with_alpha(1.0);
    colors.insert(
        "text-primary".into(),
        tint(contrast_full, primary.with_alpha(0.66)),
    );
    colors.insert(
        "text-secondary".into(),
        tint(contrast_full, secondary.with_alpha(0.66)),
    );
    colors.insert(
        "text-warning".into(),
        tint(contrast_full, warning.with_alpha(0.66)),
    );
    colors.insert(
        "text-error".into(),
        tint(contrast_full, error.with_alpha(0.66)),
    );
    colors.insert(
        "text-success".into(),
        tint(contrast_full, success.with_alpha(0.66)),
    );
    colors.insert(
        "text-accent".into(),
        tint(contrast_full, accent.with_alpha(0.66)),
    );

    let panel = if let Some(p) = theme.panel.as_deref() {
        parse(p)
    } else {
        let mut panel = blend_alpha(surface, primary, 0.1, 1.0);
        if dark {
            boost = theme
                .boost
                .as_deref()
                .map(parse)
                .unwrap_or_else(|| contrast_full.with_alpha(0.04));
            panel = add(panel, boost);
        }
        panel
    };

    // Shade table for the base color families.
    let shade_colors: [(&str, Color); 13] = [
        ("primary", primary),
        ("secondary", secondary),
        ("primary-background", primary),
        ("secondary-background", secondary),
        ("background", background),
        ("foreground", foreground),
        ("panel", panel),
        ("boost", boost),
        ("surface", surface),
        ("warning", warning),
        ("error", error),
        ("success", success),
        ("accent", accent),
    ];

    // f64 throughout the luminosity arithmetic so the delta fed into the LAB
    // lighten/darken is byte-exact with Python (`spread / 2`, `n * step` in f64).
    let luminosity_step = spread as f64 / 2.0;
    let dark_shades = ["primary-background", "secondary-background"];

    for (name, color) in shade_colors {
        let is_dark_shade = dark && dark_shades.contains(&name);
        for n in -NUMBER_OF_SHADES..=NUMBER_OF_SHADES {
            let luminosity_delta = n as f64 * luminosity_step;
            let key = shade_key(name, n);
            if is_dark_shade {
                if let Some(v) = var.get(key.as_str()) {
                    if let Some(c) = parse_color_like(v) {
                        colors.insert(key, c);
                        continue;
                    }
                }
                let dark_background = blend_alpha(background, color, 0.15, 1.0);
                let shade_color = blend_alpha(
                    dark_background,
                    Color::rgb(255, 255, 255),
                    (spread as f64 + luminosity_delta) as f32,
                    1.0,
                )
                .clamped();
                colors.insert(key, shade_color);
            } else if let Some(v) = var.get(key.as_str()) {
                colors.insert(key, parse_color_like(v).unwrap_or(color));
            } else {
                // Python emits every generated shade via `Color.hex`, which
                // quantizes a fractional alpha (boost family) to u8/255.
                colors.insert(
                    key,
                    lighten_lab(color, luminosity_delta)
                        .clamped()
                        .quantize_alpha_hex(),
                );
            }
        }
    }

    // text / text-muted / text-disabled are `auto NN%` in Python; stored as the
    // contrast-text color with the appropriate alpha (resolved like `$text`).
    let text_auto = |alpha: f32| contrast_text(background).with_alpha(alpha);
    insert_or_var(&mut colors, &var, "text", || text_auto(0.87));
    insert_or_var(&mut colors, &var, "text-muted", || text_auto(0.60));
    insert_or_var(&mut colors, &var, "text-disabled", || text_auto(0.38));

    // Muted variants of base colors (blend toward background, factor 0.7).
    insert_or_var(&mut colors, &var, "primary-muted", || {
        blend_interp(primary, background, 0.7)
    });
    insert_or_var(&mut colors, &var, "secondary-muted", || {
        blend_interp(secondary, background, 0.7)
    });
    insert_or_var(&mut colors, &var, "accent-muted", || {
        blend_interp(accent, background, 0.7)
    });
    insert_or_var(&mut colors, &var, "warning-muted", || {
        blend_interp(warning, background, 0.7)
    });
    insert_or_var(&mut colors, &var, "error-muted", || {
        blend_interp(error, background, 0.7)
    });
    insert_or_var(&mut colors, &var, "success-muted", || {
        blend_interp(success, background, 0.7)
    });

    insert_or_var(&mut colors, &var, "foreground-muted", || {
        foreground.with_alpha(0.6).quantize_alpha_hex()
    });
    insert_or_var(&mut colors, &var, "foreground-disabled", || {
        foreground.with_alpha(0.38).quantize_alpha_hex()
    });

    // Block cursor / hover.
    let text = *colors.get("text").unwrap();
    insert_or_var(&mut colors, &var, "block-cursor-foreground", || text);
    insert_or_var(&mut colors, &var, "block-cursor-background", || primary);
    insert_or_var(&mut colors, &var, "block-cursor-blurred-foreground", || {
        foreground
    });
    insert_or_var(&mut colors, &var, "block-cursor-blurred-background", || {
        primary.with_alpha(0.3).quantize_alpha_hex()
    });
    insert_or_var(&mut colors, &var, "block-hover-background", || {
        boost.with_alpha(0.1).quantize_alpha_hex()
    });

    // Borders / surface-active.
    insert_or_var(&mut colors, &var, "border", || primary);
    insert_or_var(&mut colors, &var, "border-blurred", || {
        darken_lab(surface, 0.025).clamped()
    });
    insert_or_var(&mut colors, &var, "surface-active", || {
        lighten_lab(surface, spread as f64 / 2.5).clamped()
    });

    // Scrollbars: `background-darken-1 + primary.with_alpha(0.4/0.5)`.
    let background_darken_1 = *colors.get("background-darken-1").unwrap();
    insert_or_var(&mut colors, &var, "scrollbar", || {
        add(background_darken_1, primary.with_alpha(0.4))
    });
    insert_or_var(&mut colors, &var, "scrollbar-hover", || {
        add(background_darken_1, primary.with_alpha(0.5))
    });
    insert_or_var(&mut colors, &var, "scrollbar-active", || primary);
    insert_or_var(&mut colors, &var, "scrollbar-background", || {
        background_darken_1
    });
    let scrollbar_background = *colors.get("scrollbar-background").unwrap();
    insert_or_var(&mut colors, &var, "scrollbar-corner-color", || {
        scrollbar_background
    });
    insert_or_var(&mut colors, &var, "scrollbar-background-hover", || {
        scrollbar_background
    });
    insert_or_var(&mut colors, &var, "scrollbar-background-active", || {
        scrollbar_background
    });

    // Links.
    insert_or_var(&mut colors, &var, "link-background", || {
        Color::rgba(0, 0, 0, 0)
    });
    insert_or_var(&mut colors, &var, "link-background-hover", || primary);
    insert_or_var(&mut colors, &var, "link-color", || text);
    insert_or_var(&mut colors, &var, "link-color-hover", || text);

    // Footer.
    insert_or_var(&mut colors, &var, "footer-foreground", || foreground);
    insert_or_var(&mut colors, &var, "footer-background", || panel);
    insert_or_var(&mut colors, &var, "footer-key-foreground", || accent);
    insert_or_var(&mut colors, &var, "footer-key-background", || {
        Color::rgba(0, 0, 0, 0)
    });
    insert_or_var(&mut colors, &var, "footer-description-foreground", || {
        foreground
    });
    insert_or_var(&mut colors, &var, "footer-description-background", || {
        Color::rgba(0, 0, 0, 0)
    });
    insert_or_var(&mut colors, &var, "footer-item-background", || {
        Color::rgba(0, 0, 0, 0)
    });

    // Input.
    insert_or_var(&mut colors, &var, "input-cursor-background", || foreground);
    insert_or_var(&mut colors, &var, "input-cursor-foreground", || background);
    let primary_lighten_1 = *colors.get("primary-lighten-1").unwrap();
    insert_or_var(&mut colors, &var, "input-selection-background", || {
        primary_lighten_1.with_alpha(0.4).quantize_alpha_hex()
    });
    insert_or_var(&mut colors, &var, "input-selection-foreground", || {
        foreground
    });

    // Markdown headers.
    insert_or_var(&mut colors, &var, "markdown-h1-color", || primary);
    insert_or_var(&mut colors, &var, "markdown-h2-color", || primary);
    insert_or_var(&mut colors, &var, "markdown-h3-color", || primary);
    insert_or_var(&mut colors, &var, "markdown-h4-color", || foreground);
    insert_or_var(&mut colors, &var, "markdown-h5-color", || foreground);
    let foreground_muted = *colors.get("foreground-muted").unwrap();
    insert_or_var(&mut colors, &var, "markdown-h6-color", || foreground_muted);

    // Buttons.
    insert_or_var(&mut colors, &var, "button-foreground", || foreground);
    insert_or_var(&mut colors, &var, "button-color-foreground", || text);

    colors
}

fn shade_key(name: &str, n: i32) -> String {
    use std::cmp::Ordering;
    match n.cmp(&0) {
        Ordering::Less => format!("{name}-darken-{}", n.abs()),
        Ordering::Greater => format!("{name}-lighten-{n}"),
        Ordering::Equal => name.to_string(),
    }
}

/// Insert `name` from a theme variable override if present (parsed as a color),
/// otherwise from the computed default.
fn insert_or_var(
    colors: &mut HashMap<String, Color>,
    var: &HashMap<&str, &str>,
    name: &str,
    default: impl FnOnce() -> Color,
) {
    if let Some(v) = var.get(name) {
        if let Some(c) = parse_color_like(v) {
            colors.insert(name.to_string(), c);
            return;
        }
    }
    colors.insert(name.to_string(), default());
}

// ---------------------------------------------------------------------------
// Theme catalog (process-wide) + active theme (per UI thread)
// ---------------------------------------------------------------------------
//
// The catalog of named themes is process-wide, like a class registry. The
// *active* theme (and its generated token map) is app state: Python keeps it
// on the `App` instance. Style resolution in textual-rs runs on the app's UI
// thread against thread-local state (style context, computed-style cache), so
// the active theme lives there too. Two apps on two threads (for example
// parallel `run_test`s) therefore never see each other's theme switches or
// cache invalidations.

struct Registry {
    themes: HashMap<String, NamedTheme>,
}

/// The active theme of the current (UI) thread.
#[derive(Default)]
struct ActiveTheme {
    /// Name of the active theme, or `None` for the default (`textual-dark`)
    /// resolution path in `style.rs`.
    name: Option<String>,
    /// Generated token map for the active theme (empty when default is active).
    tokens: HashMap<String, Color>,
    /// Text-style variables of the active theme (`textual-dark` when the
    /// default path is active). `None` until first read after a change, then
    /// filled lazily from the catalog (see [`active_text_style`]).
    text_styles: Option<HashMap<String, String>>,
    /// Counter bumped every time the active design-token map changes (theme
    /// switch, or re-generation of the active theme's tokens). The computed
    /// style cache reads this so a theme change invalidates cached `$token`
    /// colours: the Rust analogue of Python `App._invalidate_css` driven by
    /// `_watch_theme`.
    generation: u64,
}

thread_local! {
    static ACTIVE_THEME: RefCell<ActiveTheme> = RefCell::new(ActiveTheme::default());
}

/// Current active-theme generation of this thread. Bumped by
/// [`set_active_theme`] / [`register_theme`] whenever the resolved token map
/// changes.
pub(crate) fn theme_generation() -> u64 {
    ACTIVE_THEME.with(|active| active.borrow().generation)
}

/// Install a new active theme on this thread and bump the generation.
fn install_active(
    name: Option<String>,
    tokens: HashMap<String, Color>,
    text_styles: Option<HashMap<String, String>>,
) {
    ACTIVE_THEME.with(|active| {
        let mut active = active.borrow_mut();
        active.name = name;
        active.tokens = tokens;
        active.text_styles = text_styles;
        active.generation = active.generation.wrapping_add(1);
    });
}

fn active_name() -> Option<String> {
    ACTIVE_THEME.with(|active| active.borrow().name.clone())
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| {
        let mut themes = HashMap::new();
        for theme in builtin_themes() {
            themes.insert(theme.name.clone(), theme);
        }
        Mutex::new(Registry { themes })
    })
}

/// Register (or replace) a named theme.
///
/// If the replaced theme is active on the calling thread, its tokens are
/// regenerated there.
pub fn register_theme(theme: NamedTheme) {
    let name = theme.name.clone();
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .themes
        .insert(name.clone(), theme.clone());
    let active = active_name();
    if active.as_deref() == Some(name.as_str()) {
        let text_styles = theme.generate_text_styles();
        install_active(Some(name), theme.generate(), Some(text_styles));
    } else if active.is_none() && name == "textual-dark" {
        // The default color path keeps its hand-tuned table; only the
        // text-style variables follow the replaced theme.
        ACTIVE_THEME.with(|active| {
            let mut active = active.borrow_mut();
            active.text_styles = None;
            active.generation = active.generation.wrapping_add(1);
        });
    }
}

/// Names of all registered themes, sorted.
pub fn available_theme_names() -> Vec<String> {
    let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut names: Vec<String> = reg.themes.keys().cloned().collect();
    names.sort();
    names
}

/// Look up a registered theme by name.
pub fn get_theme(name: &str) -> Option<NamedTheme> {
    let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.themes.get(name).cloned()
}

/// The theme active on the calling thread (`textual-dark` if the default path
/// is in use).
pub fn active_theme_name() -> String {
    active_name().unwrap_or_else(|| "textual-dark".to_string())
}

/// Activate a named theme on the calling (UI) thread. Returns `false` if no
/// such theme is registered.
///
/// When the activated theme is the default `textual-dark`, the override is
/// cleared so the hand-tuned static path in `style.rs` is used (preserving
/// the calibrated goldens).
pub fn set_active_theme(name: &str) -> bool {
    let Some(theme) = get_theme(name) else {
        return false;
    };
    // No-op if already active (don't churn the token map / generation).
    let current = active_name();
    let already_active = if name == "textual-dark" {
        current.is_none()
    } else {
        current.as_deref() == Some(name)
    };
    if already_active {
        return true;
    }
    if name == "textual-dark" {
        install_active(None, HashMap::new(), None);
    } else {
        // Generate outside any borrow: generation parses colours, which may
        // consult the active token map.
        let tokens = theme.generate();
        let text_styles = theme.generate_text_styles();
        install_active(Some(name.to_string()), tokens, Some(text_styles));
    }
    true
}

/// The active theme's value for a text-style variable (`name` without the
/// `$`, e.g. `button-focus-text-style`), such as `"b reverse"` or `"none"`.
pub(crate) fn active_text_style(name: &str) -> Option<String> {
    let cached = ACTIVE_THEME.with(|active| {
        active
            .borrow()
            .text_styles
            .as_ref()
            .map(|styles| styles.get(name).cloned())
    });
    if let Some(value) = cached {
        return value;
    }
    // Default path: the text styles of the catalog's `textual-dark`.
    // Generated outside any borrow of the thread-local.
    let styles = get_theme("textual-dark")
        .map(|theme| theme.generate_text_styles())
        .unwrap_or_default();
    let value = styles.get(name).cloned();
    ACTIVE_THEME.with(|active| active.borrow_mut().text_styles = Some(styles));
    value
}

/// Resolve a design token (e.g. `primary`, `text-error`) against the active
/// non-default theme. Returns `None` when the default path should be used.
pub(crate) fn active_token(name: &str) -> Option<Color> {
    ACTIVE_THEME.with(|active| {
        let active = active.borrow();
        active.name.as_ref()?;
        if let Some(color) = active.tokens.get(name).copied() {
            return Some(color);
        }
        // Derived `-muted` for any base color not pre-generated.
        if let Some(base) = name.strip_suffix("-muted") {
            if let (Some(c), Some(bg)) = (
                active.tokens.get(base).copied(),
                active.tokens.get("background").copied(),
            ) {
                return Some(blend_interp(c, bg, 0.7));
            }
        }
        // Active theme present but token unknown: don't fall back to the dark
        // static table (which would mix two themes). `$text`/`$text-muted` etc.
        // resolve through the `auto NN%` path in `style.rs`, which is
        // theme-independent (alpha-only), so a miss here is expected only for
        // the handful of `auto` tokens and is handled there.
        None
    })
}

// ---------------------------------------------------------------------------
// BUILTIN_THEMES — exact port of Python textual/theme.py
// ---------------------------------------------------------------------------

fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The built-in named themes, ported exactly from Python `BUILTIN_THEMES`.
pub fn builtin_themes() -> Vec<NamedTheme> {
    let mut out = Vec::new();

    out.push({
        let mut t = NamedTheme::builder("textual-dark", "#0178D4");
        t.secondary = Some("#004578".into());
        t.accent = Some("#ffa62b".into());
        t.warning = Some("#ffa62b".into());
        t.error = Some("#ba3c5b".into());
        t.success = Some("#4EBF71".into());
        t.foreground = Some("#e0e0e0".into());
        t
    });

    out.push({
        let mut t = NamedTheme::builder("textual-light", "#004578");
        t.secondary = Some("#0178D4".into());
        t.accent = Some("#ffa62b".into());
        t.warning = Some("#ffa62b".into());
        t.error = Some("#ba3c5b".into());
        t.success = Some("#4EBF71".into());
        t.surface = Some("#D8D8D8".into());
        t.panel = Some("#D0D0D0".into());
        t.background = Some("#E0E0E0".into());
        t.dark = false;
        t.variables = vars(&[("footer-key-foreground", "#0178D4")]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("nord", "#88C0D0");
        t.secondary = Some("#81A1C1".into());
        t.accent = Some("#B48EAD".into());
        t.foreground = Some("#D8DEE9".into());
        t.background = Some("#2E3440".into());
        t.success = Some("#A3BE8C".into());
        t.warning = Some("#EBCB8B".into());
        t.error = Some("#BF616A".into());
        t.surface = Some("#3B4252".into());
        t.panel = Some("#434C5E".into());
        t.variables = vars(&[
            ("block-cursor-background", "#88C0D0"),
            ("block-cursor-foreground", "#2E3440"),
            ("block-cursor-text-style", "none"),
            ("footer-key-foreground", "#88C0D0"),
            ("input-selection-background", "#81a1c1 35%"),
            ("button-color-foreground", "#2E3440"),
            ("button-focus-text-style", "reverse"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("gruvbox", "#85A598");
        t.secondary = Some("#A89A85".into());
        t.warning = Some("#fe8019".into());
        t.error = Some("#fb4934".into());
        t.success = Some("#b8bb26".into());
        t.accent = Some("#fabd2f".into());
        t.foreground = Some("#fbf1c7".into());
        t.background = Some("#282828".into());
        t.surface = Some("#3c3836".into());
        t.panel = Some("#504945".into());
        t.variables = vars(&[
            ("block-cursor-foreground", "#fbf1c7"),
            ("input-selection-background", "#689d6a40"),
            ("button-color-foreground", "#282828"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("catppuccin-mocha", "#F5C2E7");
        t.secondary = Some("#cba6f7".into());
        t.warning = Some("#FAE3B0".into());
        t.error = Some("#F28FAD".into());
        t.success = Some("#ABE9B3".into());
        t.accent = Some("#fab387".into());
        t.foreground = Some("#cdd6f4".into());
        t.background = Some("#181825".into());
        t.surface = Some("#313244".into());
        t.panel = Some("#45475a".into());
        t.variables = vars(&[
            ("input-cursor-foreground", "#11111b"),
            ("input-cursor-background", "#f5e0dc"),
            ("input-selection-background", "#9399b2 30%"),
            ("border", "#b4befe"),
            ("border-blurred", "#585b70"),
            ("footer-background", "#45475a"),
            ("block-cursor-foreground", "#1e1e2e"),
            ("block-cursor-text-style", "none"),
            ("button-color-foreground", "#181825"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("dracula", "#BD93F9");
        t.secondary = Some("#6272A4".into());
        t.warning = Some("#FFB86C".into());
        t.error = Some("#FF5555".into());
        t.success = Some("#50FA7B".into());
        t.accent = Some("#FF79C6".into());
        t.background = Some("#282A36".into());
        t.surface = Some("#2B2E3B".into());
        t.panel = Some("#313442".into());
        t.foreground = Some("#F8F8F2".into());
        t.variables = vars(&[("button-color-foreground", "#282A36")]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("tokyo-night", "#BB9AF7");
        t.secondary = Some("#7AA2F7".into());
        t.warning = Some("#E0AF68".into());
        t.error = Some("#F7768E".into());
        t.success = Some("#9ECE6A".into());
        t.accent = Some("#FF9E64".into());
        t.foreground = Some("#a9b1d6".into());
        t.background = Some("#1A1B26".into());
        t.surface = Some("#24283B".into());
        t.panel = Some("#414868".into());
        t.variables = vars(&[("button-color-foreground", "#24283B")]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("monokai", "#AE81FF");
        t.secondary = Some("#F92672".into());
        t.accent = Some("#66D9EF".into());
        t.warning = Some("#FD971F".into());
        t.error = Some("#F92672".into());
        t.success = Some("#A6E22E".into());
        t.foreground = Some("#d6d6d6".into());
        t.background = Some("#272822".into());
        t.surface = Some("#2e2e2e".into());
        t.panel = Some("#3E3D32".into());
        t.variables = vars(&[
            ("foreground-muted", "#797979"),
            ("input-selection-background", "#575b6190"),
            ("button-color-foreground", "#272822"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("flexoki", "#205EA6");
        t.secondary = Some("#24837B".into());
        t.warning = Some("#AD8301".into());
        t.error = Some("#AF3029".into());
        t.success = Some("#66800B".into());
        t.accent = Some("#9B76C8".into());
        t.background = Some("#100F0F".into());
        t.surface = Some("#1C1B1A".into());
        t.panel = Some("#282726".into());
        t.foreground = Some("#FFFCF0".into());
        t.variables = vars(&[
            ("input-cursor-foreground", "#5E409D"),
            ("input-cursor-background", "#FFFCF0"),
            ("input-selection-background", "#6F6E69 35%"),
            ("button-color-foreground", "#FFFCF0"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("catppuccin-latte", "#8839EF");
        t.secondary = Some("#DC8A78".into());
        t.warning = Some("#DF8E1D".into());
        t.error = Some("#D20F39".into());
        t.success = Some("#40A02B".into());
        t.accent = Some("#FE640B".into());
        t.foreground = Some("#4C4F69".into());
        t.background = Some("#EFF1F5".into());
        t.surface = Some("#E6E9EF".into());
        t.panel = Some("#CCD0DA".into());
        t.dark = false;
        t.variables = vars(&[("button-color-foreground", "#EFF1F5")]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("catppuccin-frappe", "#CA9EE6");
        t.secondary = Some("#EF9F76".into());
        t.warning = Some("#E5C890".into());
        t.error = Some("#E78284".into());
        t.success = Some("#A6D189".into());
        t.accent = Some("#F4B8E4".into());
        t.foreground = Some("#C6D0F5".into());
        t.background = Some("#303446".into());
        t.surface = Some("#414559".into());
        t.panel = Some("#51576D".into());
        t.dark = true;
        t.variables = vars(&[
            ("input-cursor-foreground", "#232634"),
            ("input-cursor-background", "#F2D5CF"),
            ("input-selection-background", "#949CBB 30%"),
            ("border", "#BABBF1"),
            ("border-blurred", "#838BA7"),
            ("footer-background", "#51576D"),
            ("block-cursor-foreground", "#292C3C"),
            ("block-cursor-text-style", "none"),
            ("button-color-foreground", "#303446"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("catppuccin-macchiato", "#C6A0F6");
        t.secondary = Some("#F5A97F".into());
        t.warning = Some("#EED49F".into());
        t.error = Some("#ED8796".into());
        t.success = Some("#A6DA95".into());
        t.accent = Some("#F5BDE6".into());
        t.foreground = Some("#CAD3F5".into());
        t.background = Some("#24273A".into());
        t.surface = Some("#363A4F".into());
        t.panel = Some("#494D64".into());
        t.dark = true;
        t.variables = vars(&[
            ("input-cursor-foreground", "#181926"),
            ("input-cursor-background", "#F4DBD6"),
            ("input-selection-background", "#838BA7 30%"),
            ("border", "#B7BDF8"),
            ("border-blurred", "#737994"),
            ("footer-background", "#494D64"),
            ("block-cursor-foreground", "#1E2030"),
            ("block-cursor-text-style", "none"),
            ("button-color-foreground", "#24273A"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("solarized-light", "#268bd2");
        t.secondary = Some("#2aa198".into());
        t.warning = Some("#cb4b16".into());
        t.error = Some("#dc322f".into());
        t.success = Some("#859900".into());
        t.accent = Some("#6c71c4".into());
        t.foreground = Some("#586e75".into());
        t.background = Some("#fdf6e3".into());
        t.surface = Some("#eee8d5".into());
        t.panel = Some("#eee8d5".into());
        t.dark = false;
        t.variables = vars(&[
            ("button-color-foreground", "#fdf6e3"),
            ("footer-background", "#268bd2"),
            ("footer-key-foreground", "#fdf6e3"),
            ("footer-description-foreground", "#fdf6e3"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("solarized-dark", "#268bd2");
        t.secondary = Some("#2aa198".into());
        t.warning = Some("#cb4b16".into());
        t.error = Some("#dc322f".into());
        t.success = Some("#859900".into());
        t.accent = Some("#6c71c4".into());
        t.background = Some("#002b36".into());
        t.surface = Some("#073642".into());
        t.panel = Some("#073642".into());
        t.foreground = Some("#839496".into());
        t.dark = true;
        t.variables = vars(&[
            ("button-color-foreground", "#fdf6e3"),
            ("footer-background", "#268bd2"),
            ("footer-key-foreground", "#fdf6e3"),
            ("footer-description-foreground", "#fdf6e3"),
            ("input-selection-background", "#073642"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("rose-pine", "#c4a7e7");
        t.secondary = Some("#31748f".into());
        t.warning = Some("#f6c177".into());
        t.error = Some("#eb6f92".into());
        t.success = Some("#9ccfd8".into());
        t.accent = Some("#ebbcba".into());
        t.foreground = Some("#e0def4".into());
        t.background = Some("#191724".into());
        t.surface = Some("#1f1d2e".into());
        t.panel = Some("#26233a".into());
        t.dark = true;
        t.variables = vars(&[
            ("input-cursor-background", "#f4ede8"),
            ("input-selection-background", "#403d52"),
            ("border", "#524f67"),
            ("border-blurred", "#6e6a86"),
            ("footer-background", "#26233a"),
            ("block-cursor-foreground", "#191724"),
            ("block-cursor-text-style", "none"),
            ("block-cursor-background", "#c4a7e7"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("rose-pine-moon", "#c4a7e7");
        t.secondary = Some("#3e8fb0".into());
        t.warning = Some("#f6c177".into());
        t.error = Some("#eb6f92".into());
        t.success = Some("#9ccfd8".into());
        t.accent = Some("#ea9a97".into());
        t.foreground = Some("#e0def4".into());
        t.background = Some("#232136".into());
        t.surface = Some("#2a273f".into());
        t.panel = Some("#393552".into());
        t.dark = true;
        t.variables = vars(&[
            ("input-cursor-background", "#f4ede8"),
            ("input-selection-background", "#44415a"),
            ("border", "#56526e"),
            ("border-blurred", "#6e6a86"),
            ("footer-background", "#393552"),
            ("block-cursor-foreground", "#232136"),
            ("block-cursor-text-style", "none"),
            ("block-cursor-background", "#c4a7e7"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("rose-pine-dawn", "#907aa9");
        t.secondary = Some("#286983".into());
        t.warning = Some("#ea9d34".into());
        t.error = Some("#b4637a".into());
        t.success = Some("#56949f".into());
        t.accent = Some("#d7827e".into());
        t.foreground = Some("#575279".into());
        t.background = Some("#faf4ed".into());
        t.surface = Some("#fffaf3".into());
        t.panel = Some("#f2e9e1".into());
        t.dark = false;
        t.variables = vars(&[
            ("input-cursor-background", "#575279"),
            ("input-selection-background", "#dfdad9"),
            ("border", "#cecacd"),
            ("border-blurred", "#9893a5"),
            ("footer-background", "#f2e9e1"),
            ("block-cursor-foreground", "#faf4ed"),
            ("block-cursor-text-style", "none"),
            ("block-cursor-background", "#575279"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("atom-one-dark", "#61AFEF");
        t.secondary = Some("#C678DD".into());
        t.warning = Some("#DEB25B".into());
        t.error = Some("#F06262".into());
        t.success = Some("#62F062".into());
        t.accent = Some("#A378C2".into());
        t.foreground = Some("#ABB2BF".into());
        t.background = Some("#282C34".into());
        t.surface = Some("#3B414D".into());
        t.panel = Some("#4F5666".into());
        t.dark = true;
        t
    });

    out.push({
        let mut t = NamedTheme::builder("atom-one-light", "#4078F2");
        t.secondary = Some("#A626A4".into());
        t.warning = Some("#D8D938".into());
        t.error = Some("#F23F3F".into());
        t.success = Some("#6CF23F".into());
        t.accent = Some("#bf9232".into());
        t.foreground = Some("#383A42".into());
        t.background = Some("#FAFAFA".into());
        t.surface = Some("#E0E0E0".into());
        t.panel = Some("#CCCCCC".into());
        t.dark = false;
        t
    });

    out.push({
        let mut t = NamedTheme::builder("ansi-dark", "ansi_blue");
        t.ansi = true;
        t.secondary = Some("ansi_cyan".into());
        t.warning = Some("ansi_yellow".into());
        t.error = Some("ansi_red".into());
        t.success = Some("ansi_green".into());
        t.accent = Some("ansi_green".into());
        t.foreground = Some("ansi_default".into());
        t.background = Some("ansi_default".into());
        t.surface = Some("ansi_default".into());
        t.panel = Some("ansi_default".into());
        t.boost = Some("ansi_default".into());
        t.dark = true;
        t.variables = vars(&[
            ("ansi-background", "ansi_black"),
            ("ansi-foreground", "ansi_white"),
            ("border-blurred", "ansi_black"),
            ("block-cursor-foreground", "ansi_black"),
            ("block-cursor-background", "ansi_white"),
            ("input-cursor-background", "ansi_black"),
            ("input-cursor-foreground", "ansi_bright_white"),
            ("input-cursor-text-style", "none"),
            ("input-selection-background", "ansi_bright_blue"),
            ("input-selection-foreground", "ansi_black"),
            ("screen-selection-background", "ansi_bright_blue"),
            ("screen-selection-foreground", "ansi_black"),
        ]);
        t
    });

    out.push({
        let mut t = NamedTheme::builder("ansi-light", "ansi_blue");
        t.ansi = true;
        t.secondary = Some("ansi_cyan".into());
        t.warning = Some("ansi_bright_red".into());
        t.error = Some("ansi_red".into());
        t.success = Some("ansi_green".into());
        t.accent = Some("ansi_magenta".into());
        t.foreground = Some("ansi_default".into());
        t.background = Some("ansi_default".into());
        t.surface = Some("ansi_default".into());
        t.panel = Some("ansi_default".into());
        t.boost = Some("ansi_default".into());
        t.dark = false;
        t.variables = vars(&[
            ("border", "ansi_blue"),
            ("border-blurred", "ansi_white"),
            ("block-cursor-foreground", "ansi_bright_white"),
            ("block-cursor-background", "ansi_blue"),
            ("ansi-background", "ansi_white"),
            ("ansi-foreground", "ansi_black"),
            ("input-cursor-background", "ansi_bright_white"),
            ("input-cursor-foreground", "ansi_black"),
            ("input-cursor-text-style", "reverse"),
            ("input-selection-background", "ansi_cyan"),
            ("input-selection-foreground", "ansi_white"),
            ("scrollbar", "ansi_bright_blue"),
            ("scrollbar-hover", "ansi_blue"),
            ("scrollbar-active", "ansi_blue"),
            ("scrollbar-background", "ansi_white"),
            ("scrollbar-corner-color", "ansi_default"),
            ("scrollbar-background-hover", "ansi_white"),
            ("scrollbar-background-active", "ansi_white"),
            ("block-hover-background", "ansi_white"),
            ("screen-selection-background", "ansi_cyan"),
            ("screen-selection-foreground", "ansi_bright_white"),
        ]);
        t
    });

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_theme_variables_override_generate_ansi_colors() {
        // Python `ansi-dark` / `ansi-light` `variables`, applied by
        // `_generate_ansi`'s `colors.update(self.variables)`.
        let dark = get_theme("ansi-dark").unwrap().generate();
        assert_eq!(dark["block-cursor-background"], Color::ansi_standard(7));
        assert_eq!(dark["block-cursor-foreground"], Color::ansi_standard(0));
        assert_eq!(dark["input-selection-background"], Color::ansi_standard(12));
        assert_eq!(dark["screen-selection-foreground"], Color::ansi_standard(0));
        // Not overridden: `_generate_ansi`'s own value.
        assert_eq!(dark["border"], Color::ansi_standard(5));

        let light = get_theme("ansi-light").unwrap().generate();
        assert_eq!(light["border"], Color::ansi_standard(4));
        assert_eq!(light["border-blurred"], Color::ansi_standard(7));
        assert_eq!(light["scrollbar"], Color::ansi_standard(12));
        assert_eq!(light["scrollbar-background"], Color::ansi_standard(7));
        assert_eq!(light["block-hover-background"], Color::ansi_standard(7));
        assert_eq!(light["screen-selection-foreground"], Color::ansi_standard(15));
    }

    fn text_style(theme: &str, name: &str) -> String {
        get_theme(theme).unwrap().generate_text_styles()[name].clone()
    }

    #[test]
    fn ansi_themes_use_generate_ansi_text_styles() {
        // Python `_generate_ansi` text-style entries, then `Theme.variables`.
        assert_eq!(text_style("ansi-dark", "button-focus-text-style"), "b reverse");
        assert_eq!(text_style("ansi-dark", "block-cursor-text-style"), "bold");
        assert_eq!(text_style("ansi-dark", "link-style-hover"), "not underline");
        assert_eq!(text_style("ansi-dark", "markdown-h3-text-style"), "none");
        assert_eq!(text_style("ansi-dark", "markdown-h4-text-style"), "bold");
        assert_eq!(text_style("ansi-dark", "markdown-h6-text-style"), "underline");
        // `ansi-dark` overrides the `_generate_ansi` "reverse" with "none";
        // `ansi-light` sets "reverse" explicitly.
        assert_eq!(text_style("ansi-dark", "input-cursor-text-style"), "none");
        assert_eq!(text_style("ansi-light", "input-cursor-text-style"), "reverse");
    }

    #[test]
    fn theme_variables_override_text_style_defaults() {
        // nord: `block-cursor-text-style: none`, `button-focus-text-style: reverse`.
        assert_eq!(text_style("nord", "block-cursor-text-style"), "none");
        assert_eq!(text_style("nord", "button-focus-text-style"), "reverse");
        assert_eq!(text_style("textual-dark", "block-cursor-text-style"), "bold");
        assert_eq!(text_style("textual-dark", "button-focus-text-style"), "b reverse");
        assert_eq!(text_style("textual-dark", "input-cursor-text-style"), "none");
    }

    #[test]
    fn all_builtins_registered() {
        let names = available_theme_names();
        for expected in [
            "textual-dark",
            "textual-light",
            "nord",
            "gruvbox",
            "tokyo-night",
            "solarized-light",
            "dracula",
            "monokai",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "missing builtin theme {expected}"
            );
        }
    }

    fn rgb_of(t: &HashMap<String, Color>, key: &str) -> (u8, u8, u8) {
        let c = t.get(key).unwrap_or_else(|| panic!("missing token {key}"));
        (c.r, c.g, c.b)
    }

    fn hexrgb(s: &str) -> (u8, u8, u8) {
        let c = Color::parse(s).unwrap();
        (c.r, c.g, c.b)
    }

    #[test]
    fn nord_generated_tokens_match_python() {
        // Exact values from Python `ColorSystem.generate()` for the nord theme
        // (computed from textual/design.py). These exercise base copy, derived
        // muted/text/shade tokens, and theme-variable overrides.
        let tokens = get_theme("nord").unwrap().generate();
        assert_eq!(rgb_of(&tokens, "primary"), hexrgb("#88C0D0"));
        assert_eq!(rgb_of(&tokens, "background"), hexrgb("#2E3440"));
        assert_eq!(rgb_of(&tokens, "foreground"), hexrgb("#D8DEE9"));
        assert_eq!(rgb_of(&tokens, "panel"), hexrgb("#434C5E"));
        assert_eq!(rgb_of(&tokens, "primary-muted"), hexrgb("#495E6B"));
        assert_eq!(rgb_of(&tokens, "error-muted"), hexrgb("#59414C"));
        assert_eq!(rgb_of(&tokens, "text-error"), hexrgb("#D4969C"));
        assert_eq!(rgb_of(&tokens, "primary-lighten-1"), hexrgb("#9CD4E5"));
        assert_eq!(rgb_of(&tokens, "surface-active"), hexrgb("#484F60"));
        assert_eq!(rgb_of(&tokens, "scrollbar"), hexrgb("#48626F"));
        // Variable override.
        assert_eq!(rgb_of(&tokens, "footer-key-foreground"), hexrgb("#88C0D0"));
    }

    #[test]
    fn solarized_light_generated_tokens_match_python() {
        let tokens = get_theme("solarized-light").unwrap().generate();
        assert_eq!(rgb_of(&tokens, "primary"), hexrgb("#268BD2"));
        assert_eq!(rgb_of(&tokens, "background"), hexrgb("#FDF6E3"));
        assert_eq!(rgb_of(&tokens, "foreground"), hexrgb("#586E75"));
        assert_eq!(rgb_of(&tokens, "text-error"), hexrgb("#91211F"));
        assert_eq!(rgb_of(&tokens, "error-muted"), hexrgb("#F3BBAD"));
        // Variable overrides.
        assert_eq!(rgb_of(&tokens, "footer-background"), hexrgb("#268bd2"));
        assert_eq!(rgb_of(&tokens, "footer-key-foreground"), hexrgb("#fdf6e3"));
    }

    /// The active theme is per UI thread: switching it on one thread (one app)
    /// neither re-colours `$tokens` nor bumps the style-cache generation on
    /// another thread running its own app. Before, a parallel test switching
    /// themes made unrelated tests' `$primary` resolve to the wrong theme and
    /// invalidated their frozen style captures.
    #[test]
    fn active_theme_is_scoped_to_the_calling_thread() {
        let primary = || {
            crate::style::parse_color_like("$primary")
                .map(|c| (c.r, c.g, c.b))
                .expect("$primary resolves")
        };
        let default_primary = std::thread::spawn(primary).join().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let switcher = {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                assert!(set_active_theme("nord"));
                barrier.wait(); // theme switched
                barrier.wait(); // observer checked
                let switched = primary();
                assert!(set_active_theme("textual-dark"));
                switched
            })
        };
        let observer = {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                let generation = theme_generation();
                barrier.wait();
                let seen = (primary(), active_theme_name(), theme_generation());
                barrier.wait();
                (seen, generation)
            })
        };
        let switched = switcher.join().unwrap();
        let ((observed, name, generation_after), generation_before) = observer.join().unwrap();
        assert_ne!(switched, default_primary, "nord re-colours its own thread");
        assert_eq!(observed, default_primary, "other thread keeps its theme");
        assert_eq!(name, "textual-dark");
        assert_eq!(generation_after, generation_before);
    }

    /// Text-style variables follow the same per-thread scoping as tokens:
    /// nord's `block-cursor-text-style: none` applies only on the thread that
    /// switched to nord, and switching back restores the default value.
    #[test]
    fn active_text_styles_are_scoped_to_the_calling_thread() {
        let style = || active_text_style("block-cursor-text-style");
        let default_style = std::thread::spawn(style).join().unwrap();
        assert_eq!(default_style.as_deref(), Some("bold"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let switcher = {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                assert!(set_active_theme("nord"));
                barrier.wait(); // theme switched
                barrier.wait(); // observer checked
                let switched = style();
                assert!(set_active_theme("textual-dark"));
                (switched, style())
            })
        };
        let observer = {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let seen = style();
                barrier.wait();
                seen
            })
        };
        let (switched, restored) = switcher.join().unwrap();
        assert_eq!(switched.as_deref(), Some("none"));
        assert_eq!(restored, default_style);
        assert_eq!(observer.join().unwrap(), default_style);
    }
}
