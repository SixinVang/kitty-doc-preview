//! Tests for render-typst text extraction, search, and source mapping.

use std::path::{Path, PathBuf};

use render_typst::text::{
    document_text, extract_page_text, extract_text, jump_from_click, jump_from_cursor, outline,
    page_links, search, ClickTarget, PageText,
};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_ide::IdeWorld;
use typst_kit::fonts::{FontSearcher, FontSlot};

const SAMPLE: &str = r#"= Page One

Hello Typst, this is a small sample.

Some *brave* world text lives here.

#link("https://example.com/typst")[Typst website]

#pagebreak()

= Page Two

Second page content here for jump tests.

#rotate(12deg, origin: top + left)[Rotated words]
"#;

const LINK_URL: &str = "https://example.com/typst";

/// Minimal in-memory world for text tests, independent of N1's `TypstWorld`.
struct TestWorld {
    root: PathBuf,
    main: Source,
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    font_slots: Vec<FontSlot>,
}

impl TestWorld {
    fn new(source_path: &Path, text: &str) -> Self {
        let root = source_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let vpath = VirtualPath::within_root(source_path, &root)
            .unwrap_or_else(|| VirtualPath::new(source_path.file_name().unwrap()));
        let main = Source::new(FileId::new(None, vpath), text.to_string());
        let fonts = FontSearcher::new().include_system_fonts(false).search();
        let library = Library::builder().build();
        Self {
            root,
            main,
            library: LazyHash::new(library),
            book: LazyHash::new(fonts.book),
            font_slots: fonts.fonts,
        }
    }

    fn resolve(&self, id: FileId) -> FileResult<PathBuf> {
        id.vpath()
            .resolve(&self.root)
            .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()))
    }
}

impl World for TestWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main.id()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main.id() {
            return Ok(self.main.clone());
        }
        let path = self.resolve(id)?;
        let text = std::fs::read_to_string(&path).map_err(|err| FileError::from_io(err, &path))?;
        Ok(Source::new(id, text))
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        let path = self.resolve(id)?;
        let data = std::fs::read(&path).map_err(|err| FileError::from_io(err, &path))?;
        Ok(Bytes::new(data))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.font_slots.get(index).and_then(|slot| slot.get())
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        None
    }
}

impl IdeWorld for TestWorld {
    fn upcast(&self) -> &dyn World {
        self
    }
}

