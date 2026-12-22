# Third-party notices

docp itself is licensed under **AGPL-3.0-or-later** (see [LICENSE](LICENSE)).
This file lists the third-party components that are linked into the `docp`
binary or bundled as assets in this repository, with their licenses. The full
license text of every crate dependency ships with the crate on crates.io
(`~/.cargo/registry/src/.../<crate>-<version>/`); the bundled assets carry
their license files in this repository or in the crate that embeds them.

Versions are the ones pinned in `Cargo.lock`, `Cargo.toml` and each crate's
`Cargo.toml`.

## Components linked into the binary

| component | version | license | used for |
|---|---|---|---|
| `mupdf`, `mupdf-sys` | 0.8.0 | AGPL-3.0 | PDF page geometry, clipped band rasterisation, text layer (`crates/render-pdf`) |
| `typst`, `typst-render`, `typst-kit`, `typst-ide`, `typst-library`, `typst-layout`, `typst-eval`, `typst-realize`, `typst-syntax`, `typst-html`, `typst-svg`, `typst-macros`, `typst-timing`, `typst-utils`, `typst-assets` | =0.14.2 | Apache-2.0 | Typst compilation, page rasterisation, font search and source mapping (`crates/render-typst`) |
| `ratex-layout`, `ratex-parser`, `ratex-svg`, `ratex-types`, `ratex-font`, `ratex-font-loader`, `ratex-katex-fonts`, `ratex-lexer`, `ratex-unicode-font` | 0.1.16 | MIT | LaTeX math typesetting in Markdown/reStructuredText (`crates/render-md`) |
| `syntect` | 5.3.0 | MIT | code-block syntax highlighting |
| `two-face` | 0.5.2+bat-0.26.1 (0.4.5 transitively) | MIT OR Apache-2.0 | bat syntax definitions and themes for `syntect` |
| `resvg`, `usvg` | 0.45.1 | Apache-2.0 OR MIT | SVG rasterisation (Mermaid, SVG images, math) |
| `tiny-skia`, `tiny-skia-path` | 0.11.4 | BSD-3-Clause | pixel canvas behind `resvg` and `typst-render` |
| `rquickjs` | 0.9 | MIT | embedded QuickJS for Mermaid layout (Pele) |

**Why the whole binary is AGPL.** MuPDF is AGPL-3.0 and is statically linked
by `crates/render-pdf`, so any binary that includes the PDF backend must be
AGPL-3.0-or-later. Typst's crates are Apache-2.0 and would not force it on
their own.

Apart from MuPDF (and docp itself), the workspace's dependency graph contains
only permissively licensed crates — MIT, Apache-2.0, BSD-2-Clause,
BSD-3-Clause, Zlib, ISC/0BSD and Unlicense, Unicode-3.0 (the `icu_*` crates
pulled in by Typst), or dual/triple choices including one of those. Checked
against `cargo metadata` on the workspace lock file; the only copyleft entry
is `mupdf`/`mupdf-sys` (AGPL-3.0).

## Assets bundled in this repository

| asset | location | license |
|---|---|---|
| Inter (`Inter-Regular.ttf`, `Inter-SemiBold.ttf`, `InterDisplay-Bold.ttf`, `InterDisplay-SemiBold.ttf`) | `crates/render-md/assets/fonts/` | SIL OFL 1.1 — `Inter-LICENSE.txt` next to the files |
| JetBrains Mono (`JetBrainsMono-Regular.ttf`) | `crates/render-md/assets/fonts/` | SIL OFL 1.1 — `JetBrainsMono-OFL.txt` next to the file |
| Pele (`pele.iife.js`) | `crates/render-md/assets/` | MIT — `Pele-LICENSE` next to the file |

## Fonts and assets embedded via `typst-assets` 0.14.2

`typst-kit`'s `embed-fonts` feature (enabled by `crates/render-typst`) embeds
the 17 fonts from `typst-assets` into the binary; `typst-assets` also carries
other assets that its crate compiles in. Licenses, from the `NOTICE` and
`LICENSE` shipped in the `typst-assets` 0.14.2 crate:

- **Libertinus Serif** — 6 faces (`LibertinusSerif-*.otf`), **SIL OFL 1.1**.
  Copyright © 2012–2024 The Libertinus Project Authors, with reserved font
  names "Linux Libertine", "Biolinum", "STIX Fonts".
- **New Computer Modern / New Computer Modern Math** — 7 faces
  (`NewCM10-*.otf`, `NewCMMath-*.otf`), **GUST Font License 1.0** (LaTeX
  Project Public License 1.3c or later, with the GUST clause).
- **DejaVu Sans Mono** — 4 faces (`DejaVuSansMono*.ttf`), **Bitstream Vera
  Fonts license** (DejaVu changes are public domain; portions from Arev
  fonts, TeX Gyre DJV Math and AMSFonts carry their notices in the same file).
- **ICC profiles** (`files/icc/*-v4.icc`) — **CC0 1.0**.
- **Foxit PDF standard fonts** (`files/fonts/Foxit*.pfb`) — PDFium's
  BSD-3-Clause-style notice (not embedded in the docp binary; only reached if
  a Typst document names a PDF standard font).
- **WHATWG HTML data** (`files/html/data.rs`) — **CC0 1.0** and
  **BSD-3-Clause**; the parts derived from WAI-ARIA and referrer-policy are
  under the **W3C Document License**.

The full texts for all of these are in `typst-assets`' own `NOTICE` and
`LICENSE` files (crates.io: `typst-assets` 0.14.2; upstream:
<https://github.com/typst/typst/tree/v0.14.2>).

## Fonts embedded via RaTeX

`ratex-svg` is built with its `embed-fonts` feature, which embeds the KaTeX
TrueType fonts. The `ratex-katex-fonts` crate is MIT; the font files are
**SIL OFL 1.1** (provenance and license text ship in that crate's `fonts/`
directory as `OFL.txt` and `FONT_NOTICE.txt`).
