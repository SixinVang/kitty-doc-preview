//! Benchmark harness for `render_typst::raster` (node N2).
//!
//! Measures the full-page + cached-crop rasterisation strategy at 150 DPI on a
//! deterministic synthetic document:
//!
//! ```
//! cargo run -p render-typst --example raster_bench --release
//! ```
//!
//! Reports cold/warm full-page renders, `Raster` cache hits, band crops from
//! the cached full page (free and cached), free `render_band` (full render +
//! crop without caching), mark blending cost, and verifies that cached bands
//! are pixel-identical to the full-page crop. Embedded fonts only keep glyph
//! setup comparable across runs.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use render_typst::raster::{page_pixel_size, render_band, render_page, BandMark, Raster};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_kit::fonts::{FontSearcher, FontSlot};

const SCALE: f32 = 150.0 / 72.0;

struct BenchWorld {
    root: PathBuf,
    main: Source,
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    font_slots: Vec<FontSlot>,
}

impl BenchWorld {
    fn new(text: &str) -> Self {
        let root = std::env::temp_dir().join("docp-render-typst-raster-bench");
        std::fs::create_dir_all(&root).unwrap();
        let source_path = root.join("main.typ");
        let vpath = VirtualPath::within_root(&source_path, &root)
            .unwrap_or_else(|| VirtualPath::new("main.typ"));
        let fonts = FontSearcher::new().include_system_fonts(false).search();
        Self {
            root,
            main: Source::new(FileId::new(None, vpath), text.to_string()),
            library: LazyHash::new(Library::builder().build()),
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

fn synth_doc(sections: usize) -> String {
    let sentence = "Typst rasterisation renders pages and bands for the terminal \
                    viewport, with cached full-page rasters and blended search marks. ";
    let mut out = String::from("= Raster benchmark\n\n");
    for section in 0..sections {
        out.push_str(&format!("== Section {section}\n\n"));
        for _ in 0..6 {
            out.push_str(sentence);
        }
        out.push_str("\n\n");
    }
    out
}

fn ms(duration: Duration) -> String {
    format!("{:.2}", duration.as_secs_f64() * 1000.0)
}

fn main() {
    // Sized so all pages fit in `Raster`'s default 8-entry cache.
    let doc = synth_doc(25);
    let world = BenchWorld::new(&doc);
    let compiled = typst::compile::<PagedDocument>(&world);
    let document = compiled
        .output
        .unwrap_or_else(|errors| panic!("typst compile failed: {errors:?}"));
    let pages = document.pages.len();
    let (page_w, page_h) = page_pixel_size(&document.pages[0], SCALE);
    let band_h = (page_h / 4).max(1);
    let band_top = (page_h - band_h) / 2;
    let marks = [
        BandMark::search(72.0, 100.0, 400.0, 115.0, false),
        BandMark::search(72.0, 140.0, 380.0, 155.0, true),
        BandMark::tint(72.0, 200.0, 500.0, 240.0, [255, 214, 64], 0.25),
    ];

    // First full render pays lazy glyph/pixglyph rasterisation.
    let start = Instant::now();
    for page in &document.pages {
        black_box(render_page(page, SCALE).unwrap().as_raw()[0]);
    }
    let first_full = start.elapsed();

    // Warm free render_page (no cache).
    let start = Instant::now();
    for page in &document.pages {
        black_box(render_page(page, SCALE).unwrap().as_raw()[0]);
    }
    let warm_free_full = start.elapsed();

    // Free `render_band`: full render + crop without caching.
    let full_images: Vec<_> = document
        .pages
        .iter()
        .map(|page| render_page(page, SCALE).unwrap())
        .collect();
    let start = Instant::now();
    let free_bands: Vec<_> = document
        .pages
        .iter()
        .map(|page| render_band(page, SCALE, 0, band_top, page_w, band_h, &[]).unwrap())
        .collect();
    let free_band_no_cache = start.elapsed();
    for (band, full) in free_bands.iter().zip(&full_images) {
        let expected = image::imageops::crop_imm(full, 0, band_top, page_w, band_h).to_image();
        assert_eq!(
            band.as_raw(),
            expected.as_raw(),
            "free band equals full crop"
        );
    }

    // Raster: cold fill (full render once per page, crop band), then cached
    // band re-render (crop + marks only). All pages fit the 8-entry cache.
    let mut raster = Raster::new();
    let start = Instant::now();
    for page in &document.pages {
        black_box(
            raster
                .render_band(page, SCALE, 0, band_top, page_w, band_h, &[])
                .unwrap()
                .as_raw()[0],
        );
    }
    let raster_cold_band = start.elapsed();
    assert_eq!(raster.cached_pages(), pages);

    let start = Instant::now();
    for page in &document.pages {
        black_box(
            raster
                .render_band(page, SCALE, 0, band_top, page_w, band_h, &[])
                .unwrap()
                .as_raw()[0],
        );
    }
    let raster_cached_band = start.elapsed();

    let start = Instant::now();
    for page in &document.pages {
        black_box(
            raster
                .render_band(page, SCALE, 0, band_top, page_w, band_h, &marks)
                .unwrap()
                .as_raw()[0],
        );
    }
    let raster_cached_band_marks = start.elapsed();

    // Scroll-like access: four bands of each page back to back, so a page is
    // rendered once and the remaining bands crop from the cached raster.
    let band_rects: Vec<(u32, u32)> = (0..4)
        .map(|i| {
            let top = (page_h / 4) * i;
            let height = if i == 3 { page_h - top } else { page_h / 4 };
            (top, height)
        })
        .collect();
    let mut scroll_raster = Raster::new();
    let start = Instant::now();
    for page in &document.pages {
        for &(top, height) in &band_rects {
            black_box(
                scroll_raster
                    .render_band(page, SCALE, 0, top, page_w, height, &[])
                    .unwrap()
                    .as_raw()[0],
            );
        }
    }
    let raster_scroll_all_bands = start.elapsed();

    // Verify cached band pixels equal the full-page crop for every page.
    let mut max_diff = 0u8;
    for (page, full) in document.pages.iter().zip(&full_images) {
        let band = raster
            .render_band(page, SCALE, 0, band_top, page_w, band_h, &[])
            .unwrap();
        let expected = image::imageops::crop_imm(full, 0, band_top, page_w, band_h).to_image();
        for (a, b) in band.as_raw().iter().zip(expected.as_raw()) {
            max_diff = max_diff.max(a.abs_diff(*b));
        }
    }

    let per_page = |duration: Duration| duration.as_secs_f64() * 1000.0 / pages as f64;
    println!("pages={pages} page_px={page_w}x{page_h} band_px={page_w}x{band_h} scale={SCALE}");
    println!(
        "first_full_ms={} per_page={:.2}",
        ms(first_full),
        per_page(first_full)
    );
    println!(
        "warm_free_full_ms={} per_page={:.2}",
        ms(warm_free_full),
        per_page(warm_free_full)
    );
    println!(
        "free_band_no_cache_ms={} per_page={:.2} (full render + crop)",
        ms(free_band_no_cache),
        per_page(free_band_no_cache)
    );
    println!(
        "raster_cold_band_ms={} per_page={:.2}",
        ms(raster_cold_band),
        per_page(raster_cold_band)
    );
    println!(
        "raster_cached_band_ms={} per_page={:.2}",
        ms(raster_cached_band),
        per_page(raster_cached_band)
    );
    println!(
        "raster_cached_band_marks_ms={} per_page={:.2}",
        ms(raster_cached_band_marks),
        per_page(raster_cached_band_marks)
    );
    println!(
        "raster_scroll_4_bands_per_page_ms={} per_page={:.2}",
        ms(raster_scroll_all_bands),
        per_page(raster_scroll_all_bands)
    );
    println!("cached_band_vs_full_crop_max_channel_diff={max_diff}");
}
