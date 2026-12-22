//! Rasterisation of Typst pages and page bands (owned by node N2).
//!
//! Rendering goes through [`typst_render::render`], which returns a
//! premultiplied RGBA8 `tiny_skia::Pixmap`. Everything produced here is
//! opaque, straight-alpha RGBA8 composited over white: pages with the default
//! fill are returned unchanged, and pages configured with a transparent fill
//! (`#set page(fill: none)`) are flattened onto white.
//!
//! # Band rendering strategy
//!
//! `typst-render` 0.14.2 has no band/clip entry point. The alternatives are:
//!
//! - render the full page and crop the requested rectangle, or
//! - wrap the page frame in a synthetic band-sized soft group so the renderer
//!   walks the whole frame but paints only into a smaller canvas.
//!
//! The synthetic-group route is roughly 1.8–3.8x faster for a quarter-height
//! band in release mode, but glyph bitmaps are hinted at shifted subpixel
//! positions, so its pixels differ from a full-page crop by up to one channel
//! value. This module takes the full-page + crop route: band pixels are
//! **exactly** the pixels of the corresponding [`render_page`] crop. [`Raster`]
//! keeps a bounded LRU of full-page rasters keyed by `(page hash, scale)`, so
//! consecutive bands of the same page cost one full render plus a pixel copy
//! instead of re-rendering the page.
//!
//! Mark blending ([`BandMark`]) happens after cropping in band-local device
//! pixels; mark rectangles are given in Typst page points with a top-left
//! origin.
//!
//! Measured on the `raster_bench` example (release, 6 A4 pages at 150 DPI, a
//! 1240x438 px quarter-height band): free [`render_page`] ~1.2 ms/page, cached
//! [`Raster::render_band`] ~0.1 ms/band (three marks cost the same as none),
//! cold [`Raster::render_band`] ~1.8 ms/page (full render + crop + cache fill),
//! four bands per page ~1.9 ms/page, and cached band pixels equal the
//! full-page crop exactly (max channel diff 0).

use std::hash::Hash;

use anyhow::{bail, ensure, Context, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use typst::layout::Page;

/// Maximum width or height in pixels of a full-page raster request.
const MAX_PAGE_DIM: u32 = 32_768;
/// Maximum total pixels of a full-page raster request (256 MB at RGBA8).
const MAX_PAGE_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum width or height in pixels of a band request.
const MAX_BAND_DIM: u32 = 16_384;
/// Maximum total pixels of a band request.
const MAX_BAND_PIXELS: u64 = 64 * 1024 * 1024;

/// Search-hit wash for the active hit (stronger yellow).
const SEARCH_TINT_CURRENT: ([u8; 3], f32) = ([255, 208, 0], 0.55);
/// Search-hit wash for inactive hits (light yellow).
const SEARCH_TINT_OTHER: ([u8; 3], f32) = ([255, 235, 130], 0.40);

/// A tint/search mark rectangle in Typst page points (top-left origin).
///
/// Coordinates follow the page frame: `(x0, y0)` is the top-left corner and
/// `(x1, y1)` the bottom-right corner. Mark rectangles are normalized (swapped
/// if reversed), clipped to the band, and skipped when non-finite or empty.
/// A mark with `tint: None` is drawn as a search highlight, stronger when
/// `current` is set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandMark {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub current: bool,
    /// `(rgb, alpha)` straight-alpha tint in `0..=1`; `None` selects the
    /// built-in search yellow (see [`BandMark::search`]).
    pub tint: Option<([u8; 3], f32)>,
}

impl BandMark {
    /// Create a search-hit mark spanning `[x0, x1) x [y0, y1)` in page points.
    ///
    /// The active hit (`current = true`) blends a stronger yellow than
    /// inactive hits.
    pub fn search(x0: f32, y0: f32, x1: f32, y1: f32, current: bool) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            current,
            tint: None,
        }
    }

    /// Create a tint wash spanning `[x0, x1) x [y0, y1)` in page points.
    ///
    /// `color` is straight RGB (`0..=255`) and `alpha` is clamped to `0..=1`
    /// when blending; non-finite alpha is ignored.
    pub fn tint(x0: f32, y0: f32, x1: f32, y1: f32, color: [u8; 3], alpha: f32) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            current: false,
            tint: Some((color, alpha)),
        }
    }
}

/// Page pixel dimensions at `scale` pixels per point.
///
/// Matches `typst-render`'s own rounding: `(scale * pt).round().max(1.0)`,
/// evaluated in `f32` exactly as `typst_render::render` does, so the result
/// always equals the dimensions of [`render_page`].
pub fn page_pixel_size(page: &Page, scale: f32) -> (u32, u32) {
    let size = page.frame.size();
    let axis = |pt: f64| -> u32 { (scale * pt as f32).round().max(1.0) as u32 };
    (axis(size.x.to_pt()), axis(size.y.to_pt()))
}

