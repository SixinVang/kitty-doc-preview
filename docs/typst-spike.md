# Typst Phase 0 spike (node N0)

Worktree `docp-wt/n0`, branch `node-n0`, base `ead3cde`.
Machine: macOS, `rustc 1.100.0`, `cargo 1.100.0`. Workspace profile:
`resolver = "2"`, `edition = "2021"`; release uses `lto = "thin"`, `strip = true`.

This spike pins Typst 0.14.2, adds the `crates/render-typst` scaffold
(stubs for N1 `world`, N2 `raster`, N3 `text`), verifies the APIs the later
nodes need, and records honest timings. No claim of a "30 ms" compile target is
made; numbers below are what this machine measured on synthetic documents.

## Final decisions

- **Typst version**: all Typst crates pinned exactly to `=0.14.2` in
  `[workspace.dependencies]` and consumed with `workspace = true` by
  `render-typst`:
  - `typst = "=0.14.2"`
  - `typst-render = "=0.14.2"`
  - `typst-ide = "=0.14.2"`
  - `typst-kit = { version = "=0.14.2", default-features = false, features = ["fonts", "embed-fonts"] }`
  - No `typst-pdf` (PDF export is not needed for terminal rendering).
  - No direct `typst-syntax` dependency: `typst::syntax` re-exports the exact
    matching `typst-syntax` 0.14.2 crate. N1/N3 should import from
    `typst::syntax` to avoid a second version in the graph.
- **World strategy**: a thin custom `World`, **not** `tinymist-world`.
  Rationale: we need an in-memory main source, a filesystem root equal to the
  source's parent directory, embedded + system fonts via `typst-kit`, and no
  package registry/TLS stack. The whole trait is seven methods and the spike
  implementation fits in ~100 lines. `typst-ide::IdeWorld` only adds
  `upcast(&self) -> &dyn World` plus optional `packages`/`files`.
- **typst-kit features**: `default-features = false, features = ["fonts", "embed-fonts"]`.
  The default `packages` feature pulls `downloads` → `native-tls`, `ureq`,
  and (on non-Apple/Windows targets) `openssl`; not needed for local rendering.
  `cargo tree -p render-typst` confirms no `openssl`, `native-tls`, or `ureq`
  in this crate's graph. Consequence: `@preview/...` package imports are not
  supported; the world returns a `FileError` for package file IDs. System fonts
  are still available at runtime via `FontSearcher::include_system_fonts(true)`
  (not a Cargo feature).
- **Other render-typst dependencies**: `anyhow`, `image`, `xxhash-rust`
  (workspace deps, already present). No direct `png` dependency: `image`
  already provides PNG encoding for N2 if it wants PNG output, and
  `typst_render::render` returns a `tiny_skia::Pixmap` whose `.data()`/`.take()`
  holds **premultiplied** RGBA8 (with the default white page fill alpha is 255,
  so premultiplied equals straight RGBA; un-premultiply if a page can be
  transparent). No `render-img` dependency yet; N2 can add PNG/tile encoding or
  reuse `render-img::Tile` without widening the base scaffold. `serde` is not
  needed for the spike.
- **Module ownership**: `src/lib.rs` declares `pub mod world; pub mod raster;
  pub mod text;` with doc-only stubs describing the intended surface. Do not
  add logic there in N0; N1/N2/N3 own those files.

## Verified APIs and exact paths

### Compiling and the `World` trait

From `typst-library-0.14.2/src/lib.rs:58` (re-exported by `typst`):

```rust
pub trait World: Send + Sync {
    fn library(&self) -> &LazyHash<Library>;
    fn book(&self) -> &LazyHash<FontBook>;
    fn main(&self) -> FileId;
    fn source(&self, id: FileId) -> FileResult<Source>;
    fn file(&self, id: FileId) -> FileResult<Bytes>;
    fn font(&self, index: usize) -> Option<Font>;
    fn today(&self, offset: Option<i64>) -> Option<Datetime>;
}
```

