//! Thin custom Typst [`typst::World`] implementation (owned by node N1).
//!
//! Intended public surface (to be implemented by N1):
//! - A world rooted at the source file's parent directory, storing the main
//!   [`typst::syntax::Source`] in memory and resolving relative files against
//!   that root.
//! - Fonts loaded through [`typst_kit::fonts::FontSearcher`] with embedded
//!   fonts and optional system fonts, cached across compilations.
//! - A cached [`typst::Library`] and [`typst::text::FontBook`] behind
//!   [`typst::utils::LazyHash`].
//! - Compilation through `typst::compile::<typst::layout::PagedDocument>`.
