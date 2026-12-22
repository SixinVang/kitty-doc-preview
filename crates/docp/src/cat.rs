//! Non-interactive output: markdown as styled text (images noted inline),
//! images as kitty graphics with fixed width, Typst as plain text, PDFs not
//! yet.

use crate::caps::{Caps, Kind};
use crate::config::TypstSection;
use crate::links;
use anyhow::Result;
use docmodel::Theme;
use render_md::{doc, text};
use std::io::{IsTerminal, Write};
use std::path::Path;

const DEFAULT_COLS: usize = 80;

pub fn run(
    file: &Path,
    kind: Kind,
    caps: &Caps,
    theme: &Theme,
    max_width: usize,
    typst: &TypstSection,
) -> Result<()> {
    match kind {
        Kind::Markdown => markdown(file, caps, theme, max_width),
        Kind::Image => image(file, caps),
        Kind::Pdf => anyhow::bail!("pdf text output needs the text layer (M3)"),
        Kind::Typst => typst_text(file, typst),
    }
}

/// Compile a Typst document and print its extracted plain text. A compile or
/// read error fails the command (stderr, non-zero exit); warnings go to stderr
/// so stdout stays valid text.
fn typst_text(file: &Path, cfg: &TypstSection) -> Result<()> {
    crate::typstview::warn_ignored_root(cfg, file);
    let world_opts = crate::typstview::world_options(cfg);
    let engine = render_typst::world::TypstEngine::open(file, &world_opts)?;
    if let Some(status) = engine.diagnostics() {
        eprintln!("docp: {status}");
    }
    let text = render_typst::text::document_text(engine.doc(), Some(engine.world()));
    let mut o = std::io::stdout().lock();
    o.write_all(text.as_bytes())?;
    if !text.is_empty() && !text.ends_with('\n') {
        o.write_all(b"\n")?;
    }
    o.flush()?;
    Ok(())
}

fn markdown(file: &Path, caps: &Caps, theme: &Theme, max_width: usize) -> Result<()> {
    let src = std::fs::read_to_string(file)?;
    // Honour the configured clamp whether or not stdout is a terminal.
    let avail = if std::io::stdout().is_terminal() {
        caps.cols as usize
    } else {
        DEFAULT_COLS
    };
    // `max_width` 0 means auto: use the full available width.
    let width = if max_width == 0 {
        avail.max(20)
    } else {
        avail.clamp(20, max_width.max(20))
    };
    let out = if links::is_rst(file) {
        flow_text(&src, true, theme, width)
    } else {
        markdown_text(&src, theme, width)
    };
    let mut o = std::io::stdout().lock();
    o.write_all(out.as_bytes())?;
    o.flush()?;
    Ok(())
}

/// Render Markdown to styled terminal text. Kept separate from I/O so the
/// code-block highlighting path (including SGR output) is unit-testable.
pub(crate) fn markdown_text(src: &str, theme: &Theme, width: usize) -> String {
    flow_text(src, false, theme, width)
}

/// Render Markdown or reStructuredText to styled terminal text.
pub(crate) fn flow_text(src: &str, rst: bool, theme: &Theme, width: usize) -> String {
    let d = if rst {
        render_md::rst::parse(src)
    } else {
        doc::parse(src)
    };
    let ctx = text::Ctx { theme };
    let mut out = String::new();
    for (i, block) in d.blocks.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        for line in ctx.node(&block.node, width) {
            let row = line.render(width);
            out.push_str(row.trim_end());
            out.push('\n');
        }
    }
    out
}

fn image(file: &Path, caps: &Caps) -> Result<()> {
    if !caps.graphics {
        eprintln!("docp: terminal lacks kitty graphics support; cannot print image");
        return Ok(());
    }
    let img = render_img::load(file)?;
    let (cw, ch) = (caps.cell.0.max(1) as u32, caps.cell.1.max(1) as u32);
    let lay = render_img::layout(&img, (cw, ch), caps.cols)?;
    let mut buf = Vec::new();
    for t in &lay.tiles {
        let id = kgp::alloc_id();
        kgp::transmit(&mut buf, id, &t.png, t.cols, t.rows);
        for row in 0..t.rows {
            buf.extend_from_slice(kgp::placeholder_row(id, row, t.cols).as_bytes());
            buf.push(b'\n');
        }
    }
    let mut o = std::io::stdout().lock();
    o.write_all(&buf)?;
    o.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_code_emits_syntax_colors() {
        let theme = Theme::dark_default();
        let out = markdown_text("```rust\nfn main() { let x = 1; }\n```\n", &theme, 80);
        assert!(out.contains("38;2;"), "no foreground color: {out:?}");
    }

    #[test]
    fn frontmatter_renders_as_a_card_not_raw_dashes() {
        let theme = Theme::dark_default();
        let out = markdown_text("---\ntitle: Hello\ntags: [a, b]\n---\n\nbody\n", &theme, 80);
        assert!(out.contains("frontmatter"), "no card: {out:?}");
        assert!(out.contains("title"), "missing key: {out:?}");
        // Adjacent words are separate cells, so SGR codes sit inside values.
        assert!(out.contains("Hello"), "missing value: {out:?}");
        assert!(out.contains(" b"), "missing list item: {out:?}");
        assert!(!out.contains("---"), "raw delimiters leaked: {out:?}");
        assert!(out.contains("body"), "body lost: {out:?}");
    }

    #[test]
    fn rst_renders_sections_lists_and_code() {
        let theme = Theme::dark_default();
        let src = "Title\n=====\n\n- one\n- two\n\n.. code-block:: rust\n\n   fn main() {}\n";
        let out = flow_text(src, true, &theme, 80);
        assert!(out.contains("Title"), "{out:?}");
        assert!(out.contains("one") && out.contains("two"), "{out:?}");
        assert!(out.contains("fn") && out.contains("main"), "{out:?}");
        assert!(!out.contains("====="), "raw adornment leaked: {out:?}");
    }

    #[test]
    fn plain_markdown_stays_uncolored() {
        let theme = Theme::dark_default();
        let out = markdown_text("hello world\n", &theme, 80);
        assert!(!out.contains("38;2;"), "unexpected color: {out:?}");
    }
}
