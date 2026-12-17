use pulldown_cmark::{
    Event as MdEvent, Options as MdOptions, Parser as MdParser, Tag as MdTag, TagEnd as MdTagEnd,
};
use rich_rs::{Console, ConsoleOptions, MetaValue, Renderable, Segment, Segments, Text};
use textual_macros::widget;
use std::sync::{Arc, RwLock};
use unicode_width::UnicodeWidthChar;

use crate::event::Event;
use crate::message::ActionDispatchRequested;
use crate::widgets::markdown_model::{
    MarkdownBlock, parse_markdown_blocks, parse_markdown_headings,
    parse_markdown_headings_with_lines,
};

use super::{NodeSeed, Vertical, Widget, helpers::border_spacing_from_style};

/// Tag a segment with `textual:no_text_style = true` so `apply_style_to_segments`
/// skips re-applying widget CSS text attributes (bold, italic, etc.) that have
/// already been baked into the segment by `Content::render_strips`.
fn tag_segment_no_text_style(seg: &mut Segment) {
    let mut meta = seg.meta.take().unwrap_or_default();
    let mut map: std::collections::BTreeMap<String, MetaValue> = meta
        .meta
        .as_ref()
        .map(|m| (**m).clone())
        .unwrap_or_default();
    map.insert("textual:no_text_style".to_string(), MetaValue::Bool(true));
    meta.meta = Some(Arc::new(map));
    seg.meta = Some(meta);
}

/// Visual variant for a [`Label`], which adds a CSS class like `label--success`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelVariant {
    Success,
    Error,
    Warning,
    Primary,
    Secondary,
    Accent,
}

impl LabelVariant {
    fn css_class(self) -> &'static str {
        match self {
            LabelVariant::Success => "label--success",
            LabelVariant::Error => "label--error",
            LabelVariant::Warning => "label--warning",
            LabelVariant::Primary => "label--primary",
            LabelVariant::Secondary => "label--secondary",
            LabelVariant::Accent => "label--accent",
        }
    }
}

#[derive(Debug, Clone)]
#[widget(Interactive, Layout, Selectable, StyleIdentity)]
pub struct Label {
    text: String,
    wrap: bool,
    markup: bool,
    expand: bool,
    shrink: bool,
    layout_width: usize,
    variant: Option<LabelVariant>,
    border_title: Option<String>,
    border_subtitle: Option<String>,
    seed: NodeSeed,
    /// Post-mount cache of `seed.css_id` / `seed.classes`. `take_node_seed()`
    /// moves the seed out of the widget (clearing them), but OFF-TREE CSS
    /// resolution in `layout_height()` (via `selector_meta_generic`) runs AFTER
    /// mounting — so without this cache id/class-targeted rules (e.g.
    /// `#lbl1 { border: vkey }`) are invisible and the auto-height box drops its
    /// border/padding rows (breaking `align: center middle`). Mirrors `Static`.
    css_id_cache: Option<String>,
    classes_cache: Vec<String>,
    /// Screen text selection in this label (Python `Widget.text_selection`).
    text_selection: super::content_selection::ContentSelection,
}

impl Label {
    pub fn new(text: impl Into<String>) -> Self {
        let seed = NodeSeed {
            classes: vec!["label".to_string()],
            ..NodeSeed::default()
        };
        Self {
            text: text.into(),
            wrap: true,
            // Python Textual's Label/Static interpret console markup by default
            // (`markup=True`); `[link=…]`, `[@click=…]` and `[b]…[/]` are parsed.
            // Use `.with_markup(false)` to render tags literally.
            markup: true,
            expand: false,
            // Match Textual Label defaults: labels don't shrink to intrinsic width
            // unless explicitly requested.
            shrink: false,
            layout_width: 0,
            variant: None,
            border_title: None,
            border_subtitle: None,
            seed,
            css_id_cache: None,
            classes_cache: Vec::new(),
            text_selection: Default::default(),
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.seed.css_id = Some(id.into());
        self
    }

    crate::seed_ident_methods!();

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
    }

    /// Set the text rendered on the top border (Python `widget.border_title`).
    /// Only visible when the widget has a border; align/colors come from the
    /// `border-title-*` CSS properties.
    pub fn with_border_title(mut self, title: impl Into<String>) -> Self {
        self.border_title = Some(title.into());
        self
    }

    /// Set the text rendered on the bottom border (Python `widget.border_subtitle`).
    pub fn with_border_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.border_subtitle = Some(subtitle.into());
        self
    }

    /// Set or clear the border title at runtime (Python `widget.border_title = ...`).
    pub fn set_border_title(&mut self, title: Option<impl Into<String>>) {
        self.border_title = title.map(Into::into);
    }

    /// Set or clear the border subtitle at runtime.
    pub fn set_border_subtitle(&mut self, subtitle: Option<impl Into<String>>) {
        self.border_subtitle = subtitle.map(Into::into);
    }

    pub fn wrap(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }

    /// Enable or disable Rich markup parsing for this label's text content.
    pub fn with_markup(mut self, markup: bool) -> Self {
        self.markup = markup;
        self
    }

    /// When true, the widget expands to fill the available width.
    pub fn with_expand(mut self, expand: bool) -> Self {
        self.expand = expand;
        self
    }

    /// When true, the widget shrinks to its content width (default: false).
    pub fn with_shrink(mut self, shrink: bool) -> Self {
        self.shrink = shrink;
        self
    }

    /// Set the visual variant, adding a CSS class like `label--success`.
    pub fn with_variant(mut self, variant: LabelVariant) -> Self {
        self.variant = Some(variant);
        self.rebuild_classes();
        self
    }

    /// Get the current variant, if any.
    pub fn variant(&self) -> Option<LabelVariant> {
        self.variant
    }

    /// Set the variant at runtime.
    pub fn set_variant(&mut self, variant: Option<LabelVariant>) {
        self.variant = variant;
        self.rebuild_classes();
    }

    fn rebuild_classes(&mut self) {
        self.seed.classes = vec!["label".to_string()];
        if let Some(v) = self.variant {
            self.seed.classes.push(v.css_class().to_string());
        }
    }

    /// Mutable access to the pre-mount `NodeSeed` (css_id, classes, inline styles).
    ///
    /// Valid until the widget is mounted into the arena tree; after mount the
    /// node record is the single source of truth and seed changes have no effect.
    pub fn seed_mut(&mut self) -> &mut NodeSeed {
        &mut self.seed
    }

    /// The label text as `Content` (markup parsed unless disabled), the
    /// visual both rendering and selection work from.
    fn content(&self) -> crate::content::Content {
        if self.markup {
            crate::content::Content::from_markup(&self.text)
        } else {
            crate::content::Content::from_text(&self.text)
        }
    }

    fn intrinsic_height(&self) -> usize {
        // Route through the shared word-wrap line counter so the trailing-blank
        // semantics match Python: `Content.split(allow_blank=True)` keeps a final
        // empty line when the text ends with '\n' (Rust `str::lines()` drops it).
        // This is what `Static(TEXT * N)` (TEXT ending in '\n') relies on for its
        // auto height to match Python's content height (e.g. 71 vs 70 rows), which
        // in turn drives the scroll/overflow/scrollbar geometry.
        intrinsic_wrapped_height(&self.text, self.layout_width, self.wrap)
    }

    fn intrinsic_content_width(&self) -> usize {
        // Measure the RENDERED width (markup stripped), matching the render path
        // (`Content::from_markup`). Measuring the raw text counted markup tags
        // like `[b]` toward the width (e.g. `[b]Example switches` → 19 instead of
        // 16), over-reporting the intrinsic width and shifting `align: center`
        // placement by a column or two.
        let measured = |text: &str| {
            text.lines()
                .map(rich_rs::cell_len)
                .max()
                .unwrap_or(0)
                .max(1)
        };
        if self.markup {
            let content = crate::content::Content::from_markup(&self.text);
            measured(content.plain())
        } else {
            measured(&self.text)
        }
    }
}

impl crate::widgets::Interactive for Label {
    fn on_layout(&mut self, width: u16, _height: u16) {
        // Hidden/disconnected nodes can transiently receive width=0/1 during
        // tree display toggles. Keep the last stable width (>1) so wrapped-height
        // calculations remain stable across tab switches.
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

/// Python `Label` (a `Static`) is selectable: `ALLOW_SELECT` is `True` and its
/// `Content` visual provides `get_selection` and the highlight.
impl crate::widgets::Selectable for Label {
    fn allow_select(&self) -> bool {
        true
    }

    fn selection_at(&self, x: u16, y: u16) -> Option<crate::widgets::WidgetSelectionAnchor> {
        self.text_selection
            .offset_at(&self.content(), self.layout_width, x, y)
    }

    fn selection_all_range(
        &self,
    ) -> Option<(
        crate::widgets::WidgetSelectionAnchor,
        crate::widgets::WidgetSelectionAnchor,
    )> {
        Some(super::content_selection::ContentSelection::all_range(
            self.content().plain(),
        ))
    }

    fn update_selection(
        &mut self,
        from: crate::widgets::WidgetSelectionAnchor,
        to: crate::widgets::WidgetSelectionAnchor,
    ) -> bool {
        self.text_selection.update(from, to)
    }

    fn clear_selection(&mut self) -> bool {
        self.text_selection.clear()
    }

    fn get_selection(&self) -> Option<String> {
        self.text_selection.extract(self.content().plain())
    }
}

impl crate::widgets::Layout for Label {
    fn content_width(&self) -> Option<usize> {
        if self.expand {
            // No intrinsic width constraint — fill available space.
            None
        } else if self.shrink {
            Some(self.intrinsic_content_width())
        } else {
            // Neither expand nor shrink — no width hint. (See `auto_content_width`
            // for the `width: auto` measurement path, which does report the
            // rendered text width without affecting the unset-width fill default.)
            None
        }
    }

    fn auto_content_width(&self) -> Option<usize> {
        if self.expand {
            None
        } else {
            // For `width: auto` sizing, report the rendered text's cell width so
            // the box shrinks to its content (Python parity). Kept separate from
            // `content_width()` so an UNSET width (fill default, e.g. a bare
            // `Static`) is not turned into a content-width hint.
            Some(self.intrinsic_content_width())
        }
    }

    fn layout_height(&self) -> Option<usize> {
        // `layout_height()` returns PURE content height; the flow layout's
        // `extract_child_spec` height arm adds the CSS-resolved vertical chrome
        // (border+padding+margin) with full ancestor context, symmetric with the
        // width axis. So a styled `Label { padding: 1 2 }` gets its box height
        // from the layout side, and descendant-selected chrome resolves too.
        Some(self.intrinsic_height())
    }

    fn style(&self) -> Option<crate::style::Style> {
        if self.seed.styles.style != Default::default() {
            Some(self.seed.styles.style.clone())
        } else {
            None
        }
    }
}

impl crate::widgets::StyleIdentity for Label {
    fn style_id(&self) -> Option<&str> {
        if self.seed.css_id.is_some() {
            self.seed.css_id.as_deref()
        } else {
            self.css_id_cache.as_deref()
        }
    }

    fn style_classes(&self) -> &[String] {
        if !self.seed.classes.is_empty() {
            &self.seed.classes
        } else {
            &self.classes_cache
        }
    }

    fn set_inline_style(&mut self, style: crate::style::Style) {
        self.seed.styles.style = style;
    }

    fn take_node_seed(&mut self) -> NodeSeed {
        let seed = std::mem::take(&mut self.seed);
        // Preserve id/classes so off-tree CSS resolution keeps matching after the
        // seed is taken (see `css_id_cache` field doc).
        self.css_id_cache = seed.css_id.clone();
        self.classes_cache = seed.classes.clone();
        seed
    }
}

impl crate::widgets::Render for Label {
    fn border_title(&self) -> Option<&str> {
        self.border_title.as_deref()
    }

    fn border_subtitle(&self) -> Option<&str> {
        self.border_subtitle.as_deref()
    }

    fn render(&self, _console: &Console, options: &ConsoleOptions) -> Segments {
        let width = options.size.0.max(1);

        // Get the widget's resolved visual style (pushed by render_widget_with_meta
        // onto the style stack before calling render()).
        let visual_style = crate::css::current_self_style().unwrap_or_default();

        // Determine text alignment from resolved CSS.
        let text_align = visual_style
            .text_align
            .unwrap_or(crate::style::TextAlign::Left);

        // Build the effective background: flatten the widget's own bg over the
        // composited ancestor background so transparent-bg labels still get the
        // correct surface color baked into every segment.
        //
        // Use current_ancestor_composited_background() which excludes the current
        // widget's own style from the composite. This matches what
        // apply_style_to_segments sees when it runs AFTER render() returns (at
        // which point the current widget's style has been popped from the stack).
        let parent_bg = crate::css::current_ancestor_composited_background().unwrap_or_else(|| {
            crate::style::parse_color_like("$background")
                .unwrap_or(crate::style::Color::rgb(0, 0, 0))
        });
        let effective_bg = visual_style
            .bg
            .map(|c| c.flatten_over(parent_bg))
            .unwrap_or(parent_bg);

        // Construct the render-time visual style: always has an explicit bg so
        // make_segment never falls back to black. fg/attrs come from the resolved
        // style (same source as apply_style_to_segments would use).
        let mut render_style = visual_style.clone();
        render_style.bg = Some(effective_bg);

        // Build Content from the label text.
        let mut content = self.content();

        // Apply link-* CSS styling to `[@click=...]` spans.
        //
        // Python's `widget.link_style` is applied to any segment whose meta
        // carries `@click` (see `widget.py` `_StyledRenderable.__rich_console__`).
        // We mirror this: detect spans whose raw_tag starts with `@click=` and
        // overlay the link style computed from the widget's link-* CSS properties.
        //
        // `[link=url]` spans do NOT get link styling — only `@click` spans do.
        if self.markup {
            if let Some(link_span_style) = compute_link_span_style(&visual_style, effective_bg) {
                // Collect @click span ranges first to avoid borrow conflicts.
                let link_ranges: Vec<(usize, usize)> = content
                    .spans()
                    .iter()
                    .filter(|span| {
                        matches!(&span.span_style, crate::content::SpanStyle::Raw(raw)
                            if raw.starts_with("@click=") || raw == "@click")
                    })
                    .map(|span| (span.start, span.end))
                    .collect();
                for (start, end) in link_ranges {
                    content = content.stylize(link_span_style.clone(), start, end);
                }
            }
        }

        // Screen text selection highlight (Python `_wrap_and_format`); a no-op
        // without a selection.
        let content = self.text_selection.highlight(self, content, effective_bg);
        self.text_selection.record_render(width, text_align);

        // Resolve theme tokens in span styles using parse_tag_style, which calls
        // parse_color_like internally and handles $primary/$surface etc.
        let resolve_fn = |raw: &str| {
            crate::content::markup::parse_tag_style(raw)
                .map(|t| t.style)
                .unwrap_or_default()
        };

        // Render via Content::render_strips.
        // - No height cap: let wrap_and_format determine row count.
        // - overflow="fold": word-wrap (render.rs handles ellipsis/clip for no_wrap).
        // - no_wrap=false: always word-wrap here; render.rs applies overflow later.
        // - line_pad=0: handled by render_widget_with_meta.
        let strips = content.render_strips(
            width,
            None,
            &render_style,
            text_align,
            "fold",
            false,
            0,
            resolve_fn,
        );

        // Flatten strips into Segments joined by newlines.
        // Tag each data segment with textual:no_text_style so apply_style_to_segments
        // skips re-applying widget CSS text attrs (bold/italic/etc.), which have
        // already been baked in by render_strips (visual_style + span_style combined).
        // bg and fg are also already baked in; apply_style_to_segments will skip them
        // because: explicit_bg.is_some() → no bg override; s.color.is_some() → no fg
        // override (for concrete fg); fg_auto is handled when color is None.
        // tint and text_opacity are still applied by apply_style_to_segments on top.
        let mut segments = Segments::new();
        let n_strips = strips.len();
        for (i, strip) in strips.into_iter().enumerate() {
            for mut seg in strip {
                tag_segment_no_text_style(&mut seg);
                segments.push(seg);
            }
            if i + 1 < n_strips {
                segments.push(Segment::line());
            }
        }
        segments
    }
}
/// A Markdown document widget (Python `textual.widgets.Markdown`).
///
/// Each top-level block (heading, paragraph, list, table, fence, quote, rule)
/// is a child widget. Replace the whole document with
/// [`set_markup`](Self::set_markup) (Python `update`), or grow it with
/// [`append`](Self::append), which re-parses only the last block plus the new
/// text and replaces only the changed trailing block widgets (see the
/// `markdown_blocks` module docs for the incremental strategy). To stream text
/// produced by a worker (for example LLM output), use
/// [`Markdown::get_stream`] / [`MarkdownStream`](crate::widgets::MarkdownStream),
/// which batches fragments written between deliveries.
///
/// Child widget changes land on the arena tree through one deferred
/// `SpliceChildren` command, applied by the post-dispatch flush of the
/// handler (or `Handle::update`, or stream delivery) that changed the
/// document.
#[widget(Focus, Interactive, Layout, Selectable)]
pub struct Markdown {
    markup: String,
    /// Shared content reference for parent-driven content updates (e.g. from MarkdownViewer).
    /// When set, `on_layout()` syncs `self.markup` from this shared state before computing height.
    shared_markup: Option<Arc<RwLock<String>>>,
    layout_width: usize,
    can_focus: bool,
    /// Incremental block list: source map, measurements, staged child widgets.
    blocks: super::markdown_blocks::MarkdownBlocks,
    /// A self-targeted flush command is queued (coalesces repeated appends
    /// within one dispatch into a single splice).
    flush_requested: bool,
    /// Document headings as `(level, title, source line)`, kept up to date
    /// incrementally across appends (Python `Markdown.table_of_contents`).
    headings: Vec<(usize, String, usize)>,
    /// A `TableOfContentsUpdated` message is owed, posted by the next flush.
    toc_pending: bool,
    seed: NodeSeed,
}

impl std::fmt::Debug for Markdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Markdown")
            .field("markup_len", &self.markup.len())
            .field("pending_children", &self.blocks.has_pending_children())
            .finish()
    }
}

