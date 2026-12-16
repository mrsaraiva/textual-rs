use rich_rs::{Console, ConsoleOptions, Renderable, Segments};

use crate::style::color_from_simple;

/// Renderable that blends text foreground into background by opacity.
///
/// Rust counterpart to Python Textual `renderables/text_opacity.py`.
#[derive(Debug, Clone)]
pub struct TextOpacity<R> {
    renderable: R,
    opacity: f32,
}

impl<R> TextOpacity<R> {
    pub fn new(renderable: R, opacity: f32) -> Self {
        Self {
            renderable,
            opacity: opacity.clamp(0.0, 1.0),
        }
    }

    pub fn from_percent(renderable: R, opacity_percent: u8) -> Self {
        Self::new(renderable, (opacity_percent as f32 / 100.0).clamp(0.0, 1.0))
    }

    pub fn process_segments(segments: Segments, opacity: f32) -> Segments {
        Self::process_segments_with_native_ansi(segments, opacity, false)
    }

    /// Whether native-ANSI text opacity sets `dim` (Python 8.2.7,
    /// `TextOpacity.process_segments(native_ansi=True)`): without RGB the real
    /// blend is unknowable, so opacity of 50% or less becomes the terminal
    /// `dim` attribute and anything above leaves the text untouched.
    pub fn native_ansi_dims(opacity: f32) -> bool {
        opacity <= 0.5
    }

    /// [`TextOpacity::process_segments`] with Python's `native_ansi` flag.
    ///
    /// With `native_ansi`, a segment whose background is the terminal default
    /// (`SimpleColor::Default`) keeps its colors (no RGB blend) and gains `dim`
    /// when it has a foreground and `opacity <= 0.5`. Every other segment, and
    /// the `opacity == 0` case, behaves exactly as without the flag.
    pub fn process_segments_with_native_ansi(
        segments: Segments,
        opacity: f32,
        native_ansi: bool,
    ) -> Segments {
        let opacity = opacity.clamp(0.0, 1.0);
        if (opacity - 1.0).abs() < f32::EPSILON {
            return segments;
        }

        segments
            .into_iter()
            .map(|mut seg| {
                if seg.control.is_some() {
                    return seg;
                }

                let style = seg.style.unwrap_or_else(rich_rs::Style::new);
                if opacity <= 0.0 {
                    let invisible_style = rich_rs::Style::from_color(None, style.bgcolor);
                    seg.text = " ".repeat(rich_rs::cell_len(seg.text.as_ref())).into();
                    seg.style = Some(invisible_style);
                    return seg;
                }

                if native_ansi && matches!(style.bgcolor, Some(rich_rs::SimpleColor::Default)) {
                    if style.color.is_some() && Self::native_ansi_dims(opacity) {
                        seg.style = Some(style.with_dim(true));
                    }
                    return seg;
                }

                let Some(fg_simple) = style.color else {
                    return seg;
                };
                let Some(bg_simple) = style.bgcolor else {
                    return seg;
                };

                let fg = color_from_simple(fg_simple);
                let bg = color_from_simple(bg_simple);
                let blended = Self::blend_foreground_over_background(fg, bg, opacity);
                seg.style = Some(style.with_color(blended.to_simple_opaque()));
                seg
            })
            .collect()
    }

    pub fn apply_alpha(color: crate::style::Color, opacity: f32) -> crate::style::Color {
        // Python `Color.multiply_alpha`: `a * opacity`, kept as a float.
        color.with_alpha(color.a * opacity.clamp(0.0, 1.0))
    }

    pub fn blend_foreground_over_background(
        foreground: crate::style::Color,
        background: crate::style::Color,
        opacity: f32,
    ) -> crate::style::Color {
        Self::apply_alpha(foreground, opacity).flatten_over(background)
    }
}

