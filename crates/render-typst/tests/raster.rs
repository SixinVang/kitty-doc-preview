//! Rasterisation tests for `render-typst` (node N2).
//!
//! Uses a minimal local `World` (copied from `tests/spike.rs`) with embedded
//! fonts only so compilation is deterministic and fast.

use std::path::PathBuf;

use image::RgbaImage;
use render_typst::raster::{
    encode_png, page_pixel_size, render_band, render_page, BandMark, Raster,
};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_kit::fonts::{FontSearcher, FontSlot};

const SCALE_150: f32 = 150.0 / 72.0;

/// Minimal `World` with an in-memory main source and a filesystem root.
struct RasterWorld {
    root: PathBuf,
    main: Source,
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    font_slots: Vec<FontSlot>,
}

impl RasterWorld {
    fn new(name: &str, text: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "docp-render-typst-raster-{}-{name}",
            std::process::id()
        ));
        let source_path = root.join("main.typ");
        std::fs::create_dir_all(&root).unwrap();
        let vpath = VirtualPath::within_root(&source_path, &root)
            .unwrap_or_else(|| VirtualPath::new(source_path.file_name().unwrap()));
        let main = Source::new(FileId::new(None, vpath), text.to_string());
        let fonts = FontSearcher::new().include_system_fonts(false).search();
        Self {
            root,
            main,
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

impl World for RasterWorld {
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

fn compile(name: &str, text: &str) -> (RasterWorld, PagedDocument) {
    let world = RasterWorld::new(name, text);
    let compiled = typst::compile::<PagedDocument>(&world);
    let document = compiled
        .output
        .unwrap_or_else(|errors| panic!("typst compile failed: {errors:?}"));
    (world, document)
}

fn pixel(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    let p = img.get_pixel(x, y);
    [p[0], p[1], p[2], p[3]]
}

fn crop(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> RgbaImage {
    image::imageops::crop_imm(img, x, y, w, h).to_image()
}

fn assert_image_eq(actual: &RgbaImage, expected: &RgbaImage, context: &str) {
    assert_eq!(
        actual.dimensions(),
        expected.dimensions(),
        "{context}: dimensions differ"
    );
    if actual.as_raw() != expected.as_raw() {
        let (mut differing, mut sample) = (0usize, None);
        for (index, (a, b)) in actual
            .as_raw()
            .chunks_exact(4)
            .zip(expected.as_raw().chunks_exact(4))
            .enumerate()
        {
            if a != b {
                differing += 1;
                if sample.is_none() {
                    let x = index as u32 % actual.width();
                    let y = index as u32 / actual.width();
                    sample = Some((x, y, a.to_vec(), b.to_vec()));
                }
            }
        }
        panic!(
            "{context}: {differing} differing pixels, first at {:?}",
            sample.unwrap()
        );
    }
}

const CONTENT_PAGE: &str = "\
= Typst raster test

A paragraph with *bold* and _italic_ text, plus a rule below.

#rect(width: 120pt, height: 30pt, fill: rgb(\"#3366cc\"))[
  #set text(fill: white)
  Boxed text
]

#place(top + left, dx: 30pt, dy: 40pt, rect(width: 24pt, height: 24pt, fill: rgb(220, 40, 40)))
";

#[test]
fn render_page_dimensions_are_opaque_and_match_typst_render() {
    let (_world, document) = compile("content", CONTENT_PAGE);
    let page = &document.pages[0];

    // Scale 1.0 and 150 DPI both match typst-render's own dimensions.
    for scale in [1.0_f32, SCALE_150] {
        let image = render_page(page, scale).unwrap();
        let pixmap = typst_render::render(page, scale);
        assert_eq!(
            image.dimensions(),
            page_pixel_size(page, scale),
            "page_pixel_size must match render_page at {scale}"
        );
        assert_eq!(
            image.dimensions(),
            (pixmap.width(), pixmap.height()),
            "dimensions must match typst-render at {scale}"
        );
        // The default page fill is white, so premultiplied == straight and
        // bytes equal the raw pixmap.
        assert_eq!(image.as_raw(), pixmap.data(), "pixels at scale {scale}");

        assert!(
            image.as_raw().chunks_exact(4).all(|p| p[3] == 255),
            "output must be opaque RGBA at scale {scale}"
        );
        assert!(
            image
                .as_raw()
                .chunks_exact(4)
                .any(|p| p[..3] != [255, 255, 255]),
            "expected rendered content (non-white pixels)"
        );
    }

    // A4 at 150 DPI is 1240x1754 px.
    let a4 = render_page(page, SCALE_150).unwrap();
    assert_eq!(a4.dimensions(), (1240, 1754));
}

#[test]
fn render_page_composites_transparent_fill_over_white() {
    let source = "\
#set page(width: 60pt, height: 40pt, margin: 0pt, fill: none)
#place(top + left, dx: 10pt, dy: 10pt, rect(width: 20pt, height: 20pt, fill: black))
";
    let (_world, document) = compile("transparent", source);
    let page = &document.pages[0];

    let raw = typst_render::render(page, 1.0);
    assert_eq!(
        raw.data()[3],
        0,
        "transparent page fill must leave alpha 0 in the raw pixmap"
    );

    let image = render_page(page, 1.0).unwrap();
    assert_eq!(image.dimensions(), (60, 40));
    assert!(
        image.as_raw().chunks_exact(4).all(|p| p[3] == 255),
        "output must be opaque after compositing over white"
    );
    assert_eq!(pixel(&image, 0, 0), [255, 255, 255, 255]);
    assert_eq!(pixel(&image, 59, 39), [255, 255, 255, 255]);
    assert_eq!(pixel(&image, 20, 20), [0, 0, 0, 255]);
}

#[test]
fn render_band_equals_full_page_crop() {
    let (_world, document) = compile("content", CONTENT_PAGE);
    let page = &document.pages[0];
    let scale = 1.5_f32;
    let full = render_page(page, scale).unwrap();
    let (pw, ph) = full.dimensions();

    let rects = [
        (0, 0, 100, 80),
        (120, 340, 260, 180),
        (pw - 80, ph - 60, 80, 60),
        (pw - 1, ph - 1, 1, 1),
        (0, 0, pw, ph),
    ];
    let mut raster = Raster::new();
    for (x, y, w, h) in rects {
        let expected = crop(&full, x, y, w, h);
        let free = render_band(page, scale, x, y, w, h, &[]).unwrap();
        assert_image_eq(&free, &expected, &format!("free band ({x},{y},{w},{h})"));
        let cached = raster.render_band(page, scale, x, y, w, h, &[]).unwrap();
        assert_image_eq(
            &cached,
            &expected,
            &format!("cached band ({x},{y},{w},{h})"),
        );
    }
    // A second pass through the cache returns the same pixels.
    let cached_again = raster
        .render_band(page, scale, 120, 340, 260, 180, &[])
        .unwrap();
    assert_image_eq(
        &cached_again,
        &crop(&full, 120, 340, 260, 180),
        "cached band repeat",
    );
    assert_eq!(raster.cached_pages(), 1);
}

#[test]
fn render_band_out_of_bounds_clamps_and_rejects_invalid_requests() {
    let source = "\
#set page(width: 100pt, height: 80pt, margin: 0pt)
#place(top + left, dx: 60pt, dy: 50pt, rect(width: 20pt, height: 20pt, fill: black))
";
    let (_world, document) = compile("bounds", source);
    let page = &document.pages[0];
    let full = render_page(page, 1.0).unwrap();
    assert_eq!(full.dimensions(), (100, 80));

    // Partial overlap is clipped to the page, keeping pixel equality.
    let bottom_right = render_band(page, 1.0, 80, 70, 500, 500, &[]).unwrap();
    assert_eq!(bottom_right.dimensions(), (20, 10));
    assert_image_eq(
        &bottom_right,
        &crop(&full, 80, 70, 20, 10),
        "band clipped at bottom-right",
    );

    let wide = render_band(page, 1.0, 0, 0, 150, 5, &[]).unwrap();
    assert_eq!(wide.dimensions(), (100, 5));
    assert_image_eq(&wide, &crop(&full, 0, 0, 100, 5), "band clipped at right");

    let last_pixel = render_band(page, 1.0, 99, 79, 10, 10, &[]).unwrap();
    assert_eq!(last_pixel.dimensions(), (1, 1));
    assert_eq!(pixel(&last_pixel, 0, 0), pixel(&full, 99, 79));

    // Requests that do not intersect the page are errors.
    for (x, y, w, h) in [(100, 0, 10, 10), (0, 80, 10, 10), (150, 80, 10, 10)] {
        assert!(
            render_band(page, 1.0, x, y, w, h, &[]).is_err(),
            "band ({x},{y},{w},{h}) should not intersect the page"
        );
    }

    // Zero-sized and absurd band requests are rejected.
    for (w, h) in [
        (0, 10),
        (10, 0),
        (0, 0),
        (20_000, 1),
        (1, 20_000),
        (10_000, 10_000),
    ] {
        assert!(
            render_band(page, 1.0, 0, 0, w, h, &[]).is_err(),
            "band {w}x{h} should be rejected"
        );
    }

    // Invalid scales are rejected by both entry points.
    for scale in [0.0_f32, -1.0, f32::NAN, f32::INFINITY] {
        assert!(
            render_page(page, scale).is_err(),
            "scale {scale} should fail"
        );
        assert!(
            render_band(page, scale, 0, 0, 10, 10, &[]).is_err(),
            "band at scale {scale} should fail"
        );
    }

    // A tiny scale still yields at least a 1x1 raster.
    assert_eq!(page_pixel_size(page, 0.001), (1, 1));
    assert_eq!(render_page(page, 0.001).unwrap().dimensions(), (1, 1));
}

#[test]
fn render_band_marks_affect_only_covered_pixels() {
    let source = "\
#set page(width: 100pt, height: 80pt, margin: 0pt)
#place(top + left, dx: 60pt, dy: 50pt, rect(width: 20pt, height: 20pt, fill: black))
";
    let (_world, document) = compile("marks", source);
    let page = &document.pages[0];

    let baseline = render_band(page, 1.0, 0, 0, 100, 80, &[]).unwrap();
    assert_eq!(baseline.dimensions(), (100, 80));
    assert_eq!(pixel(&baseline, 0, 0), [255, 255, 255, 255]);
    assert_eq!(pixel(&baseline, 70, 60), [0, 0, 0, 255]);

    let marks = [
        // Straight-alpha tint over white: 255*0.5 + 255*0.5 = 255 (r),
        // 255*0.5 + 0*0.5 = 127.5 -> 128 (g, b).
        BandMark::tint(10.0, 10.0, 30.0, 20.0, [255, 0, 0], 0.5),
        // Reversed corners are normalized (x 75..80, y 10..20).
        BandMark::tint(80.0, 10.0, 75.0, 20.0, [0, 255, 0], 1.0),
        // Out-of-range alpha is clamped to 1.0 (x 60..70, y 10..20).
        BandMark::tint(60.0, 10.0, 70.0, 20.0, [10, 20, 30], 5.0),
        // Inactive search hit: 255/235/130 at 0.4.
        BandMark::search(10.0, 30.0, 30.0, 40.0, false),
        // Active search hit: stronger yellow at 0.55.
        BandMark::search(35.0, 30.0, 55.0, 40.0, true),
        // Tint over the black rect at x 60..80, y 50..70.
        BandMark::tint(60.0, 50.0, 80.0, 70.0, [255, 0, 0], 0.5),
        // Zero alpha, non-finite alpha, and NaN coordinates are ignored.
        BandMark::tint(5.0, 40.0, 15.0, 45.0, [0, 0, 0], 0.0),
        BandMark {
            x0: 5.0,
            y0: 60.0,
            x1: 15.0,
            y1: 70.0,
            current: true,
            tint: Some(([255, 208, 0], f32::NAN)),
        },
        BandMark::tint(f32::NAN, 40.0, 20.0, 45.0, [0, 0, 0], 1.0),
        // Empty/inverted-degenerate mark is ignored.
        BandMark::tint(20.0, 20.0, 20.0, 30.0, [0, 0, 0], 1.0),
    ];
    let marked = render_band(page, 1.0, 0, 0, 100, 80, &marks).unwrap();
    assert_eq!(marked.dimensions(), (100, 80));

    // Tint blend formula.
    assert_eq!(pixel(&marked, 10, 10), [255, 128, 128, 255]);
    assert_eq!(pixel(&marked, 29, 19), [255, 128, 128, 255]);
    // Reversed coordinates.
    assert_eq!(pixel(&marked, 75, 10), [0, 255, 0, 255]);
    assert_eq!(pixel(&marked, 79, 19), [0, 255, 0, 255]);
    // Alpha clamped to 1.0.
    assert_eq!(pixel(&marked, 60, 10), [10, 20, 30, 255]);
    // Search marks: yellowish, active hit stronger than inactive.
    let other = pixel(&marked, 10, 30);
    let current = pixel(&marked, 35, 30);
    assert_eq!(other[0], 255);
    assert_eq!(current[0], 255);
    assert!(
        other[1] > other[2],
        "inactive search hit should be yellow: {other:?}"
    );
    assert!(
        current[1] > current[2],
        "active search hit should be yellow: {current:?}"
    );
    assert!(
        current[2] < other[2] && current[1] < other[1],
        "active search hit must be stronger: current={current:?} other={other:?}"
    );
    assert_eq!(other[3], 255);
    assert_eq!(current[3], 255);
    // Tint over black content: 0*0.5 + 255*0.5 = 127.5 -> 128.
    assert_eq!(pixel(&marked, 70, 60), [128, 0, 0, 255]);

    // Every pixel outside the marked rectangles is untouched.
    let rects = [
        (10, 10, 30, 20),
        (75, 10, 80, 20),
        (60, 10, 70, 20),
        (10, 30, 30, 40),
        (35, 30, 55, 40),
        (60, 50, 80, 70),
    ];
    for y in 0..80 {
        for x in 0..100 {
            let covered = rects
                .iter()
                .any(|&(x0, y0, x1, y1)| x >= x0 && x < x1 && y >= y0 && y < y1);
            if !covered {
                assert_eq!(
                    pixel(&marked, x, y),
                    pixel(&baseline, x, y),
                    "pixel ({x},{y}) outside marks changed"
                );
            }
        }
    }
}

#[test]
fn render_band_marks_use_page_points_and_clip_to_band() {
    let source = "\
#set page(width: 100pt, height: 80pt, margin: 0pt)
#place(top + left, dx: 60pt, dy: 50pt, rect(width: 20pt, height: 20pt, fill: black))
";
    let (_world, document) = compile("marks-offset", source);
    let page = &document.pages[0];

    let baseline = render_band(page, 1.0, 5, 5, 40, 40, &[]).unwrap();
    assert_eq!(baseline.dimensions(), (40, 40));
    assert_eq!(pixel(&baseline, 0, 0), [255, 255, 255, 255]);

    let marks = [
        // Page rect (10,10)-(20,15) -> band-local (5,5)-(15,10).
        BandMark::tint(10.0, 10.0, 20.0, 15.0, [0, 0, 255], 1.0),
        // Page rect (35,40)-(100,100) -> local x 30..40, y 35..40 after clipping.
        BandMark::tint(35.0, 40.0, 100.0, 100.0, [0, 255, 0], 1.0),
        // Starts before the band: page (0,20)-(8,30) -> local x 0..3, y 15..25.
        BandMark::tint(0.0, 20.0, 8.0, 30.0, [255, 0, 255], 1.0),
        // Entirely outside the band: no effect.
        BandMark::tint(0.0, 0.0, 4.0, 4.0, [0, 0, 0], 1.0),
    ];
    let marked = render_band(page, 1.0, 5, 5, 40, 40, &marks).unwrap();
    assert_eq!(marked.dimensions(), (40, 40));

    assert_eq!(pixel(&marked, 5, 5), [0, 0, 255, 255]);
    assert_eq!(pixel(&marked, 14, 9), [0, 0, 255, 255]);
    assert_eq!(pixel(&marked, 30, 35), [0, 255, 0, 255]);
    assert_eq!(pixel(&marked, 39, 39), [0, 255, 0, 255]);
    assert_eq!(pixel(&marked, 0, 15), [255, 0, 255, 255]);
    assert_eq!(pixel(&marked, 2, 24), [255, 0, 255, 255]);

    // Band-local coordinates are offset from page coordinates.
    assert_eq!(pixel(&marked, 4, 5), pixel(&baseline, 4, 5)); // left of blue
    assert_eq!(pixel(&marked, 15, 5), pixel(&baseline, 15, 5)); // right of blue
    assert_eq!(pixel(&marked, 5, 10), pixel(&baseline, 5, 10)); // below blue
    assert_eq!(pixel(&marked, 29, 39), pixel(&baseline, 29, 39)); // left of green
    assert_eq!(pixel(&marked, 30, 34), pixel(&baseline, 30, 34)); // above green
    assert_eq!(pixel(&marked, 3, 15), pixel(&baseline, 3, 15)); // right of magenta

    let rects = [(5, 5, 15, 10), (30, 35, 40, 40), (0, 15, 3, 25)];
    for y in 0..40 {
        for x in 0..40 {
            let covered = rects
                .iter()
                .any(|&(x0, y0, x1, y1)| x >= x0 && x < x1 && y >= y0 && y < y1);
            if !covered {
                assert_eq!(
                    pixel(&marked, x, y),
                    pixel(&baseline, x, y),
                    "band pixel ({x},{y}) outside marks changed"
                );
            }
        }
    }
}

#[test]
fn raster_cache_distinguishes_pages_scales_and_is_bounded() {
    let source = "\
#page(width: 120pt, height: 80pt, margin: 0pt, fill: white)[
  #place(top + left, rect(width: 120pt, height: 80pt, fill: rgb(200, 30, 30)))
]
#page(width: 200pt, height: 140pt, margin: 0pt, fill: white)[
  #place(top + left, rect(width: 200pt, height: 140pt, fill: rgb(30, 60, 200)))
]
";
    let (_world, document) = compile("sizes", source);
    assert_eq!(document.pages.len(), 2);
    let (first, second) = (&document.pages[0], &document.pages[1]);
    assert_ne!(page_pixel_size(first, 1.0), page_pixel_size(second, 1.0));

    let mut raster = Raster::new();
    let first_img = raster.render_page(first, 1.0).unwrap();
    assert_eq!(first_img.dimensions(), (120, 80));
    assert_eq!(pixel(&first_img, 60, 40), [200, 30, 30, 255]);

    let second_img = raster.render_page(second, 1.0).unwrap();
    assert_eq!(second_img.dimensions(), (200, 140));
    assert_eq!(pixel(&second_img, 100, 70), [30, 60, 200, 255]);

    // Different pages do not collide in the cache; the band of each page
    // matches the corresponding full-page crop.
    let first_band = raster.render_band(first, 1.0, 10, 10, 40, 30, &[]).unwrap();
    assert_image_eq(
        &first_band,
        &crop(&first_img, 10, 10, 40, 30),
        "first page band",
    );
    let second_band = raster
        .render_band(second, 1.0, 10, 10, 40, 30, &[])
        .unwrap();
    assert_image_eq(
        &second_band,
        &crop(&second_img, 10, 10, 40, 30),
        "second page band",
    );
    assert_eq!(pixel(&first_band, 0, 0), [200, 30, 30, 255]);
    assert_eq!(pixel(&second_band, 0, 0), [30, 60, 200, 255]);

    // The same page at a different scale is a distinct cache entry.
    let first_double = raster.render_page(first, 2.0).unwrap();
    assert_eq!(first_double.dimensions(), (240, 160));
    assert_eq!(pixel(&first_double, 0, 0), [200, 30, 30, 255]);
    // Re-requesting the original scale still returns identical pixels.
    let first_again = raster.render_page(first, 1.0).unwrap();
    assert_image_eq(&first_again, &first_img, "cached page repeat");
    assert_eq!(raster.cached_pages(), 3);
}

