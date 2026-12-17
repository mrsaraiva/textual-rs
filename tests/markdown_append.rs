//! `Markdown::append` and `MarkdownStream` against a live headless app.
//!
//! Python baselines (tests/snapshot_tests/test_snapshots.py):
//! `test_markdown_append`, `test_append_with_initial_document` and
//! `test_markdown_stream_switch_theme`. Each appended document must render
//! exactly like the same document mounted whole, and appends must splice only
//! the changed trailing block widgets into the arena tree (earlier block
//! nodes keep their identity, unlike a full recompose).

use std::sync::{Arc, Mutex};

use textual::handle::Handle;
use textual::prelude::*;
use textual::runtime::{App, Pilot};

/// The `call_from_thread` bridge is process-global: a worker-running app
/// registers its thread as THE UI thread, which would misroute a concurrently
/// running test's writes. Serialize the tests in this binary.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

const WIDTH: u16 = 60;
const HEIGHT: u16 = 30;

/// Python `test_markdown_append`.
const PY_APPEND: [&str; 3] = [
    "# Title\n",
    "\n",
    "1. List item 1\n2. List item 2\n\n> There can be only one\n",
];

/// Python `test_markdown_stream_switch_theme` (issue #6518).
const PY_STREAM: &str = "\
# Some Python code

```python
def generate_fibonacci(n: int):
    sequence = [0, 1]
    while len(sequence) < n:
        next_number = sequence[-1] + sequence[-2]
        sequence.append(next_number)
    return sequence[:n]
```

How's that?
";

/// What a [`StreamApp`] does from `on_mount`.
#[derive(Clone, Copy)]
enum Producer {
    /// Nothing: the test body drives the widget.
    None,
    /// Write every line from a worker thread, then stop (Python's streaming
    /// idiom, run off the UI thread as an LLM client would).
    Worker,
    /// Write every line synchronously on the UI thread, then stop.
    UiThread,
}

struct StreamApp {
    initial: &'static str,
    producer: Producer,
    text: &'static str,
    stream: Arc<Mutex<Option<MarkdownStream>>>,
}

impl StreamApp {
    fn new(initial: &'static str) -> Self {
        Self {
            initial,
            producer: Producer::None,
            text: "",
            stream: Arc::default(),
        }
    }

    fn streaming(producer: Producer, text: &'static str) -> Self {
        Self {
            producer,
            text,
            ..Self::new("")
        }
    }
}

impl TextualApp for StreamApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(Markdown::new(self.initial))
    }

    fn on_mount_with_app(&mut self, app: &mut App, ctx: &mut WidgetCtx) {
        let markdown = app
            .query_one_typed::<Markdown>("Markdown")
            .expect("Markdown is mounted");
        let stream = Markdown::get_stream(markdown);
        *self.stream.lock().unwrap() = Some(stream.clone());
        let text = self.text;
        match self.producer {
            Producer::None => {}
            Producer::Worker => {
                ctx.request_worker_task(Some("markdown-stream"), move |_cancel| {
                    for line in text.split_inclusive('\n') {
                        stream.write(line).map_err(|e| e.to_string())?;
                    }
                    stream.stop();
                    Ok(())
                });
            }
            Producer::UiThread => {
                for line in text.split_inclusive('\n') {
                    stream.write(line).expect("write on the UI thread");
                }
                stream.stop();
            }
        }
    }
}

fn markdown(pilot: &Pilot) -> Handle<Markdown> {
    pilot
        .app()
        .query_one_typed::<Markdown>("Markdown")
        .expect("Markdown is mounted")
}

fn block_nodes(pilot: &Pilot) -> Vec<NodeId> {
    let handle = markdown(pilot);
    let tree = pilot
        .app()
        .tree_by_id(handle.tree_id())
        .expect("Markdown tree");
    tree.children(handle.node_id()).to_vec()
}

fn source(pilot: &Pilot) -> String {
    markdown(pilot)
        .read(pilot.app(), |md| md.source().to_string())
        .expect("read Markdown")
}

