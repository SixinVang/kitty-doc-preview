# docp

Preview PDFs, images, Markdown, reStructuredText and Typst in terminals that
speak the
[kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).
Built for macOS + [Rex](https://github.com/tfcace/rex), zero external
dependencies (no Node, no browser, no poppler, no Typst CLI).

Source: <https://github.com/SixinVang/kitty-doc-preview>

Status: **M3b** — images + Markdown/reStructuredText (live preview, Neovim scroll sync) + PDF (paged, zoom, reload) + agent control socket (`goto`/`highlight`/`state`) + Typst (`.typ`, paged, live reload, see [Typst](#typst)).

![Neovim on the left, docp previewing the same Markdown on the right](docs/nvim-with-docp.png)

## Install

docp is not on crates.io yet; install it from the GitHub repository. A Rust
toolchain (`rustup`) and the platform C toolchain (make + a C compiler) are
needed because the PDF backend compiles MuPDF — macOS: `xcode-select --install`,
Linux: `build-essential`.

Typst support embeds Typst 0.14.2 (`typst`, `typst-render`, `typst-kit`,
`typst-ide` and the crates they pull in — the Typst backend alone is ~320
crates) plus Typst's default fonts, so the first build takes a few minutes
longer and the release binary is noticeably larger than the PDF-only one.
Build `--release`: Typst compilation and rasterisation are roughly 10–40x
slower in a debug build.

**With Cargo (simplest, easy to update):**

```sh
cargo install --git https://github.com/SixinVang/kitty-doc-preview docp
```

This puts the binary in `~/.cargo/bin` (keep that on your `PATH`). Update to the
latest `main` at any time with the same command plus `--force`:

```sh
cargo install --git https://github.com/SixinVang/kitty-doc-preview docp --force
```

Check the installed version and uninstall:

```sh
cargo install --list          # shows docp's version
docp --version
cargo uninstall docp
```

**From a clone (for development):**

```sh
git clone https://github.com/SixinVang/kitty-doc-preview
cd kitty-doc-preview
cargo build --release
ln -sf "$PWD/target/release/docp" ~/.local/bin/docp   # or: cp ... /usr/local/bin/
```

Update with `git pull && cargo build --release`; the symlink picks up the new
binary. Uninstall with `rm ~/.local/bin/docp` and delete the clone.

If you copy the binary instead of symlinking it, remove the old file first
(`rm -f ~/.local/bin/docp && cp target/release/docp ~/.local/bin/`). macOS
caches the ad-hoc code signature per inode, so `cp -f` over a running install
gets the new binary killed by AMFI (`Killed: 9`).

## Usage

```sh
docp image.png              # image viewer (PNG/JPEG/GIF/WebP/SVG)
docp notes.md               # markdown, re-renders on save
docp docs/index.rst         # reStructuredText, same live preview
docp paper.pdf              # PDF, fit-width, n/p pages, z/Z zoom
docp report.typ             # Typst, paged like a PDF, re-renders on save
docp --page 12 paper.pdf    # start on page 12
docp --page 2 report.typ    # Typst, start on page 2
docp --line 42 report.typ   # Typst, jump to where source line 42 lands
docp --theme light notes.md # terminal (default) | dark | light
docp --cat notes.md         # plain styled output, no alt screen
docp --info                 # print detected capabilities and config
docp --ipc /tmp/p.sock n.md # also serve editor scroll sync (Neovim plugin)
docp --control /tmp/d.sock paper.pdf  # serve agent control (goto/highlight/state)
docp --line 240 notes.md    # open a flow document at source line 240
docp --highlight "TODO" notes.md      # tint matches on open
```

### Agent control

`--control <socket>` (or the same server via `--ipc`) accepts newline-delimited
JSON commands from an agent, and `docp ctl` is the bundled client:

```sh
docp ctl --socket /tmp/d.sock goto --page 12            # PDF/Typst, 1-based
docp ctl --socket /tmp/d.sock goto --page 12 --pos 0.3  # 30 % down the page
docp ctl --socket /tmp/d.sock goto --line 240           # Markdown/Typst source line
docp ctl --socket /tmp/d.sock state                     # JSON page/line/hits
docp ctl --socket /tmp/d.sock highlight "conclusion" --color "#7aa2f7"
docp ctl --socket /tmp/d.sock highlight --mark "error=#f7768e" --mark "warn=#e0af68"
docp ctl --socket /tmp/d.sock clear
```

Highlights are **tints**, not opaque fills: the colour is mixed into the cell
background (Markdown) or blended into the tile at low alpha (PDF and Typst), so
the text underneath keeps its own colours. `--alpha` defaults to `0.22` and is capped at
`0.45`. `goto`/`state` print one JSON line; a `highlight` replaces the previous
set. Run `docp ctl --help` for the full command list.

Fonts and layout are configurable, by file or by flag (flags win):

```sh
docp --font-sans "Atkinson Hyperlegible" notes.md
docp --font-sans-file ~/Library/Fonts/MySans.ttf notes.md
docp --max-width 90 notes.md
docp --config ./docp.toml notes.md
```

```toml
# ~/.config/docp/config.toml   (see docp.example.toml)
[theme]
name = "terminal"            # terminal | dark | light

[fonts]
sans = "PingFang SC"         # headings / pixel text (system family is fine)
mono = "JetBrains Mono"      # diagram labels
emoji = "Noto Color Emoji"   # emoji runs (defaults to the best installed)
sans_file = ""               # optional files win over the families
mono_file = ""
emoji_file = ""

[layout]
max_width = 0                # text column cap in cells (0 = fill panel)

[typst]
font_paths = []              # extra font dirs/files Typst may use
package_paths = []           # local Typst package caches (no network download)
# root = "/path/to/docs"     # directory relative paths resolve from (default: the .typ file's dir)
```

Keys: `j/k` scroll · `space/b` page · `d/u` half page · `g/G` top/bottom
(`G` also follows the file) · `]`/`[` next/previous heading · `+`/`-` adjust
content width · `0` reset width to auto (fill panel) · `o` follow the
link under the pointer · `Backspace` back to the previously opened document ·
`/pattern` search forward · `?pattern` search backward · `n`/`N` next/previous
match · `Esc` clear the search highlight · `r` redraw · `q` quit · mouse
wheel, click a link to follow it, drag to select (release copies), `y` copy
again, `Esc` clear selection.

PDF and Typst add: `n/p` (or `]`/`[`) next/previous page when no search is
active · `1`–`9` jump to 10 %…90 % · `z`/`Z` zoom in/out (re-rasterised, never
upscaled) · `+`/`-` adjust page width · `0` reset page width to auto (fill
panel) · `h/l` pan when zoomed · `Option+J/K` instant 5-row jumps (the old
non-animated feel) · `r` reopen. Scroll with `j/k`/wheel is pixel-smooth. Page
number sits in the left gutter and in the status bar.

## What it does

- **Typst documents.** `.typ` files are compiled in-process by Typst 0.14.2 and
  shown in the paged viewer: headings, lists, tables, shapes, code blocks,
  math and links are laid out by Typst itself, then rasterised page by page
  (see [Typst](#typst) for configuration, performance and the current limits).
- **Markdown and reStructuredText.** `.rst`/`.rest` files get the same live
  preview as Markdown. Sections, paragraphs with inline markup, bullet,
  enumerated, definition and field lists, literal/code blocks, doctests, block
  quotes, admonitions, transitions, grid and simple tables, images and
  figures, raw HTML, hyperlink targets, substitutions, footnote definitions
  and the common directives are all mapped onto the shared block model.
- **Hybrid flow-document rendering.** Body text, lists, quotes, tables, links
  and highlighted code stay real terminal text — searchable, copyable,
  tmux-safe.
  Only what a cell grid cannot express becomes pixels: H1/H2 display headings,
  Mermaid diagrams, display math, and embedded images. Local images load from disk; `http:`
  and `https:` image URLs are fetched in the background (cached per URL, so
  resizing re-lays out without another request). Bitmap and SVG sources both
  work, local or remote: SVG is kept as text and rasterised at the current
  pane width, so vector diagrams stay sharp instead of being upscaled.
- **LaTeX formulas.** `$$…$$` in Markdown and `.. math::` in reStructuredText
  are typeset by [RaTeX](https://github.com/erweixin/RaTeX) — KaTeX metrics,
  fonts embedded as outlines — and drawn as pixels, following the ink color of
  the theme. Inline math (`$x^2$`, `:math:`) stays terminal text approximated
  in Unicode (`x²`, `a/b`, `√c`), so the paragraph remains searchable and
  copyable; the same approximation is the fallback when graphics are off.
- **Raw HTML, rendered not dumped.** The common subset becomes native blocks
  instead of tag soup: `<img>` (including remote `src`, and images inside
  `<a>`/`<picture>` wrappers), `<b>`/`<i>`/`<s>`/`<code>`/`<a href>`/`<br>`,
  headings, lists, block quotes, `<pre>` code, and `<table>`. Text-only tables
  become real aligned tables; tables whose cells hold images (the usual
  "screenshot side by side" README pattern) are flattened cell by cell so
  every image still renders. `script`/`style`/`svg` content and comments are
  dropped, and unclosed tags are tolerated.
- **Links work like links.** `[text](#install)` jumps to that heading (GitHub
  slug rules, duplicate anchors get `-1`, `-2`, …), and
  `[text](docs/ARCH.md#54-editor)` opens that Markdown file in the same pane at
  the anchored heading, `Backspace` going back. Other relative paths and `http:`
  URLs open with the OS; external links also carry an OSC 8 hyperlink, while
  in-document anchors stay internal.
- **Code blocks in 200+ languages.** Syntax definitions come from bat, so TOML,
  Dockerfile, TypeScript, Nix, Protobuf, GraphQL and friends highlight properly,
  not just the handful syntect ships. Fence names are resolved leniently
  (`console`/`shell-session` → shell, `language-rs`, `rust,ignore`, shebangs in
  unlabelled blocks), and the colors are mapped onto the terminal palette with
  comments, strings, numbers, keywords, types, tags, attributes, escapes,
  doc comments and diff markers each getting their own treatment.
- **YAML frontmatter.** A `---` block at the top of a Markdown file renders as
  a compact properties card instead of leaking into the body: nested keys are
  flattened to `author.name`, lists join into one line, block scalars wrap
  under the key column, and malformed YAML falls back to a highlighted block.
- **Agent control socket.** `--control <socket>` serves `goto` (PDF/Typst page +
  position, Markdown/Typst source line), `highlight` (agent-chosen colour,
  applied as a low-alpha tint), `clear`, `state` and `reload` over
  line-delimited JSON; `docp ctl` is a zero-dependency client. Editor sync
  (`--ipc`) and control can run side by side, each on its own socket, with any
  number of clients.
- **Vim-style search.** `/` searches forward and `?` backward; `n`/`N` repeat
  in the same or opposite direction and wrap around the document. Matching is
  smartcase (case-insensitive until the pattern contains an uppercase letter)
  and CJK-aware. Markdown hits are highlighted in the text grid; PDF hits are
  extracted by MuPDF and Typst hits from the page frames, tinted into the
  rasterised tiles, then the view jumps to the page and position of each hit
  (panning when zoomed).
- **Mouse selection with copy.** Drag over the terminal text to select it; the
  highlight follows the document when you scroll, releasing the mouse copies
  through OSC 52 (plus a local `pbcopy`/`wl-copy`/`xclip` helper), and `y`
  copies the current selection again.
- **Pixels are sent once.** Images ride in the text grid as Unicode
  placeholders, so scrolling, redraws and resizes cost zero image traffic;
  a resize rescales in the terminal immediately and re-rasterizes after 80 ms.
- **Live preview.** Saving the file re-renders only changed blocks, keeps your
  scroll anchor, and follows the end when you are at the bottom. PDFs and Typst
  documents reopen in place, keeping the page and the scroll offset inside it;
  a Typst compile error leaves the previous page on screen and puts the first
  diagnostic in the status bar.
- **PDF is vector, tiled to the viewport.** Fit-width layout is pure geometry;
  only the visible rectangle (± prefetch) is rasterised by MuPDF on a dedicated
  thread, sliced into ≤64-row tiles and cached in the terminal. Zooming
  re-rasterises at the new scale and pans horizontally instead of stretching
  pixels.
- **Smooth PDF scrolling.** Tiles are transmitted once and shown as placements
  with a source crop; a scroll only changes the crop, so the page glides by
  pixels (a few hundred bytes per frame) instead of jumping a whole cell row.
- **Colors from your terminal.** The `terminal` theme asks Rex for its
  foreground, background and 16-color palette at startup; `dark`/`light` are
  built-in overrides.
- **CJK aware.** Wrapping, table padding and alignment measure display width
  (`图片` is 4 columns, not 2 chars), with hanging punctuation so closing marks
  never start a line.

## Typst

`.typ` files (`docp report.typ`, or `examples/typst-demo.typ` in this repo)
open in the paged viewer, so what works for a PDF works here too: fit-width
pages, `n`/`p` (or `]`/`[`) page turns, `1`–`9`, `z`/`Z` zoom, `h`/`l` pan,
`/`?` search with tinted hits, agent highlights and the control socket. The
file is compiled in-process by Typst 0.14.2 — no `typst` binary is needed —
and re-rendered when you save it.

```sh
docp report.typ              # preview, live reload on save
docp --page 3 report.typ     # open on page 3
docp --line 42 report.typ    # open where source line 42 lands on the page
docp --highlight "TODO" report.typ

docp --ipc /tmp/p.sock report.typ     # Neovim scroll sync (source lines)
docp --control /tmp/d.sock report.typ # agent control
docp ctl --socket /tmp/d.sock goto --page 2
docp ctl --socket /tmp/d.sock goto --line 42
docp --cat report.typ        # extracted plain text, no alt screen
```

`--line` and `--ipc` use Typst's own source spans to map a source line to the
page position it was laid out at; a line that produces no text (a blank line,
a bare `#let`) maps to the next one that does. Editor sync (`--ipc`) is
line-based like Markdown's, not character-exact.

### Fonts

- **Embedded:** Libertinus Serif (headings and body), New Computer Modern
  and New Computer Modern Math (math), DejaVu Sans Mono (code). These are
  always available, so a plain English/math document renders with no system
  fonts at all.
- **System:** the system font book is scanned (once, cached) so CJK and other
  scripts work when a suitable font is installed. On macOS with ~1,000 faces
  that scan costs about 85–120 ms in a release build and about 1 s in a debug
  build. Latin text, math and code still render with the embedded fonts when a
  system font is missing; CJK has no embedded font, so it needs a system font
  or one from `font_paths`.
- **Extra:** `[typst] font_paths` in the config adds directories or single
  font files (for example a project font folder) without installing them
  system-wide. Paths are used verbatim (no `~` expansion), a path that does
  not exist is ignored, and a single file is scanned through its parent
  directory — so sibling fonts in that folder become available too.

### Packages

Typst packages are **local only**. `@preview/...` imports are never downloaded
from the network (the TLS/HTTP client is deliberately left out of the build).
If you vendor a package, point `[typst] package_paths` at the cache root laid
out as `<root>/<namespace>/<name>/<version>` — the standard Typst package
cache layout; a matching local copy resolves, anything else is reported as a
missing package by the compiler.

### Configuration

See `docp.example.toml`; `docp --info` prints the effective `[typst]` section
along with everything else.

```toml
[typst]
font_paths = ["/Users/me/Library/Fonts", "/opt/fonts/NotoSerifCJK.ttc"]
package_paths = ["/Users/me/Library/Caches/typst/packages"]
# root = "/path/to/project"      # default: the .typ file's own directory
```

`root` is the directory relative paths resolve from (`#include`, `#image`,
`#read`, relative imports); the default is the directory of the `.typ` file
you opened. Paths that escape the root are rejected.

### Live reload and diagnostics

Saving the `.typ` file (or a file it includes) triggers a recompile after a
short debounce (15 ms watcher debounce, same as Markdown/PDF), and the preview
keeps the current page and scroll offset. Pages are identified by a content
hash, so a page whose layout did not change keeps its cached tiles and is not
re-rendered. If the new source does not compile, the previous document stays
on screen and the first error diagnostic appears in the status bar; fix the
file and save again to recover. A file that does not compile when it is first
opened fails to open with the compiler's message instead.

### Performance

Honest numbers from `docs/typst-spike.md` (macOS, release build, synthetic
A4 text documents; real documents with CJK fonts, images or bibliographies
will differ):

- **Compile:** ~4 ms for a 1-page document, ~14 ms for 17 pages, ~59 ms for 80
  pages. Recompiling unchanged source is a memo cache hit (sub-millisecond); a
  small edit at the end of a document recompiles in ~0.1–5 ms. A **debug**
  build is 10–40x slower, so use `--release`.
- **First font scan:** 1–5 ms embedded only; 85–120 ms with ~1,000 system
  faces. Cached process-wide and reused across documents; setting
  `font_paths` makes the scan run per document (so a font folder can change
  while docp is running).
- **Rasterisation (150 DPI, A4 = 1240×1754 px):** the first pass pays for
  loading glyph bitmaps (~90 ms for 17 pages, ~460 ms for 80 pages); after
  warm-up a full page is ~0.4–1 ms/page. A band cropped from the cached
  full-page raster is ~0.1 ms.
- **Memory:** the full-page raster cache holds up to 8 pages and 64M pixels
  (an A4 page at 150 DPI is ~2.2M pixels), so a huge document scrolls
  comfortably while the pages around the viewport stay cached.

There is no fixed "compile + render in 30 ms" promise: the first paint of a
large document is the expensive case, and machine/fonts/content dominate.

### Current limits

- **Typst 0.14.2 is pinned.** Syntax added in newer Typst releases does not
  work until the pin is raised.
- **No network packages.** `@preview/...` must be vendored locally (see
  [Packages](#packages)); `typst-kit`'s download feature is off.
- **Raster pages, not vector.** Each page is rendered by `typst-render` to a
  full-page raster and cropped into bands for the terminal (MuPDF's PDF path
  clips bands before rasterising; Typst has no public band API). Page
  background is flattened onto white, so the terminal theme applies to the
  chrome, not to the page.
- **Interactive features are the paged view's:** scrolling, page turns, zoom,
  pan, search, agent highlights, live reload, control socket. Typst's text
  layer (`render-typst::text`) can also map clicks to source offsets, extract
  link rectangles and build a heading outline, but those are library APIs
  today: there is no outline panel, no click-to-follow link and no text
  selection/copy of page contents in the paged view (same as PDF).
- **Typst is not a flow document.** Wrapping, tables, code colours and math
  are Typst's, not the terminal text grid's, so Markdown's hybrid
  text-grid features do not apply; `--cat` prints the extracted plain text
  without colours.

## Neovim + Rex: synced preview

Edit Markdown or reStructuredText in Neovim with a live docp pane beside it;
scrolling in either
pane follows the other. Requires Neovim 0.10+, a Rust toolchain and
[Rex](https://github.com/tfcace/rex) (the pane is opened with `rex split`).

Install with lazy.nvim — it clones the repo and builds the `docp` binary for
you, no manual clone:

```lua
{
  "SixinVang/kitty-doc-preview",
  name = "docp",
  lazy = false, -- config() adds nvim/ to 'runtimepath'
  build = "cargo build --release",
  config = function(plugin)
    vim.opt.rtp:append(plugin.dir .. "/nvim")
    require("docp").setup({ docp_bin = plugin.dir .. "/target/release/docp" })
  end,
}
```

The first `build` compiles the workspace (MuPDF included, a few minutes).
Rebuild after updates with `:Lazy build docp`.

Already have `docp` on your `PATH` (see [Install](#install))? Drop `build` and
pass `docp_bin = "docp"`.

Then, in a Markdown buffer inside a Rex pane:

```vim
:DocpPreview   " open a preview pane for this buffer (reuses it next time)
:DocpToggle    " open or close
:DocpClose     " close the pane and the socket
```

`setup()` options: `docp_bin` (name on `PATH` or absolute), `docp_args`,
`ratio` (share of the Rex split, default 50), `debounce` (ms, default 40),
`takeover_ms` (how long preview-driven scrolls suppress editor echo, default
120).

### Standalone binary

If you only want the plugin without lazy's build step — or want `docp` on
`PATH` for the CLI too — install it with Cargo (see [Install](#install) for
updating and uninstalling):

```sh
cargo install --git https://github.com/SixinVang/kitty-doc-preview docp
```

### Without a plugin manager

Clone the repo and add its `nvim/` directory to `runtimepath` before plugins
load, then build the binary as above:

```lua
vim.opt.rtp:append(vim.fn.expand("~/src/kitty-doc-preview/nvim"))
require("docp").setup({ docp_bin = "docp" })
```

Under the hood `docp --ipc <socket> file.md` serves newline-delimited JSON on a
Unix socket: the editor sends the top visible line (`sync`), the preview
answers with its top block's line (`top`). Rendering still reloads on save;
sync is block-granular in v1 (see
[ARCHITECTURE §5.4](docs/ARCHITECTURE.md#54-编辑器同步neovim--rex)).

## Agent skill: opening documents from an agent

The repo ships an [Agent Skills](https://agentskills.io/specification) skill in
[`skill/docp-preview/`](skill/docp-preview/SKILL.md) that teaches an agent when
and how to put a Markdown, PDF or image file into a docp preview pane with
`rex split`, then reuse, steer and close it. The skill bundles
`scripts/docp-pane.sh`, which opens a pane idempotently (reuse by
`docp: <basename>` label), verifies that docp actually rendered, and closes the
pane again when docp bails out.

Install it once by linking the directory into a skills location. User-wide, for
any project (Pi and other Agent Skills hosts):

```sh
git clone https://github.com/SixinVang/kitty-doc-preview ~/src/kitty-doc-preview
mkdir -p ~/.agents/skills
ln -sfn ~/src/kitty-doc-preview/skill/docp-preview ~/.agents/skills/docp-preview
```

Or per project, committed with the code (discovered from the working directory
up to the repository root):

```sh
mkdir -p .agents/skills
ln -sfn ../../skill/docp-preview .agents/skills/docp-preview   # or: cp -R
```

Pi also scans `~/.pi/agent/skills/` and `.pi/skills/`, and any directory listed
under the `skills` setting; copying or linking the same directory there works
too. Verify with `/skill:docp-preview` (or the skill appears in the startup
skill list), run `/reload` after editing it. A link is enough — the script
resolves everything relative to its own directory, and `docp` must be on
`PATH` (`command -v docp`).

Typical agent use, after the skill loads:

```sh
~/.agents/skills/docp-preview/scripts/docp-pane.sh open docs/ARCHITECTURE.md
~/.agents/skills/docp-preview/scripts/docp-pane.sh open paper.pdf --page 12 --ratio 55
~/.agents/skills/docp-preview/scripts/docp-pane.sh goto paper.pdf --page 12
~/.agents/skills/docp-preview/scripts/docp-pane.sh highlight paper.pdf "conclusion" --color "#7aa2f7"
~/.agents/skills/docp-preview/scripts/docp-pane.sh state paper.pdf
~/.agents/skills/docp-preview/scripts/docp-pane.sh list
~/.agents/skills/docp-preview/scripts/docp-pane.sh close docs/ARCHITECTURE.md
```

The pane is opened with `--focus=false` and a `docp: <basename>` label. Editing
the file reloads it in place, so the agent saves instead of reopening. docp dies
with `q` or when the pane is closed; PDF text extraction is not part of the
skill because `--cat` prints Markdown/reStructuredText, images and Typst
(extracted plain text), but not PDF.

## Architecture

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Crates:

| crate | role |
|---|---|
| `kgp` | kitty graphics: probing, transmission, placeholders, tiling |
| `termui` | /dev/tty, winsize ioctl, raw mode, timed query reads |
| `docmodel` | `Row`/`Line`/`Cell` display model, SGR/OSC8 encoding, theme |
| `render-img` | decode, viewport scale, cell-grid canvas, PNG tiles |
| `render-md` | markdown blocks, text layout, syntect/two-face syntax highlight, big-type headings, Mermaid, LaTeX math |
| `render-pdf` | MuPDF open/page geometry, clipped band rasterisation |
| `render-typst` | Typst 0.14.2 world/compile, page + band rasterisation, text/search/source mapping |
| `docp` | CLI, screen painter, image view, markdown view, paged view (PDF + Typst), cat mode |

## License

docp is licensed under **AGPL-3.0-or-later**; the full text is in
[LICENSE](LICENSE) and the SPDX identifier is declared in every crate's
`Cargo.toml`.

This is the most permissive license the project can ship as-is: the PDF
backend (`crates/render-pdf`) statically links MuPDF, which is AGPL-3.0, so the
combined binary must be AGPL. Going permissive (MIT/Apache-2.0) would require
changing the code — e.g. dropping MuPDF or moving PDF rendering out of process.

Bundled third-party assets keep their own licenses (see
[THIRD_PARTY.md](THIRD_PARTY.md) for the full list and license texts):

- Inter and JetBrains Mono — SIL OFL 1.1 (`crates/render-md/assets/fonts/`)
- Pele — MIT (`crates/render-md/assets/Pele-LICENSE`)
- Typst crates (`typst`, `typst-render`, `typst-kit`, `typst-ide` and their
  Typst siblings) — Apache-2.0; the fonts embedded from `typst-assets`
  (Libertinus Serif: SIL OFL 1.1; New Computer Modern / New Computer Modern
  Math: GUST Font License; DejaVu Sans Mono: Bitstream Vera / DejaVu licence)
