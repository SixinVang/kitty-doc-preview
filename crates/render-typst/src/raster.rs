//! Rasterisation of Typst pages and page bands (owned by node N2).
//!
//! Intended public surface (to be implemented by N2):
//! - Full-page rasterisation from a [`typst::layout::Page`] via
//!   [`typst_render::render`] at a caller-supplied pixels-per-point scale.
//! - Band/slice rasterisation that clips the page frame to a vertical range
//!   without recompiling the document.
//! - Conversion from a `tiny_skia::Pixmap` to RGBA pixels / PNG output.