impl Clone for Markdown {
    fn clone(&self) -> Self {
        let mut cloned = Self {
            markup: self.markup.clone(),
            shared_markup: self.shared_markup.clone(),
            layout_width: self.layout_width,
            can_focus: self.can_focus,
            blocks: Default::default(),
            flush_requested: false,
            headings: Vec::new(),
            toc_pending: false,
            seed: self.seed.clone(),
        };
        cloned.rebuild_blocks();
        cloned
    }
}

pub(crate) fn count_rendered_lines(segments: Segments) -> usize {
    let mut lines = Segment::split_lines(segments);
    while lines
        .last()
        .is_some_and(|line| Segment::get_line_length(line) == 0)
    {
        lines.pop();
    }
    lines.len().max(1)
}

pub(crate) fn rendered_plain_height(text: &str, width: usize) -> usize {
    let console = Console::new();
    let mut options = console.options().clone();
    options.size = (width.max(1), 1);
    options.max_width = width.max(1);
    options.max_height = 1;
    let rendered = Text::plain(text.to_string()).render(&console, &options);
    count_rendered_lines(rendered)
}

/// Word-wrap-aware intrinsic line count for a `Static`/`Label`-style plain text
/// body, shared so widgets don't re-implement (and under-count) wrapping.
///
/// This is the EXACT analog of Python `Content.get_height(rules, width)`
/// (content.py ~595): it splits the text on newlines with
/// `split(allow_blank=True)` (so internal blanks are kept and a trailing `\n`
/// yields a final blank line), then word-wraps each logical line via
/// `divide_line` and sums the resulting line count. We reuse
/// [`Content::wrap_and_format`], which is the line-for-line port of Python's
/// `_wrap_and_format`, so the count matches Python for:
/// - plain single-line and multi-line text,
/// - internal blank lines (`a\n\nb` -> 3) and trailing newlines (`hello\n` -> 2),
/// - WORD-WRAPPED paragraphs at a width (word-boundary breaks, NOT a naive
///   `cell_len.div_ceil(width)` char-count, which under-counts and clips the
///   wrapped tail).
///
/// `wrap == false` maps to Python's `no_wrap=True` (text-wrap: nowrap): each
/// logical line is char-folded at `width` (overflow "fold") rather than
/// word-wrapped. When `width == 0` (unknown layout width) we fall back to the
/// hard-line-break count, since no wrapping can be computed yet.
pub(crate) fn intrinsic_wrapped_height(text: &str, width: usize, wrap: bool) -> usize {
    if width == 0 {
        // Unknown layout width: only hard line breaks are known. Mirror Python's
        // `split(allow_blank=True)` count (newline count + 1), keeping a trailing
        // blank line that `str::lines()` would otherwise drop.
        let mut lines = text.lines().count().max(1);
        if text.ends_with('\n') {
            lines += 1;
        }
        return lines.max(1);
    }

    // Exact Python `Content.get_height`: number of formatted (wrapped) lines.
    crate::content::Content::from_text(text)
        .wrap_and_format(width, "fold", !wrap, 0)
        .len()
        .max(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InlineRun {
    text: String,
    classes: Vec<&'static str>,
    link_href: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct InlineTextDoc {
    plain: String,
    runs: Vec<InlineRun>,
    /// Screen text selection in the block rendering this text.
    selection: super::content_selection::ContentSelection,
}

impl InlineTextDoc {
    fn parse(markup: &str) -> Self {
        let mut options = MdOptions::empty();
        options.insert(MdOptions::ENABLE_TABLES);
        options.insert(MdOptions::ENABLE_STRIKETHROUGH);
        options.insert(MdOptions::ENABLE_TASKLISTS);
        options.insert(MdOptions::ENABLE_HEADING_ATTRIBUTES);
        let parser = MdParser::new_ext(markup, options);

        let mut runs: Vec<InlineRun> = Vec::new();
        let mut emphasis = 0usize;
        let mut strong = 0usize;
        let mut strike = 0usize;
        let mut link_stack: Vec<String> = Vec::new();

        for event in parser {
            match event {
                MdEvent::Start(MdTag::Emphasis) => emphasis = emphasis.saturating_add(1),
                MdEvent::End(MdTagEnd::Emphasis) => emphasis = emphasis.saturating_sub(1),
                MdEvent::Start(MdTag::Strong) => strong = strong.saturating_add(1),
                MdEvent::End(MdTagEnd::Strong) => strong = strong.saturating_sub(1),
                MdEvent::Start(MdTag::Strikethrough) => strike = strike.saturating_add(1),
                MdEvent::End(MdTagEnd::Strikethrough) => strike = strike.saturating_sub(1),
                MdEvent::Start(MdTag::Link { dest_url, .. }) => {
                    link_stack.push(dest_url.to_string());
                }
                MdEvent::End(MdTagEnd::Link) => {
                    link_stack.pop();
                }
                MdEvent::Text(text) => {
                    push_inline_run(
                        &mut runs,
                        collapse_inline_whitespace(&text),
                        emphasis,
                        strong,
                        strike,
                        link_stack.last().map(String::as_str),
                        false,
                    );
                }
                MdEvent::Code(text) => {
                    push_inline_run(
                        &mut runs,
                        text.to_string(),
                        emphasis,
                        strong,
                        strike,
                        link_stack.last().map(String::as_str),
                        true,
                    );
                }
                MdEvent::SoftBreak => {
                    push_inline_run(
                        &mut runs,
                        " ".to_string(),
                        emphasis,
                        strong,
                        strike,
                        link_stack.last().map(String::as_str),
                        false,
                    );
                }
                MdEvent::HardBreak => {
                    push_inline_run(
                        &mut runs,
                        "\n".to_string(),
                        emphasis,
                        strong,
                        strike,
                        link_stack.last().map(String::as_str),
                        false,
                    );
                }
                _ => {}
            }
        }

        let plain = runs.iter().map(|run| run.text.as_str()).collect::<String>();
        Self {
            plain,
            runs,
            selection: Default::default(),
        }
    }

    /// Text position under content-local cell `(x, y)` (Python
    /// `get_widget_and_offset_at` on a `MarkdownBlock`), through the rich
    /// `Text` wrap the block renders with.
    fn selection_at(
        &self,
        x: u16,
        y: u16,
        width: usize,
    ) -> Option<crate::widgets::WidgetSelectionAnchor> {
        self.selection.offset_at_rich(&self.plain, width, x, y)
    }

    fn rendered_height(&self, width: usize) -> usize {
        rendered_plain_height(&self.plain, width)
    }

    fn render_for_widget(
        &self,
        widget: &dyn Widget,
        console: &Console,
        options: &ConsoleOptions,
        hovered_link: Option<&str>,
    ) -> Segments {
        let mut text = Text::plain(self.plain.clone());
        let meta = crate::css::selector_meta_generic(widget);
        let resolved = crate::css::resolve_style(widget, &meta);
        let mut offset = 0usize;
        for run in &self.runs {
            let start = offset;
            let end = start + run.text.chars().count();
            offset = end;

            let mut style = rich_rs::Style::new();
            let mut has_style = false;
            for class in &run.classes {
                if let Some(component) =
                    crate::css::resolve_component_style(widget, &[class]).to_rich()
                {
                    style = style.combine(&component);
                    has_style = true;
                }
            }

            if let Some(href) = run.link_href.as_deref() {
                let hovered = hovered_link.is_some_and(|active| active == href);
                if hovered {
                    if let Some(color) = resolved.link_color_hover.or(resolved.link_color) {
                        style = style.with_color(color.to_simple_opaque());
                        has_style = true;
                    }
                    if let Some(bg) = resolved.link_background_hover.or(resolved.link_background) {
                        if bg.a > 0.0 {
                            style = style.with_bgcolor(bg.to_simple_opaque());
                            has_style = true;
                        }
                    }
                    if let Some(flags) = resolved.link_style_hover.or(resolved.link_style) {
                        apply_text_style_flags(&mut style, &flags);
                        has_style = true;
                    }
                } else {
                    if let Some(color) = resolved.link_color {
                        style = style.with_color(color.to_simple_opaque());
                        has_style = true;
                    }
                    if let Some(bg) = resolved.link_background {
                        if bg.a > 0.0 {
                            style = style.with_bgcolor(bg.to_simple_opaque());
                            has_style = true;
                        }
                    }
                    if let Some(flags) = resolved.link_style {
                        apply_text_style_flags(&mut style, &flags);
                        has_style = true;
                    }
                }
            }

            if has_style {
                text.stylize(start, end, style);
            }

            if let Some(href) = run.link_href.as_deref() {
                let mut link_meta = std::collections::BTreeMap::new();
                link_meta.insert(
                    "@click".to_string(),
                    rich_rs::MetaValue::str(format_markdown_link_action(href)),
                );
                text.apply_meta(link_meta, start as isize, Some(end as isize));
            }
        }
        // Screen text selection highlight; untouched without a selection.
        self.selection
            .record_render(options.max_width.max(1), crate::style::TextAlign::Left);
        let surface = super::content_selection::current_surface();
        match self.selection.highlight_text(widget, &text, surface) {
            Some(highlighted) => highlighted.render(console, options),
            None => text.render(console, options),
        }
    }

    fn link_at_coords(&self, x: u16, y: u16, width: usize) -> Option<&str> {
        let idx = self.char_index_at_coords(usize::from(x), usize::from(y), width.max(1))?;
        self.link_at_char_index(idx)
    }

    fn link_at_char_index(&self, idx: usize) -> Option<&str> {
        let mut start = 0usize;
        for run in &self.runs {
            let end = start + run.text.chars().count();
            if idx >= start && idx < end {
                return run.link_href.as_deref();
            }
            start = end;
        }
        None
    }

    /// Char index (into `plain`) of the character drawn at content-local cell
    /// `(x, y)`, or `None` for cells with no character. Uses the same rich
    /// `Text` word wrap as the render (`rich_text_line_sources`), so link
    /// hit-testing and text selection agree with what is on screen.
    fn char_index_at_coords(&self, x: usize, y: usize, width: usize) -> Option<usize> {
        let sources = crate::content::rich_text_line_sources(&self.plain, width);
        let source = sources.get(y)?;
        let line_start: usize = self
            .plain
            .split('\n')
            .take(source.row)
            .map(|line| line.len() + 1)
            .sum();
        let line = &self.plain[line_start..];
        let mut cells = 0usize;
        for (offset, ch) in line[source.start..source.end].char_indices() {
            let cell_width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            if x >= cells && x < cells + cell_width {
                let byte = line_start + source.start + offset;
                return Some(self.plain[..byte].chars().count());
            }
            cells += cell_width;
        }
        None
    }
}

fn push_inline_run(
    runs: &mut Vec<InlineRun>,
    text: String,
    emphasis: usize,
    strong: usize,
    strike: usize,
    link_href: Option<&str>,
    code_inline: bool,
) {
    if text.is_empty() {
        return;
    }

    let mut classes = Vec::new();
    if code_inline {
        classes.push("code_inline");
    }
    if emphasis > 0 {
        classes.push("em");
    }
    if strong > 0 {
        classes.push("strong");
    }
    if strike > 0 {
        classes.push("s");
    }
    if link_href.is_some() {
        classes.push("link");
    }

    if let Some(last) = runs.last_mut()
        && last.classes == classes
        && last.link_href.as_deref() == link_href
    {
        last.text.push_str(&text);
        return;
    }
    runs.push(InlineRun {
        text,
        classes,
        link_href: link_href.map(ToString::to_string),
    });
}

fn collapse_inline_whitespace(text: &str) -> String {
    let mut out = String::new();
    let mut prior_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prior_space {
                out.push(' ');
            }
            prior_space = true;
        } else {
            prior_space = false;
            out.push(ch);
        }
    }
    out
}

/// Compute the link span style from a widget's resolved CSS properties.
///
/// Mirrors Python `Widget.link_style`:
/// ```python
/// link_background = background + styles.link_background
/// link_color = link_background + styles.link_color  # (when auto_link_color=False)
/// style = styles.link_style + Style.from_color(link_color.rich_color,
///     link_background.rich_color if styles.link_background.a else None)
/// ```
///
/// Returns `None` if no link_color is set (no visible link styling to apply).
/// This matches Python: `link-color` defaults to the contrast text, which
/// has alpha 0.87 — always Some in practice.
pub(crate) fn compute_link_span_style(
    visual_style: &crate::style::Style,
    effective_bg: crate::style::Color,
) -> Option<crate::style::Style> {
    let link_color = visual_style.link_color?;

    // Compose link_background over the effective background.
    let link_bg = if let Some(lb) = visual_style.link_background {
        if lb.a > 0.0 {
            lb.flatten_over(effective_bg)
        } else {
            effective_bg
        }
    } else {
        effective_bg
    };

    // Compose link_color over link_bg.
    //
    // For `link-color: auto` (the default `$link-color`/`$text`), Python computes
    // `link_background.get_contrast_text(alpha)` — a contrast color resolved
    // against the LINK background, NOT a fixed color resolved against the screen.
    // (widget.py `link_style`: `link_background.get_contrast_text(styles.link_color.a)`
    // when `auto_link_color`.) Recompute the contrast against `link_bg` here so a
    // bright link background (e.g. `link-background: $accent`) yields dark link text.
    let computed_fg = if let Some(auto) = visual_style.link_color_auto {
        crate::style::contrast_text(link_bg).blend_over_float(link_bg, auto.alpha())
    } else {
        link_color.flatten_over(link_bg)
    };

    let mut style = crate::style::Style::new();
    style.fg = Some(computed_fg);

    // Only set link background in the span style when link_background has alpha.
    if let Some(lb) = visual_style.link_background {
        if lb.a > 0.0 {
            style.bg = Some(lb.flatten_over(effective_bg));
        }
    }

    // Apply text style flags (bold, italic, underline, etc.).
    if let Some(flags) = visual_style.link_style {
        if flags.bold {
            style.bold = Some(true);
        }
        if flags.dim {
            style.dim = Some(true);
        }
        if flags.italic {
            style.italic = Some(true);
        }
        if flags.underline {
            style.underline = Some(true);
        }
        if flags.reverse {
            style.reverse = Some(true);
        }
        if flags.strike {
            style.strike = Some(true);
        }
    }

    Some(style)
}

fn apply_text_style_flags(style: &mut rich_rs::Style, flags: &crate::style::TextStyleFlags) {
    if flags.bold {
        *style = style.with_bold(true);
    }
    if flags.dim {
        *style = style.with_dim(true);
    }
    if flags.italic {
        *style = style.with_italic(true);
    }
    if flags.underline {
        *style = style.with_underline(true);
    }
    if flags.reverse {
        *style = style.with_reverse(true);
    }
    if flags.strike {
        *style = style.with_strike(true);
    }
}

fn format_markdown_link_action(href: &str) -> String {
    let escaped = href.replace('\\', "\\\\").replace('\'', "\\'");
    format!("link('{escaped}')")
}

#[derive(Debug)]
#[widget(Interactive, Layout, Selectable)]
struct MarkdownHeadingBlock {
    level: usize,
    text: String,
    layout_width: usize,
    seed: NodeSeed,
    /// Screen text selection in this heading.
    text_selection: super::content_selection::ContentSelection,
}

impl MarkdownHeadingBlock {
    fn new(level: usize, text: String) -> Self {
        let seed = NodeSeed {
            classes: vec![format!("markdown--h{}", level.clamp(1, 6))],
            ..NodeSeed::default()
        };
        Self {
            level,
            text,
            layout_width: 0,
            seed,
            text_selection: Default::default(),
        }
    }
}

/// Python `MarkdownHeader` is a `MarkdownBlock` (a `Static`): selectable.
impl crate::widgets::Selectable for MarkdownHeadingBlock {
    fn allow_select(&self) -> bool {
        true
    }

    fn selection_at(&self, x: u16, y: u16) -> Option<crate::widgets::WidgetSelectionAnchor> {
        self.text_selection.offset_at(
            &crate::content::Content::from_text(self.text.as_str()),
            self.layout_width,
            x,
            y,
        )
    }

    fn selection_all_range(
        &self,
    ) -> Option<(
        crate::widgets::WidgetSelectionAnchor,
        crate::widgets::WidgetSelectionAnchor,
    )> {
        Some(super::content_selection::ContentSelection::all_range(
            &self.text,
        ))
    }

    fn update_selection(
        &mut self,
        from: crate::widgets::WidgetSelectionAnchor,
        to: crate::widgets::WidgetSelectionAnchor,
    ) -> bool {
        self.text_selection.update(from, to)
    }

    fn clear_selection(&mut self) -> bool {
        self.text_selection.clear()
    }

    fn get_selection(&self) -> Option<String> {
        self.text_selection.extract(&self.text)
    }
}

impl crate::widgets::Interactive for MarkdownHeadingBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

impl crate::widgets::Layout for MarkdownHeadingBlock {
    fn content_width(&self) -> Option<usize> {
        if self.level == 1 {
            None
        } else {
            Some(rich_rs::cell_len(&self.text).max(1))
        }
    }

    fn layout_height(&self) -> Option<usize> {
        Some(rendered_plain_height(&self.text, self.layout_width.max(1)))
    }
}

impl crate::widgets::Render for MarkdownHeadingBlock {
    fn render(&self, _console: &Console, options: &ConsoleOptions) -> Segments {
        let width = options.size.0.max(1);

        // Get the resolved visual style (pushed by render_widget_with_meta).
        let visual_style = crate::css::current_self_style().unwrap_or_default();

        // Flatten the widget's own bg over the composited ancestor background.
        let parent_bg = crate::css::current_ancestor_composited_background().unwrap_or_else(|| {
            crate::style::parse_color_like("$background")
                .unwrap_or(crate::style::Color::rgb(0, 0, 0))
        });
        let effective_bg = visual_style
            .bg
            .map(|c| c.flatten_over(parent_bg))
            .unwrap_or(parent_bg);
        let mut render_style = visual_style.clone();
        render_style.bg = Some(effective_bg);

        let content = crate::content::Content::from_text(&self.text);
        // Screen text selection highlight; untouched without a selection.
        let content = self.text_selection.highlight(self, content, effective_bg);
        self.text_selection
            .record_render(width, crate::style::TextAlign::Left);

        let resolve_fn = |raw: &str| {
            crate::content::markup::parse_tag_style(raw)
                .map(|t| t.style)
                .unwrap_or_default()
        };

        // Heading blocks wrap to width and may have multiple output lines.
        let strips = content.render_strips(
            width,
            None,
            &render_style,
            crate::style::TextAlign::Left,
            "fold",
            false,
            0,
            resolve_fn,
        );

        let mut segments = Segments::new();
        let n_strips = strips.len();
        for (i, strip) in strips.into_iter().enumerate() {
            for mut seg in strip {
                tag_segment_no_text_style(&mut seg);
                segments.push(seg);
            }
            if i + 1 < n_strips {
                segments.push(Segment::line());
            }
        }
        segments
    }

    fn style_type(&self) -> &'static str {
        match self.level {
            1 => "MarkdownH1",
            2 => "MarkdownH2",
            3 => "MarkdownH3",
            4 => "MarkdownH4",
            5 => "MarkdownH5",
            _ => "MarkdownH6",
        }
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownHeader", "MarkdownBlock"]
    }
}