struct Fixture {
    world: TestWorld,
    _dir: PathBuf,
    doc: PagedDocument,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "docp-render-typst-text-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source_path = dir.join("main.typ");
        let world = TestWorld::new(&source_path, SAMPLE);
        let compiled = typst::compile::<PagedDocument>(&world);
        let doc = compiled
            .output
            .unwrap_or_else(|errors| panic!("typst compile failed: {errors:?}"));
        Self {
            world,
            _dir: dir,
            doc,
        }
    }

    fn source(&self) -> Source {
        self.world.source(self.world.main()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

fn unique_suffix() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn page_bounds(fixture: &Fixture, page: usize) -> (f32, f32) {
    let size = fixture.doc.pages[page].frame.size();
    (size.x.to_pt() as f32, size.y.to_pt() as f32)
}

fn line_number(needle: &str) -> usize {
    SAMPLE
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("line containing {needle:?}"))
        + 1
}

#[test]
fn extract_text_positions_sources_and_links() {
    let fixture = Fixture::new();
    assert_eq!(fixture.doc.pages.len(), 2, "sample should span two pages");

    let pages = extract_text(&fixture.doc, Some(&fixture.world));
    assert_eq!(pages.len(), 2);

    let text = document_text(&fixture.doc, Some(&fixture.world));
    assert!(text.contains("Hello Typst"), "document text: {text:?}");
    assert!(text.contains("Some brave world"), "document text: {text:?}");
    assert!(
        text.contains("Second page content"),
        "document text: {text:?}"
    );
    assert!(text.contains("Rotated words"), "document text: {text:?}");

    let mut saw_source = false;
    let mut saw_link = false;
    for (page_idx, page) in pages.iter().enumerate() {
        assert!(!page.runs.is_empty(), "page {page_idx} has no runs");
        let (w, h) = page_bounds(&fixture, page_idx);
        for run in &page.runs {
            assert!(run.x1 > run.x0, "zero-width run: {run:?}");
            assert!(run.y1 > run.y0, "zero-height run: {run:?}");
            assert!(
                run.x0 >= -1.0 && run.y0 >= -1.0 && run.x1 <= w + 1.0 && run.y1 <= h + 1.0,
                "run out of page {page_idx} bounds ({w}x{h}): {run:?}"
            );
            assert!(
                run.span.is_some(),
                "normal text should carry a span: {run:?}"
            );
            if let Some(source) = &run.source {
                saw_source = true;
                assert_eq!(source.file, "main.typ");
                assert!(source.start < source.end, "empty source range: {source:?}");
                assert!(
                    SAMPLE.get(source.start..source.end).is_some(),
                    "source range not on char boundaries: {source:?}"
                );
            }
            if run.link.as_deref() == Some(LINK_URL) {
                saw_link = true;
            }
        }
    }
    assert!(saw_source, "expected resolved source ranges");

    let linked_text: String = pages
        .iter()
        .flat_map(|page| page.runs.iter())
        .filter(|run| run.link.as_deref() == Some(LINK_URL))
        .map(|run| run.text.as_str())
        .collect();
    assert!(
        linked_text.contains("Typst website"),
        "expected linked runs, got {linked_text:?}"
    );
    assert!(saw_link, "expected a TextRun with the link URL");

    let hello_run = pages
        .iter()
        .flat_map(|page| page.runs.iter())
        .find(|run| run.text.contains("Hello Typst"))
        .expect("run containing Hello Typst");
    let hello_source = hello_run.source.as_ref().expect("hello source range");
    assert!(SAMPLE[hello_source.start..hello_source.end].contains("Hello"));

    let plain = pages[0].plain_text();
    assert!(plain.contains("Hello Typst"));

    // `extract_page_text` without a world keeps spans but cannot resolve source.
    let no_world: PageText = extract_page_text(&fixture.doc.pages[0], None);
    assert!(!no_world.runs.is_empty());
    for run in &no_world.runs {
        assert!(run.source.is_none(), "source should be unresolved: {run:?}");
    }
    assert!(no_world.runs.iter().any(|run| run.span.is_some()));
}

#[test]
fn rotated_text_has_transformed_positive_rect() {
    let fixture = Fixture::new();
    let pages = extract_text(&fixture.doc, Some(&fixture.world));
    let rotated = pages
        .iter()
        .flat_map(|page| page.runs.iter())
        .find(|run| run.text.contains("Rotated words"))
        .expect("rotated run");
    assert!(rotated.x1 > rotated.x0 && rotated.y1 > rotated.y0);
    let (w, h) = page_bounds(&fixture, 1);
    assert!(
        rotated.x0 >= 0.0 && rotated.y0 >= 0.0 && rotated.x1 <= w && rotated.y1 <= h,
        "rotated run out of bounds: {rotated:?} in {w}x{h}"
    );
}

#[test]
fn page_links_extracts_url_rects() {
    let fixture = Fixture::new();
    let mut found = None;
    for (page_idx, page) in fixture.doc.pages.iter().enumerate() {
        for link in page_links(page) {
            if link.target == LINK_URL {
                let (w, h) = page_bounds(&fixture, page_idx);
                assert!(
                    link.x1 > link.x0 && link.y1 > link.y0,
                    "empty link rect: {link:?}"
                );
                assert!(
                    link.x0 >= 0.0 && link.y0 >= 0.0 && link.x1 <= w && link.y1 <= h,
                    "link rect out of bounds: {link:?}"
                );
                found = Some((page_idx, link));
            }
        }
    }
    assert!(found.is_some(), "expected a link rect for {LINK_URL}");
}

#[test]
fn search_smartcase_and_run_boundaries() {
    let fixture = Fixture::new();
    let world = Some(&fixture.world as &dyn World);

    // Case-insensitive search finds the capitalized "Hello".
    let insensitive = search(&fixture.doc, world, "hello", false);
    assert!(
        !insensitive.is_empty(),
        "case-insensitive search missed Hello"
    );
    assert_eq!(insensitive[0].page, 0);
    assert!(insensitive[0].x1 > insensitive[0].x0);
    assert!(insensitive[0].y1 > insensitive[0].y0);

    // Case-sensitive mode rejects the case mismatch.
    let sensitive = search(&fixture.doc, world, "hello", true);
    assert!(
        sensitive.is_empty(),
        "case-sensitive search matched: {sensitive:?}"
    );

    // Exact-case search finds it.
    let exact = search(&fixture.doc, world, "Hello", true);
    assert!(!exact.is_empty());

    // Cross-run match: "Some *brave* world" is split across styled text runs.
    let pages = extract_text(&fixture.doc, world);
    let runs: Vec<_> = pages[0].runs.iter().collect();
    assert!(
        !runs.iter().any(|run| run.text.contains("Some brave world")),
        "expected the phrase to be split across runs"
    );
    let cross = search(&fixture.doc, world, "Some brave world", true);
    assert_eq!(cross.len(), 1, "cross-run match hits: {cross:?}");
    let cross_hit = cross[0];
    assert_eq!(cross_hit.page, 0);
    assert!(cross_hit.x1 - cross_hit.x0 > 10.0);

    // A word split with no space between runs still matches.
    let second = search(&fixture.doc, world, "SECOND PAGE", false);
    assert!(!second.is_empty());
    assert_eq!(second[0].page, 1);

    // Ordering is by page, then y, then x.
    let page_words = search(&fixture.doc, world, "page", false);
    assert!(page_words.len() >= 2);
    for pair in page_words.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let ordered = a.page < b.page
            || (a.page == b.page && (a.y0 < b.y0 || (a.y0 == b.y0 && a.x0 <= b.x0)));
        assert!(ordered, "hits out of order: {a:?} then {b:?}");
    }
    for hit in &page_words {
        let (w, h) = page_bounds(&fixture, hit.page);
        assert!(
            hit.x0 >= 0.0 && hit.y0 >= 0.0 && hit.x1 <= w && hit.y1 <= h && hit.x1 > hit.x0,
            "hit out of bounds: {hit:?} in {w}x{h}"
        );
    }

    // Search works without a world as well.
    let no_world = search(&fixture.doc, None, "Hello", false);
    assert_eq!(no_world.len(), insensitive.len());

    // Empty needle yields no hits.
    assert!(search(&fixture.doc, world, "", false).is_empty());
}

