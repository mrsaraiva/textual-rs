use rich_rs::Console;
use textual::css::set_style_context;
use textual::prelude::*;
use textual::runtime::{build_widget_tree_from_root, render_tree_to_frame_with_stylesheet};
use textual::style::AutoColor;
use textual::style::parse_color_like;
use textual::widgets::WidgetRenderable;

fn render_with_sheet(
    root: &mut dyn Widget,
    width: usize,
    height: usize,
    stylesheet: StyleSheet,
) -> textual::render::FrameBuffer {
    let console = Console::new();
    if let Some(mut tree) = build_widget_tree_from_root(root) {
        render_tree_to_frame_with_stylesheet(&mut tree, root, &console, width, height, stylesheet)
    } else {
        let _guard = set_style_context(stylesheet);
        let mut options = console.options().clone();
        options.size = (width, height);
        options.max_width = width;
        options.max_height = height;
        textual::render::FrameBuffer::from_renderable(
            &console,
            &options,
            &WidgetRenderable::new(root),
            None,
        )
    }
}

#[test]
fn stylesheet_parser_applies_rules() {
    let css = r#"
Label { fg: red; bold: true; }
#hero { underline: true; }
.notice { bg: blue; }
"#;

    let sheet = StyleSheet::parse(css);
    let mut label = Container::new().with_child(Label::new("hi").id("hero").class("notice"));
    let buf = render_with_sheet(&mut label, 6, 1, sheet);

    let cell = buf.get(0, 0);
    let style = cell.style.expect("style should be present");
    let red = Color::parse("red").expect("parse red");
    let blue = Color::parse("blue").expect("parse blue");
    assert_eq!(style.bold, Some(true));
    assert_eq!(style.underline, Some(true));
    assert_eq!(style.color, Some(red.to_simple_opaque()));
    assert_eq!(style.bgcolor, Some(blue.to_simple_opaque()));
}

#[test]
fn rgba_background_is_composited_over_base_background() {
    let css = r#"
Label { bg: rgba(255,0,0,0.5); }
"#;
    let sheet = StyleSheet::parse(css);
    let mut label = Label::new("x");
    let buf = render_with_sheet(&mut label, 1, 1, sheet);

    let cell = buf.get(0, 0);
    let style = cell.style.expect("style should be present");
    let base = parse_color_like("$background").expect("parse $background");
    let expected = Color::rgba_f(255, 0, 0, 0.5).flatten_over(base);
    assert_eq!(style.bgcolor, Some(expected.to_simple_opaque()));
}

#[test]
fn stylesheet_parser_text_style_tokens_and_not_semantics() {
    let css = r#"
Label {
    text-style: $button-focus-text-style not underline;
}
Input {
    text-style: $input-cursor-text-style;
}
    "#;
    let sheet = StyleSheet::parse(css);
    let rules = sheet.rules();
    assert_eq!(rules.len(), 1);

    let label_style = &rules[0].style();
    assert_eq!(label_style.bold, Some(true));
    assert_eq!(label_style.reverse, Some(true));
    assert_eq!(label_style.underline, Some(false));
}

#[test]
fn stylesheet_parser_skips_block_comments() {
    // `/* */` comments may appear before/between rules and inside blocks. They
    // must be stripped so the rule that follows a comment is still parsed (a
    // comment-before-rule previously folded into the selector and dropped it).
    let css = r#"
/* leading comment */
Label {
    /* inline comment */
    height: 3; /* trailing comment */
}
/* comment between rules */
Input {
    width: 5;
}
"#;
    let sheet = StyleSheet::parse(css);
    let rules = sheet.rules();
    assert_eq!(
        rules.len(),
        2,
        "both rules should survive comment stripping"
    );
    assert_eq!(
        rules[0].style().height,
        Some(textual::style::Scalar::Cells(3))
    );
    assert_eq!(
        rules[1].style().width,
        Some(textual::style::Scalar::Cells(5))
    );
}

#[test]
fn stylesheet_parser_handles_unterminated_comment() {
    // An unterminated `/*` consumes to end of input (standard CSS) without
    // panicking; the preceding rule is still parsed.
    let css = "Label { height: 2; }\n/* dangling comment with no close";
    let sheet = StyleSheet::parse(css);
    let rules = sheet.rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0].style().height,
        Some(textual::style::Scalar::Cells(2))
    );
}

#[test]
fn parse_color_like_supports_transparent_and_ansi_names() {
    use textual::style::{AnsiColor, parse_color_like};

    assert_eq!(
        parse_color_like("transparent"),
        Some(Color::rgba(0, 0, 0, 0))
    );
    // `ansi_*` names keep their RGBA and carry an ANSI tag (Python
    // `Color.ansi`), so they compare unequal to the plain RGB color.
    assert_eq!(
        parse_color_like("ansi_default"),
        Some(Color {
            ansi: Some(AnsiColor::Default),
            ..Color::rgb(0, 0, 0)
        })
    );
    assert_eq!(
        parse_color_like("ansi_black"),
        Some(Color {
            ansi: Some(AnsiColor::Standard(0)),
            ..Color::rgb(0, 0, 0)
        })
    );
    assert_eq!(
        parse_color_like("ansi_bright_white"),
        Some(Color {
            ansi: Some(AnsiColor::Standard(15)),
            ..Color::rgb(255, 255, 255)
        })
    );
    assert_ne!(parse_color_like("ansi_black"), Some(Color::rgb(0, 0, 0)));
}

#[test]
fn stylesheet_parser_markdown_heading_tokens_resolve_in_parse_flow() {
    let css = r#"
Label {
    bg: $markdown-h1-background;
    fg: $markdown-h1-color;
    text-style: $markdown-h1-text-style;
}
"#;
    let sheet = StyleSheet::parse(css);
    let rules = sheet.rules();
    assert_eq!(rules.len(), 1);

    let style = &rules[0].style();
    assert_eq!(style.bg, Some(Color::rgba(0, 0, 0, 0)));
    assert_eq!(style.fg, parse_color_like("$markdown-h1-color"));
    assert_eq!(style.bold, Some(true));
    assert_eq!(style.dim, None);
    assert_eq!(style.italic, None);
    assert_eq!(style.underline, None);
}

#[test]
fn stylesheet_parser_markdown_h6_text_style_token_maps_to_bold() {
    // Python `ColorSystem._generate`: `markdown-h6-text-style` defaults to "bold".
    let css = r#"
Label {
    text-style: $markdown-h6-text-style;
}
"#;
    let sheet = StyleSheet::parse(css);
    let rules = sheet.rules();
    assert_eq!(rules.len(), 1);

    let style = &rules[0].style();
    assert_eq!(style.bold, Some(true));
    assert_eq!(style.dim, None);
    assert_eq!(style.italic, None);
    assert_eq!(style.underline, None);
    assert_eq!(style.reverse, None);
}

#[test]
fn stylesheet_parser_color_auto_percent_sets_fg_auto() {
    let css = r#"
Label {
    color: auto 90%;
}
"#;
    let sheet = StyleSheet::parse(css);
    let style = sheet.rules()[0].style();
    assert_eq!(style.fg, None);
    assert_eq!(style.fg_auto, Some(AutoColor::new(90)));
}

#[test]
fn stylesheet_parser_fg_auto_percent_sets_fg_auto() {
    let css = r#"
Label {
    fg: auto 50%;
}
"#;
    let sheet = StyleSheet::parse(css);
    let style = sheet.rules()[0].style();
    assert_eq!(style.fg, None);
    assert_eq!(style.fg_auto, Some(AutoColor::new(50)));
}