#[derive(Debug)]
#[widget(Focus, Interactive, Layout, Selectable)]
struct MarkdownParagraphBlock {
    inline_doc: InlineTextDoc,
    layout_width: usize,
    hovered_link: Option<String>,
}

impl MarkdownParagraphBlock {
    fn new(raw: String) -> Self {
        Self {
            inline_doc: InlineTextDoc::parse(&raw),
            layout_width: 0,
            hovered_link: None,
        }
    }
}

impl crate::widgets::Focus for MarkdownParagraphBlock {
    fn mouse_interactive(&self) -> bool {
        true
    }
}

impl crate::widgets::Interactive for MarkdownParagraphBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }

    fn on_mouse_move(&mut self, x: u16, y: u16) -> bool {
        let hovered = self
            .inline_doc
            .link_at_coords(x, y, self.layout_width.max(1))
            .map(ToString::to_string);
        if hovered != self.hovered_link {
            self.hovered_link = hovered;
            return true;
        }
        false
    }

    fn on_node_state_changed(
        &mut self,
        _old: crate::widgets::NodeState,
        new: crate::widgets::NodeState,
    ) {
        if !new.hovered {
            self.hovered_link = None;
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut crate::event::WidgetCtx) {
        if let Event::MouseUp(mouse) = event
            && mouse.target.is_some_and(|t| t == self.node_id())
            && let Some(href) =
                self.inline_doc
                    .link_at_coords(mouse.x, mouse.y, self.layout_width.max(1))
        {
            ctx.post_message(ActionDispatchRequested {
                action: format_markdown_link_action(href),
            });
            ctx.set_handled();
        }
    }
}

/// Python `MarkdownBlock` is a `Static`: its text is selectable.
macro_rules! inline_text_selectable {
    ($ty:ty) => {
        impl crate::widgets::Selectable for $ty {
            fn allow_select(&self) -> bool {
                true
            }

            fn selection_at(
                &self,
                x: u16,
                y: u16,
            ) -> Option<crate::widgets::WidgetSelectionAnchor> {
                self.inline_doc.selection_at(x, y, self.layout_width)
            }

            fn selection_all_range(
                &self,
            ) -> Option<(
                crate::widgets::WidgetSelectionAnchor,
                crate::widgets::WidgetSelectionAnchor,
            )> {
                Some(super::content_selection::ContentSelection::all_range(
                    &self.inline_doc.plain,
                ))
            }

            fn update_selection(
                &mut self,
                from: crate::widgets::WidgetSelectionAnchor,
                to: crate::widgets::WidgetSelectionAnchor,
            ) -> bool {
                self.inline_doc.selection.update(from, to)
            }

            fn clear_selection(&mut self) -> bool {
                self.inline_doc.selection.clear()
            }

            fn get_selection(&self) -> Option<String> {
                self.inline_doc.selection.extract(&self.inline_doc.plain)
            }
        }
    };
}

inline_text_selectable!(MarkdownParagraphBlock);
inline_text_selectable!(MarkdownInlineItem);
inline_text_selectable!(MarkdownTableCell);

impl crate::widgets::Layout for MarkdownParagraphBlock {
    fn layout_height(&self) -> Option<usize> {
        Some(self.inline_doc.rendered_height(self.layout_width.max(1)))
    }
}

impl crate::widgets::Render for MarkdownParagraphBlock {
    fn render(&self, console: &Console, options: &ConsoleOptions) -> Segments {
        self.inline_doc
            .render_for_widget(self, console, options, self.hovered_link.as_deref())
    }

    fn style_type(&self) -> &'static str {
        "MarkdownParagraph"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

#[derive(Debug)]
#[widget(Interactive, Layout, Selectable)]
struct MarkdownFenceBlock {
    language: String,
    code: String,
    layout_width: usize,
    /// Screen text selection in the code.
    text_selection: super::content_selection::ContentSelection,
}

impl MarkdownFenceBlock {
    fn new(language: String, code: String) -> Self {
        Self {
            language,
            code,
            layout_width: 0,
            text_selection: Default::default(),
        }
    }

    fn code_line_count(&self) -> usize {
        self.code.trim_end_matches('\n').split('\n').count().max(1)
    }

    /// The code as displayed: one row per line, no trailing newline.
    fn code_text(&self) -> &str {
        self.code.trim_end_matches('\n')
    }
}

/// Python `MarkdownFence` is a `MarkdownBlock`: the code is selectable. Code
/// lines do not wrap (`overflow: scroll hidden`), so a cell maps straight to
/// its line and column.
impl crate::widgets::Selectable for MarkdownFenceBlock {
    fn allow_select(&self) -> bool {
        true
    }

    fn selection_at(&self, x: u16, y: u16) -> Option<crate::widgets::WidgetSelectionAnchor> {
        crate::selection::anchor_in_text(self.code_text(), usize::from(x), usize::from(y))
    }

    fn selection_all_range(
        &self,
    ) -> Option<(
        crate::widgets::WidgetSelectionAnchor,
        crate::widgets::WidgetSelectionAnchor,
    )> {
        Some(super::content_selection::ContentSelection::all_range(
            self.code_text(),
        ))
    }

    fn update_selection(
        &mut self,
        from: crate::widgets::WidgetSelectionAnchor,
        to: crate::widgets::WidgetSelectionAnchor,
    ) -> bool {
        self.text_selection.update(from, to)
    }

    fn clear_selection(&mut self) -> bool {
        self.text_selection.clear()
    }

    fn get_selection(&self) -> Option<String> {
        self.text_selection.extract(self.code_text())
    }
}

impl crate::widgets::Interactive for MarkdownFenceBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

impl crate::widgets::Layout for MarkdownFenceBlock {
    fn layout_height(&self) -> Option<usize> {
        // Python: the fence Label holds one row per code line; `overflow:
        // scroll hidden` means long lines clip instead of wrapping.
        Some(self.code_line_count())
    }
}

impl crate::widgets::Render for MarkdownFenceBlock {
    /// Python parity (`MarkdownFence` + `textual/highlight.py`): lex the code
    /// and style tokens from THEME tokens ($text-accent, $text-warning, …) —
    /// not a highlighter colour scheme — over the fence's own CSS surface.
    /// (rich-rs' Markdown/Syntax renderable would paint a foreign syntect
    /// theme, including its own background.)
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        // The fence surface: its own `background: black 10%` composited over
        // the ancestor surface (STYLE_STACK top is this widget's style during
        // render). Fractional-alpha token styles flatten over it, matching
        // Python's Content flattening.
        let surface = crate::css::current_composited_background()
            .or_else(|| crate::style::parse_color_like("$background"))
            .unwrap_or(crate::style::Color::rgb(0, 0, 0));
        let resolve = |color: crate::highlight::HighlightColor, alpha: f32| {
            let token = crate::style::parse_color_like(&format!("${}", color.token()))?;
            // Token colours apply their STYLE's alpha, not the token's own
            // (e.g. `$text` = contrast at 87%, but the base code style renders
            // it opaque — measured against Python).
            let opaque = crate::style::Color::rgb(token.r, token.g, token.b);
            Some(if alpha < 1.0 {
                opaque.blend_over_float(surface, alpha)
            } else {
                opaque
            })
        };

        let lines = crate::highlight::highlight_lines(&self.code, &self.language);
        let line_count = lines.len();
        // Screen text selection: the selected byte range of each code line.
        let selection_style = if self.text_selection.is_active() {
            super::content_selection::selection_rich_style(self, surface)
        } else {
            None
        };
        let code_lines: Vec<&str> = self.code_text().split('\n').collect();
        let mut segments: Vec<Segment> = Vec::new();
        for (idx, spans) in lines.into_iter().enumerate() {
            let selected_span = selection_style.and_then(|_| {
                code_lines
                    .get(idx)
                    .and_then(|line| self.text_selection.line_span(idx, line))
            });
            let mut offset = 0usize;
            for span in spans {
                let mut style = rich_rs::Style::new();
                // Python's `highlight()` lays a base `$text` span under the
                // whole code, so unstyled runs are $text — not the fence CSS
                // `color`.
                let color = span.style.color.unwrap_or(crate::highlight::HighlightColor::Text);
                if let Some(resolved) = resolve(color, span.style.alpha) {
                    style = style.with_color(resolved.to_simple_opaque());
                }
                if span.style.bold {
                    style = style.with_bold(true);
                }
                if span.style.italic {
                    style = style.with_italic(true);
                }
                if span.style.underline {
                    style = style.with_underline(true);
                }
                match (selected_span, selection_style) {
                    (Some(range), Some(selected)) => {
                        let len = span.text.len();
                        for (text, style) in super::content_selection::split_selected(
                            &span.text,
                            offset,
                            Some(range),
                            style,
                            |style| style.combine(&selected),
                        ) {
                            segments.push(Segment::styled(text, style));
                        }
                        offset += len;
                    }
                    _ => {
                        offset += span.text.len();
                        segments.push(Segment::styled(span.text, style));
                    }
                }
            }
            if idx + 1 < line_count {
                segments.push(Segment::line());
            }
        }
        Segments::from(segments)
    }

    fn style_type(&self) -> &'static str {
        "MarkdownFence"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

#[derive(Debug)]
#[widget(Layout)]
struct MarkdownHorizontalRuleBlock;

impl MarkdownHorizontalRuleBlock {
    fn new() -> Self {
        Self
    }
}

impl crate::widgets::Layout for MarkdownHorizontalRuleBlock {
    fn layout_height(&self) -> Option<usize> {
        Some(1)
    }
}

impl crate::widgets::Render for MarkdownHorizontalRuleBlock {
    fn render(&self, _console: &Console, options: &ConsoleOptions) -> Segments {
        let width = options.size.0.max(1);
        Segments::from(vec![Segment::new("─".repeat(width))])
    }

