//! Phase 0 API spike for Typst 0.14.2.
//!
//! Verifies the exact APIs the later nodes depend on:
//! - a thin in-memory `World` rooted at the source's parent directory,
//! - fonts discovered through `typst-kit`'s `FontSearcher` (embedded fonts),
//! - compilation to `PagedDocument`,
//! - rasterisation through `typst-render` at ~150 DPI,
//! - `FrameItem` / `TextItem` / `Glyph` field access,
//! - Page hash stability across recompiles,
//! - `typst-ide`'s `jump_from_cursor` and `jump_from_click`.

use std::hash::Hash;
use std::path::{Path, PathBuf};

use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::{Frame, FrameItem, Page, PagedDocument};
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_ide::{IdeWorld, Jump};
use typst_kit::fonts::{FontSearcher, FontSlot};

const HELLO_SOURCE: &str = "= Hello Typst\n\nHello, world! This is a Typst spike.\n";

/// Minimal `World` with an in-memory main source and a filesystem root.
struct SpikeWorld {
    root: PathBuf,
    main: Source,
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    font_slots: Vec<FontSlot>,
}

impl SpikeWorld {
    /// Build a world whose root is `source_path`'s parent directory.
    ///
    /// The main source is kept in memory; other files resolve relative to
    /// `root`. Fonts are scanned with `typst-kit`'s `FontSearcher`.
    fn new(source_path: &Path, text: &str, include_system_fonts: bool) -> Self {
        let root = source_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let vpath = VirtualPath::within_root(source_path, &root)
            .unwrap_or_else(|| VirtualPath::new(source_path.file_name().unwrap()));
        let main = Source::new(FileId::new(None, vpath), text.to_string());
        let fonts = FontSearcher::new()
            .include_system_fonts(include_system_fonts)
            .search();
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

impl World for SpikeWorld {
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

impl IdeWorld for SpikeWorld {
    fn upcast(&self) -> &dyn World {
        self
    }
}

fn compile(world: &SpikeWorld) -> PagedDocument {
    let compiled = typst::compile::<PagedDocument>(world);
    compiled
        .output
        .unwrap_or_else(|errors| panic!("typst compile failed: {errors:?}"))
}

fn page_hash(page: &Page) -> u128 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    page.hash(&mut hasher);
    hasher.digest128()
}

fn collect_text(frame: &Frame, out: &mut Vec<String>) {
    for (_, item) in frame.items() {
        match item {
            FrameItem::Group(group) => collect_text(&group.frame, out),
            FrameItem::Text(text) => {
                // Verify the exact TextItem/Glyph fields later nodes will read.
                let _font: &Font = &text.font;
                let _size = text.size;
                let _fill = &text.fill;
                let _stroke = &text.stroke;
                let _lang = text.lang;
                let _region = text.region;
                let _width = text.width();
                let _height = text.height();
                let _bbox = text.bbox();
                for glyph in &text.glyphs {
                    let _id: u16 = glyph.id;
                    let _x_advance = glyph.x_advance.at(text.size);
                    let _x_offset = glyph.x_offset.at(text.size);
                    let _y_advance = glyph.y_advance.at(text.size);
                    let _y_offset = glyph.y_offset.at(text.size);
                    let _range: std::ops::Range<usize> = glyph.range();
                    let (_span, _span_offset): (typst::syntax::Span, u16) = glyph.span;
                }
                out.push(text.text.to_string());
            }
            FrameItem::Shape(shape, span) => {
                let _ = (shape, span);
            }
            FrameItem::Image(image, size, span) => {
                let _ = (image, size, span);
            }
            FrameItem::Link(dest, size) => {
                let _ = (dest, size);
            }
            FrameItem::Tag(tag) => {
                let _ = tag;
            }
        }
    }
}

#[test]
fn spike_world_compile_render_and_ide_apis() {
    let dir = std::env::temp_dir().join(format!("docp-render-typst-spike-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source_path = dir.join("main.typ");

    // Embedded fonts only keeps the API test deterministic and fast.
    let world = SpikeWorld::new(&source_path, HELLO_SOURCE, false);
    let document = compile(&world);

    assert_eq!(document.pages.len(), 1);
    let page = &document.pages[0];
    let size = page.frame.size();
    assert!(size.x.to_pt() > 0.0 && size.y.to_pt() > 0.0);
    let _ = page.fill_or_white();
    let _number: u64 = page.number;

    // Frame / TextItem / Glyph inspection.
    let mut texts = Vec::new();
    collect_text(&page.frame, &mut texts);
    assert!(
        texts.iter().any(|text| text.contains("Hello")),
        "expected text items, got {texts:?}"
    );

    // Rasterise at ~150 DPI (150 / 72 pixels per point).
    let scale = 150.0 / 72.0;
    let pixmap = typst_render::render(page, scale);
    let (pxw, pxh) = (pixmap.width(), pixmap.height());
    assert!(pxw > 0 && pxh > 0);
    assert_eq!(
        pxw,
        (size.x.to_pt() * f64::from(scale)).round().max(1.0) as u32
    );
    assert_eq!(
        pxh,
        (size.y.to_pt() * f64::from(scale)).round().max(1.0) as u32
    );
    let raw = pixmap.take();
    let raw_hash = xxhash_rust::xxh3::xxh3_128(&raw);
    let image = image::RgbaImage::from_raw(pxw, pxh, raw).expect("RGBA8 pixmap");
    assert_eq!(image.dimensions(), (pxw, pxh));
    assert!(image.as_raw().chunks_exact(4).any(|px| px[3] > 0));

    // Page hash stability: same world recompile and a fresh world.
    let hash_first = page_hash(page);
    let document_again = compile(&world);
    assert_eq!(hash_first, page_hash(&document_again.pages[0]));
    let world_fresh = SpikeWorld::new(&source_path, HELLO_SOURCE, false);
    let document_fresh = compile(&world_fresh);
    assert_eq!(hash_first, page_hash(&document_fresh.pages[0]));
    // Rendered pixels are stable too.
    let fresh_pixmap = typst_render::render(&document_fresh.pages[0], scale);
    assert_eq!(raw_hash, xxhash_rust::xxh3::xxh3_128(&fresh_pixmap.take()));

    // typst-ide jump_from_cursor(document, source, cursor) -> Vec<Position>.
    let source = world.source(world.main()).unwrap();
    let cursor = HELLO_SOURCE.find("world").unwrap();
    let positions = typst_ide::jump_from_cursor(&document, &source, cursor);
    assert!(!positions.is_empty(), "jump_from_cursor returned nothing");
    let position = positions[0];
    assert_eq!(position.page.get(), 1);

    // typst-ide jump_from_click(world, document, frame, point) -> Option<Jump>.
    let jump =
        typst_ide::jump_from_click(&world, &document, &document.pages[0].frame, position.point);
    assert!(
        matches!(jump, Some(Jump::File(id, _)) if id == source.id()),
        "unexpected click jump: {jump:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