#[test]
fn raster_cache_evicts_old_pages_beyond_the_entry_limit() {
    let source = "\
#for i in range(10) {
  page(width: 40pt, height: 30pt, margin: 0pt, fill: rgb(i * 20, 40, 60))[#i]
}
";
    let (_world, document) = compile("ten-pages", source);
    assert_eq!(document.pages.len(), 10, "expected ten pages");

    let mut raster = Raster::new();
    let first = raster.render_page(&document.pages[0], 1.0).unwrap();
    assert_eq!(first.dimensions(), (40, 30));
    assert_eq!(pixel(&first, 0, 0), [0, 40, 60, 255]);
    let mut seen = vec![pixel(&first, 0, 0)];
    for page in &document.pages[1..] {
        let image = raster.render_page(page, 1.0).unwrap();
        assert_eq!(image.dimensions(), (40, 30));
        let color = pixel(&image, 0, 0);
        assert!(!seen.contains(&color), "pages must render distinct pixels");
        seen.push(color);
        assert!(
            raster.cached_pages() <= Raster::DEFAULT_MAX_ENTRIES,
            "cache must stay within {} entries, got {}",
            Raster::DEFAULT_MAX_ENTRIES,
            raster.cached_pages()
        );
    }
    assert_eq!(raster.cached_pages(), Raster::DEFAULT_MAX_ENTRIES);

    // Page 0 was evicted; re-rendering recomputes identical pixels.
    let first_again = raster.render_page(&document.pages[0], 1.0).unwrap();
    assert_image_eq(&first_again, &first, "evicted page recomputed");
    assert_eq!(raster.cached_pages(), Raster::DEFAULT_MAX_ENTRIES);
}

#[test]
fn encode_png_has_signature_and_roundtrips_pixels() {
    let source = "\
#set page(width: 80pt, height: 40pt, margin: 0pt)
#place(top + left, dx: 10pt, dy: 10pt, rect(width: 30pt, height: 20pt, fill: rgb(20, 140, 60)))
";
    let (_world, document) = compile("png", source);
    let page = &document.pages[0];

    let band = render_band(
        page,
        1.0,
        5,
        5,
        60,
        30,
        &[BandMark::tint(10.0, 10.0, 20.0, 20.0, [255, 0, 0], 0.5)],
    )
    .unwrap();
    let png = encode_png(&band).unwrap();
    assert!(
        png.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
        "PNG signature missing: {:?}",
        &png[..png.len().min(8)]
    );
    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    assert_image_eq(&decoded, &band, "PNG roundtrip");

    // Encoding an image whose pixels include content blended with a mark keeps
    // straight RGBA. Band-local (5,5) is the green rect at page (10,10) tinted
    // 50% red: r = 20*0.5 + 255*0.5 = 137.5 -> 138, g = 70, b = 30.
    let marked_pixel = pixel(&decoded, 5, 5);
    assert_eq!(marked_pixel, [138, 70, 30, 255]);
}