    fn style_type(&self) -> &'static str {
        "MarkdownHorizontalRule"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

/// One child of a blockquote: either a paragraph (with inline markup) or a
/// nested blockquote. Mirrors Python `MarkdownBlockQuote` containing a mix of
/// `MarkdownParagraph` blocks and nested `MarkdownBlockQuote` blocks.
#[derive(Debug, Clone)]
enum QuoteChild {
    Paragraph(InlineTextDoc),
    Quote(Vec<QuoteChild>),
}

/// Left bar drawn by Python's `border-left: outer ...` on `MarkdownBlockQuote`.
const QUOTE_BAR: char = '\u{258c}'; // ▌

/// Build the children of a blockquote from a pulldown-cmark event stream that is
/// already positioned just after a `Start(BlockQuote)` event. Consumes events up
/// to and including the matching `End(BlockQuote)`.
fn parse_quote_children<'a, I>(parser: &mut std::iter::Peekable<I>) -> Vec<QuoteChild>
where
    I: Iterator<Item = MdEvent<'a>>,
{
    let mut children: Vec<QuoteChild> = Vec::new();
    while let Some(event) = parser.next() {
        match event {
            MdEvent::End(MdTagEnd::BlockQuote(_)) => break,
            MdEvent::Start(MdTag::BlockQuote(_)) => {
                children.push(QuoteChild::Quote(parse_quote_children(parser)));
            }
            MdEvent::Start(MdTag::Paragraph) => {
                let raw = collect_inline_markup_until_paragraph_end(parser);
                if !raw.trim().is_empty() {
                    children.push(QuoteChild::Paragraph(InlineTextDoc::parse(&raw)));
                }
            }
            _ => {}
        }
    }
    children
}

/// Reconstruct a paragraph's inline Markdown source from events until the
/// matching `End(Paragraph)`. We rebuild a small markup string so the existing
/// `InlineTextDoc::parse` can apply emphasis/strong/code/link styling uniformly.
fn collect_inline_markup_until_paragraph_end<'a, I>(parser: &mut std::iter::Peekable<I>) -> String
where
    I: Iterator<Item = MdEvent<'a>>,
{
    let mut out = String::new();
    let mut depth_emphasis = 0usize;
    let mut depth_strong = 0usize;
    let mut depth_strike = 0usize;
    let mut link_stack: Vec<String> = Vec::new();
    for event in parser.by_ref() {
        match event {
            MdEvent::End(MdTagEnd::Paragraph) => break,
            MdEvent::Start(MdTag::Emphasis) => {
                out.push('*');
                depth_emphasis += 1;
            }
            MdEvent::End(MdTagEnd::Emphasis) => {
                out.push('*');
                depth_emphasis = depth_emphasis.saturating_sub(1);
            }
            MdEvent::Start(MdTag::Strong) => {
                out.push_str("**");
                depth_strong += 1;
            }
            MdEvent::End(MdTagEnd::Strong) => {
                out.push_str("**");
                depth_strong = depth_strong.saturating_sub(1);
            }
            MdEvent::Start(MdTag::Strikethrough) => {
                out.push_str("~~");
                depth_strike += 1;
            }
            MdEvent::End(MdTagEnd::Strikethrough) => {
                out.push_str("~~");
                depth_strike = depth_strike.saturating_sub(1);
            }
            MdEvent::Start(MdTag::Link { dest_url, .. }) => {
                out.push('[');
                link_stack.push(dest_url.to_string());
            }
            MdEvent::End(MdTagEnd::Link) => {
                out.push(']');
                if let Some(url) = link_stack.pop() {
                    out.push('(');
                    out.push_str(&url);
                    out.push(')');
                }
            }
            MdEvent::Text(text) => out.push_str(&text),
            MdEvent::Code(text) => {
                out.push('`');
                out.push_str(&text);
                out.push('`');
            }
            MdEvent::SoftBreak | MdEvent::HardBreak => out.push(' '),
            _ => {}
        }
    }
    let _ = (depth_emphasis, depth_strong, depth_strike);
    out
}

/// Wrap a plain string to `width` columns using rich's text layout, returning
/// one `String` per visual line (trailing blank lines dropped).
fn wrap_plain_lines(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let console = Console::new();
    let mut options = console.options().clone();
    options.size = (width, 1);
    options.max_width = width;
    options.max_height = 1;
    let rendered = Text::plain(text.to_string()).render(&console, &options);
    let mut lines: Vec<String> = Segment::split_lines(rendered)
        .into_iter()
        .map(|line| {
            line.iter()
                .map(|seg| seg.text.as_ref())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// A blockquote Markdown block, rendered with a left `▌` bar per nesting level
/// and blank bar lines around nested quotes — matching Python `MarkdownBlockQuote`
/// (`border-left: outer`, `margin: 1 0`, nested `> BlockQuote { margin-left: 2; margin-top: 1 }`).
#[derive(Debug, Clone)]
#[widget(Interactive, Layout, Selectable)]
struct MarkdownBlockQuoteBlock {
    children: Vec<QuoteChild>,
    layout_width: usize,
    /// Screen text selection over the quoted paragraphs (one logical row per
    /// paragraph, in document order).
    text_selection: super::content_selection::ContentSelection,
}

/// One rendered blockquote row, with where its text comes from.
struct QuoteRow {
    /// The row as rendered (bar prefix plus wrapped paragraph text).
    text: String,
    /// `(paragraph index, wrapped line source, prefix bytes, prefix cells)`
    /// for rows that show paragraph text; `None` for blank bar rows.
    source: Option<(usize, crate::content::WrappedLineSource, usize, usize)>,
}

impl MarkdownBlockQuoteBlock {
    fn new(children: Vec<QuoteChild>) -> Self {
        Self {
            children,
            layout_width: 0,
            text_selection: Default::default(),
        }
    }

    /// The quoted paragraphs' plain text in document order.
    fn paragraphs(children: &[QuoteChild], out: &mut Vec<String>) {
        for child in children {
            match child {
                QuoteChild::Paragraph(doc) => out.push(doc.plain.clone()),
                QuoteChild::Quote(nested) => Self::paragraphs(nested, out),
            }
        }
    }

    /// The selectable text: one line per quoted paragraph (Python's quote
    /// holds one paragraph block per paragraph, each ending with `"\n"`).
    fn selection_text(&self) -> String {
        let mut paragraphs = Vec::new();
        Self::paragraphs(&self.children, &mut paragraphs);
        paragraphs.join("\n")
    }

    /// [`render_lines`](Self::render_lines) with each row's text source: the
    /// rich wrap of the paragraph (the same wrap `wrap_plain_lines` renders).
    fn rows(children: &[QuoteChild], depth: usize, total_width: usize) -> Vec<QuoteRow> {
        let mut paragraph = 0usize;
        Self::rows_inner(children, depth, total_width, &mut paragraph)
    }

    fn rows_inner(
        children: &[QuoteChild],
        depth: usize,
        total_width: usize,
        paragraph: &mut usize,
    ) -> Vec<QuoteRow> {
        let prefix = format!("{} ", QUOTE_BAR).repeat(depth);
        let prefix_width = rich_rs::cell_len(&prefix);
        let content_width = total_width.saturating_sub(prefix_width).max(1);
        let blank_bar = prefix.trim_end().to_string();
        let mut rows = Vec::new();
        for child in children {
            match child {
                QuoteChild::Paragraph(doc) => {
                    let wrapped = wrap_plain_lines(&doc.plain, content_width);
                    let sources = crate::content::rich_text_line_sources(&doc.plain, content_width);
                    for (index, line) in wrapped.into_iter().enumerate() {
                        rows.push(QuoteRow {
                            text: format!("{}{}", prefix, line),
                            source: sources
                                .get(index)
                                .map(|source| (*paragraph, *source, prefix.len(), prefix_width)),
                        });
                    }
                    *paragraph += 1;
                }
                QuoteChild::Quote(nested) => {
                    rows.push(QuoteRow {
                        text: blank_bar.clone(),
                        source: None,
                    });
                    rows.extend(Self::rows_inner(nested, depth + 1, total_width, paragraph));
                    rows.push(QuoteRow {
                        text: blank_bar.clone(),
                        source: None,
                    });
                }
            }
        }
        rows
    }

    /// Produce the plain text lines for this blockquote subtree.
    ///
    /// `depth` is the nesting level *relative to this widget's content box*. The
    /// outermost bar + left padding are drawn by the framework from the
    /// `MarkdownBlockQuote { border-left: outer; padding: 0 1 }` default CSS, so
    /// content starts at `depth = 0` (no prefix). Each additional nesting level
    /// adds a `▌ ` prefix; nested quotes are surrounded by a single blank bar line
    /// at the parent depth (Python's vertical margins around `MarkdownBlockQuote`).
    fn render_lines(children: &[QuoteChild], depth: usize, total_width: usize) -> Vec<String> {
        Self::rows(children, depth, total_width)
            .into_iter()
            .map(|row| row.text)
            .collect()
    }
}

impl crate::widgets::Interactive for MarkdownBlockQuoteBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

/// Python `MarkdownBlockQuote` holds selectable paragraph blocks: a drag
/// selects their text (without the quote bars), one line per paragraph.
impl crate::widgets::Selectable for MarkdownBlockQuoteBlock {
    fn allow_select(&self) -> bool {
        true
    }

    fn selection_at(&self, x: u16, y: u16) -> Option<crate::widgets::WidgetSelectionAnchor> {
        let rows = Self::rows(&self.children, 0, self.layout_width.max(1));
        let (paragraph, source, _, prefix_cells) = rows.get(usize::from(y))?.source?;
        let text = self.selection_text();
        let line = text.split('\n').nth(paragraph)?;
        let x = usize::from(x).saturating_sub(prefix_cells);
        let byte = source.byte_at(line, x, usize::MAX, crate::style::TextAlign::Left);
        Some(crate::selection::anchor(
            unicode_segmentation::UnicodeSegmentation::graphemes(&line[..byte], true).count(),
            paragraph,
        ))
    }

    fn selection_all_range(
        &self,
    ) -> Option<(
        crate::widgets::WidgetSelectionAnchor,
        crate::widgets::WidgetSelectionAnchor,
    )> {
        Some(super::content_selection::ContentSelection::all_range(
            &self.selection_text(),
        ))
    }

    fn update_selection(
        &mut self,
        from: crate::widgets::WidgetSelectionAnchor,
        to: crate::widgets::WidgetSelectionAnchor,
    ) -> bool {
        self.text_selection.update(from, to)
    }

    fn clear_selection(&mut self) -> bool {
        self.text_selection.clear()
    }

    fn get_selection(&self) -> Option<String> {
        self.text_selection.extract(&self.selection_text())
    }
}

impl crate::widgets::Layout for MarkdownBlockQuoteBlock {
    fn layout_height(&self) -> Option<usize> {
        Some(Self::render_lines(&self.children, 0, self.layout_width.max(1)).len())
    }
}

impl crate::widgets::Render for MarkdownBlockQuoteBlock {
    fn render(&self, _console: &Console, options: &ConsoleOptions) -> Segments {
        let width = options.size.0.max(self.layout_width.max(1));
        let selection_style = if self.text_selection.is_active() {
            super::content_selection::selection_rich_style(
                self,
                super::content_selection::current_surface(),
            )
        } else {
            None
        };
        let Some(selected) = selection_style else {
            let lines = Self::render_lines(&self.children, 0, width);
            let mut segments: Vec<Segment> = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                if idx > 0 {
                    segments.push(Segment::new("\n"));
                }
                segments.push(Segment::new(line.clone()));
            }
            return Segments::from(segments);
        };
        // With a selection: split each row around its selected span.
        let text = self.selection_text();
        let paragraphs: Vec<&str> = text.split('\n').collect();
        let mut segments: Vec<Segment> = Vec::new();
        for (idx, row) in Self::rows(&self.children, 0, width).into_iter().enumerate() {
            if idx > 0 {
                segments.push(Segment::new("\n"));
            }
            let span = row.source.and_then(|(paragraph, source, prefix_bytes, _)| {
                let line = paragraphs.get(paragraph)?;
                let (start, end) = self.text_selection.line_span(paragraph, line)?;
                // Row-local byte range: the row is `prefix + line[source.start..]`.
                let lo = start.max(source.start) - source.start + prefix_bytes;
                let hi = end.min(source.end).saturating_sub(source.start) + prefix_bytes;
                (hi > lo).then_some((lo, hi))
            });
            for (piece, style) in
                super::content_selection::split_selected(&row.text, 0, span, None, |_| {
                    Some(selected)
                })
            {
                segments.push(match style {
                    Some(style) => Segment::styled(piece, style),
                    None => Segment::new(piece),
                });
            }
        }
        Segments::from(segments)
    }

    fn style_type(&self) -> &'static str {
        "MarkdownBlockQuote"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

#[derive(Debug)]
#[widget(Layout, Selectable)]
struct MarkdownBullet {
    symbol: String,
    /// Whether a screen selection covers this bullet.
    selected: bool,
}

impl MarkdownBullet {
    fn new(symbol: String) -> Self {
        Self {
            symbol,
            selected: false,
        }
    }
}

impl crate::widgets::Layout for MarkdownBullet {
    fn content_width(&self) -> Option<usize> {
        Some(rich_rs::cell_len(&self.symbol).max(1))
    }
}

/// Python `MarkdownBullet.get_selection` returns `(symbol, " ")`: a selected
/// bullet contributes its whole symbol, followed by a space.
impl crate::widgets::Selectable for MarkdownBullet {
    fn allow_select(&self) -> bool {
        true
    }

    fn selection_all_range(
        &self,
    ) -> Option<(
        crate::widgets::WidgetSelectionAnchor,
        crate::widgets::WidgetSelectionAnchor,
    )> {
        Some(super::content_selection::ContentSelection::all_range(
            &self.symbol,
        ))
    }

    fn update_selection(
        &mut self,
        _from: crate::widgets::WidgetSelectionAnchor,
        _to: crate::widgets::WidgetSelectionAnchor,
    ) -> bool {
        !std::mem::replace(&mut self.selected, true)
    }

    fn clear_selection(&mut self) -> bool {
        std::mem::replace(&mut self.selected, false)
    }

    fn get_selection(&self) -> Option<String> {
        self.selected.then(|| self.symbol.clone())
    }

    fn selection_ending(&self) -> &'static str {
        " "
    }
}

impl crate::widgets::Render for MarkdownBullet {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        if self.selected {
            let surface = super::content_selection::current_surface();
            if let Some(style) = super::content_selection::selection_rich_style(self, surface) {
                return Segments::from(vec![Segment::styled(self.symbol.clone(), style)]);
            }
        }
        Segments::from(vec![Segment::new(self.symbol.clone())])
    }

    fn style_type(&self) -> &'static str {
        "MarkdownBullet"
    }
}

#[derive(Debug)]
#[widget(Focus, Interactive, Layout, Selectable)]
struct MarkdownInlineItem {
    inline_doc: InlineTextDoc,
    layout_width: usize,
    hovered_link: Option<String>,
}

impl MarkdownInlineItem {
    fn new(raw: String) -> Self {
        Self {
            inline_doc: InlineTextDoc::parse(&raw),
            layout_width: 0,
            hovered_link: None,
        }
    }
}

impl crate::widgets::Focus for MarkdownInlineItem {
    fn mouse_interactive(&self) -> bool {
        true
    }
}

impl crate::widgets::Interactive for MarkdownInlineItem {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }

    fn on_mouse_move(&mut self, x: u16, y: u16) -> bool {
        let hovered = self
            .inline_doc
            .link_at_coords(x, y, self.layout_width.max(1))
            .map(ToString::to_string);
        if hovered != self.hovered_link {
            self.hovered_link = hovered;
            return true;
        }
        false
    }

    fn on_node_state_changed(
        &mut self,
        _old: crate::widgets::NodeState,
        new: crate::widgets::NodeState,
    ) {
        if !new.hovered {
            self.hovered_link = None;
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut crate::event::WidgetCtx) {
        if let Event::MouseUp(mouse) = event
            && mouse.target.is_some_and(|t| t == self.node_id())
            && let Some(href) =
                self.inline_doc
                    .link_at_coords(mouse.x, mouse.y, self.layout_width.max(1))
        {
            ctx.post_message(ActionDispatchRequested {
                action: format_markdown_link_action(href),
            });
            ctx.set_handled();
        }
    }
}

impl crate::widgets::Layout for MarkdownInlineItem {
    fn layout_height(&self) -> Option<usize> {
        Some(self.inline_doc.rendered_height(self.layout_width.max(1)))
    }
}

impl crate::widgets::Render for MarkdownInlineItem {
    fn render(&self, console: &Console, options: &ConsoleOptions) -> Segments {
        self.inline_doc
            .render_for_widget(self, console, options, self.hovered_link.as_deref())
    }

    fn style_type(&self) -> &'static str {
        "MarkdownParagraph"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

#[widget(Interactive, Layout)]
struct MarkdownListItemBlock {
    symbol: String,
    item_inline_doc: InlineTextDoc,
    layout_width: usize,
    children: Vec<Box<dyn Widget>>,
}

impl MarkdownListItemBlock {
    fn new(symbol: String, _item_text: String, item_markup: String) -> Self {
        let content = Vertical::new().with_child(MarkdownInlineItem::new(item_markup.clone()));
        let children: Vec<Box<dyn Widget>> = vec![
            Box::new(MarkdownBullet::new(symbol.clone())),
            Box::new(content),
        ];
        Self {
            symbol,
            item_inline_doc: InlineTextDoc::parse(&item_markup),
            layout_width: 0,
            children,
        }
    }
}

impl crate::widgets::Interactive for MarkdownListItemBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

impl crate::widgets::Layout for MarkdownListItemBlock {
    fn layout_height(&self) -> Option<usize> {
        let bullet_width = rich_rs::cell_len(&self.symbol).max(1);
        let content_width = self.layout_width.saturating_sub(bullet_width).max(1);
        Some(self.item_inline_doc.rendered_height(content_width))
    }
}

impl crate::widgets::Render for MarkdownListItemBlock {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn style_type(&self) -> &'static str {
        "MarkdownListItem"
    }

    fn compose(&mut self) -> crate::compose::ComposeResult {
        std::mem::take(&mut self.children)
            .into_iter()
            .map(crate::compose::ChildDecl::new)
            .collect()
    }
}

#[widget(Interactive, Layout)]
struct MarkdownListBlock {
    ordered: bool,
    items: Vec<String>,
    item_inline_docs: Vec<InlineTextDoc>,
    layout_width: usize,
    children: Vec<Box<dyn Widget>>,
}

impl MarkdownListBlock {
    fn new(ordered: bool, items: Vec<String>, item_markups: Vec<String>) -> Self {
        let items_copy = items.clone();
        let children: Vec<Box<dyn Widget>> = if ordered {
            let width = items.len().to_string().len().saturating_add(2).max(2);
            items
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    Box::new(MarkdownListItemBlock::new(
                        format!("{:>width$}", format!("{}. ", index + 1), width = width),
                        item,
                        item_markups.get(index).cloned().unwrap_or_else(String::new),
                    )) as Box<dyn Widget>
                })
                .collect()
        } else {
            const BULLET: &str = "• ";
            items
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    Box::new(MarkdownListItemBlock::new(
                        BULLET.to_string(),
                        item,
                        item_markups.get(index).cloned().unwrap_or_else(String::new),
                    )) as Box<dyn Widget>
                })
                .collect()
        };
        Self {
            ordered,
            items: items_copy,
            item_inline_docs: item_markups
                .into_iter()
                .map(|item| InlineTextDoc::parse(&item))
                .collect(),
            layout_width: 0,
            children,
        }
    }
}

impl crate::widgets::Interactive for MarkdownListBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

impl crate::widgets::Layout for MarkdownListBlock {
    fn layout_height(&self) -> Option<usize> {
        let width = self.layout_width.max(1);
        let bullet_width = if self.ordered {
            self.items.len().to_string().len().saturating_add(2).max(2)
        } else {
            2
        };
        let text_width = width.saturating_sub(bullet_width).max(1);
        let content_height = self
            .item_inline_docs
            .iter()
            .map(|item| item.rendered_height(text_width))
            .sum::<usize>()
            .max(1);
        Some(content_height)
    }
}

impl crate::widgets::Render for MarkdownListBlock {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn style_type(&self) -> &'static str {
        if self.ordered {
            "MarkdownOrderedList"
        } else {
            "MarkdownBulletList"
        }
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownList", "MarkdownBlock"]
    }

    fn compose(&mut self) -> crate::compose::ComposeResult {
        std::mem::take(&mut self.children)
            .into_iter()
            .map(crate::compose::ChildDecl::new)
            .collect()
    }
}

#[derive(Debug)]
#[widget(Focus, Interactive, Layout, HasTooltip, Selectable)]
struct MarkdownTableCell {
    text: String,
    inline_doc: InlineTextDoc,
    layout_width: usize,
    hovered_link: Option<String>,
    seed: NodeSeed,
}

impl MarkdownTableCell {
    fn new(text: String, raw: String, classes: Vec<String>) -> Self {
        let seed = NodeSeed {
            classes,
            ..NodeSeed::default()
        };
        Self {
            text,
            inline_doc: InlineTextDoc::parse(&raw),
            layout_width: 0,
            hovered_link: None,
            seed,
        }
    }
}

impl crate::widgets::Focus for MarkdownTableCell {
    fn mouse_interactive(&self) -> bool {
        true
    }
}

impl crate::widgets::Interactive for MarkdownTableCell {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }

    fn on_mouse_move(&mut self, x: u16, y: u16) -> bool {
        let hovered = self
            .inline_doc
            .link_at_coords(x, y, self.layout_width.max(1))
            .map(ToString::to_string);
        if hovered != self.hovered_link {
            self.hovered_link = hovered;
            return true;
        }
        false
    }

    fn on_node_state_changed(
        &mut self,
        _old: crate::widgets::NodeState,
        new: crate::widgets::NodeState,
    ) {
        if !new.hovered {
            self.hovered_link = None;
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut crate::event::WidgetCtx) {
        if let Event::MouseUp(mouse) = event
            && mouse.target.is_some_and(|t| t == self.node_id())
            && let Some(href) =
                self.inline_doc
                    .link_at_coords(mouse.x, mouse.y, self.layout_width.max(1))
        {
            ctx.post_message(ActionDispatchRequested {
                action: format_markdown_link_action(href),
            });
            ctx.set_handled();
        }
    }
}

impl crate::widgets::Layout for MarkdownTableCell {
    fn layout_height(&self) -> Option<usize> {
        let _ = &self.text;
        Some(1)
    }
}

impl crate::widgets::HasTooltip for MarkdownTableCell {
    fn tooltip(&self) -> Option<String> {
        let value = self.text.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }

    fn tooltip_anchor(&self) -> Option<(u16, u16)> {
        // Keep tooltip placement pinned to this cell's local center so runtime
        // can convert through scroll-aware content-local coordinates.
        let x = (self.layout_width.max(1) / 2).min(u16::MAX as usize) as u16;
        Some((x, 0))
    }
}

impl crate::widgets::Render for MarkdownTableCell {
    fn render(&self, console: &Console, options: &ConsoleOptions) -> Segments {
        let mut one_line = options.clone();
        one_line.max_height = 1;
        one_line.size.1 = 1;
        self.inline_doc
            .render_for_widget(self, console, &one_line, self.hovered_link.as_deref())
    }

    fn style_type(&self) -> &'static str {
        "MarkdownTableCell"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }
}

fn table_cell_content_width(markup: &str) -> usize {
    rich_rs::cell_len(&InlineTextDoc::parse(markup).plain).max(1)
}

/// Minimal (wrap) width of a table cell: the widest single word (the
/// `padding: 0 1` cell gutter is added by the caller). Mirrors Python's
/// `visualize(...).get_minimal_width` plus `styles.gutter.width` used for the
/// grid `auto_minimum` column minimums (textual/src/textual/layouts/grid.py:256-271).
fn table_cell_minimal_width(markup: &str) -> usize {
    InlineTextDoc::parse(markup)
        .plain
        .split_whitespace()
        .map(rich_rs::cell_len)
        .max()
        .unwrap_or(1)
        .max(1)
}

fn compute_markdown_table_column_fractions(
    header_markups: &[String],
    row_markups: &[Vec<String>],
    column_count: usize,
) -> Vec<crate::style::Scalar> {
    let columns = column_count.max(1);
    (0..columns)
        .map(|column| {
            let mut max_content = header_markups
                .get(column)
                .map(|cell| table_cell_content_width(cell))
                .unwrap_or(1);
            for row in row_markups {
                if let Some(cell) = row.get(column) {
                    max_content = max_content.max(table_cell_content_width(cell));
                }
            }
            // Python resolves each `grid-columns: auto` track to the column's
            // max content width + the cell's `padding: 0 1` gutter
            // (textual/src/textual/layouts/grid.py:234-254), then
            // `GridLayout.expand` scales those widths PROPORTIONALLY to fill
            // the table (textual/src/textual/_resolve.py:74-81). Proportional
            // scaling of fixed weights is exactly `fr` track resolution, so
            // handing the auto widths as fraction weights reproduces Python's
            // expand path bit-for-bit (both use exact rationals + cumulative
            // floor over gutter-interleaved offsets).
            crate::style::Scalar::Fraction(max_content.saturating_add(2) as f32)
        })
        .collect()
}

/// Estimate final integer column widths for a Markdown table.
///
/// Port of Python's grid track resolution for this widget's configuration
/// (`grid-columns: auto` + `expand`/`shrink`/`auto_minimum`, gutter 1):
/// `textual/src/textual/_resolve.py::resolve` (lines 18-120) as invoked from
/// `textual/src/textual/layouts/grid.py:273-283`.
///
/// Only feeds row-height estimation; the real column layout is the fraction
/// weights above resolved by `crate::layout::grid`.
fn compute_markdown_table_column_widths(
    header_markups: &[String],
    row_markups: &[Vec<String>],
    table_width: usize,
    column_count: usize,
) -> Vec<usize> {
    let columns = column_count.max(1);
    let gutter = 1usize; // `grid-gutter: 1 1`
    let total_gutter = gutter * columns.saturating_sub(1);

    // Auto track widths and `auto_minimum` minimums (content + `padding: 0 1`).
    let mut widths: Vec<f64> = Vec::with_capacity(columns);
    let mut minimums: Vec<f64> = Vec::with_capacity(columns);
    for column in 0..columns {
        let mut max_content = header_markups
            .get(column)
            .map(|cell| table_cell_content_width(cell))
            .unwrap_or(1);
        let mut minimal = header_markups
            .get(column)
            .map(|cell| table_cell_minimal_width(cell))
            .unwrap_or(1);
        for row in row_markups {
            if let Some(cell) = row.get(column) {
                max_content = max_content.max(table_cell_content_width(cell));
                minimal = minimal.max(table_cell_minimal_width(cell));
            }
        }
        widths.push(max_content.saturating_add(2) as f64);
        minimums.push(minimal.saturating_add(2) as f64);
    }

    let total_space = table_width.saturating_sub(total_gutter) as f64;
    let mut used_space: f64 = widths.iter().sum();

    // Python `_resolve.py:74-81` (expand): grow proportionally to fill.
    if used_space > 0.0 && total_space > used_space {
        let remaining = total_space - used_space;
        for width in widths.iter_mut() {
            *width += (*width / used_space) * remaining;
        }
    } else if used_space > total_space {
        // Python `_resolve.py:82-100` (shrink): first pull columns toward their
        // minimums in order, then shrink proportionally if still over budget.
        let mut excess = used_space - total_space;
        for index in 0..columns {
            let width = widths[index];
            let remove = (width / used_space).max(1.0) * excess;
            let updated = minimums[index].max(width - remove);
            widths[index] = updated;
            used_space = used_space - width + updated;
            excess = used_space - total_space;
            if excess <= 0.0 {
                break;
            }
        }
        used_space = widths.iter().sum();
        excess = used_space - total_space;
        if excess > 0.0 && used_space > 0.0 {
            for width in widths.iter_mut() {
                *width -= (*width / used_space) * excess;
            }
        }
    }

    // Python `_resolve.py:102-115`: integerize via cumulative floor over
    // gutter-interleaved offsets.
    let mut result = Vec::with_capacity(columns);
    let mut acc = 0.0f64;
    let mut prev_offset = 0i64;
    for width in &widths {
        acc += width;
        let offset = acc.floor() as i64;
        result.push((offset - prev_offset).max(0) as usize);
        acc += gutter as f64;
        prev_offset = acc.floor() as i64;
    }
    result
}

fn estimate_markdown_table_row_heights(
    header_markups: &[String],
    row_markups: &[Vec<String>],
    column_widths: &[usize],
    row_count_hint: usize,
) -> Vec<usize> {
    let _ = (header_markups, row_markups, column_widths);
    let mut row_heights: Vec<usize> = vec![1];
    row_heights.extend(vec![1; row_markups.len()]);

    if row_heights.len() < row_count_hint {
        row_heights.resize(row_count_hint, 1);
    }
    if row_heights.is_empty() {
        row_heights.push(1);
    }
    row_heights
}

fn estimate_markdown_table_height(
    header_markups: &[String],
    row_markups: &[Vec<String>],
    table_width: usize,
    column_count: usize,
    row_count_hint: usize,
) -> usize {
    // Python grid keyline reserves a 1-cell ring around content.
    let table_width = table_width.saturating_sub(2).max(1);
    let column_widths = compute_markdown_table_column_widths(
        header_markups,
        row_markups,
        table_width,
        column_count,
    );
    let row_heights = estimate_markdown_table_row_heights(
        header_markups,
        row_markups,
        &column_widths,
        row_count_hint,
    );
    let vertical_gutter = row_heights.len().saturating_sub(1); // `grid-gutter: 1 1`
    row_heights
        .into_iter()
        .sum::<usize>()
        .saturating_add(vertical_gutter)
        .saturating_add(2)
        .max(1)
}

#[widget(Interactive, Layout)]
struct MarkdownTableContentBlock {
    column_count: usize,
    header_markups: Vec<String>,
    row_count: usize,
    row_markups: Vec<Vec<String>>,
    layout_width: usize,
    children: Vec<Box<dyn Widget>>,
    /// Computed row heights from the last on_layout call; contributed via style() hook.
    grid_rows: Option<Vec<crate::style::Scalar>>,
    seed: NodeSeed,
}