impl<R: Renderable> Renderable for TextOpacity<R> {
    fn render(&self, console: &Console, options: &ConsoleOptions) -> Segments {
        let rendered = self.renderable.render(console, options);
        Self::process_segments(rendered, self.opacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rich_rs::Segment;

    #[derive(Debug, Clone)]
    struct Sample;

    impl Renderable for Sample {
        fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
            let style = rich_rs::Style::new()
                .with_bgcolor(rich_rs::SimpleColor::Rgb { r: 0, g: 0, b: 0 })
                .with_color(rich_rs::SimpleColor::Rgb {
                    r: 255,
                    g: 255,
                    b: 255,
                });
            vec![Segment::styled("X", style)].into()
        }
    }

    #[test]
    fn text_opacity_zero_hides_text() {
        let wrapped = TextOpacity::new(Sample, 0.0);
        let console = Console::new();
        let options = ConsoleOptions {
            size: (1, 1),
            max_width: 1,
            ..Default::default()
        };
        let rendered = wrapped.render(&console, &options);
        let first = rendered.iter().next().expect("segment");
        assert_eq!(first.text.as_ref(), " ");
    }

    #[test]
    fn text_opacity_blends_fg_to_bg() {
        let wrapped = TextOpacity::new(Sample, 0.5);
        let console = Console::new();
        let options = ConsoleOptions {
            size: (1, 1),
            max_width: 1,
            ..Default::default()
        };
        let rendered = wrapped.render(&console, &options);
        let fg = rendered
            .iter()
            .next()
            .and_then(|seg| seg.style)
            .and_then(|s| s.color)
            .expect("fg");
        let fg = color_from_simple(fg);
        assert!(fg.r >= 120 && fg.r <= 136);
        assert_eq!(fg.g, fg.r);
        assert_eq!(fg.b, fg.r);
    }

    fn default_bg_segment(color: Option<rich_rs::SimpleColor>) -> Segments {
        let mut style = rich_rs::Style::new().with_bgcolor(rich_rs::SimpleColor::Default);
        style.color = color;
        vec![Segment::styled("X", style)].into()
    }

    fn only_style(segments: Segments) -> rich_rs::Style {
        segments
            .iter()
            .next()
            .and_then(|seg| seg.style)
            .expect("styled segment")
    }

    // Python 8.2.7 `test_text_opacity_native_ansi`: on the terminal-default
    // background, opacity <= 50% sets `dim` and above it leaves the text alone;
    // neither case may produce RGB colors.
    #[test]
    fn native_ansi_opacity_dims_at_or_below_half_without_rgb() {
        let red = rich_rs::SimpleColor::Standard(1);
        for (opacity, dims) in [
            (0.1, true),
            (0.3, true),
            (0.5, true),
            (0.6, false),
            (0.9, false),
        ] {
            let out = only_style(TextOpacity::<()>::process_segments_with_native_ansi(
                default_bg_segment(Some(red)),
                opacity,
                true,
            ));
            assert_eq!(
                out.color,
                Some(red),
                "opacity {opacity}: fg must stay native"
            );
            assert_eq!(
                out.bgcolor,
                Some(rich_rs::SimpleColor::Default),
                "opacity {opacity}: bg must stay terminal default"
            );
            assert_eq!(out.dim == Some(true), dims, "opacity {opacity}: dim");
        }
    }

    #[test]
    fn native_ansi_opacity_without_foreground_does_not_dim() {
        let out = only_style(TextOpacity::<()>::process_segments_with_native_ansi(
            default_bg_segment(None),
            0.3,
            true,
        ));
        assert_eq!(out.dim, None);
        assert_eq!(out.color, None);
    }

    #[test]
    fn native_ansi_opacity_still_blends_over_explicit_rgb_background() {
        // Only the terminal-default background is special-cased; a painted
        // background keeps the RGB blend (Python falls through to the
        // truecolor branch).
        let segments: Segments = vec![Segment::styled(
            "X",
            rich_rs::Style::new()
                .with_bgcolor(rich_rs::SimpleColor::Rgb { r: 0, g: 0, b: 0 })
                .with_color(rich_rs::SimpleColor::Rgb {
                    r: 200,
                    g: 100,
                    b: 50,
                }),
        )]
        .into();
        let native = only_style(TextOpacity::<()>::process_segments_with_native_ansi(
            segments.clone(),
            0.5,
            true,
        ));
        let truecolor = only_style(TextOpacity::<()>::process_segments(segments, 0.5));
        assert_eq!(native, truecolor);
        assert_eq!(native.dim, None);
    }

    #[test]
    fn opacity_on_default_background_blends_when_not_native() {
        // Without the flag the default-background special case is off:
        // behavior is exactly the pre-8.2.7 `process_segments`.
        let segments = default_bg_segment(Some(rich_rs::SimpleColor::Standard(1)));
        let plain = only_style(TextOpacity::<()>::process_segments(segments.clone(), 0.3));
        let flagged = only_style(TextOpacity::<()>::process_segments_with_native_ansi(
            segments, 0.3, false,
        ));
        assert_eq!(plain, flagged);
        assert_eq!(plain.dim, None);
    }
}