#[test]
fn jump_from_cursor_maps_lines_and_columns() {
    let fixture = Fixture::new();
    let source = fixture.source();

    // A paragraph on the second page.
    let second_line = line_number("Second page content");
    let targets = jump_from_cursor(&fixture.world, &fixture.doc, &source, second_line, 0);
    assert!(!targets.is_empty(), "no target for line {second_line}");
    let target = targets[0].clone();
    assert_eq!(target.page, 1, "second page should be 0-based page 1");
    let (w, h) = page_bounds(&fixture, 1);
    assert!(
        target.x > 0.0 && target.x < w,
        "x out of bounds: {target:?}"
    );
    assert!(
        target.y > 0.0 && target.y < h,
        "y out of bounds: {target:?}"
    );

    // A col inside a later styled run on the same line maps further right.
    let styled_line = line_number("Some *brave* world");
    let line_text = SAMPLE.lines().nth(styled_line - 1).unwrap();
    let brave_col = line_text.find("brave").unwrap();
    let some_targets = jump_from_cursor(&fixture.world, &fixture.doc, &source, styled_line, 0);
    let brave_targets = jump_from_cursor(
        &fixture.world,
        &fixture.doc,
        &source,
        styled_line,
        brave_col,
    );
    assert!(!some_targets.is_empty() && !brave_targets.is_empty());
    assert_eq!(some_targets[0].page, 0);
    assert_eq!(brave_targets[0].page, 0);
    assert!(
        brave_targets[0].x > some_targets[0].x,
        "col mapping did not advance: {:?} vs {:?}",
        some_targets[0],
        brave_targets[0]
    );

    // Starting at column 0 of a markup heading line falls forward to its text.
    let heading_line = line_number("= Page Two");
    let heading_targets = jump_from_cursor(&fixture.world, &fixture.doc, &source, heading_line, 0);
    assert!(
        !heading_targets.is_empty(),
        "heading line {heading_line} did not map to a page"
    );
    assert_eq!(heading_targets[0].page, 1);
}

#[test]
fn jump_from_click_maps_text_and_links() {
    let fixture = Fixture::new();
    let source = fixture.source();
    let second_line = line_number("Second page content");
    let targets = jump_from_cursor(&fixture.world, &fixture.doc, &source, second_line, 0);
    let target = targets[0].clone();

    // Click near the start of the first glyph ("Second...").
    let click_x = target.x + 0.5;
    let click_y = target.y - 3.0;
    let click = jump_from_click(&fixture.world, &fixture.doc, 1, click_x, click_y);
    let expected = SAMPLE.find("Second page content").unwrap();
    match click {
        Some(ClickTarget::Source { file, offset }) => {
            assert_eq!(file, "main.typ");
            assert!(
                offset >= expected && offset <= expected + 2,
                "click offset {offset} not near {expected}"
            );
        }
        other => panic!("expected source click target, got {other:?}"),
    }

    // Clicking the empty page margin finds nothing.
    let empty = jump_from_click(&fixture.world, &fixture.doc, 1, 2.0, 2.0);
    assert!(empty.is_none(), "margin click returned {empty:?}");

    // Clicking a URL link returns the URL.
    let mut link_hit = None;
    for (page_idx, page) in fixture.doc.pages.iter().enumerate() {
        for link in page_links(page) {
            if link.target == LINK_URL {
                link_hit = Some((page_idx, link));
            }
        }
    }
    let (page_idx, link) = link_hit.expect("link rect");
    let click = jump_from_click(
        &fixture.world,
        &fixture.doc,
        page_idx,
        (link.x0 + link.x1) * 0.5,
        (link.y0 + link.y1) * 0.5,
    );
    assert_eq!(click, Some(ClickTarget::Url(LINK_URL.to_string())));

    // Out-of-range page yields None.
    assert!(jump_from_click(&fixture.world, &fixture.doc, 99, 10.0, 10.0).is_none());
}

#[test]
fn outline_lists_headings() {
    let fixture = Fixture::new();
    let entries = outline(&fixture.world, &fixture.doc);
    assert_eq!(entries.len(), 2, "expected two headings, got {entries:?}");

    assert_eq!(entries[0].title, "Page One");
    assert_eq!(entries[0].level, 1);
    assert_eq!(entries[0].page, Some(0));
    assert_eq!(entries[0].line, Some(line_number("= Page One")));

    assert_eq!(entries[1].title, "Page Two");
    assert_eq!(entries[1].level, 1);
    assert_eq!(entries[1].page, Some(1));
    assert_eq!(entries[1].line, Some(line_number("= Page Two")));
}
