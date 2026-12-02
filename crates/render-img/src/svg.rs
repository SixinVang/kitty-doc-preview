//! SVG payloads: detection, parsing and rasterisation.
//!
//! Markdown images are often SVG (diagrams, badges, logos), both on disk and
//! over HTTP. [`crate::Source`] keeps those as text and rasterises them at
//! layout time, when the viewport width and cell size are known, so vectors
//! stay sharp instead of being scaled from a 1× bitmap.

use anyhow::{bail, Context, Result};
use image::{DynamicImage, RgbaImage};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg;
use std::sync::{Arc, OnceLock};

/// Refuse to rasterise beyond this many device pixels; an SVG can describe an
/// arbitrarily large canvas and the result still has to fit in memory.
const MAX_PIXELS: f64 = 16_000_000.0;

/// Whether `data` looks like an SVG document rather than a bitmap.
pub fn is_svg(data: &[u8]) -> bool {
    let head = &data[..data.len().min(4096)];
    let Ok(text) = std::str::from_utf8(head) else {
        return false;
    };
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let lower = text.to_ascii_lowercase();
    let Some(at) = lower.find("<svg") else {
        return false;
    };
    let pre = lower[..at].trim_start();
    // The preamble may only be XML, a doctype or comments; a stray `<svg` in
    // prose or in an HTML page is not an SVG image.
    !pre.contains("<html")
        && (pre.is_empty()
            || pre.starts_with("<?xml")
            || pre.starts_with("<!doctype")
            || pre.starts_with("<!--"))
}

/// Rasterise `svg` so it fits `max_w` pixels wide while keeping its aspect
/// ratio and staying under [`MAX_PIXELS`].
pub fn rasterize(svg: &str, max_w: u32) -> Result<DynamicImage> {
    let tree = tree(svg)?;
    let size = tree.size();
    let (w, h) = (size.width() as f64, size.height() as f64);
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        bail!("SVG has no usable size");
    }
    let scale = (max_w.max(1) as f64 / w).min((MAX_PIXELS / (w * h)).sqrt());
    if !scale.is_finite() || scale <= 0.0 {
        bail!("SVG has no usable size");
    }
    let pw = ((w * scale).round() as u32).max(1);
    let ph = ((h * scale).round() as u32).max(1);
    let mut pixmap = Pixmap::new(pw, ph).ok_or_else(|| anyhow::anyhow!("SVG too large to rasterise"))?;
    resvg::render(
        &tree,
        Transform::from_scale(scale as f32, scale as f32),
        &mut pixmap.as_mut(),
    );
    let raw = pixmap.take();
    let img = RgbaImage::from_raw(pw, ph, raw).ok_or_else(|| anyhow::anyhow!("SVG rasterisation produced no pixels"))?;
    Ok(DynamicImage::ImageRgba8(img))
}

/// Parse once; usvg needs a font database for `<text>`.
fn tree(svg: &str) -> Result<usvg::Tree> {
    let opts = usvg::Options {
        fontdb: system_fonts(),
        ..Default::default()
    };
    usvg::Tree::from_str(svg, &opts).context("parse SVG")
}

/// The SVG's intrinsic size in CSS pixels, if it declares one.
pub fn intrinsic_size(svg: &str) -> Option<(u32, u32)> {
    let tree = tree(svg).ok()?;
    let size = tree.size();
    Some((
        (size.width().round() as u32).max(1),
        (size.height().round() as u32).max(1),
    ))
}

fn system_fonts() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="100" height="50" fill="#ff0000"/></svg>"##;

    #[test]
    fn detects_svg_payloads() {
        assert!(is_svg(SVG.as_bytes()));
        assert!(is_svg(
            b"\xef\xbb\xbf  <?xml version=\"1.0\"?><!DOCTYPE svg><svg/>"
        ));
        assert!(is_svg(b"<!-- c --><svg xmlns=\"http://www.w3.org/2000/svg\"/>"));
        assert!(!is_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_svg(b"<html><body><svg></svg></body></html>"));
        assert!(!is_svg(b"text mentioning <svg somewhere"));
        assert!(!is_svg(&[0xff, 0xfe, 0x00]));
    }

    #[test]
    fn rasterizes_and_upscales_to_the_requested_width() {
        let img = rasterize(SVG, 640).unwrap();
        assert_eq!(img.width(), 640);
        assert_eq!(img.height(), 320);
        // The red rect must land in the pixels, not stay transparent.
        let px = img.to_rgba8().get_pixel(320, 160).0;
        assert_eq!(px[3], 255);
        assert!(px[0] > 200 && px[1] < 40, "{px:?}");
    }

    #[test]
    fn oversized_svgs_are_capped_by_pixel_budget() {
        let img = rasterize(SVG, u32::MAX).unwrap();
        assert!(
            img.width() as u64 * img.height() as u64 <= MAX_PIXELS as u64 * 2,
            "{}x{}",
            img.width(),
            img.height()
        );
    }
}