/// Render a full page at `scale` pixels per point.
///
/// Returns straight-alpha RGBA8 composited over opaque white: every pixel has
/// alpha `255`, and page areas left transparent by `#set page(fill: none)` are
/// white. Dimensions match [`page_pixel_size`] and `typst_render::render`.
///
/// Fails when `scale` is non-finite or non-positive, or when the resulting
/// raster would exceed the supported size limits (32 768 px per side, 64M
/// pixels).
pub fn render_page(page: &Page, scale: f32) -> Result<RgbaImage> {
    checked_page_pixels(page, scale)?;
    let pixmap = typst_render::render(page, scale);
    let (width, height) = (pixmap.width(), pixmap.height());
    let raw = pixmap.take();
    let expected = width as usize * height as usize * 4;
    ensure!(
        raw.len() == expected,
        "typst-render produced {} bytes for a {width}x{height} pixmap (expected {expected})",
        raw.len()
    );
    let mut image = RgbaImage::from_raw(width, height, raw)
        .with_context(|| format!("invalid RGBA8 pixmap buffer for {width}x{height}"))?;
    composite_over_white(&mut image);
    Ok(image)
}

/// Render a band of a page at `scale` pixels per point.
///
/// The requested rectangle is `[x0, x0 + w) x [y0, y0 + h)` in device pixels of
/// the page rasterised at `scale`. The rectangle is clipped to the page: a
/// partially out-of-bounds request returns the intersecting pixels, and a
/// request with no intersection is an error. Zero-sized requests, requests
/// exceeding the band limits (16 384 px per side, 64M pixels), and invalid
/// scales are rejected.
///
/// The returned pixels equal the corresponding crop of [`render_page`] with
/// `marks` blended over them. Marks are in Typst page points and are not
/// shifted by the band origin.
pub fn render_band(
    page: &Page,
    scale: f32,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    marks: &[BandMark],
) -> Result<RgbaImage> {
    let (page_w, page_h) = checked_page_pixels(page, scale)?;
    let rect = band_crop_rect(page_w, page_h, x0, y0, w, h)?;
    let full = render_page(page, scale)?;
    Ok(crop_band(&full, scale, rect, marks))
}

/// Encode an RGBA image as PNG bytes.
///
/// Uses the same encoder settings as `render-img`'s PNG output (fast
/// compression, adaptive filtering) so kgp tiles have consistent cost.
pub fn encode_png(img: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    encoder
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            ExtendedColorType::Rgba8,
        )
        .context("encode RGBA image as PNG")?;
    Ok(out)
}

/// Cached page rasteriser for interactive band rendering.
///
/// Keeps a bounded LRU of full-page rasters keyed by `(page hash, scale)`, so
/// scrolling through bands of the same recompiled page renders the page once.
/// The cache is capped at [`Raster::DEFAULT_MAX_ENTRIES`] pages and
/// [`Raster::DEFAULT_MAX_PIXELS`] pixels (an A4 page at 150 DPI is ~2.2M
/// pixels, so ~8 pages fit under the entry cap and the pixel budget allows a
/// handful of larger pages). The page hash includes Typst glyph spans, so it
/// is stable across recompiles in one process but is not a cross-process
/// content hash.
pub struct Raster {
    entries: Vec<CacheEntry>,
    tick: u64,
}

