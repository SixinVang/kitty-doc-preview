//! Backend tests against a checked-in one-page PDF: page geometry and that a
//! clipped band is pixel-identical to the same region of a full-page render.

use render_pdf::{Mark, Pdf};
use std::sync::{Mutex, MutexGuard};

/// MuPDF keeps process-wide font caches and asserts when several `Document`s
/// load base-14 fonts concurrently, so these tests take turns.
static PDF_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    PDF_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn open() -> Pdf {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/one.pdf");
    Pdf::open(&path).expect("open fixture")
}

#[test]
fn reports_pages_and_size() {
    let _guard = serial();
    let pdf = open();
    assert_eq!(pdf.meta().pages, 1);
    let (w, h) = pdf.meta().sizes[0];
    assert!((w - 595.0).abs() < 1.0, "width {w}");
    assert!((h - 842.0).abs() < 1.0, "height {h}");
}

#[test]
fn renders_ink_and_paper() {
    let _guard = serial();
    let mut pdf = open();
    let (w, h) = pdf.meta().sizes[0];
    let (px, py) = (w.round() as u32, h.round() as u32);
    let img = pdf.render_band(0, 1.0, 0, 0, px, py, &[]).unwrap();
    assert_eq!((img.width(), img.height()), (px, py));
    // White paper dominates; the test page has text and colored boxes.
    let dark = img.pixels().filter(|p| p[0] < 200 || p[1] < 200).count();
    assert!(dark > 100, "expected ink, got {dark} dark pixels");
    assert!(dark < (px * py / 2) as usize, "page is suspiciously dark");
    assert_eq!(img.get_pixel(0, 0)[0], 255, "corner should be white");
}

#[test]
fn band_matches_full_render() {
    let _guard = serial();
    let mut pdf = open();
    let (w, h) = pdf.meta().sizes[0];
    let (px, py) = (w.round() as u32, h.round() as u32);
    let full = pdf.render_band(0, 1.0, 0, 0, px, py, &[]).unwrap();

    let (x0, y0, bw, bh) = (37u32, 211u32, 400u32, 250u32);
    let band = pdf.render_band(0, 1.0, x0, y0, bw, bh, &[]).unwrap();
    assert_eq!((band.width(), band.height()), (bw, bh));

    for y in 0..bh {
        for x in 0..bw {
            assert_eq!(
                band.get_pixel(x, y),
                full.get_pixel(x0 + x, y0 + y),
                "pixel ({x},{y}) of band at ({x0},{y0})"
            );
        }
    }
}

#[test]
fn deep_zoom_stays_within_bounds() {
    let _guard = serial();
    let mut pdf = open();
    let scale = 4.0;
    // The visible rectangle in the middle of the page at 4x.
    let img = pdf.render_band(0, scale, 800, 1200, 640, 480, &[]).unwrap();
    assert_eq!((img.width(), img.height()), (640, 480));
    // The strip at that height contains the "1x zoom crispness" band; it must
    // not be pure paper.
    assert!(img.pixels().any(|p| p[0] < 250 || p[1] < 250 || p[2] < 250));
}

#[test]
fn page_out_of_range_is_an_error() {
    let _guard = serial();
    let mut pdf = open();
    assert!(pdf.render_band(1, 1.0, 0, 0, 10, 10, &[]).is_err());
}

#[test]
fn search_returns_page_space_hits() {
    let _guard = serial();
    let mut pdf = open();
    let hits = pdf.search("quick brown fox").unwrap();
    assert!(!hits.is_empty(), "fixture contains the pangram");
    assert!(hits.iter().all(|(page, _)| *page == 0));
    let (w, h) = pdf.meta().sizes[0];
    for (_, hit) in &hits {
        assert!(hit.x0 >= 0.0 && hit.x1 <= w, "{hit:?} outside {w}");
        assert!(hit.y0 >= 0.0 && hit.y1 <= h, "{hit:?} outside {h}");
        assert!(hit.x0 < hit.x1 && hit.y0 < hit.y1);
    }
    assert!(pdf.search("no-such-phrase-xyz").unwrap().is_empty());
}

#[test]
fn search_hits_are_tinted_into_the_band() {
    let _guard = serial();
    let mut pdf = open();
    let hits = pdf.search("quick brown fox").unwrap();
    let first = hits[0];
    let scale = 1.0;
    let (w, h) = pdf.meta().sizes[0];
    let x0 = first.1.x0.floor().max(0.0) as u32;
    let y0 = first.1.y0.floor().max(0.0) as u32;
    let plain = pdf.render_band(0, scale, x0, y0, 120, 40, &[]).unwrap();
    let tinted = pdf
        .render_band(0, scale, x0, y0, 120, 40, &[Mark::search(first.1, true)])
        .unwrap();
    let changed = plain
        .pixels()
        .zip(tinted.pixels())
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        changed > 100,
        "expected a highlight, changed {changed} pixels"
    );
    assert!((w, h) == (595.0, 842.0));
}

#[test]
fn agent_tint_is_a_subtle_wash() {
    let _guard = serial();
    let mut pdf = open();
    let hits = pdf.search("quick brown fox").unwrap();
    let first = hits[0].1;
    let scale = 1.0;
    let x0 = first.x0.floor().max(0.0) as u32;
    let y0 = first.y0.floor().max(0.0) as u32;
    let plain = pdf.render_band(0, scale, x0, y0, 120, 40, &[]).unwrap();
    let tinted = pdf
        .render_band(
            0,
            scale,
            x0,
            y0,
            120,
            40,
            &[Mark::tint(first, [40, 120, 255], 0.22)],
        )
        .unwrap();
    let changed = plain
        .pixels()
        .zip(tinted.pixels())
        .filter(|(a, b)| a != b)
        .count();
    assert!(changed > 100, "expected a tint, changed {changed} pixels");
    // A wash keeps the ink dark: no pixel should jump to the tint colour.
    assert!(
        tinted
            .pixels()
            .any(|p| p[0] < 60 && p[1] < 60 && p[2] < 120),
        "text ink was washed out"
    );
}
