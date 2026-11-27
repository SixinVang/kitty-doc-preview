//! PDF backend: MuPDF via the `mupdf` crate.
//!
//! The renderer is deliberately band-based: `render_band` rasterises only a
//! horizontal slice of a page at a given scale and returns it as RGBA. The
//! document object is not `Sync`, so callers keep one `Pdf` on a single
//! thread and ship jobs to it over a channel.

use anyhow::{anyhow, bail, Context, Result};
use image::RgbaImage;
use mupdf::{Colorspace, Device, Document, Matrix, Page, Pixmap, Rect};
use std::path::Path;

/// A search hit: a text-run rectangle in page points (MuPDF's top-left
/// origin), ready to be scaled into a raster band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// One highlighted text run. Agent marks carry their own tint colour and
/// alpha; search marks use the built-in yellow pair (the current hit stronger).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub hit: Hit,
    pub current: bool,
    /// `Some((r, g, b, alpha))` washes the run with this colour.
    pub tint: Option<([u8; 3], f32)>,
}

impl Mark {
    pub fn search(hit: Hit, current: bool) -> Mark {
        Mark {
            hit,
            current,
            tint: None,
        }
    }

    /// A subtle wash: callers keep `alpha` low (≈0.05–0.45) so the text
    /// underneath stays readable.
    pub fn tint(hit: Hit, color: [u8; 3], alpha: f32) -> Mark {
        Mark {
            hit,
            current: false,
            tint: Some((color, alpha.clamp(0.0, 1.0))),
        }
    }
}

/// Page sizes in PostScript points (1/72 inch), in page order.
#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub pages: usize,
    pub sizes: Vec<(f32, f32)>,
}

pub struct Pdf {
    doc: Document,
    meta: Meta,
    /// MuPDF re-parses a page on `load_page`; tiles of the same page are
    /// rendered back to back, so keep one page object around.
    current: Option<(usize, Page)>,
}

