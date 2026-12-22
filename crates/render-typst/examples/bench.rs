//! Phase 0 benchmark harness for Typst 0.14.2.
//!
//! Run one document size per process for a clean first compile:
//! `cargo run -p render-typst --example bench --release -- small`
//! or run all sizes: `... -- all`.
//!
//! Reports font scan, library build, cold/warm compile, page hash stability,
//! and full-page vs band render timings at ~150 DPI. Synthetic documents are
//! generated deterministically; nothing is written to disk.

use std::hash::Hash;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::{
    Abs, Frame, FrameItem, FrameKind, GroupItem, Page, PagedDocument, Point, Size, Transform,
};
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_kit::fonts::{FontSearcher, FontSlot, Fonts};

const DPI_SCALE: f32 = 150.0 / 72.0;

struct BenchWorld {
    root: PathBuf,
    main: Source,
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    font_slots: Vec<FontSlot>,
}

impl BenchWorld {
    fn new(source_path: &Path, text: &str, fonts: Fonts, library: Library) -> Self {
        let root = source_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let vpath = VirtualPath::within_root(source_path, &root)
            .unwrap_or_else(|| VirtualPath::new(source_path.file_name().unwrap()));
        let main = Source::new(FileId::new(None, vpath), text.to_string());
        Self {
            root,
            main,
            library: LazyHash::new(library),
            book: LazyHash::new(fonts.book),
            font_slots: fonts.fonts,
        }
    }

    fn update_source(&mut self, text: &str) {
        self.main.replace(text);
    }

    fn resolve(&self, id: FileId) -> FileResult<PathBuf> {
        id.vpath()
            .resolve(&self.root)
            .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()))
    }
}

