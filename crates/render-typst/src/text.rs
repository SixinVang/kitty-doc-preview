//! Text extraction and source-position mapping (owned by node N3).
//!
//! Intended public surface (to be implemented by N3):
//! - Walking [`typst::layout::FrameItem`] text items and glyphs to recover
//!   selectable text, glyph positions, and source spans.
//! - Click-to-source lookup via [`typst_ide::jump_from_click`] and
//!   source-to-page lookup via [`typst_ide::jump_from_cursor`], using an
//!   `IdeWorld` adapter over [`crate::world`].