struct CacheEntry {
    key: CacheKey,
    image: RgbaImage,
    pixels: u64,
    last_used: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheKey {
    page_hash: u128,
    scale_bits: u32,
}

impl Raster {
    /// Maximum number of full-page rasters held by the cache.
    pub const DEFAULT_MAX_ENTRIES: usize = 8;
    /// Maximum total pixels held by the cache.
    pub const DEFAULT_MAX_PIXELS: u64 = 64 * 1024 * 1024;

    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            tick: 0,
        }
    }

    /// Number of full-page rasters currently cached.
    pub fn cached_pages(&self) -> usize {
        self.entries.len()
    }

    /// Render a full page, reusing the cached raster when `(page, scale)`
    /// matches an entry.
    pub fn render_page(&mut self, page: &Page, scale: f32) -> Result<RgbaImage> {
        self.tick += 1;
        let key = cache_key(page, scale);
        if let Some(index) = self.lookup(key) {
            return Ok(self.entries[index].image.clone());
        }
        let image = render_page(page, scale)?;
        self.insert(key, image.clone());
        Ok(image)
    }

    /// Render a band, cropping from the cached full-page raster.
    ///
    /// Geometry, clipping, and error behavior match [`render_band`]; only the
    /// full-page rasterisation is cached.
    pub fn render_band(
        &mut self,
        page: &Page,
        scale: f32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        marks: &[BandMark],
    ) -> Result<RgbaImage> {
        let (page_w, page_h) = checked_page_pixels(page, scale)?;
        let rect = band_crop_rect(page_w, page_h, x0, y0, w, h)?;
        self.tick += 1;
        let key = cache_key(page, scale);
        if let Some(index) = self.lookup(key) {
            return Ok(crop_band(&self.entries[index].image, scale, rect, marks));
        }
        let full = render_page(page, scale)?;
        let band = crop_band(&full, scale, rect, marks);
        self.insert(key, full);
        Ok(band)
    }

    fn lookup(&mut self, key: CacheKey) -> Option<usize> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        self.entries[index].last_used = self.tick;
        Some(index)
    }

    fn insert(&mut self, key: CacheKey, image: RgbaImage) {
        let pixels = u64::from(image.width()) * u64::from(image.height());
        if pixels > Self::DEFAULT_MAX_PIXELS {
            // A single page larger than the whole budget is returned to the
            // caller but never cached.
            return;
        }
        loop {
            let total: u64 = self.entries.iter().map(|entry| entry.pixels).sum();
            let fits = self.entries.len() < Self::DEFAULT_MAX_ENTRIES
                && total + pixels <= Self::DEFAULT_MAX_PIXELS;
            if fits || self.entries.is_empty() {
                break;
            }
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(index, _)| index)
                .expect("non-empty cache");
            self.entries.swap_remove(oldest);
        }
        self.entries.push(CacheEntry {
            key,
            image,
            pixels,
            last_used: self.tick,
        });
    }
}

impl Default for Raster {
    fn default() -> Self {
        Self::new()
    }
}

fn cache_key(page: &Page, scale: f32) -> CacheKey {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    page.hash(&mut hasher);
    CacheKey {
        page_hash: hasher.digest128(),
        scale_bits: scale.to_bits(),
    }
}

/// A validated, clipped band rectangle in page device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BandRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

fn validate_scale(scale: f32) -> Result<()> {
    if !scale.is_finite() || scale <= 0.0 {
        bail!("scale must be finite and positive (got {scale} px/pt)");
    }
    Ok(())
}

fn checked_page_pixels(page: &Page, scale: f32) -> Result<(u32, u32)> {
    validate_scale(scale)?;
    let (w, h) = page_pixel_size(page, scale);
    let pixels = u64::from(w) * u64::from(h);
    if w == 0 || h == 0 || w > MAX_PAGE_DIM || h > MAX_PAGE_DIM || pixels > MAX_PAGE_PIXELS {
        bail!(
            "page raster at {scale} px/pt would be {w}x{h} px, outside the supported limits \
             ({MAX_PAGE_DIM} px per side, {MAX_PAGE_PIXELS} pixels)"
        );
    }
    Ok((w, h))
}

fn check_band_request(w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 {
        bail!("band must have non-zero width and height (got {w}x{h})");
    }
    if w > MAX_BAND_DIM || h > MAX_BAND_DIM {
        bail!("band {w}x{h} px exceeds the maximum dimension of {MAX_BAND_DIM} px");
    }
    if u64::from(w) * u64::from(h) > MAX_BAND_PIXELS {
        bail!("band {w}x{h} px exceeds the maximum of {MAX_BAND_PIXELS} pixels");
    }
    Ok(())
}

/// Clip a band request against the page raster and reject empty/absurd ones.
fn band_crop_rect(page_w: u32, page_h: u32, x0: u32, y0: u32, w: u32, h: u32) -> Result<BandRect> {
    check_band_request(w, h)?;
    let x1 = u64::from(x0) + u64::from(w);
    let y1 = u64::from(y0) + u64::from(h);
    let cx0 = x0.min(page_w);
    let cy0 = y0.min(page_h);
    let cx1 = x1.min(u64::from(page_w)) as u32;
    let cy1 = y1.min(u64::from(page_h)) as u32;
    if cx1 <= cx0 || cy1 <= cy0 {
        bail!("band [{x0}, {x1}) x [{y0}, {y1}) does not intersect the {page_w}x{page_h} px page");
    }
    Ok(BandRect {
        x: cx0,
        y: cy0,
        w: cx1 - cx0,
        h: cy1 - cy0,
    })
}