impl World for BenchWorld {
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

fn compile(world: &BenchWorld) -> PagedDocument {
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

fn page_hashes(document: &PagedDocument) -> Vec<u128> {
    document.pages.iter().map(page_hash).collect()
}

fn synth_doc(words: usize) -> String {
    const VOCAB: &[&str] = &[
        "typst",
        "layout",
        "document",
        "column",
        "paragraph",
        "terminal",
        "viewport",
        "glyph",
        "baseline",
        "margin",
        "section",
        "heading",
        "render",
        "raster",
        "pixel",
        "window",
        "incremental",
        "compile",
        "frame",
        "source",
        "page",
        "width",
        "height",
        "line",
        "text",
        "style",
        "cache",
        "query",
        "state",
    ];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };

    let mut out = String::with_capacity(words * 8 + 1024);
    out.push_str("= Synthetic Typst document\n\n");
    out.push_str("This document is generated deterministically for the Phase 0 spike.\n\n");
    let mut produced = 0;
    let mut section = 1usize;
    while produced < words {
        out.push_str(&format!("== Section {section}\n\n"));
        section += 1;
        for _ in 0..12 {
            if produced >= words {
                break;
            }
            let n = 55.min(words - produced);
            for i in 0..n {
                if i > 0 {
                    out.push(' ');
                }
                let word = VOCAB[next() % VOCAB.len()];
                if i == 0 {
                    // Capitalize the paragraph's first word without allocating.
                    let mut chars = word.chars();
                    if let Some(first) = chars.next() {
                        out.extend(first.to_uppercase());
                        out.push_str(chars.as_str());
                    }
                } else {
                    out.push_str(word);
                }
                produced += 1;
            }
            out.push_str(".\n\n");
        }
        if section % 7 == 0 {
            out.push_str("$ sum_(i=1)^n i = n(n+1)/2 $\n\n");
        }
    }
    out
}

fn band_page(page: &Page, top_px: u32, height_px: u32) -> Page {
    let scale = f64::from(DPI_SCALE);
    let top = Abs::pt(f64::from(top_px) / scale);
    let height = Abs::pt(f64::from(height_px) / scale);
    let width = page.frame.width();
    let mut frame = Frame::new(Size::new(width, height), FrameKind::Hard);
    // Use a soft group so the renderer applies only the translation instead
    // of resetting the container transform for a nested hard frame.
    let mut group_frame = page.frame.clone();
    group_frame.set_kind(FrameKind::Soft);
    let mut group = GroupItem::new(group_frame);
    group.transform = Transform::translate(Abs::zero(), -top);
    frame.push(Point::zero(), FrameItem::Group(group));
    Page {
        frame,
        fill: page.fill.clone(),
        numbering: page.numbering.clone(),
        supplement: page.supplement.clone(),
        number: page.number,
    }
}

fn band_geometry(page: &Page) -> (u32, u32) {
    let full_h = (f64::from(DPI_SCALE) * page.frame.height().to_pt())
        .round()
        .max(1.0) as u32;
    let band_h = (full_h / 4).max(1);
    let top = (full_h - band_h) / 2;
    (top, band_h)
}

fn full_render_all(pages: &[Page]) -> (Duration, (u32, u32)) {
    let start = Instant::now();
    let mut dims = (0u32, 0u32);
    for page in pages {
        let pixmap = typst_render::render(page, DPI_SCALE);
        dims = (pixmap.width(), pixmap.height());
        black_box(pixmap.data()[0]);
    }
    (start.elapsed(), dims)
}

fn band_render_all(pages: &[Page]) -> (Duration, (u32, u32)) {
    let start = Instant::now();
    let mut dims = (0u32, 0u32);
    for page in pages {
        let (top, band_h) = band_geometry(page);
        let cropped = band_page(page, top, band_h);
        let pixmap = typst_render::render(&cropped, DPI_SCALE);
        dims = (pixmap.width(), pixmap.height());
        black_box(pixmap.data()[0]);
    }
    (start.elapsed(), dims)
}

fn full_render_then_crop_all(pages: &[Page]) -> Duration {
    let start = Instant::now();
    for page in pages {
        let pixmap = typst_render::render(page, DPI_SCALE);
        let (top, band_h) = band_geometry(page);
        let row_bytes = (pixmap.width() * 4) as usize;
        let start_row = top as usize * row_bytes;
        let end_row = start_row + band_h as usize * row_bytes;
        if end_row <= pixmap.data().len() {
            let band = pixmap.data()[start_row..end_row].to_vec();
            black_box(band[0]);
        }
    }
    start.elapsed()
}

/// Compare a band render against the corresponding crop of a full-page
/// render. Returns `(max_channel_diff, differing_pixels, total_pixels)`.
fn band_crop_diff(page: &Page) -> (u8, u64, u64) {
    let (top, band_h) = band_geometry(page);
    let full = typst_render::render(page, DPI_SCALE);
    let cropped = band_page(page, top, band_h);
    let band = typst_render::render(&cropped, DPI_SCALE);
    if band.width() != full.width() || band.height() != band_h {
        return (u8::MAX, u64::MAX, 0);
    }
    let row_bytes = (full.width() * 4) as usize;
    let start = top as usize * row_bytes;
    let end = start + band_h as usize * row_bytes;
    if end > full.data().len() {
        return (u8::MAX, u64::MAX, 0);
    }
    let expected = &full.data()[start..end];
    let mut max_diff = 0u8;
    let mut differing = 0u64;
    let mut total = 0u64;
    for (band_px, full_px) in band.data().chunks_exact(4).zip(expected.chunks_exact(4)) {
        let diff = band_px
            .iter()
            .zip(full_px)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        if diff > 0 {
            differing += 1;
            max_diff = max_diff.max(diff);
        }
        total += 1;
    }
    (max_diff, differing, total)
}

fn measure_scan(include_system_fonts: bool) -> (Duration, usize) {
    let start = Instant::now();
    let fonts = FontSearcher::new()
        .include_system_fonts(include_system_fonts)
        .search();
    let elapsed = start.elapsed();
    (elapsed, fonts.fonts.len())
}

fn ms(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f64() * 1000.0)
}

