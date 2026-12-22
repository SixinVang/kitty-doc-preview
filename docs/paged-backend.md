# Paged view backends

`crates/docp/src/pagedview.rs` hosts the paged viewing engine (fit-width
layout, tile cache, glide scrolling, search, highlight marks, IPC/control
socket, live reload). The document itself is behind the `PagedBackend` trait,
so the same engine drives PDF (`render_pdf::Pdf`) and, later, Typst.

## Contract

```rust
pub trait PagedBackend {
    /// Short name for `state.kind` and the render thread name.
    const KIND: &'static str = "pdf";

    fn open(path: &Path) -> anyhow::Result<Self> where Self: Sized;
    fn meta(&self) -> &render_pdf::Meta;          // page count + sizes in points

    fn page_hash(&self, page: usize) -> Option<u64> { None }

    #[allow(clippy::too_many_arguments)]
    fn render_band(
        &mut self,
        page: usize,
        scale: f32,   // pixels per point
        x0: u32, y0: u32, w: u32, h: u32, // device-pixel band
        marks: &[render_pdf::Mark],
    ) -> anyhow::Result<image::RgbaImage>;

    fn search(&mut self, needle: &str) -> anyhow::Result<Vec<(usize, render_pdf::Hit)>>;

    fn reload(&mut self, path: &Path) -> anyhow::Result<render_pdf::Meta>;

    fn status(&self) -> Option<String> { None }
}
```

- `meta` returns page sizes in PostScript points (1/72 in). `render_band`
  returns RGBA pixels for the requested band with `marks` already blended in;
  the engine PNG-encodes it on the render thread.
- `page_hash` is optional per-page content identity. When a backend returns
  `Some` for pages, `TileKey` pins `gen` to 0 and keys on the hash, so a reload
  that leaves a page unchanged keeps that page's cached tiles; changed pages
  miss the cache and re-render. Returning `None` (the PDF default) falls back
  to the reload generation, which invalidates every tile on reload. A page
  hash must change whenever that page's pixels or size change.
- `reload` reopens the file in place for live reload. On error the previous
  document should stay usable (the PDF impl only overwrites `self` after the
  new document opens successfully).
- `status` is an optional diagnostics string (e.g. Typst compile errors) read
  after open/reload, render and search. It is shown in the status bar when no
  transient message is active. PDF has none.
- The backend lives only on the `-render` worker thread, so it need not be
  `Send`/`Sync`; all requests and replies go over channels.

## Wiring a new backend

Implement `PagedBackend` for an adapter type (in `docp`, converting any
backend-native hit/mark/meta types to `render_pdf::{Hit, Mark, Meta}`) and call:

```rust
pagedview::run_backend::<MyBackend>(&file, caps, theme, pagedview::Options { .. })
```

`pagedview::run` remains the PDF entry point (`run_backend::<render_pdf::Pdf>`).
`render_pdf`'s public API is unchanged.