impl MarkdownTableContentBlock {
    fn new(
        headers: Vec<String>,
        header_markups: Vec<String>,
        rows: Vec<Vec<String>>,
        row_markups: Vec<Vec<String>>,
    ) -> Self {
        let column_count = headers.len().max(1) as u16;
        let mut effective_header_markups = Vec::with_capacity(headers.len());
        for (index, header) in headers.iter().enumerate() {
            effective_header_markups.push(
                header_markups
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| header.clone()),
            );
        }
        let mut effective_row_markups: Vec<Vec<String>> = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            let mut effective_row = Vec::with_capacity(row.len());
            for (cell_index, cell) in row.iter().enumerate() {
                effective_row.push(
                    row_markups
                        .get(row_index)
                        .and_then(|cells| cells.get(cell_index))
                        .cloned()
                        .unwrap_or_else(|| cell.clone()),
                );
            }
            effective_row_markups.push(effective_row);
        }
        let row_count = rows.len().saturating_add(1).max(1);
        let column_fractions = compute_markdown_table_column_fractions(
            &effective_header_markups,
            &effective_row_markups,
            column_count as usize,
        );
        let mut children: Vec<Box<dyn Widget>> = Vec::new();
        for (index, header) in headers.into_iter().enumerate() {
            children.push(Box::new(MarkdownTableCell::new(
                header,
                effective_header_markups
                    .get(index)
                    .cloned()
                    .unwrap_or_else(String::new),
                vec!["header".to_string(), "markdown-table--header".to_string()],
            )));
        }
        for (row_index, row) in rows.into_iter().enumerate() {
            for (cell_index, cell) in row.into_iter().enumerate() {
                children.push(Box::new(MarkdownTableCell::new(
                    cell,
                    effective_row_markups
                        .get(row_index)
                        .and_then(|cells| cells.get(cell_index))
                        .cloned()
                        .unwrap_or_else(String::new),
                    vec!["cell".to_string()],
                )));
            }
        }
        let mut seed = NodeSeed::default();
        seed.styles.style.grid_size_columns = Some(column_count);
        seed.styles.style.grid_size_rows = Some(row_count as u16);
        seed.styles.style.grid_columns = Some(column_fractions);
        Self {
            column_count: column_count as usize,
            header_markups: effective_header_markups,
            row_count,
            row_markups: effective_row_markups,
            layout_width: 0,
            children,
            grid_rows: None,
            seed,
        }
    }
}

impl crate::widgets::Interactive for MarkdownTableContentBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
        let content_width = self.layout_width.saturating_sub(2).max(1);
        let column_widths = compute_markdown_table_column_widths(
            &self.header_markups,
            &self.row_markups,
            content_width,
            self.column_count,
        );
        let mut row_heights = estimate_markdown_table_row_heights(
            &self.header_markups,
            &self.row_markups,
            &column_widths,
            self.row_count,
        );
        if row_heights.len() < self.row_count {
            row_heights.resize(self.row_count, 1);
        }
        // Rule 6: post-layout style contribution via style() hook instead of
        // mutating stored inline styles.
        self.grid_rows = Some(
            row_heights
                .into_iter()
                .map(|height| crate::style::Scalar::Cells(height.min(u16::MAX as usize) as u16))
                .collect(),
        );
    }
}

impl crate::widgets::Layout for MarkdownTableContentBlock {
    fn style(&self) -> Option<crate::style::Style> {
        self.grid_rows.as_ref().map(|rows| crate::style::Style {
            grid_rows: Some(rows.clone()),
            ..Default::default()
        })
    }

    fn layout_height(&self) -> Option<usize> {
        Some(estimate_markdown_table_height(
            &self.header_markups,
            &self.row_markups,
            self.layout_width.max(1),
            self.column_count,
            self.row_count,
        ))
    }
}

impl crate::widgets::Render for MarkdownTableContentBlock {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn style_type(&self) -> &'static str {
        "MarkdownTableContent"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }

    fn compose(&mut self) -> crate::compose::ComposeResult {
        std::mem::take(&mut self.children)
            .into_iter()
            .map(crate::compose::ChildDecl::new)
            .collect()
    }
}

#[widget(Interactive, Layout)]
struct MarkdownTableBlock {
    column_count: usize,
    header_markups: Vec<String>,
    row_count: usize,
    row_markups: Vec<Vec<String>>,
    layout_width: usize,
    children: Vec<Box<dyn Widget>>,
}

impl MarkdownTableBlock {
    fn new(
        headers: Vec<String>,
        header_markups: Vec<String>,
        rows: Vec<Vec<String>>,
        row_markups: Vec<Vec<String>>,
    ) -> Self {
        let mut effective_header_markups = Vec::with_capacity(headers.len());
        for (index, header) in headers.iter().enumerate() {
            effective_header_markups.push(
                header_markups
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| header.clone()),
            );
        }
        let mut effective_row_markups: Vec<Vec<String>> = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            let mut effective_row = Vec::with_capacity(row.len());
            for (cell_index, cell) in row.iter().enumerate() {
                effective_row.push(
                    row_markups
                        .get(row_index)
                        .and_then(|cells| cells.get(cell_index))
                        .cloned()
                        .unwrap_or_else(|| cell.clone()),
                );
            }
            effective_row_markups.push(effective_row);
        }
        let column_count = headers.len().max(1);
        let row_count = rows.len().saturating_add(1).max(1);
        Self {
            column_count,
            header_markups: effective_header_markups.clone(),
            row_count,
            row_markups: effective_row_markups.clone(),
            layout_width: 0,
            children: vec![Box::new(MarkdownTableContentBlock::new(
                headers,
                effective_header_markups,
                rows,
                effective_row_markups,
            ))],
        }
    }
}

impl crate::widgets::Interactive for MarkdownTableBlock {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if width > 1 {
            self.layout_width = usize::from(width);
        }
    }
}

impl crate::widgets::Layout for MarkdownTableBlock {
    fn layout_height(&self) -> Option<usize> {
        Some(estimate_markdown_table_height(
            &self.header_markups,
            &self.row_markups,
            self.layout_width.max(1),
            self.column_count,
            self.row_count,
        ))
    }
}

impl crate::widgets::Render for MarkdownTableBlock {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn style_type(&self) -> &'static str {
        "MarkdownTable"
    }

    fn style_type_aliases(&self) -> &[&'static str] {
        &["MarkdownBlock"]
    }

    fn compose(&mut self) -> crate::compose::ComposeResult {
        std::mem::take(&mut self.children)
            .into_iter()
            .map(crate::compose::ChildDecl::new)
            .collect()
    }
}

/// One top-level block of a Markdown document: its byte range in the source
/// and whether it is a blockquote (which has a dedicated widget builder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TopLevelBlock {
    pub(super) range: std::ops::Range<usize>,
    pub(super) blockquote: bool,
}

fn markdown_parser_options() -> MdOptions {
    let mut options = MdOptions::empty();
    options.insert(MdOptions::ENABLE_TABLES);
    options.insert(MdOptions::ENABLE_STRIKETHROUGH);
    options.insert(MdOptions::ENABLE_TASKLISTS);
    options.insert(MdOptions::ENABLE_HEADING_ATTRIBUTES);
    options
}

/// Split a Markdown document into its top-level blocks (the analogue of
/// markdown-it's level-0 tokens, whose `map` Python's `Markdown.append` uses
/// to find where re-parsing must resume).
pub(super) fn top_level_blocks(markup: &str) -> Vec<TopLevelBlock> {
    let mut top_level = MdParser::new_ext(markup, markdown_parser_options())
        .into_offset_iter()
        .peekable();
    let mut blocks = Vec::new();
    while let Some((event, range)) = top_level.next() {
        match &event {
            MdEvent::Start(MdTag::BlockQuote(_)) => {
                blocks.push(TopLevelBlock {
                    range,
                    blockquote: true,
                });
                // Skip the rest of this blockquote's events in the top-level stream.
                skip_until_blockquote_end(&mut top_level);
            }
            MdEvent::Start(_) | MdEvent::Rule => {
                blocks.push(TopLevelBlock {
                    range,
                    blockquote: false,
                });
                // Consume the rest of this top-level block's events.
                skip_balanced_block(&mut top_level, &event);
            }
            _ => {}
        }
    }
    blocks
}

/// Build the child widgets for one top-level block from its source slice.
///
/// Blockquotes are re-parsed into a nested quote tree so we control the `▌`
/// bar/indent rendering ourselves (Python renders them with a dedicated
/// `MarkdownBlockQuote` widget); every other block goes through the shared
/// `parse_markdown_blocks` path. Usually yields one widget; a block the widget
/// set does not render (for example raw HTML) yields none.
pub(super) fn build_block_widgets(slice: &str, blockquote: bool) -> Vec<Box<dyn Widget>> {
    let mut children: Vec<Box<dyn Widget>> = Vec::new();
    if blockquote {
        let mut inner = MdParser::new_ext(slice, markdown_parser_options()).peekable();
        // Advance to the opening BlockQuote of the slice.
        let mut quote_children = Vec::new();
        while let Some(ev) = inner.next() {
            if let MdEvent::Start(MdTag::BlockQuote(_)) = ev {
                quote_children = parse_quote_children(&mut inner);
                break;
            }
        }
        if !quote_children.is_empty() {
            children.push(Box::new(MarkdownBlockQuoteBlock::new(quote_children)));
        }
    } else {
        for block in parse_markdown_blocks(slice) {
            push_block_widget(&mut children, block);
        }
    }
    children
}

/// Build the per-block child widgets for a whole Markdown document.
///
/// Walks the top-level blocks ([`top_level_blocks`]) and builds each one from
/// its own source slice ([`build_block_widgets`]), so document order is
/// preserved and the result matches what incremental `Markdown::append`
/// builds block by block.
#[cfg(test)]
fn build_markdown_children(markup: &str) -> Vec<Box<dyn Widget>> {
    top_level_blocks(markup)
        .into_iter()
        .flat_map(|block| {
            build_block_widgets(markup.get(block.range).unwrap_or(""), block.blockquote)
        })
        .collect()
}