fn crop_band(full: &RgbaImage, scale: f32, rect: BandRect, marks: &[BandMark]) -> RgbaImage {
    debug_assert!(
        rect.x + rect.w <= full.width() && rect.y + rect.h <= full.height(),
        "band rect {:?} escapes the {}x{} page raster",
        rect,
        full.width(),
        full.height()
    );
    let src = full.as_raw();
    let src_stride = full.width() as usize * 4;
    let dst_stride = rect.w as usize * 4;
    let mut raw = Vec::with_capacity(dst_stride * rect.h as usize);
    for row in 0..rect.h as usize {
        let start = (rect.y as usize + row) * src_stride + rect.x as usize * 4;
        raw.extend_from_slice(&src[start..start + dst_stride]);
    }
    let mut band = RgbaImage::from_raw(rect.w, rect.h, raw).expect("band buffer is w*h*4 bytes");
    blend_marks(&mut band, scale, rect.x, rect.y, marks);
    band
}

/// Composite premultiplied RGBA pixels over opaque white.
///
/// `typst-render` returns premultiplied bytes; for an opaque (alpha 255) pixel
/// the premultiplied value already is the straight color, and compositing it
/// over white reduces to `c + (255 - alpha)`.
fn composite_over_white(image: &mut RgbaImage) {
    let bytes: &mut [u8] = &mut *image;
    for px in bytes.chunks_exact_mut(4) {
        let alpha = px[3];
        if alpha == 255 {
            continue;
        }
        let white = 255 - alpha;
        px[0] = px[0].saturating_add(white);
        px[1] = px[1].saturating_add(white);
        px[2] = px[2].saturating_add(white);
        px[3] = 255;
    }
}

fn search_tint(current: bool) -> ([u8; 3], f32) {
    if current {
        SEARCH_TINT_CURRENT
    } else {
        SEARCH_TINT_OTHER
    }
}

/// Blend marks into a cropped band.
///
/// `origin_x`/`origin_y` are the band's top-left corner in page device pixels,
/// so marks in page points map into band-local pixels.
fn blend_marks(band: &mut RgbaImage, scale: f32, origin_x: u32, origin_y: u32, marks: &[BandMark]) {
    let (band_w, band_h) = band.dimensions();
    if band_w == 0 || band_h == 0 || marks.is_empty() {
        return;
    }
    let bytes: &mut [u8] = &mut *band;
    let scale = f64::from(scale);
    let band_w_f = f64::from(band_w);
    let band_h_f = f64::from(band_h);
    let origin_x_f = f64::from(origin_x);
    let origin_y_f = f64::from(origin_y);

    for mark in marks {
        if !(mark.x0.is_finite()
            && mark.y0.is_finite()
            && mark.x1.is_finite()
            && mark.y1.is_finite())
        {
            continue;
        }
        let (color, alpha) = match mark.tint {
            Some((color, alpha)) => (color, alpha),
            None => search_tint(mark.current),
        };
        if !alpha.is_finite() {
            continue;
        }
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 {
            continue;
        }
        let (mx0, mx1) = if mark.x0 <= mark.x1 {
            (mark.x0, mark.x1)
        } else {
            (mark.x1, mark.x0)
        };
        let (my0, my1) = if mark.y0 <= mark.y1 {
            (mark.y0, mark.y1)
        } else {
            (mark.y1, mark.y0)
        };
        if mx1 <= mx0 || my1 <= my0 {
            continue;
        }

        // Page points -> page device pixels, covering partially overlapped
        // pixels, then to band-local pixels clipped to the band.
        let px0 = (f64::from(mx0) * scale).floor();
        let px1 = (f64::from(mx1) * scale).ceil();
        let py0 = (f64::from(my0) * scale).floor();
        let py1 = (f64::from(my1) * scale).ceil();
        let left = (px0 - origin_x_f).clamp(0.0, band_w_f);
        let right = (px1 - origin_x_f).clamp(0.0, band_w_f);
        let top = (py0 - origin_y_f).clamp(0.0, band_h_f);
        let bottom = (py1 - origin_y_f).clamp(0.0, band_h_f);
        if right <= left || bottom <= top {
            continue;
        }
        let (xs, xe) = (left as u32, right as u32);
        let (ys, ye) = (top as u32, bottom as u32);

        let inv = 1.0 - alpha;
        let (cr, cg, cb) = (
            f32::from(color[0]),
            f32::from(color[1]),
            f32::from(color[2]),
        );
        let row_bytes = band_w as usize * 4;
        for y in ys..ye {
            let row = y as usize * row_bytes;
            for x in xs..xe {
                let index = row + x as usize * 4;
                let px = &mut bytes[index..index + 4];
                px[0] = (f32::from(px[0]) * inv + cr * alpha)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                px[1] = (f32::from(px[1]) * inv + cg * alpha)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                px[2] = (f32::from(px[2]) * inv + cb * alpha)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                px[3] = 255;
            }
        }
    }
}