fn append(pilot: &mut Pilot, fragment: &str) {
    let handle = markdown(pilot);
    handle
        .update(pilot.app_mut(), |md, _| md.append(fragment))
        .expect("append");
}

/// The frame of `text` mounted whole (the reference rendering).
fn whole_document_frame(text: &'static str) -> String {
    let mut frame = String::new();
    textual::run_test_sized(StreamApp::new(text), WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        frame = pilot.app().frame_plain_text();
        Ok(())
    })
    .expect("headless run");
    frame
}

/// Python `test_markdown_append`: appending piece by piece (pausing between
/// pieces, so each append lands on an already-mounted tree) renders the same
/// as the whole document.
#[test]
fn appended_pieces_render_like_whole_document() {
    let _serial = serial();
    let expected = whole_document_frame(
        "# Title\n\n1. List item 1\n2. List item 2\n\n> There can be only one\n",
    );
    textual::run_test_sized(StreamApp::new(""), WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        for piece in PY_APPEND {
            append(pilot, piece);
            pilot.pause()?;
        }
        assert_eq!(source(pilot), PY_APPEND.concat());
        assert_eq!(block_nodes(pilot).len(), 3, "H1, ordered list, quote");
        let frame = pilot.app().frame_plain_text();
        assert!(frame.contains("There can be only one"), "{frame}");
        assert_eq!(frame, expected);
        Ok(())
    })
    .expect("headless run");
}

/// Python `test_append_with_initial_document`: " *World*" joins the bold
/// "Hello" paragraph on the last line instead of starting a new block.
#[test]
fn append_to_initial_document_joins_last_paragraph() {
    let _serial = serial();
    let expected = whole_document_frame("### Header\n**Hello** *World*");
    textual::run_test_sized(
        StreamApp::new("### Header\n**Hello**"),
        WIDTH,
        HEIGHT,
        |pilot| {
            pilot.pause()?;
            append(pilot, " *World*");
            pilot.pause()?;
            assert_eq!(block_nodes(pilot).len(), 2);
            let frame = pilot.app().frame_plain_text();
            assert!(frame.contains("Hello World"), "{frame}");
            assert_eq!(frame, expected);
            Ok(())
        },
    )
    .expect("headless run");
}

/// An append splices only the changed tail: the untouched heading keeps its
/// node, the grown paragraph is replaced, and new blocks are mounted after it.
#[test]
fn append_keeps_prefix_block_nodes() {
    let _serial = serial();
    textual::run_test_sized(StreamApp::new("# Title\n\nFirst"), WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        let before = block_nodes(pilot);
        assert_eq!(before.len(), 2);

        append(pilot, " paragraph.\n\n- item\n");
        pilot.pause()?;
        let after = block_nodes(pilot);
        assert_eq!(after.len(), 3);
        assert_eq!(
            after[0], before[0],
            "unchanged heading must not be remounted"
        );
        assert_ne!(after[1], before[1], "grown paragraph is replaced");

        append(pilot, "- second item\n");
        pilot.pause()?;
        let last = block_nodes(pilot);
        assert_eq!(last.len(), 3);
        assert_eq!(last[..2], after[..2], "only the growing list is replaced");

        let frame = pilot.app().frame_plain_text();
        assert!(frame.contains("First paragraph."), "{frame}");
        assert!(frame.contains("second item"), "{frame}");
        Ok(())
    })
    .expect("headless run");
}

