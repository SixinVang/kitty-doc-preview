//! Typst 0.14.2 support for docp.
//!
//! The crate is split into three modules with separate owners:
//! - [`world`]: a thin custom [`typst::World`] implementation (node N1).
//! - [`raster`]: page and band rasterisation (node N2).
//! - [`text`]: glyph/source mapping and click/cursor jumps (node N3).

pub mod raster;
pub mod text;
pub mod world;