Imports used by the spike:

```rust
use typst::diag::{FileError, FileResult, Warned};
use typst::foundations::{Bytes, Datetime};
use typst::layout::{Frame, FrameItem, Page, PagedDocument};
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
```

- `Library::builder().build()` comes from the `LibraryExt` trait
  (`typst::LibraryExt`; typst-0.14.2/src/lib.rs:327). `Library::default()` is
  also provided by that trait. The spike builds one library per world; library
  build is ~0.1–0.6 ms in release (measured below) and can be cached/singleton.
- Compile call:
  `typst::compile::<PagedDocument>(world) -> Warned<SourceResult<PagedDocument>>`,
  where `Warned { output: SourceResult<T>, warnings: EcoVec<SourceDiagnostic> }`,
  `SourceResult<T> = Result<T, EcoVec<SourceDiagnostic>>`, and
  `FileResult<T> = Result<T, FileError>` (`typst::diag`).
  Errors are not `anyhow`; format the `SourceDiagnostic`s (message/hints).
- File IDs / paths:
  - `FileId::new(None, VirtualPath::new("main.typ"))` interns globally by
    `(package, virtual path)`. `VirtualPath::new` accepts a relative path and
    normalizes it to a leading `/`.
  - `id.vpath().resolve(&root) -> Option<PathBuf>` resolves a virtual path
    relative to the real root and returns `None` if it lexically escapes.
  - `virtual_path.within_root(path, root)` builds a virtual path from a real
    path + real root.
  - `Source::new(id: FileId, text: String)`; `Source::replace(&mut self, &str)`
    does an incremental reparse (used for the warm incremental benchmark).
- `Font`/`FontBook` are at `typst::text::{Font, FontBook}`;
  `LazyHash` is at `typst::utils::LazyHash`; `Bytes` at
  `typst::foundations::Bytes`. `typst::WorldExt` provides
  `fn range(&self, span: Span) -> Option<std::ops::Range<usize>>` (N3 can use it
  to map a glyph span to a byte range in its source).

### Fonts via typst-kit

From `typst-kit-0.14.2/src/fonts.rs`:

```rust
pub struct Fonts {
    pub book: FontBook,
    pub fonts: Vec<FontSlot>,
}
pub struct FontSlot { /* ... */ }
impl FontSlot {
    pub fn path(&self) -> Option<&Path>;
    pub fn index(&self) -> u32;
    pub fn get(&self) -> Option<Font>; // lazily loads and caches in OnceLock
}
impl FontSearcher {
    pub fn new() -> Self;
    pub fn include_system_fonts(&mut self, value: bool) -> &mut Self;
    #[cfg(feature = "embed-fonts")]
    pub fn include_embedded_fonts(&mut self, value: bool) -> &mut Self;
    pub fn search(&mut self) -> Fonts;
    pub fn search_with<I, P>(&mut self, font_dirs: I) -> Fonts where I: IntoIterator<Item = P>, P: AsRef<Path>;
}
```

- Call pattern:
  `let fonts = FontSearcher::new().include_system_fonts(true).search();`
  then `world.book = LazyHash::new(fonts.book)` and
  `world.font(index) = fonts.fonts.get(index).and_then(|slot| slot.get())`.
- `FontBook`/`fonts.fonts` indices align: system fonts are pushed first
  (in `fontdb` order), then embedded fonts. `FontBook` has no `len()` method;
  use `fonts.fonts.len()` (968 fonts on this Mac with system + embedded;
  17 with embedded only).
- Fonts are loaded lazily by `FontSlot::get()`, so sharing an `Arc<Fonts>`
  across worlds avoids rescanning; `OnceLock` makes `get` safe from `&self`.

### Pages, frames, text, glyphs

From `typst-library-0.14.2/src/layout/page.rs:479-506`,
`src/layout/frame.rs`, and `src/text/item.rs`:

```rust
pub struct PagedDocument {
    pub pages: Vec<Page>,
    pub info: DocumentInfo,
    pub introspector: Introspector,
}
pub struct Page {
    pub frame: Frame,
    pub fill: Smart<Option<Paint>>,
    pub numbering: Option<Numbering>,
    pub supplement: Content,
    pub number: u64,
}
impl Page {
    pub fn fill_or_transparent(&self) -> Option<Paint>;
    pub fn fill_or_white(&self) -> Option<Paint>;
}
impl Frame {
    pub fn size(&self) -> Size;                // Size = Axes<Abs>
    pub fn width(&self) -> Abs;
    pub fn height(&self) -> Abs;
    pub fn items(&self) -> std::slice::Iter<'_, (Point, FrameItem)>;
    pub fn new(size: Size, kind: FrameKind) -> Self;
    pub fn set_kind(&mut self, kind: FrameKind);
    pub fn push(&mut self, pos: Point, item: FrameItem);
}
pub enum FrameItem {
    Group(GroupItem),
    Text(TextItem),
    Shape(Shape, Span),
    Image(Image, Size, Span),
    Link(Destination, Size),
    Tag(Tag),
}
pub struct GroupItem {
    pub frame: Frame,
    pub transform: Transform,
    pub clip: Option<Curve>,
    pub label: Option<Label>,
    pub parent: Option<FrameParent>,
}
pub struct TextItem {
    pub font: Font,
    pub size: Abs,
    pub fill: Paint,
    pub stroke: Option<FixedStroke>,
    pub lang: Lang,
    pub region: Option<Region>,
    pub text: EcoString,
    pub glyphs: Vec<Glyph>,
}
impl TextItem {
    pub fn width(&self) -> Abs;
    pub fn height(&self) -> Abs;
    pub fn bbox(&self) -> Rect; // y-up text coordinates; flips y internally
}
pub struct Glyph {
    pub id: u16,
    pub x_advance: Em,
    pub x_offset: Em,
    pub y_advance: Em,
    pub y_offset: Em,
    pub range: Range<u16>,       // UTF-8 byte range in text.text
    pub span: (Span, u16),       // source span + offset inside node
}
impl Glyph {
    pub fn range(&self) -> Range<usize>;
}
```

- Frame positions are `(Point, FrameItem)` with `Point { x: Abs, y: Abs }`;
  `Abs::pt(f64)` / `.to_pt()`; `Em::at(font_size: Abs) -> Abs`.
- Text glyph metrics are in em; multiply by `text.size` using
  `glyph.x_advance.at(text.size)`. `TextItem::bbox()` returns a rect in
  y-up text coordinates (it negates y at the end).
