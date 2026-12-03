//! Pick the block parser for a flow document: Markdown or reStructuredText.

use crate::links;
use render_md::doc::Doc;
use std::path::Path;

pub fn parse(path: &Path, src: &str) -> Doc {
    if links::is_rst(path) {
        render_md::rst::parse(src)
    } else {
        render_md::doc::parse(src)
    }
}