/// Skip events until the matching `End(BlockQuote)` for the blockquote whose
/// `Start` was just consumed (balanced over nested blockquotes).
fn skip_until_blockquote_end<'a, I>(parser: &mut std::iter::Peekable<I>)
where
    I: Iterator<Item = (MdEvent<'a>, std::ops::Range<usize>)>,
{
    let mut depth = 1usize;
    for (event, _) in parser.by_ref() {
        match event {
            MdEvent::Start(MdTag::BlockQuote(_)) => depth += 1,
            MdEvent::End(MdTagEnd::BlockQuote(_)) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// Consume the remaining events of a top-level container block whose `Start`
/// was just read, stopping after its matching `End`. Leaf events (`Rule`) and
/// blocks already fully consumed are handled by the caller.
fn skip_balanced_block<'a, I>(parser: &mut std::iter::Peekable<I>, start: &MdEvent<'a>)
where
    I: Iterator<Item = (MdEvent<'a>, std::ops::Range<usize>)>,
{
    let target_end = match start {
        MdEvent::Start(tag) => tag.to_end(),
        _ => return,
    };
    let mut depth = 1usize;
    for (event, _) in parser.by_ref() {
        match event {
            MdEvent::Start(tag) if tag.to_end() == target_end => depth += 1,
            MdEvent::End(end) if end == target_end => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
}

fn push_block_widget(children: &mut Vec<Box<dyn Widget>>, block: MarkdownBlock) {
    match block {
        MarkdownBlock::Heading { level, text, .. } => {
            children.push(Box::new(MarkdownHeadingBlock::new(level, text)));
        }
        MarkdownBlock::Paragraph { raw, .. } => {
            children.push(Box::new(MarkdownParagraphBlock::new(raw)));
        }
        MarkdownBlock::List {
            ordered,
            items,
            item_markups,
            ..
        } => {
            children.push(Box::new(MarkdownListBlock::new(
                ordered,
                items,
                item_markups,
            )));
        }
        MarkdownBlock::Table {
            headers,
            header_markups,
            rows,
            row_markups,
            ..
        } => {
            children.push(Box::new(MarkdownTableBlock::new(
                headers,
                header_markups,
                rows,
                row_markups,
            )));
        }
        MarkdownBlock::CodeFence { language, code, .. } => {
            children.push(Box::new(MarkdownFenceBlock::new(language, code)));
        }
        MarkdownBlock::HorizontalRule => {
            children.push(Box::new(MarkdownHorizontalRuleBlock::new()));
        }
    }
}

/// Measure one top-level block widget for `Markdown`'s intrinsic height.
///
/// The caller must have pushed the `Markdown`'s own selector/style context
/// (`push_style_context`) so descendant CSS (`Markdown > MarkdownParagraph`)
/// resolves as it will in the tree. Mirrors `extract_child_spec` box heights:
/// an explicit cells height is border-box; auto/unset heights are PURE content
/// from `layout_height()` plus the child's own vertical padding+border (the
/// layout side owns chrome). Without the chrome the measure under-reports
/// scroll height for padded blocks (e.g. MarkdownFence `padding: 1 2`).
pub(super) fn measure_block_widget(
    child: &mut dyn Widget,
    layout_width: u16,
) -> super::markdown_blocks::BlockMeasure {
    let child_meta = crate::css::selector_meta_generic(child);
    let child_style = crate::css::resolve_style(child, &child_meta);
    let margin = child_style.effective_margin();
    let padding = child_style.effective_padding();
    let (border_top, border_bottom, border_left, border_right) =
        border_spacing_from_style(&child_style);
    let horizontal_inset = margin.left as usize
        + margin.right as usize
        + padding.left as usize
        + padding.right as usize
        + border_left
        + border_right;
    let child_content_width = (layout_width as usize)
        .saturating_sub(horizontal_inset)
        .max(1)
        .min(u16::MAX as usize) as u16;
    child.on_layout(child_content_width, 1);
    let height = match child_style.height.as_ref() {
        Some(crate::style::Scalar::Cells(cells)) => usize::from(*cells).max(1),
        _ => child
            .layout_height()
            .unwrap_or(1)
            .max(1)
            .saturating_add(padding.top as usize)
            .saturating_add(padding.bottom as usize)
            .saturating_add(border_top)
            .saturating_add(border_bottom),
    };
    super::markdown_blocks::BlockMeasure {
        margin_top: margin.top as usize,
        margin_bottom: margin.bottom as usize,
        height,
    }
}

impl Markdown {
    crate::seed_ident_methods!();

    /// Run `f` against the block list with this widget's CSS context pushed,
    /// so block measurement resolves descendant selectors correctly.
    fn with_block_context<R>(
        &mut self,
        f: impl FnOnce(&mut super::markdown_blocks::MarkdownBlocks, &str, u16) -> R,
    ) -> R {
        let parent_meta = crate::css::selector_meta_generic(self);
        let parent_style = crate::css::resolve_style(self, &parent_meta);
        crate::css::push_style_context(parent_meta, parent_style);
        let width = self.layout_width.clamp(1, u16::MAX as usize) as u16;
        let result = f(&mut self.blocks, &self.markup, width);
        crate::css::pop_style_context();
        result
    }

    /// Re-parse the whole document into blocks (staging a full child swap).
    /// The blocks are measured by the next layout pass.
    fn rebuild_blocks(&mut self) {
        self.blocks.reset(&self.markup);
        self.headings = parse_markdown_headings_with_lines(&self.markup);
    }

    /// The document's table of contents as `(level, title, block_id)` (Python
    /// `Markdown.table_of_contents`), the payload of
    /// [`MarkdownTableOfContentsUpdated`](crate::message::MarkdownTableOfContentsUpdated).
    pub fn table_of_contents(&self) -> Vec<(usize, String, String)> {
        let ids = super::markdown_viewer::heading_block_ids(
            self.headings.iter().map(|(_, title, _)| title.as_str()),
        );
        self.headings
            .iter()
            .zip(ids)
            .map(|((level, title, _), id)| (*level, title.clone(), id))
            .collect()
    }

    fn with_markup(markup: String, shared_markup: Option<Arc<RwLock<String>>>) -> Self {
        let mut markdown = Self {
            markup,
            shared_markup,
            layout_width: 1,
            can_focus: false,
            blocks: Default::default(),
            flush_requested: false,
            headings: Vec::new(),
            toc_pending: false,
            seed: NodeSeed::default(),
        };
        markdown.rebuild_blocks();
        markdown
    }

    pub fn new(markup: impl Into<String>) -> Self {
        Self::with_markup(markup.into(), None)
    }

    /// Create a Markdown widget with shared content driven by a parent widget.
    ///
    /// The parent (e.g. `MarkdownViewer`) writes new content into the `Arc<RwLock<String>>`,
    /// and `on_layout()` syncs `self.markup` from it before the next height computation.
    pub fn with_shared_markup(shared: Arc<RwLock<String>>) -> Self {
        let initial = shared.read().map(|s| s.clone()).unwrap_or_default();
        Self::with_markup(initial, Some(shared))
    }

    pub fn with_can_focus(mut self, can_focus: bool) -> Self {
        self.can_focus = can_focus;
        self
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.seed.css_id = Some(id.into());
        self
    }

    /// Replace the whole document (Python `Markdown.update`).
    ///
    /// On a mounted widget the block widgets are replaced by the same
    /// post-dispatch flush that applies other deferred widget commands (see
    /// [`append`](Self::append)), which also posts
    /// [`MarkdownTableOfContentsUpdated`](crate::message::MarkdownTableOfContentsUpdated)
    /// (Python `update` posts `TableOfContentsUpdated` every time).
    pub fn set_markup(&mut self, markup: impl Into<String>) {
        self.markup = markup.into();
        self.rebuild_blocks();
        self.toc_pending = true;
        self.request_flush();
    }

    /// The Markdown source of the document (Python `Markdown.source`).
    pub fn source(&self) -> &str {
        &self.markup
    }

    /// Append a fragment of Markdown to the document (Python
    /// `Markdown.append`).
    ///
    /// Only the last two top-level blocks and the new text are re-parsed;
    /// blocks the re-parse changed are replaced and new blocks are added
    /// after them, and every earlier block widget is left mounted as is.
    /// Appending the pieces of a document, in fragments of any size, renders
    /// the same as [`set_markup`](Self::set_markup) of the whole text.
    ///
    /// On a mounted widget, the changed block widgets are spliced into the
    /// tree by the post-dispatch flush of the handler, `Handle::update` or
    /// `WidgetCtx` query update that called this (Python: once the returned
    /// awaitable completes). Several appends in one dispatch produce a single
    /// splice. To append from a worker thread, or faster than the UI
    /// refreshes, use [`Markdown::get_stream`].
    ///
    /// On a widget driven by shared markup (`MarkdownViewer`), the fragment
    /// is appended to the shared source too, so the next sync keeps it.
    ///
    /// When the append changes the document's headings, the same flush posts
    /// [`MarkdownTableOfContentsUpdated`](crate::message::MarkdownTableOfContentsUpdated)
    /// (Python posts it when the re-parsed blocks contain a header); an
    /// append that leaves the heading list as it was posts nothing.
    pub fn append(&mut self, markdown: &str) {
        if markdown.is_empty() {
            return;
        }
        self.markup.push_str(markdown);
        if let Some(shared) = &self.shared_markup
            && let Ok(mut current) = shared.write()
        {
            current.push_str(markdown);
        }
        let (resume_byte, resume_line) = self.blocks.resume_point();
        self.blocks.append(&self.markup);
        self.update_headings_from(resume_byte, resume_line);
        self.request_flush();
    }

    /// Re-derive the heading list after an append: headings before the
    /// re-parse point (a top-level block start) are final, so only the tail
    /// from `(byte, line)` is scanned, keeping appends linear in the size of
    /// the re-parsed tail. Marks a table-of-contents update as owed when the
    /// `(level, title)` list changed.
    fn update_headings_from(&mut self, byte: usize, line: usize) {
        let tail = self.markup.get(byte..).unwrap_or("");
        let mut headings: Vec<(usize, String, usize)> = self
            .headings
            .iter()
            .filter(|(_, _, heading_line)| *heading_line < line)
            .cloned()
            .collect();
        headings.extend(
            parse_markdown_headings_with_lines(tail)
                .into_iter()
                .map(|(level, title, tail_line)| (level, title, tail_line + line)),
        );
        let changed = headings.len() != self.headings.len()
            || headings
                .iter()
                .zip(&self.headings)
                .any(|(new, old)| new.0 != old.0 || new.1 != old.1);
        self.headings = headings;
        if changed {
            self.toc_pending = true;
        }
    }

    /// Get a [`MarkdownStream`](crate::widgets::MarkdownStream) that appends
    /// to the mounted Markdown widget behind `markdown` (Python
    /// `Markdown.get_stream`).
    ///
    /// The stream can be written to from a worker thread (it is `Send + Sync`
    /// and cheap to clone); fragments written faster than they can be
    /// rendered are combined into a single append.
    ///
    /// ```ignore
    /// let stream = Markdown::get_stream(markdown_handle);
    /// ctx.request_worker_task(Some("stream"), move |_token| {
    ///     for chunk in fetch_chunks() {
    ///         stream.write(&chunk).map_err(|e| e.to_string())?;
    ///     }
    ///     stream.stop();
    ///     Ok(())
    /// });
    /// ```
    pub fn get_stream(markdown: crate::handle::Handle<Markdown>) -> crate::widgets::MarkdownStream {
        crate::widgets::MarkdownStream::new(markdown)
    }

    /// Splice any staged block widget changes into the arena tree (one
    /// deferred `SpliceChildren` command, applied by the current flush), and
    /// post an owed table-of-contents update.
    pub(crate) fn flush_pending_children(&mut self, ctx: &mut crate::event::WidgetCtx) {
        self.flush_requested = false;
        self.blocks.flush(ctx);
        if self.toc_pending {
            self.toc_pending = false;
            ctx.post_message(crate::message::MarkdownTableOfContentsUpdated {
                headings: self.table_of_contents(),
            });
        }
    }

    /// Queue one self-targeted command that splices the staged block changes,
    /// so they land in the post-dispatch flush of the current dispatch.
    ///
    /// Needs the dispatch context to name this node (a widget does not own its
    /// `NodeId`): handlers, `UpdateWidget` applies and `Handle::update` all
    /// provide it. Without one (before mount, or the shared-markup sync in
    /// `on_layout`), the `Tick` handler flushes instead.
    fn request_flush(&mut self) {
        if self.flush_requested || (!self.blocks.has_pending_children() && !self.toc_pending) {
            return;
        }
        let Some(node) = crate::runtime::dispatch_ctx::dispatch_recipient() else {
            return;
        };
        crate::runtime::commands::enqueue_widget_command(
            crate::runtime::commands::WidgetCommand::UpdateWidget {
                target: crate::runtime::commands::CommandTarget::Node {
                    node,
                    tree: crate::runtime::dispatch_ctx::dispatch_tree_id(),
                },
                apply: Box::new(|widget, ctx: &mut crate::event::WidgetCtx| {
                    if let Some(markdown) =
                        (widget as &mut dyn std::any::Any).downcast_mut::<Markdown>()
                    {
                        markdown.flush_pending_children(ctx);
                    }
                }),
            },
        );
        self.flush_requested = true;
    }

    /// Test access to the incremental block model.
    #[cfg(test)]
    pub(super) fn blocks_mut(&mut self) -> &mut super::markdown_blocks::MarkdownBlocks {
        &mut self.blocks
    }

    /// Extract all headings from the markdown as `(level, title)` pairs.
    ///
    /// Used by `MarkdownTableOfContents` to build the sidebar tree.
    pub fn extract_headings(&self) -> Vec<(usize, String)> {
        parse_markdown_headings(&self.markup)
    }
}

impl crate::widgets::Focus for Markdown {
    fn focusable(&self) -> bool {
        self.can_focus
    }

    fn can_focus(&self) -> bool {
        self.can_focus
    }
}

impl crate::widgets::Interactive for Markdown {
    fn on_layout(&mut self, width: u16, _height: u16) {
        if let Some(shared) = self.shared_markup.clone()
            && let Ok(current) = shared.read()
            && *current != self.markup
        {
            let new_content = current.clone();
            drop(current);
            // No dispatch context during layout: the `Tick` flush applies it.
            self.markup = new_content;
            self.rebuild_blocks();
        }
        // Block heights are measured here, inside the layout pass, where CSS
        // resolves against the app stylesheet: everything on a width change,
        // otherwise only the blocks `set_markup` / `append` added since.
        if width > 1 && usize::from(width) != self.layout_width {
            self.layout_width = usize::from(width);
            self.with_block_context(|blocks, markup, width| blocks.remeasure(markup, width));
        } else {
            self.with_block_context(|blocks, markup, width| blocks.measure_pending(markup, width));
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut crate::event::WidgetCtx) {
        if matches!(event, Event::Tick(_)) {
            self.flush_pending_children(ctx);
        }
    }
}

impl crate::widgets::Layout for Markdown {
    fn layout_height(&self) -> Option<usize> {
        Some(self.blocks.total_height())
    }

    fn content_width(&self) -> Option<usize> {
        None
    }
}

/// Python `Markdown` is a `Widget` with the default `ALLOW_SELECT = True`:
/// a drag that starts between blocks selects across them as a container.
impl crate::widgets::Selectable for Markdown {
    fn allow_select(&self) -> bool {
        true
    }
}

impl crate::widgets::Render for Markdown {
    fn render(&self, _console: &Console, _options: &ConsoleOptions) -> Segments {
        Segments::new()
    }

    fn compose(&mut self) -> crate::compose::ComposeResult {
        self.blocks
            .take_for_compose(&self.markup)
            .into_iter()
            .map(crate::compose::ChildDecl::new)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::{Label, Markdown, MarkdownTableCell, MarkdownTableContentBlock};
    use crate::widgets::Widget;
    use rich_rs::Console;

    /// The scrollbar-demo body: 7 lines + a trailing newline.
    const SCROLLBAR_TEXT: &str = "I must not fear.\nFear is the mind-killer.\nFear is the little-death that brings total obliteration.\nI will face my fear.\nI will permit it to pass over me and through me.\nAnd when it has gone past, I will turn the inner eye to see its path.\nWhere the fear has gone there will be nothing. Only I will remain.\n";

    /// `intrinsic_wrapped_height` must reproduce Python `Content.get_height`
    /// EXACTLY. The expected values below were computed by running Python
    /// Textual's `Content(text).get_height({}, width)` directly
    /// (textual/src/textual/content.py).
    #[test]
    fn intrinsic_wrapped_height_matches_python_content_get_height() {
        use super::intrinsic_wrapped_height as h;

        // --- Word-wrapped scrollbar demo body (TEXT * 10). ---
        // Drives the scrollbar virtual_size / thumb geometry.
        let text = SCROLLBAR_TEXT.repeat(10);
        assert_eq!(
            h(&text, 75, true),
            71,
            "no-wrap width: 70 content + 1 trailing blank"
        );
        assert_eq!(h(&text, 40, true), 111);
        assert_eq!(h(&text, 30, true), 131);
        assert_eq!(h(&text, 25, true), 151);
        assert_eq!(h(&text, 20, true), 191);
        assert_eq!(h(&text, 15, true), 251);
        assert_eq!(h(&text, 10, true), 401);

        // --- Single copy of the demo body. ---
        assert_eq!(h(SCROLLBAR_TEXT, 75, true), 8, "7 lines + trailing blank");
        assert_eq!(h(SCROLLBAR_TEXT, 40, true), 12, "two long lines wrap");

        // --- Trailing / internal blank-line semantics (split allow_blank=True). ---
        assert_eq!(h("hello", 40, true), 1, "no newline -> single line");
        assert_eq!(
            h("hello\n", 40, true),
            2,
            "trailing newline keeps a blank line"
        );
        assert_eq!(h("a\n\nb", 40, true), 3, "internal blank line preserved");
        assert_eq!(
            h("a\n\n\n", 40, true),
            4,
            "multiple trailing blanks preserved"
        );

        // --- no_wrap (text-wrap: nowrap) char-fold height. ---
        assert_eq!(
            h(SCROLLBAR_TEXT, 75, false),
            8,
            "no_wrap, nothing exceeds width"
        );
        assert_eq!(
            h(SCROLLBAR_TEXT, 20, false),
            19,
            "no_wrap char-folds wide lines"
        );
    }

    #[test]
    fn intrinsic_wrapped_height_unknown_width_counts_hard_breaks() {
        use super::intrinsic_wrapped_height as h;
        // width == 0 means layout width is not yet known: only hard line breaks
        // are countable, but a trailing newline still adds its blank line.
        assert_eq!(h(SCROLLBAR_TEXT, 0, true), 8);
        assert_eq!(h("a\nb\nc", 0, true), 3);
        assert_eq!(h("a\nb\n", 0, true), 3);
    }

    #[test]
    fn markdown_layout_height_tracks_composed_block_geometry() {
        let mut markdown = Markdown::new(
            r#"
# Markdown Viewer

## Features

- Typography *emphasis*, **strong**, `inline code` etc.
- Headers
- Lists (bullet and ordered)
- Syntax highlighted code blocks
- Tables!

## Tables

| Name         | Type | Default | Description |
|--------------|------|---------|-------------|
| show_header  | bool | True    | Show the table header |
| fixed_rows   | int  | 0       | Number of fixed rows |
| fixed_columns| int  | 0       | Number of fixed columns |
| zebra_stripes| bool | False   | Display alternating colors on rows |
| header_height| int  | 1       | Height of header row |
| show_cursor  | bool | True    | Show a cell cursor |

## Code Blocks

```python
class ListViewExample(App):
    def compose(self) -> ComposeResult:
        yield ListView(
            ListItem(Label("One")),
            ListItem(Label("Two")),
            ListItem(Label("Three")),
        )
        yield Footer()
```

## Litany Against Fear

I must not fear. Fear is the mind-killer. Fear is the little-death that brings total obliteration.
"#,
        );
        markdown.on_layout(47, 24);
        let measured = markdown.layout_height().expect("markdown height");
        let source_lines = markdown.markup.lines().count().max(1);
        assert!(
            measured < source_lines,
            "intrinsic markdown height should reflect composed markdown blocks (collapsed table/list/code structure), not raw source line count"
        );
    }

    #[test]
    fn markdown_focusable_when_enabled() {
        let markdown = Markdown::new("# Heading").with_can_focus(true);
        assert!(markdown.focusable());
        assert!(markdown.can_focus());
        let markdown_not_focusable = Markdown::new("# Heading");
        assert!(!markdown_not_focusable.focusable());
        assert!(!markdown_not_focusable.can_focus());
    }

    #[test]
    fn inline_text_doc_marks_link_runs_with_link_class() {
        let doc = super::InlineTextDoc::parse("See [example.md](./example.md) for details.");
        assert!(
            doc.runs
                .iter()
                .any(|run| run.classes.iter().any(|class| *class == "link")),
            "expected at least one inline run to carry the link class"
        );
    }

    #[test]
    fn inline_text_doc_link_coords_resolve_href() {
        let doc = super::InlineTextDoc::parse("See [example.md](./example.md) for details.");
        assert_eq!(doc.link_at_coords(5, 0, 80), Some("./example.md"));
        assert_eq!(doc.link_at_coords(0, 0, 80), None);
    }

    #[test]
    fn markdown_paragraph_renders_click_action_meta_for_links() {
        let paragraph = super::MarkdownParagraphBlock::new(
            "See [example.md](./example.md) for details.".to_string(),
        );
        let console = Console::new();
        let mut options = console.options().clone();
        options.size = (80, 1);
        options.max_width = 80;
        options.max_height = 1;
        let rendered = paragraph.render(&console, &options);
        let found = rendered.iter().any(|seg| {
            seg.meta
                .as_ref()
                .and_then(|meta| meta.meta.as_ref())
                .and_then(|meta| meta.get("@click"))
                == Some(&rich_rs::MetaValue::str("link('./example.md')"))
        });
        assert!(
            found,
            "expected markdown links to carry @click action metadata"
        );
    }

    /// Link hit-testing uses the render's word wrap: at width 10 the rich
    /// render draws "hello " / "wonderful " / "link", so the link is on row 2
    /// (a character fold would have put it at the end of row 1).
    #[test]
    fn markdown_link_hit_test_follows_the_rendered_word_wrap() {
        let doc = super::InlineTextDoc::parse("hello wonderful [link](./x.md)");
        let console = Console::new();
        let mut options = console.options().clone();
        options.size = (10, 3);
        options.max_width = 10;
        // The paragraph renders its plain text through `rich_rs::Text`.
        let rendered = rich_rs::Renderable::render(
            &rich_rs::Text::plain(doc.plain.clone()),
            &console,
            &options,
        );
        let rows: Vec<String> = rich_rs::Segment::split_lines(rendered)
            .iter()
            .map(|line| line.iter().map(|seg| seg.text.as_ref()).collect())
            .collect();
        assert_eq!(rows[2].trim_end(), "link");
        assert_eq!(doc.link_at_coords(0, 2, 10), Some("./x.md"));
        assert_eq!(doc.link_at_coords(3, 2, 10), Some("./x.md"));
        assert_eq!(doc.link_at_coords(4, 2, 10), None, "past the link text");
        assert_eq!(
            doc.link_at_coords(6, 1, 10),
            None,
            "\"wonderful\" is no link"
        );
    }

    #[test]
    fn markdown_paragraph_link_default_background_is_transparent() {
        let paragraph = super::MarkdownParagraphBlock::new(
            "See [example.md](./example.md) for details.".to_string(),
        );
        let console = Console::new();
        let mut options = console.options().clone();
        options.size = (80, 1);
        options.max_width = 80;
        options.max_height = 1;
        let rendered = paragraph.render(&console, &options);
        let link_segment = rendered
            .iter()
            .find(|seg| seg.text.as_ref().contains("example.md"))
            .expect("expected rendered link segment");
        let bg = link_segment.style.and_then(|s| s.bgcolor);
        assert!(
            bg.is_none(),
            "transparent link background should not force an opaque background color"
        );
    }

    #[test]
    fn label_layout_height_ignores_transient_zero_width_layout_updates() {
        let mut label = Label::new("Bene Gesserit and concubine of Leto, and mother of Paul.");
        label.on_layout(32, 1);
        let stable = label.layout_height().expect("label height");
        assert!(stable < 10, "sanity: wrapped label should stay compact");

        label.on_layout(1, 0);
        let after_one = label.layout_height().expect("label height");
        assert_eq!(
            after_one, stable,
            "provisional width=1 updates must not inflate label height"
        );

        label.on_layout(0, 0);
        let after_zero = label.layout_height().expect("label height");
        assert_eq!(
            after_zero, stable,
            "zero-width hidden layout updates must not collapse width to 1 and inflate height"
        );
    }

    #[test]
    fn markdown_table_cell_tooltip_anchor_uses_local_center() {
        let mut cell = MarkdownTableCell::new(
            "True".to_string(),
            "True".to_string(),
            vec!["cell".to_string()],
        );
        cell.on_layout(12, 1);
        assert_eq!(cell.tooltip_anchor(), Some((6, 0)));
    }

    #[test]
    fn label_defaults_to_non_shrinking_width_hint() {
        let label = Label::new("I must not fear.");
        assert_eq!(
            label.content_width(),
            None,
            "Label default should match Textual: no intrinsic shrink width unless explicitly enabled"
        );
    }

    #[test]
    fn label_auto_content_width_reports_rendered_text_width() {
        // `width: auto` measurement sizes to the rendered text width (Python
        // parity) via `auto_content_width()`, without turning the unset-width
        // fill default into a content-width hint (`content_width()` stays None).
        let text = "I must not fear.";
        let label = Label::new(text);
        assert_eq!(label.content_width(), None);
        assert_eq!(
            Widget::auto_content_width(&label),
            Some(rich_rs::cell_len(text))
        );
    }

    #[test]
    fn label_intrinsic_width_strips_markup() {
        // Markup tags must NOT count toward the intrinsic/auto width (they are
        // stripped at render time). Regression for the `switch` demo's
        // `[b]Example switches\n` title being measured 3 cols too wide, which
        // shifted its `align: center middle` placement.
        let label = Label::new("[b]Example switches\n");
        assert_eq!(
            Widget::auto_content_width(&label),
            Some(rich_rs::cell_len("Example switches")),
            "markup tags must not inflate the measured width"
        );
        // A label with markup DISABLED measures the literal text (tags included).
        let literal = Label::new("[b]Example switches\n").with_markup(false);
        assert_eq!(
            Widget::auto_content_width(&literal),
            Some(rich_rs::cell_len("[b]Example switches")),
            "with markup disabled the tags are literal and DO count"
        );
    }

    #[test]
    fn markdown_bullet_render_has_explicit_style() {
        let mut root =
            crate::widgets::Container::new().with_child(Markdown::new("- first\n- second"));
        let mut tree =
            crate::runtime::build_widget_tree_from_root(&mut root).expect("tree should exist");
        let console = Console::new();
        let frame = crate::runtime::render_tree_to_frame(&mut tree, &mut root, &console, 40, 8);
        let lines = frame.as_plain_lines();
        let (row, col) = lines
            .iter()
            .enumerate()
            .find_map(|(row, line)| line.find('•').map(|col| (row, col)))
            .expect("expected bullet glyph in rendered markdown list");
        let bullet_style = frame
            .get(col, row)
            .style
            .expect("bullet cell should carry resolved style");
        assert!(
            bullet_style.color.is_some(),
            "bullet should resolve an explicit foreground color"
        );
    }

    #[test]
    fn markdown_table_header_style_differs_from_cell_style() {
        let mut root = crate::widgets::Container::new().with_child(Markdown::new(
            "| Name | Type |\n| --- | --- |\n| show_header | bool |\n| fixed_rows | int |\n",
        ));
        let mut tree =
            crate::runtime::build_widget_tree_from_root(&mut root).expect("tree should exist");
        let console = Console::new();
        let frame = crate::runtime::render_tree_to_frame(&mut tree, &mut root, &console, 80, 16);
        let lines = frame.as_plain_lines();
        let (header_row, header_col) = lines
            .iter()
            .enumerate()
            .find_map(|(row, line)| line.find("Name").map(|col| (row, col)))
            .expect("header text should exist");
        let (cell_row, cell_col) = lines
            .iter()
            .enumerate()
            .find_map(|(row, line)| line.find("show_header").map(|col| (row, col)))
            .expect("data cell text should exist");
        let header_style = frame
            .get(header_col, header_row)
            .style
            .expect("header style");
        let cell_style = frame.get(cell_col, cell_row).style.expect("cell style");
        assert_ne!(
            header_style.color, cell_style.color,
            "header foreground should differ from body cell foreground"
        );
    }

    #[test]
    fn markdown_table_content_sets_non_uniform_grid_column_weights() {
        let content = MarkdownTableContentBlock::new(
            vec![
                "Name".to_string(),
                "Type".to_string(),
                "Default".to_string(),
                "Description".to_string(),
            ],
            vec![
                "Name".to_string(),
                "Type".to_string(),
                "Default".to_string(),
                "Description".to_string(),
            ],
            vec![
                vec![
                    "`show_header`".to_string(),
                    "`bool`".to_string(),
                    "`True`".to_string(),
                    "Show the table header".to_string(),
                ],
                vec![
                    "`fixed_columns`".to_string(),
                    "`int`".to_string(),
                    "`0`".to_string(),
                    "Number of fixed columns".to_string(),
                ],
            ],
            vec![
                vec![
                    "`show_header`".to_string(),
                    "`bool`".to_string(),
                    "`True`".to_string(),
                    "Show the table header".to_string(),
                ],
                vec![
                    "`fixed_columns`".to_string(),
                    "`int`".to_string(),
                    "`0`".to_string(),
                    "Number of fixed columns".to_string(),
                ],
            ],
        );

        let style = content.seed.styles.style.clone();
        let columns = style.grid_columns.as_ref().expect("grid columns");
        assert_eq!(columns.len(), 4);
        let first_weight = match columns.first().expect("first column") {
            crate::style::Scalar::Fraction(weight) => *weight,
            _ => panic!("expected fraction column width"),
        };
        let has_distinct_weight = columns.iter().any(|column| match column {
            crate::style::Scalar::Fraction(weight) => (weight - first_weight).abs() > f32::EPSILON,
            _ => false,
        });
        assert!(
            has_distinct_weight,
            "table content should assign non-uniform column weights from cell contents"
        );
    }

    #[test]
    fn markdown_table_fraction_weights_keep_type_and_default_columns_readable() {
        let fractions = super::compute_markdown_table_column_fractions(
            &[
                "Name".to_string(),
                "Type".to_string(),
                "Default".to_string(),
                "Description".to_string(),
            ],
            &[
                vec![
                    "`show_header`".to_string(),
                    "`bool`".to_string(),
                    "`True`".to_string(),
                    "Show the table header".to_string(),
                ],
                vec![
                    "`fixed_columns`".to_string(),
                    "`int`".to_string(),
                    "`0`".to_string(),
                    "Number of fixed columns".to_string(),
                ],
            ],
            4,
        );
        let weights: Vec<f32> = fractions
            .iter()
            .map(|scalar| match scalar {
                crate::style::Scalar::Fraction(value) => *value,
                _ => panic!("expected fraction scalar"),
            })
            .collect();
        assert_eq!(weights.len(), 4);
        assert!(
            weights[1] >= 6.0,
            "type column should preserve a readable weight"
        );
        assert!(
            weights[2] >= 9.0,
            "default column should preserve a readable weight"
        );
        assert!(
            weights[3] > weights[1] && weights[3] > weights[2],
            "description column should still be the widest"
        );
    }

    #[test]
    fn markdown_table_column_compaction_preserves_narrow_semantic_columns() {
        let headers = vec![
            "Name".to_string(),
            "Type".to_string(),
            "Default".to_string(),
            "Description".to_string(),
        ];
        let rows = vec![
            vec![
                "`show_header`".to_string(),
                "`bool`".to_string(),
                "`True`".to_string(),
                "Show the table header".to_string(),
            ],
            vec![
                "`fixed_columns`".to_string(),
                "`int`".to_string(),
                "`0`".to_string(),
                "Number of fixed columns".to_string(),
            ],
        ];
        let widths = super::compute_markdown_table_column_widths(&headers, &rows, 47, 4);
        assert_eq!(widths.len(), 4);
        assert!(
            widths[1] >= 6,
            "type column should retain readable width under compaction"
        );
        assert!(
            widths[2] >= 9,
            "default column should retain readable width under compaction"
        );
        assert!(
            widths[3] >= widths[1] && widths[3] >= widths[2],
            "description column should absorb most tight-width shrink"
        );
    }

    #[test]
    fn markdown_table_content_style_survives_tree_build() {
        let mut root = crate::widgets::Container::new().with_child(Markdown::new(
            "| Name | Type | Default | Description |\n| --- | --- | --- | --- |\n| `show_header` | `bool` | `True` | Show the table header |\n| `fixed_columns` | `int` | `0` | Number of fixed columns |\n",
        ));
        let tree =
            crate::runtime::build_widget_tree_from_root(&mut root).expect("tree should exist");
        let node_id = *tree
            .query("MarkdownTableContent")
            .expect("query should parse")
            .first()
            .expect("table content node should exist");
        let styles = tree.styles(node_id).expect("table content node styles");
        let style = styles.style.clone();
        assert_eq!(style.grid_size_columns, Some(4));
        let columns = style.grid_columns.expect("grid columns");
        assert_eq!(columns.len(), 4);
    }

    #[test]
    fn markdown_nested_blockquote_renders_bar_and_indent() {
        // A blockquote span must produce a single `MarkdownBlockQuote` block.
        let markup = "> a\n> > b\n> > > c\n";
        let children = super::build_markdown_children(markup);
        assert_eq!(
            children
                .iter()
                .filter(|c| c.style_type() == "MarkdownBlockQuote")
                .count(),
            1,
            "exactly one MarkdownBlockQuote block should be produced"
        );

        // Nested blockquotes must render with one `▌` bar per nesting level,
        // plus blank bar lines around each nested quote (Python parity). The
        // outermost bar + left padding come from the `MarkdownBlockQuote`
        // default CSS, so this widget's own content starts at depth 0.
        let mut inner = pulldown_cmark::Parser::new(markup).peekable();
        let mut quote_children = Vec::new();
        while let Some(ev) = inner.next() {
            if let pulldown_cmark::Event::Start(pulldown_cmark::Tag::BlockQuote(_)) = ev {
                quote_children = super::parse_quote_children(&mut inner);
                break;
            }
        }
        let lines = super::MarkdownBlockQuoteBlock::render_lines(&quote_children, 0, 80);
        assert_eq!(
            lines,
            vec![
                "a".to_string(),     // depth 0 paragraph (CSS adds outer bar)
                String::new(),       // margin before nested quote (CSS adds bar)
                "▌ b".to_string(),   // depth 1 paragraph
                "▌".to_string(),     // margin before deeper quote
                "▌ ▌ c".to_string(), // depth 2 paragraph
                "▌".to_string(),     // margin after depth-2 quote
                String::new(),       // margin after depth-1 quote
            ]
        );
    }

    #[test]
    fn markdown_blockquote_preserves_document_order() {
        // Blocks before/after a blockquote must keep their order and type.
        let markup = "# Title\n\n> quote\n\nAfter.\n";
        let children = super::build_markdown_children(markup);
        let types: Vec<&str> = children.iter().map(|c| c.style_type()).collect();
        assert_eq!(
            types,
            vec!["MarkdownH1", "MarkdownBlockQuote", "MarkdownParagraph"]
        );
    }

    #[test]
    fn intrinsic_wrapped_height_counts_trailing_blank_line() {
        // Python `Content.split(allow_blank=True)`: text ending in '\n' keeps a
        // final empty line. Rust `str::lines()` drops it, so without the fix
        // "a\nb\n" measures 2 (Rust) vs 3 (Python). No-wrap path:
        assert_eq!(super::intrinsic_wrapped_height("a\nb", 20, false), 2);
        assert_eq!(super::intrinsic_wrapped_height("a\nb\n", 20, false), 3);
        // Repeated block (TEXT * N where TEXT ends in '\n'): the intermediate
        // '\n's are line separators (3 lines per block), and the WHOLE string ends
        // in '\n' so exactly ONE trailing blank is added — matching Python's
        // `Label(TEXT * N)` height (3*N + 1), not `str::lines()`'s 3*N.
        let block = "x\ny\nz\n";
        let n = 10;
        let text = block.repeat(n);
        assert_eq!(super::intrinsic_wrapped_height(&text, 20, false), 3 * n + 1);
    }

    #[test]
    fn label_layout_height_counts_trailing_blank_line() {
        // `Label(TEXT)` whose TEXT ends in '\n' must include the trailing blank
        // row in its auto/content height — the keystone for the scrollbars2
        // scroll geometry (Python 71 vs Rust 70 before the fix).
        let no_nl = Label::new("line1\nline2");
        let with_nl = Label::new("line1\nline2\n");
        // Wide layout so wrapping does not add rows; isolate the trailing-blank.
        let mut a = no_nl;
        let mut b = with_nl;
        a.on_layout(40, 1);
        b.on_layout(40, 1);
        let ha = a.layout_height().expect("height");
        let hb = b.layout_height().expect("height");
        assert_eq!(hb, ha + 1, "trailing '\\n' must add exactly one blank row");
    }
}
