//! Typst view. The CLI surface and dispatch exist so `.typ` files reach a
//! preview; the renderer behind it is not wired yet.

use crate::caps::Caps;
use anyhow::Result;
use docmodel::Theme;
use std::path::{Path, PathBuf};

/// What the CLI hands a Typst preview.
///
/// The stub below does not read these yet; drop the `allow` once `run` does.
#[allow(dead_code)]
pub struct Options {
    /// 1-based page to open on (`--page`).
    pub page: Option<usize>,
    /// Source line to scroll to on open, 1-based (`--line`).
    pub line: Option<usize>,
    /// Phrase to tint on open (`--highlight`).
    pub highlight: Option<String>,
    /// Editor scroll-sync socket (`--ipc`, Neovim).
    pub ipc: Option<PathBuf>,
    /// Agent control socket (`--control`, `docp ctl`).
    pub control: Option<PathBuf>,
}

pub fn run(file: &Path, _caps: Caps, _theme: Theme, _opts: Options) -> Result<()> {
    anyhow::bail!("Typst preview not yet implemented: {}", file.display())
}