- `FrameItem::Group` items nest frames and carry `transform`/`clip`; walk them
  recursively (the spike's `collect_text` does).
- `Page` derives `Clone + Hash`; `PagedDocument` does **not** derive `Hash`.
  Page frame size is `page.frame.size()` (points); 150 DPI is
  `pixel_per_pt = 150.0 / 72.0 = 2.0833335`, and `typst-render` computes
  `px = (pixel_per_pt * size_pt).round().max(1.0)`.

### Rendering

From `typst-render-0.14.2/src/lib.rs:18` and `:62`:

```rust
pub fn render(page: &Page, pixel_per_pt: f32) -> tiny_skia::Pixmap;
pub fn render_merged(
    document: &PagedDocument,
    pixel_per_pt: f32,
    gap: Abs,
    fill: Option<Color>,
) -> tiny_skia::Pixmap;
```

- `Pixmap::width()/height()` are pixels; `.data() -> &[u8]` and
  `.take() -> Vec<u8>` are **premultiplied** RGBA8 (`4 * w * h` bytes; tiny-skia
  `Pixmap` stores premultiplied pixels). With default page fill `Auto`, `render`
  fills white (alpha 255), so `image::RgbaImage::from_raw(w, h, data)` works
  directly; un-premultiply if you configure a transparent page background.
- There is **no public band/clip render API** in `typst-render`. The spike
  built a band `Page` whose frame is
  `Frame::new(Size::new(page.frame.width(), band_height_pt), FrameKind::Hard)`
  containing one `FrameItem::Group(GroupItem)` around a **Soft**
  (`group.frame.set_kind(FrameKind::Soft)`) clone of the original page frame
  with `Transform::translate(Abs::zero(), -top_pt)`. See "Band rendering"
  below for alignment caveats.
- A 150 DPI A4 page is `1240 x 1754` px; a quarter-height band is
  `1240 x 438` px.

### Page hashing

`Page` implements `std::hash::Hash`; hash it with `xxhash_rust::xxh3::Xxh3`:

```rust
use std::hash::Hash;
let mut hasher = xxhash_rust::xxh3::Xxh3::new();
page.hash(&mut hasher);
let hash: u128 = hasher.digest128();
```

`typst::utils::hash128(&value)` (SipHash128) also works, but the workspace
already depends on `xxhash-rust` with `xxh3`. The spike verified:
- same world, immediate recompile -> identical Page hash and identical pixels;
- a fresh world with the same virtual path + source -> identical Page hash
  and pixels (test `spike_world_compile_render_and_ide_apis`);
- after appending a paragraph -> Page hash changes where content reflows
  (1-page small doc changes page 0; multi-page docs keep page 0 hash and change
  later pages).

**Hashing gotcha**: `Page` hash includes `FrameItem::Text` glyph spans and
`Span` encodes the interned `FileId` (a process-global counter) in its high
16 bits. It is stable across recompiles/worlds that use the same virtual path
and interning order, but it is not a cross-process/content-only hash. If N2
needs a cache key stable across processes or different file IDs, hash rendered
pixels or a span-stripped frame representation instead.

### typst-ide jumps

From `typst-ide-0.14.2/src/lib.rs` and `src/jump.rs`:

```rust
pub trait IdeWorld: World {
    fn upcast(&self) -> &dyn World;
    fn packages(&self) -> &[(PackageSpec, Option<EcoString>)] { &[] }
    fn files(&self) -> Vec<FileId> { vec![] }
}
pub enum Jump {
    File(FileId, usize),
    Url(Url),
    Position(Position),
}
pub fn jump_from_click(
    world: &dyn IdeWorld,
    document: &PagedDocument,
    frame: &Frame,
    click: Point,
) -> Option<Jump>;
pub fn jump_from_cursor(
    document: &PagedDocument,
    source: &Source,
    cursor: usize,
) -> Vec<Position>;
```

`Position` is in `typst::layout::Position { page: NonZeroUsize (1-based), point:
Point }`. The spike calls both and asserts `jump_from_cursor` returns a page-1
position and `jump_from_click` at that point returns `Jump::File(source.id(),
offset)`. `jump_from_click` also handles links (`Destination`), shapes, images,
and recursion into groups with clip/transform inversion; N3 should reuse it
rather than duplicating span logic. Note `jump_from_cursor` only considers
`SyntaxKind::Text | SyntaxKind::MathText` leaves and matches glyph spans.

## Benchmarks

Synthetic documents are deterministic lorem-style English text with section
headings and occasional display math. `words` counts generated prose words;
pages are Typst A4 pages from default styles. Run each size in a fresh process:

```
cargo run -p render-typst --example bench --release -- small|medium|large|all
```

`first_compile` = `typst::compile` only, after font scan/library build.
`first_compile_incl_scan` = world setup (system+embedded font scan + library
build) + first compile, measured end to end.
`warm_recompile` = compiling the same unmodified source again with the same
world (comemo cache hit). `warm_incremental_compile` = `Source::replace`
appending one paragraph, then `typst::compile` in the same world.
Render numbers are 150 DPI (`scale = 150/72`); `first_render_full` includes
lazy glyph/pixglyph loading; `full`, `band`, `full+crop` are steady-state after
one warm-up pass on every page. “Band” is the middle quarter of the page
(438 px of 1754 px).

### Build times (observed, this worktree)

| Command / mode | Context | Time |
|---|---|---:|
| dev `cargo test -p render-typst --no-run` | cold target, 323 crates + test link | 45 s |
| release `cargo build --release -p render-typst --example bench` | cold target, 323 crates + example (thin LTO) | 65 s |
| `cargo check -p render-typst --all-targets` | first check (271 checking units; some proc macros compiled) | 17.9 s |
| dev `cargo build -p render-typst --example bench` | incremental crate-only build | 1.3 s |
| release `cargo build --release -p render-typst --example bench` | incremental crate-only build + thin-LTO link | 28.3 s |

The 323-crate dependency graph includes `typst-library`, `typst-layout`,
`typst-eval`, `typst-realize`, `typst-render`, `typst-ide`, `typst-kit`,
`typst-assets`, `typst-html`, `typst-svg`, and transitive crates. Release
incremental builds of a crate that pulls Typst are dominated by LTO linking;
development builds are quick. Plan CI/release build time accordingly.

### Font scan (cold/warm in one process)

| Mode | Embedded only (17 fonts) | System + embedded (968 fonts) |
|---|---:|---:|
| release, first scan | 4.2–1.3 ms | 86.1–119.0 ms |
| release, second scan | 2.0–1.1 ms | 87.2–94.6 ms |
| dev, first scan | 29.5–13.6 ms | 1140.7–1166.4 ms |
| dev, second scan | 17.2–13.2 ms | 1132.7–1173.4 ms |

System font scanning is ~86–120 ms in release and ~1.1 s in dev on this macOS
machine (968 faces from `fontdb`). Embedded-only scanning is 1–5 ms release.
`FontSearcher::search()` returns lazy `FontSlot`s; actual font file loading and
glyph rasterization happen on first use. N1 should scan once and share the
result (`Arc<Fonts>` or store slots in the world) across compilations; never
rescan per keystroke/compile. If CJK system fonts are required, budget the
~100 ms release startup (or scan off the UI path).

### Compile times (release, fresh process per size)

| Size | words | pages | first_compile | first_compile_incl_scan | warm_recompile | warm_incremental |
|---|---:|---:|---:|---:|---:|---:|
| small | 150 | 1 | 3.7 ms | 92.4 ms | 0.0 ms | 0.1 ms |
| medium | 8 000 | 17 | 14.1 ms | 101.4 ms | 0.0 ms | 0.9 ms |
| large | 40 000 | 80 | 58.7 ms | 144.4 ms | 0.0 ms | 4.9 ms |

Dev mode (unoptimized), same synthetic docs:

| Size | words | pages | first_compile | first_compile_incl_scan | warm_recompile | warm_incremental |
|---|---:|---:|---:|---:|---:|---:|
| small | 150 | 1 | 32.2 ms | 1235.3 ms | 0.0 ms | 0.8 ms |
| medium | 8 000 | 17 | 480.1 ms | 1617.9 ms | 0.1 ms | 7.3 ms |
| large | 40 000 | 80 | 2351.5 ms | 3531.3 ms | 0.2 ms | 33.3 ms |

`world_setup` is ~99% font scan (release small: 88.6 ms; library build 0.6 ms).
The warm recompile of an unchanged source is a pure comemo cache hit
(≤0.2 ms). Incremental recompile after an edit at the end of the document is
0.1–4.9 ms release; it is not a full relayout. These are synthetic English
documents; real documents with CJK fonts, large images, or bibliographies will
differ. Release mode is strongly recommended for docp; dev compile/layout is
~40x slower on the large case.

### Page hash stability

For all three sizes: `page_hashes_stable_same_source=true`,
`pixels_stable_same_source=true` (same world recompile and fresh world with
same path in the spike test). `edited_page_hashes_changed=true` when an edit
reflows a page. Sample first/warm/edited page-0 hashes from the release run:

- small: `0x40f293ef...` / same / `0xd8aa2bc2...`
- medium: `0x39889279...` / same / same page 0 (edit at end; later pages changed)
- large: `0x517ae3d4...` / same / same page 0 (edit at end; later pages changed)

### Render times at 150 DPI (release)

Full page `1240 x 1754` px; band `1240 x 438` px (quarter height, middle).

| Size | pages | first_render_full | warm full (per page) | warm band (per page) | full+crop (per page) |
|---|---:|---:|---:|---:|---:|
| small | 1 | 2.9 ms | 0.4 ms (0.41) | 0.1 ms (0.10) | 0.4 ms (0.38) |
| medium | 17 | 90.4 ms | 13.0 ms (0.77) | 6.1 ms (0.36) | 12.4 ms (0.73) |
| large | 80 | 459.4 ms | 77.4 ms (0.97) | 42.8 ms (0.54) | 79.7 ms (1.00) |

Dev mode (unoptimized):

| Size | pages | first_render_full | warm full (per page) | warm band (per page) | full+crop (per page) |
|---|---:|---:|---:|---:|---:|
| small | 1 | 27.8 ms | 8.5 ms (8.51) | 2.4 ms (2.39) | 8.6 ms (8.55) |
| medium | 17 | 1115.6 ms | 242.3 ms (14.25) | 97.5 ms (5.73) | 271.7 ms (15.98) |
| large | 80 | 5561.8 ms | 1215.7 ms (15.20) | 493.5 ms (6.17) | 1255.0 ms (15.69) |

Takeaways:
- Release steady-state full-page rendering is ~0.4–1.0 ms/page at 150 DPI;
  the first render pass is much slower because pixglyph rasterizes every glyph
  (`pixglyph` is very slow unoptimized: up to 5.5 s for 80 pages in dev).
  Do not promise a fixed 30 ms figure; first paint and large docs are the
  expensive cases, and machine/fonts/document content dominate.
- Band rendering was ~1.8–3.8x faster than full-page rendering for a
  quarter-height band in release (e.g. large: 42.8 ms vs 77.4 ms), not 4x:
  `typst-render` still walks all frame items and clips painting to the canvas.
  Full render + crop costs the same as full render (large: 79.7 ms vs 77.4 ms).
  For interactive scrolling, band rendering is worthwhile; for one-off full
  pages, render once and slice pixels.

### Band rendering caveats

- `typst-render` has no clip/band entry point; the only way to avoid rasterising
  the whole page is a synthetic `Page` with a band-sized frame and a translated
  copy of the page frame.
- If the wrapped group frame keeps `FrameKind::Hard`, `render_group`'s container
  transform reset misaligns the band. Set the cloned group frame to
  `FrameKind::Soft` (`group.frame.set_kind(FrameKind::Soft)`) so only the
  translation applies.
- Align `top` and `height` to integer device pixels via
  `Abs::pt(px / scale)`; otherwise the band crops a subpixel-shifted image.
  Even with integer-pixel alignment and a Soft group, band pixels differ from
  the full-render crop by at most 1 channel value on 524–4096 of 543120 pixels
  (0.1–0.75%) because `pixglyph` keys glyph bitmaps by the f32 subpixel
  position. Do not assert byte equality between band render and full crop; use
  a tolerance or crop the full render if exact pixels are required.

## Caveats for later nodes

### N1 (`world.rs`)

- Root = parent directory of the main source path; main source in memory,
  other sources read from `root.join(id.vpath().resolve(&root))`. Use
  `VirtualPath::resolve` to reject path escapes.
- Cache `Fonts`/`FontSlot`s and `Library`; `FontSlot::get` is lazy and
  once-initialized. `Library::builder().build()` ≈ 0.1–0.6 ms release but still
  cache it. Decide whether `include_system_fonts(true)` is on by default:
  ~100 ms release startup for 968 fonts, needed for CJK; consider a config
  switch or background warmup.
- `typst-kit` `packages` feature is off; package file IDs cannot be loaded.
  Return a meaningful `FileError` (e.g. `NotFound`/`Other`) rather than
  panicking if a document imports `@preview/...`.
- `today()` returning `None` keeps compiles deterministic (good for hash/cache
  tests); if real date is needed, pass a fixed date or implement it explicitly.
- Derive/implement `IdeWorld` (`fn upcast(&self) -> &dyn World { self }`) for
  N3's click lookup; optional `packages`/`files` can stay default.
- `cargo check` currently warns that `typst-ide`, `typst-kit`, `typst-render`,
  `xxhash-rust` are unused in the stub lib; those warnings disappear as N1/N2/N3
  use them. Keeping them as normal dependencies is intentional.

### N2 (`raster.rs`)

- `typst_render::render(page, pixel_per_pt)` returns a `tiny_skia::Pixmap`
  with premultiplied RGBA8 bytes; default page fill is white, so alpha is 255
  and premultiplied == straight. If the page background is configured
  transparent, un-premultiply before encoding straight-alpha PNG/tile data.
  `Pixmap::take()` gives `Vec<u8>`; `data()` borrows `&[u8]`. Do not depend on
  the `tiny_skia` crate directly unless needed; methods used are `width()`,
  `height()`, `data()`, `take()`.
- A4 at 150 DPI is 1240x1754 px (~8.7 MB RGBA). Band render quarter height is
  1240x438 (~2.2 MB). Copy only the visible band into the terminal tile buffer;
  avoid holding all page pixmaps at once for large documents.
- There is no band API; use the synthetic Soft-group `Page` described above if
  you need to avoid full-page rasterisation, or render full and crop (same
  cost as full render). Pixel differences ≤1 channel vs full crop are expected.
- PNG: `image` 0.25 is available with its default encoders (`image::codecs::png`);
  alternatively add `render-img` or `png` only if you need tile layout/encoding.
- If using `Page` as a cache key, remember hash includes spans/FileIds. Prefer
  hashing rendered pixels or a span-free frame digest for cross-process caches.

### N3 (`text.rs`)

- Walk `Frame` recursively through `FrameItem::Group`, accumulating `pos +
  point.transform(group.transform)` and respecting `group.clip` if doing hit
  tests. `TextItem` positions are frame-space; glyph advances are
  `glyph.x_advance.at(text.size)`; glyph `range` is UTF-8 byte range in
  `text.text`; `glyph.span` is `(Span, u16)` where the `u16` is the offset used
  by `typst-ide` for click mapping (mirror its `jump_from_click` logic).
- `jump_from_cursor(document, source, cursor) -> Vec<Position>` uses
  `SyntaxKind::Text | SyntaxKind::MathText` leaves and returns 1-based page
  numbers; `jump_from_click(world, document, frame, click) -> Option<Jump>`
  expects page-space `Point` and returns `Jump::File(FileId, usize)` offsets
  (plus `Url`/`Position`). Implement `IdeWorld` on the N1 world and call these
  rather than re-deriving spans.
- `TextItem::bbox()` uses y-up text coordinates and flips y internally; frame
  item positions are y-down while glyph `y_advance`/`y_offset` are y-up.
- For selection/text extraction, decode `EcoString` plus glyph ranges; ligatures
  can make glyph count differ from character count.

## Reproduce

```
cargo check -p render-typst --all-targets
cargo test -p render-typst
cargo run -p render-typst --example bench --release -- small
cargo run -p render-typst --example bench --release -- medium
cargo run -p render-typst --example bench --release -- large
# dev-mode comparison: omit --release
```