/// Python `test_markdown_stream_switch_theme` (minus the theme switch): a
/// worker streams the document line by line, and the code fence (lost in
/// issue #6518) and every other block arrive intact, in order.
#[test]
fn worker_stream_delivers_whole_document() {
    let _serial = serial();
    let expected = whole_document_frame(PY_STREAM);
    let app = StreamApp::streaming(Producer::Worker, PY_STREAM);
    let stream = Arc::clone(&app.stream);
    textual::run_test_sized(app, WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        pilot.pause()?;
        let stream = stream.lock().unwrap().clone().expect("stream created");
        assert!(stream.is_stopped());
        assert_eq!(source(pilot), PY_STREAM);
        let deliveries = stream.deliveries();
        let lines = PY_STREAM.lines().count() as u64;
        assert!((1..=lines).contains(&deliveries), "{deliveries} deliveries");
        let frame = pilot.app().frame_plain_text();
        assert!(frame.contains("def generate_fibonacci"), "{frame}");
        assert!(frame.contains("How's that?"), "{frame}");
        assert_eq!(frame, expected);
        Ok(())
    })
    .expect("headless run");
}

/// Fragments written before the scheduled delivery runs are combined into a
/// single append (Python batches everything pending into one `append`).
#[test]
fn ui_thread_writes_are_batched_into_one_append() {
    let _serial = serial();
    let expected = whole_document_frame(PY_STREAM);
    let app = StreamApp::streaming(Producer::UiThread, PY_STREAM);
    let stream = Arc::clone(&app.stream);
    textual::run_test_sized(app, WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        let stream = stream.lock().unwrap().clone().expect("stream created");
        assert_eq!(stream.deliveries(), 1);
        assert_eq!(source(pilot), PY_STREAM);
        assert_eq!(pilot.app().frame_plain_text(), expected);
        Ok(())
    })
    .expect("headless run");
}

#[test]
fn write_after_stop_is_rejected() {
    let _serial = serial();
    let app = StreamApp::new("");
    let slot = Arc::clone(&app.stream);
    textual::run_test_sized(app, WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        let stream = slot.lock().unwrap().clone().expect("stream created");
        assert_eq!(stream.write("# One\n"), Ok(()));
        stream.stop();
        stream.stop(); // idempotent
        assert_eq!(stream.write("more"), Err(MarkdownStreamError::Stopped));
        pilot.pause()?;
        assert_eq!(source(pilot), "# One\n");
        assert!(pilot.app().frame_plain_text().contains("One"));
        Ok(())
    })
    .expect("headless run");
}

// ---------------------------------------------------------------------------
// Markdown nested in auto-height containers (pty_parity `docs_collapsible`).
// ---------------------------------------------------------------------------

const JESSICA: &str = "
# Lady Jessica

Bene Gesserit and concubine of Leto, and mother of Paul and Alia.
";

/// Python `docs/examples/widgets/collapsible.py`, reduced: an expanded
/// Collapsible (auto height, `Contents` auto height) around a Markdown,
/// followed by a collapsed one.
struct NestedApp;

impl TextualApp for NestedApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new()
            .with_child(
                Collapsible::new("Jessica")
                    .collapsed(false)
                    .with_child(Markdown::new(JESSICA)),
            )
            .with_child(
                Collapsible::new("Paul")
                    .collapsed(true)
                    .with_child(Markdown::new("# Paul Atreides\n")),
            )
    }
}

/// The auto-height ancestors of a Markdown are sized from its content height
/// on the FIRST settled frame: the heading and paragraph are visible and the
/// following Collapsible sits below them.
#[test]
fn markdown_in_auto_height_container_has_content_height_on_first_frame() {
    let _serial = serial();
    textual::run_test_sized(NestedApp, 80, 24, |pilot| {
        pilot.pause()?;
        let frame = pilot.app().frame_plain_text();
        let lines: Vec<&str> = frame.lines().collect();
        let row = |needle: &str| lines.iter().position(|line| line.contains(needle));
        let heading = row("Lady Jessica").unwrap_or_else(|| panic!("heading missing:\n{frame}"));
        let paragraph =
            row("Bene Gesserit").unwrap_or_else(|| panic!("paragraph missing:\n{frame}"));
        let paul = row("▶ Paul").unwrap_or_else(|| panic!("Paul title missing:\n{frame}"));
        assert!(heading < paragraph && paragraph < paul, "{frame}");
        Ok(())
    })
    .expect("headless run");
}