fn run_size(name: &str, words: usize) {
    let source_path = PathBuf::from("/tmp/docp-render-typst-bench/main.typ");
    let doc = synth_doc(words);

    // Standalone font scan measurements (first calls in this process).
    let (scan_embedded_1, embedded_fonts) = measure_scan(false);
    let (scan_embedded_2, _) = measure_scan(false);
    let (scan_full_1, full_fonts) = measure_scan(true);
    let (scan_full_2, _) = measure_scan(true);

    // World setup includes a fresh full font scan and library build.
    let world_start = Instant::now();
    let scan_start = Instant::now();
    let fonts = FontSearcher::new().include_system_fonts(true).search();
    let scan_doc = scan_start.elapsed();
    let library_start = Instant::now();
    let library = Library::builder().build();
    let library_build = library_start.elapsed();
    let mut world = BenchWorld::new(&source_path, &doc, fonts, library);
    let world_setup = world_start.elapsed();

    let compile_start = Instant::now();
    let document = compile(&world);
    let first_compile = compile_start.elapsed();
    let first_compile_incl_scan = world_setup + first_compile;
    let hashes_first = page_hashes(&document);

    let warm_start = Instant::now();
    let document_warm = compile(&world);
    let warm_recompile = warm_start.elapsed();
    let hashes_warm = page_hashes(&document_warm);

    let edit_start = Instant::now();
    let mut edited = doc.clone();
    edited.push_str("\nAppended paragraph for an incremental recompile check.\n");
    world.update_source(&edited);
    let edit_time = edit_start.elapsed();

    let inc_start = Instant::now();
    let document_edited = compile(&world);
    let warm_incremental = inc_start.elapsed();
    let hashes_edited = page_hashes(&document_edited);

    // First render pass also pays lazy font/glyph loading for the document.
    let (first_render_time, first_dims) = full_render_all(&document.pages);
    // Warm both paths once before the steady-state comparison.
    black_box(band_render_all(&document.pages).1);
    let (full_time, full_dims) = full_render_all(&document.pages);
    let (band_time, band_dims) = band_render_all(&document.pages);
    let crop_time = full_render_then_crop_all(&document.pages);

    let first_page_pixels = typst_render::render(&document.pages[0], DPI_SCALE);
    let warm_page_pixels = typst_render::render(&document_warm.pages[0], DPI_SCALE);
    let pixels_stable = first_page_pixels.data() == warm_page_pixels.data();
    let band_diff = band_crop_diff(&document.pages[0]);
    let pages = document.pages.len();
    let per_page = |d: Duration| d.as_secs_f64() * 1000.0 / pages as f64;

    println!("== size={name} words={words} pages={pages}");
    println!(
        "font_scan_embedded_only_ms={} fonts={embedded_fonts}",
        ms(scan_embedded_1)
    );
    println!("font_scan_embedded_only_second_ms={}", ms(scan_embedded_2));
    println!(
        "font_scan_system_plus_embedded_ms={} fonts={full_fonts}",
        ms(scan_full_1)
    );
    println!(
        "font_scan_system_plus_embedded_second_ms={}",
        ms(scan_full_2)
    );
    println!("doc_font_scan_ms={}", ms(scan_doc));
    println!("library_build_ms={}", ms(library_build));
    println!("world_setup_ms={}", ms(world_setup));
    println!("first_compile_ms={}", ms(first_compile));
    println!("first_compile_incl_scan_ms={}", ms(first_compile_incl_scan));
    println!("warm_recompile_ms={}", ms(warm_recompile));
    println!("source_edit_ms={}", ms(edit_time));
    println!("warm_incremental_compile_ms={}", ms(warm_incremental));
    println!(
        "page_hashes_stable_same_source={}",
        hashes_first == hashes_warm
    );
    println!("pixels_stable_same_source={pixels_stable}");
    println!(
        "edited_page_hashes_changed={}",
        hashes_edited != hashes_first
    );
    println!("page0_hash_first=0x{:032x}", hashes_first[0]);
    println!("page0_hash_warm=0x{:032x}", hashes_warm[0]);
    println!("page0_hash_edited=0x{:032x}", hashes_edited[0]);
    println!("render_scale={DPI_SCALE:.6} (150 dpi)");
    println!(
        "first_render_full_all_ms={} dims={}x{}",
        ms(first_render_time),
        first_dims.0,
        first_dims.1
    );
    println!(
        "full_render_all_ms={} per_page_ms={:.2} dims={}x{}",
        ms(full_time),
        per_page(full_time),
        full_dims.0,
        full_dims.1
    );
    println!(
        "band_render_all_ms={} per_page_ms={:.2} dims={}x{} band_px={} crop_max_diff={} crop_differing_px={}/{}",
        ms(band_time),
        per_page(band_time),
        band_dims.0,
        band_dims.1,
        band_geometry(&document.pages[0]).1,
        band_diff.0,
        band_diff.1,
        band_diff.2
    );
    println!(
        "full_then_crop_all_ms={} per_page_ms={:.2}",
        ms(crop_time),
        per_page(crop_time)
    );
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_else(|| "all".to_string());
    let sizes: &[(&str, usize)] = &[("small", 150), ("medium", 8_000), ("large", 40_000)];
    if arg == "all" {
        for (name, words) in sizes {
            run_size(name, *words);
        }
    } else if let Some((name, words)) = sizes.iter().find(|(name, _)| *name == arg) {
        run_size(name, *words);
    } else {
        eprintln!("usage: bench [small|medium|large|all]");
        std::process::exit(2);
    }
}