impl Pdf {
    pub fn open(path: &Path) -> Result<Pdf> {
        let name = path.to_string_lossy();
        let doc =
            Document::open(name.as_ref()).map_err(|e| anyhow!("open {}: {e}", path.display()))?;
        if doc.needs_password().unwrap_or(false) {
            bail!("encrypted PDF (password entry is not supported yet)");
        }
        let pages = doc.page_count().context("page count")?.max(0) as usize;
        if pages == 0 {
            bail!("document has no pages");
        }
        let mut sizes = Vec::with_capacity(pages);
        for i in 0..pages {
            let page = doc
                .load_page(i as i32)
                .with_context(|| format!("load page {}", i + 1))?;
            let b = page
                .bounds()
                .with_context(|| format!("bounds of page {}", i + 1))?;
            sizes.push((b.width().max(1.0), b.height().max(1.0)));
        }
        Ok(Pdf {
            doc,
            meta: Meta { pages, sizes },
            current: None,
        })
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    /// Rasterise the device-pixel rectangle `[x0, x0 + w) x [y0, y0 + h)` of
    /// `page` at `scale` pixels per point. The rectangle is clipped by the
    /// pixmap, so MuPDF never rasterises the rest of the page.
    #[allow(clippy::too_many_arguments)]
    pub fn render_band(
        &mut self,
        page: usize,
        scale: f32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        marks: &[Mark],
    ) -> Result<RgbaImage> {
        if page >= self.meta.pages {
            bail!("page {} out of range", page + 1);
        }
        if w == 0 || h == 0 {
            bail!("empty band {w}x{h}");
        }
        if w as u64 * h as u64 > 160_000_000 {
            bail!("band too large ({w}x{h})");
        }
        let bounds = self.page(page)?.bounds().context("page bounds")?;
        let cs = Colorspace::device_rgb();
        let mut pix =
            Pixmap::new_with_w_h(&cs, w as i32, h as i32, false).context("allocate pixmap")?;
        pix.clear_with(255).context("clear pixmap")?;
        {
            let dev = Device::from_pixmap(&pix).context("draw device")?;
            // Map page points to band pixels: normalise the page origin,
            // scale, then move the requested rectangle to the pixmap origin.
            let ctm = Matrix::new(
                scale,
                0.0,
                0.0,
                scale,
                -bounds.x0 * scale - x0 as f32,
                -bounds.y0 * scale - y0 as f32,
            );
            self.page(page)?.run(&dev, &ctm).context("render page")?;
        }

        let (stride, n) = (pix.stride() as usize, pix.n() as usize);
        if n != 3 {
            bail!("unexpected pixmap layout: {n} components");
        }
        let samples = pix.samples();
        let (wu, hu) = (w as usize, h as usize);
        let mut rgba = vec![255u8; wu * hu * 4];
        for row in 0..hu {
            let start = row * stride;
            let end = start + wu * 3;
            let src = samples
                .get(start..end)
                .ok_or_else(|| anyhow!("pixmap row {row} out of bounds"))?;
            let dst = &mut rgba[row * wu * 4..(row + 1) * wu * 4];
            let (s3, _) = src.as_chunks::<3>();
            let (d4, _) = dst.as_chunks_mut::<4>();
            for (sp, dp) in s3.iter().zip(d4.iter_mut()) {
                dp[0] = sp[0];
                dp[1] = sp[1];
                dp[2] = sp[2];
            }
        }
        blend_marks(&mut rgba, w, h, bounds, scale, x0, y0, marks);
        RgbaImage::from_raw(w, h, rgba).ok_or_else(|| anyhow!("rgba buffer size mismatch"))
    }

    /// Search every page. Hits are returned in page order and page-space
    /// rectangles; callers use them both to jump and to paint highlights.
    pub fn search(&mut self, needle: &str) -> Result<Vec<(usize, Hit)>> {
        let mut out = Vec::new();
        for page in 0..self.meta.pages {
            // MuPDF's page search is case-insensitive and handles words split
            // across text runs, which is what users expect from a preview.
            let quads = self
                .page(page)?
                .search(needle, 4096)
                .with_context(|| format!("search page {}", page + 1))?;
            for q in quads.iter() {
                let r = Rect::from(q.clone());
                out.push((
                    page,
                    Hit {
                        x0: r.x0.min(r.x1),
                        y0: r.y0.min(r.y1),
                        x1: r.x0.max(r.x1),
                        y1: r.y0.max(r.y1),
                    },
                ));
            }
        }
        out.sort_by(|a, b| {
            (a.0, a.1.y0, a.1.x0)
                .partial_cmp(&(b.0, b.1.y0, b.1.x0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(out)
    }

    fn page(&mut self, no: usize) -> Result<&Page> {
        if self.current.as_ref().map(|(n, _)| *n) != Some(no) {
            let page = self
                .doc
                .load_page(no as i32)
                .with_context(|| format!("load page {}", no + 1))?;
            self.current = Some((no, page));
        }
        Ok(&self.current.as_ref().expect("page just stored").1)
    }
}

/// Tint the pixels covered by search hits. The band is a window into the
/// scaled page, so page points map through the same transform as rendering.
#[allow(clippy::too_many_arguments)]
fn blend_marks(
    rgba: &mut [u8],
    w: u32,
    h: u32,
    bounds: Rect,
    scale: f32,
    x0: u32,
    y0: u32,
    marks: &[Mark],
) {
    for mark in marks {
        let hit = &mark.hit;
        let px0 = ((hit.x0 - bounds.x0) * scale - x0 as f32).floor();
        let py0 = ((hit.y0 - bounds.y0) * scale - y0 as f32).floor();
        let px1 = ((hit.x1 - bounds.x0) * scale - x0 as f32).ceil();
        let py1 = ((hit.y1 - bounds.y0) * scale - y0 as f32).ceil();
        let px0 = px0.max(0.0).min(w as f32) as u32;
        let py0 = py0.max(0.0).min(h as f32) as u32;
        let px1 = px1.max(0.0).min(w as f32) as u32;
        let py1 = py1.max(0.0).min(h as f32) as u32;
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        // Agent marks are a low-alpha wash in their own colour. Search marks
        // are yellow, with the current hit warmer and stronger so `n` visibly
        // moves through the document.
        let (r, g, b, a) = match mark.tint {
            Some((c, alpha)) => (c[0] as f32, c[1] as f32, c[2] as f32, alpha),
            None if mark.current => (255.0, 150.0, 40.0, 0.42),
            None => (255.0, 224.0, 70.0, 0.26),
        };
        for py in py0..py1 {
            for px in px0..px1 {
                let i = ((py * w + px) * 4) as usize;
                let px = &mut rgba[i..i + 3];
                px[0] = (px[0] as f32 * (1.0 - a) + r * a) as u8;
                px[1] = (px[1] as f32 * (1.0 - a) + g * a) as u8;
                px[2] = (px[2] as f32 * (1.0 - a) + b * a) as u8;
            }
        }
    }
}