// ---------------------------------------------------------------------------
// Table-of-contents updates (Python `Markdown.TableOfContentsUpdated`).
// ---------------------------------------------------------------------------

type TocLog = Arc<Mutex<Vec<Vec<(usize, String, String)>>>>;

/// A Markdown app recording every `MarkdownTableOfContentsUpdated` that
/// bubbles to the app.
struct TocApp {
    initial: &'static str,
    log: TocLog,
}

impl TextualApp for TocApp {
    fn compose(&mut self) -> AppRoot {
        AppRoot::new().with_child(Markdown::new(self.initial))
    }

    fn on_message(&mut self, message: &MessageEvent, _ctx: &mut WidgetCtx) {
        if let Some(update) =
            message.downcast_ref::<textual::message::MarkdownTableOfContentsUpdated>()
        {
            self.log.lock().unwrap().push(update.headings.clone());
        }
    }
}

fn toc_entry(level: usize, title: &str, id: &str) -> (usize, String, String) {
    (level, title.to_string(), id.to_string())
}

fn take_toc(log: &TocLog) -> Vec<Vec<(usize, String, String)>> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// Python `Markdown.append` posts `TableOfContentsUpdated` when the appended
/// blocks add a heading. An append that adds a heading posts exactly one
/// update carrying the whole table of contents; plain text posts none.
#[test]
fn append_posts_table_of_contents_update_only_when_headings_change() {
    let _serial = serial();
    let log: TocLog = Arc::default();
    let app = TocApp {
        initial: "# Title\n\nIntro text.\n",
        log: Arc::clone(&log),
    };
    textual::run_test_sized(app, WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        take_toc(&log);

        append(pilot, "\nMore plain text.\n");
        pilot.pause()?;
        assert!(take_toc(&log).is_empty(), "plain text leaves the TOC as is");

        append(pilot, "\n## Section\n\nBody.\n");
        pilot.pause()?;
        assert_eq!(
            take_toc(&log),
            vec![vec![
                toc_entry(1, "Title", "title"),
                toc_entry(2, "Section", "section"),
            ]],
            "one update with the whole table of contents"
        );

        // Two fragments in one dispatch: still a single update.
        let handle = markdown(pilot);
        handle
            .update(pilot.app_mut(), |md, _| {
                md.append("\n## Section\n");
                md.append("\nMore.\n");
            })
            .expect("append");
        pilot.pause()?;
        assert_eq!(
            take_toc(&log),
            vec![vec![
                toc_entry(1, "Title", "title"),
                toc_entry(2, "Section", "section"),
                toc_entry(2, "Section", "section-1"),
            ]]
        );

        // A fragment that turns the last paragraph into a setext heading
        // changes the headings too.
        append(pilot, "\nClosing\n");
        pilot.pause()?;
        assert!(take_toc(&log).is_empty());
        append(pilot, "=======\n");
        pilot.pause()?;
        let updates = take_toc(&log);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].last(), Some(&toc_entry(1, "Closing", "closing")));
        Ok(())
    })
    .expect("headless run");
}

/// Python `Markdown.update` always posts `TableOfContentsUpdated`.
#[test]
fn set_markup_posts_table_of_contents_update() {
    let _serial = serial();
    let log: TocLog = Arc::default();
    let app = TocApp {
        initial: "",
        log: Arc::clone(&log),
    };
    textual::run_test_sized(app, WIDTH, HEIGHT, |pilot| {
        pilot.pause()?;
        take_toc(&log);
        let handle = markdown(pilot);
        handle
            .update(pilot.app_mut(), |md, _| md.set_markup("# One\n\n## Two\n"))
            .expect("set_markup");
        pilot.pause()?;
        assert_eq!(
            take_toc(&log),
            vec![vec![toc_entry(1, "One", "one"), toc_entry(2, "Two", "two")]]
        );
        Ok(())
    })
    .expect("headless run");
}
