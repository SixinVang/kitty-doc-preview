//! Paged view: fit-width layout, viewport tile rasterisation, page navigation,
//! zoom and live reload, driven by a [`PagedBackend`] document backend (PDF
//! today, Typst later).
//!
//! Layout is pure geometry (page sizes in points + zoom); pixels arrive later
//! as tiles from a dedicated render thread that owns the backend document
//! (MuPDF's document is not `Sync`). Only the visible tiles (plus a small
//! prefetch) are rasterised, and the cache is bounded by both tile count and
//! decoded pixel area. The cell size is re-synced after resizes: a tile's
//! pixel aspect must match its c*r placement or the terminal letterboxes it
//! (visible as background bands).

use crate::caps::Caps;
use crate::input::Input;
use crate::ipc::{self, Case, Command, Goto, Role};
use crate::screen::{Frame, Screen};
use crate::search::{Prompt, Step};
use anyhow::{bail, Context, Result};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use docmodel::{Attrs, Theme};
use image::RgbaImage;
use notify::Watcher;
use render_pdf::{Hit, Mark, Meta, Pdf};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(15);
const SETTLE: Duration = Duration::from_millis(100);
/// Scroll animation. Tiles are shown with placements and source crops, so a
/// glide moves the image by a few pixels per frame (真·平滑滚动), not by whole
/// cell rows. Only small movements glide; page turns snap.
const GLIDE_FRAME: Duration = Duration::from_millis(10);
const GLIDE_MS_PER_ROW: u64 = 28;
const GLIDE_MAX_ROWS: usize = 24;
/// Option+j/k: the pre-smooth behaviour — a bigger step shown immediately,
/// with no glide, for fast skimming.
const FAST_STEP: isize = 5;
/// Placement id reused for every tile image; (image id, placement id) is the
/// terminal-side key, so re-placing the same pair updates in place.
const PLACEMENT: u32 = 1;

/// Rows per raster tile. Big enough to amortise PNG encoding and protocol
/// overhead, small enough that a scroll crossing a tile boundary renders one
/// screenful, not a whole zoomed page.
const TILE_ROWS: usize = 64;
/// Blank rows between pages.
const GAP: usize = 1;
/// Minimum columns reserved for the page number.
const MIN_GUTTER: usize = 4;
/// Keep one column free on the right so the page is not flush with the edge.
const RIGHT: usize = 1;
/// Hard cap on cached tiles, and a pixel budget so a 4K-cell terminal at 4x
/// zoom cannot make the terminal cache hundreds of megabytes of RGBA.
const CACHE_TILES: usize = 32;
const CACHE_PIXELS: u64 = 48_000_000;
const ZOOMS: [f32; 7] = [1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0];

/// One source line mapped onto the rendered document (see
/// [`PagedBackend::line_map`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineAnchor {
    /// 1-based source line.
    pub line: usize,
    /// 0-based page index.
    pub page: usize,
    /// Vertical position within the page, in points from the top edge.
    pub y: f32,
}

/// Backend contract for the paged viewing engine.
///
/// The engine owns layout, tile caching, scrolling, search state, IPC and
/// gliding; a backend owns the document and answers metadata, tile
/// rasterisation, text search and reload. [`Pdf`] is the PDF implementation
/// (`render_pdf`); a Typst backend implements the same contract. The backend
/// value lives on the render thread only, so it need not be `Send` or `Sync`.
pub trait PagedBackend {
    /// Short backend name, used in `state.kind` and the render thread name.
    const KIND: &'static str = "pdf";

    /// Open `path` for the first time.
    fn open(path: &Path) -> Result<Self>
    where
        Self: Sized;

    /// Page count and page sizes in points, in page order.
    fn meta(&self) -> &Meta;

    /// Content hash for one page (0-based). When a backend supplies `Some`,
    /// tiles for unchanged pages keep their cache entries across a reload
    /// while changed pages invalidate; when `None`, every reload invalidates
    /// all tiles (document generation is used instead).
    fn page_hash(&self, page: usize) -> Option<u64> {
        let _ = page;
        None
    }

    /// Rasterise the device-pixel band `[x0, x0 + w) x [y0, y0 + h)` of
    /// `page` at `scale` pixels per point, with `marks` baked into the pixels.
    #[allow(clippy::too_many_arguments)]
    fn render_band(
        &mut self,
        page: usize,
        scale: f32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        marks: &[Mark],
    ) -> Result<RgbaImage>;

    /// Search every page; hits are in page order and page-space points.
    fn search(&mut self, needle: &str) -> Result<Vec<(usize, Hit)>>;

    /// Reopen `path` in place for live reload, returning the new metadata.
    /// On failure the previous document should remain usable.
    fn reload(&mut self, path: &Path) -> Result<Meta>;

    /// Optional diagnostics for the status line (e.g. Typst compile errors).
    /// `None` when there is nothing to report; the PDF backend has none.
    fn status(&self) -> Option<String> {
        None
    }

    /// Real files the backend reads for the current document besides the main
    /// file (Typst includes and images). The engine keeps its file watcher
    /// aligned with this list after every open and reload, so new or removed
    /// dependencies are followed. Empty (the default) watches only the main
    /// file.
    fn watch_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Source-line anchors for line-addressed backends (Typst): 1-based source
    /// line to `(page, y)`, sorted by line and unique per line. Empty (the
    /// default) leaves the backend page-addressed, where `goto --line` is an
    /// error and editor scroll sync is ignored.
    fn line_map(&self) -> Vec<LineAnchor> {
        Vec::new()
    }
}

impl PagedBackend for Pdf {
    const KIND: &'static str = "pdf";

    fn open(path: &Path) -> Result<Self> {
        Pdf::open(path)
    }

    fn meta(&self) -> &Meta {
        Pdf::meta(self)
    }

    fn render_band(
        &mut self,
        page: usize,
        scale: f32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        marks: &[Mark],
    ) -> Result<RgbaImage> {
        Pdf::render_band(self, page, scale, x0, y0, w, h, marks)
    }

    fn search(&mut self, needle: &str) -> Result<Vec<(usize, Hit)>> {
        Pdf::search(self, needle)
    }

    fn reload(&mut self, path: &Path) -> Result<Meta> {
        let next = Pdf::open(path)?;
        let meta = next.meta().clone();
        *self = next;
        Ok(meta)
    }
}

/// Identifies one raster tile. `px_w` covers zoom + cell width; `cell_h`
/// covers the tile's pixel height.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct TileKey {
    page: u32,
    idx: u32,
    px_w: u32,
    cell_h: u32,
    /// Horizontal offset into the page, in device pixels at the current scale.
    x: u32,
    /// Document generation; bumps on reload so tiles from the old file are
    /// never shown against the new one. When the backend supplies a page
    /// content hash this field is pinned to 0 and the hash takes over.
    gen: u64,
    /// Page content hash (`PagedBackend::page_hash`) when the backend
    /// supplies one; `None` for backends that invalidate per generation.
    page_hash: Option<u64>,
    /// Highlight generation; bumps when search hits or the current hit
    /// change, because highlights are baked into the rasterised tile.
    hgen: u64,
}

/// Document-version fields of a tile key. A content hash is authoritative
/// across reloads (unchanged pages keep their tiles); without one the reload
/// generation invalidates every tile.
fn tile_version(gen: u64, page_hash: Option<u64>) -> (u64, Option<u64>) {
    match page_hash {
        Some(hash) => (0, Some(hash)),
        None => (gen, None),
    }
}

/// Whether a cached tile `key` still matches the current-view key `view`.
/// Page and index select the tile; everything else is its render state.
fn tile_key_current(key: &TileKey, view: &TileKey) -> bool {
    key.page == view.page
        && key.idx == view.idx
        && key.px_w == view.px_w
        && key.cell_h == view.cell_h
        && key.x == view.x
        && key.hgen == view.hgen
        && key.gen == view.gen
        && key.page_hash == view.page_hash
}

/// Page-number gutter: a space, the digits, and a space. Grows with the
/// page count so a 1000-page document never writes past the terminal edge.
fn gutter_for(pages: usize) -> usize {
    (pages.to_string().len() + 1).max(MIN_GUTTER)
}

/// Fit-width columns: terminal width minus the page-number gutter and the
/// right margin, never below 8.
fn fit_cols(cols: u16, pages: usize) -> u16 {
    cols.saturating_sub((gutter_for(pages) + RIGHT) as u16)
        .max(8)
}

/// Fit-width scale in pixels per point: the page is normalised to the viewport
/// pixel width times `zoom`, independent of its own width.
fn page_scale(page_w: f32, px_w: u32, zoom: f32) -> f32 {
    px_w as f32 / page_w.max(1.0) * zoom
}

/// Terminal rows a page occupies at `scale` with `cell_h`-pixel cells.
fn page_rows(page_h: f32, scale: f32, cell_h: u32) -> usize {
    (page_h * scale / cell_h.max(1) as f32)
        .ceil()
        .max(1.0) as usize
}

/// Page layout in terminal rows: the first row of each page and its height.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PageGeometry {
    starts: Vec<usize>,
    page_rows: Vec<usize>,
    total: usize,
}

impl PageGeometry {
    /// Lay pages out vertically at fit-width with `GAP` blank rows between
    /// them. Pure geometry: no terminal or backend state.
    fn build(sizes: &[(f32, f32)], px_w: u32, cell_h: u32, zoom: f32) -> PageGeometry {
        let mut g = PageGeometry::default();
        let mut y = 0;
        for (i, &(w, h)) in sizes.iter().enumerate() {
            g.starts.push(y);
            let rows = page_rows(h, page_scale(w, px_w, zoom), cell_h);
            g.page_rows.push(rows);
            y += rows;
            if i + 1 < sizes.len() {
                y += GAP;
            }
        }
        g.total = y;
        g
    }
}

/// Pick tiles to evict: least recently used first, never a visible tile,
/// until the cache is within both the tile-count and decoded-pixel budgets.
fn evicted_tiles(
    tiles: &HashMap<TileKey, Tile>,
    visible: &HashSet<TileKey>,
    max_tiles: usize,
    max_pixels: u64,
) -> Vec<TileKey> {
    let mut count = tiles.len();
    let mut px: u64 = tiles.values().map(|t| t.px).sum();
    let mut candidates: Vec<(u64, TileKey)> = tiles
        .iter()
        .filter(|(k, _)| !visible.contains(*k))
        .map(|(k, t)| (t.used, *k))
        .collect();
    candidates.sort_by_key(|(used, key)| (*used, *key));
    let mut out = Vec::new();
    for (_, key) in candidates {
        if count <= max_tiles && px <= max_pixels {
            break;
        }
        let freed = tiles.get(&key).map(|t| t.px).unwrap_or(0);
        px = px.saturating_sub(freed);
        count = count.saturating_sub(1);
        out.push(key);
    }
    out
}

struct Tile {
    id: u32,
    cols: u16,
    used: u64,
    /// Decoded size (cols * cell_w * rows * cell_h) for the cache budget.
    px: u64,
}

/// A short scroll glide, in document pixels at the current scale.
struct Glide {
    from: f64,
    to: f64,
    started: Instant,
    dur: Duration,
}

enum Req {
    Open {
        path: PathBuf,
        gen: u64,
    },
    Render {
        key: TileKey,
        page: usize,
        scale: f32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        marks: Vec<Mark>,
    },
    Search {
        seq: u64,
        needle: String,
    },
}

enum Rep {
    Opened {
        gen: u64,
        result: Result<OpenedDoc, String>,
    },
    Tile {
        key: TileKey,
        result: Result<Vec<u8>, String>,
        ms: f32,
        /// Backend diagnostics after this request (Typst compile errors).
        status: Option<String>,
    },
    Searched {
        seq: u64,
        result: Result<Vec<(usize, Hit)>, String>,
        status: Option<String>,
    },
}

/// What the render thread reports when a document opens or reloads.
struct OpenedDoc {
    meta: Meta,
    /// Per-page content hash supplied by the backend, page-ordered.
    page_hashes: Vec<Option<u64>>,
    status: Option<String>,
    /// Files the backend wants watched for live reload (empty: main file only).
    watch: Vec<PathBuf>,
    /// Source-line anchors for `goto --line` and editor scroll sync.
    line_map: Vec<LineAnchor>,
}

/// Snapshot metadata, page hashes, diagnostics and watcher inputs from an open
/// backend.
fn describe<B: PagedBackend>(backend: &B, meta: Meta) -> OpenedDoc {
    let page_hashes = (0..meta.pages).map(|i| backend.page_hash(i)).collect();
    OpenedDoc {
        meta,
        page_hashes,
        status: backend.status(),
        watch: backend.watch_paths(),
        line_map: backend.line_map(),
    }
}

/// The render thread owns the document and answers open, render and search
/// requests. It is generic over the backend so the same engine can drive the
/// PDF library and Typst. The first document is opened through `open` when
/// given (Typst passes its configuration this way); reloads always go through
/// [`PagedBackend::reload`].
fn worker<B, F>(rx: Receiver<Req>, tx: Sender<Rep>, mut open: Option<F>)
where
    B: PagedBackend,
    F: FnOnce(&Path) -> Result<B> + Send,
{
    let mut backend: Option<B> = None;
    while let Ok(req) = rx.recv() {
        match req {
            Req::Open { path, gen } => {
                let result = if gen == 0 || backend.is_none() {
                    let opened = match open.take() {
                        Some(open) => open(&path),
                        None => B::open(&path),
                    };
                    opened
                        .map(|b| {
                            let doc = describe(&b, b.meta().clone());
                            backend = Some(b);
                            doc
                        })
                        .map_err(|e| format!("{e:#}"))
                } else {
                    let b = backend.as_mut().expect("checked above");
                    b.reload(&path)
                        .map(|meta| describe(b, meta))
                        .map_err(|e| format!("{e:#}"))
                };
                let _ = tx.send(Rep::Opened { gen, result });
            }
            Req::Render {
                key,
                page,
                scale,
                x0,
                y0,
                w,
                h,
                marks,
            } => {
                let start = Instant::now();
                let result = match backend.as_mut() {
                    Some(b) => b
                        .render_band(page, scale, x0, y0, w, h, &marks)
                        .and_then(|img| render_img::encode_png(&img)),
                    None => Err(anyhow::anyhow!("document is not open")),
                }
                .map_err(|e| format!("{e:#}"));
                let ms = start.elapsed().as_secs_f32() * 1000.0;
                let status = backend.as_ref().and_then(|b| b.status());
                let _ = tx.send(Rep::Tile {
                    key,
                    result,
                    ms,
                    status,
                });
            }
            Req::Search { seq, needle } => {
                let result = match backend.as_mut() {
                    Some(b) => b.search(&needle).map_err(|e| format!("{e:#}")),
                    None => Err("document is not open".to_string()),
                };
                let status = backend.as_ref().and_then(|b| b.status());
                let _ = tx.send(Rep::Searched {
                    seq,
                    result,
                    status,
                });
            }
        }
    }
}

/// Interaction options parsed from the CLI.
pub struct Options<'a> {
    /// 1-based page to open on.
    pub page: Option<usize>,
    /// Fraction of the page height to put at the top of the viewport when
    /// opening on `page` (0.0–1.0); ignored without a page.
    pub pos: Option<f32>,
    /// Phrase to tint on open.
    pub highlight: Option<&'a str>,
    /// Editor scroll-sync socket (line-addressed backends only).
    pub ipc: Option<&'a Path>,
    /// Agent control socket (`docp ctl`).
    pub control: Option<&'a Path>,
    /// Cap for the page width in cells (0 = fill the panel width).
    pub max_width: usize,
}

/// Run the PDF view (kept as the default entry point for `main`).
pub fn run(path: &Path, caps: Caps, theme: Theme, opts: Options<'_>) -> Result<()> {
    run_backend::<Pdf>(path, caps, theme, opts)
}

/// Run the paged view with any [`PagedBackend`]. Typst support (N6) calls this
/// with its own backend type; `run` is the PDF instantiation.
pub fn run_backend<B: PagedBackend + 'static>(
    path: &Path,
    caps: Caps,
    theme: Theme,
    opts: Options<'_>,
) -> Result<()> {
    run_with::<B, fn(&Path) -> Result<B>>(path, caps, theme, opts, None)
}

/// Run the paged view with any [`PagedBackend`], opening the first document
/// through `open` instead of [`PagedBackend::open`]. Typst uses this to hand
/// its configuration (font and package paths) to the render thread, which owns
/// the backend; `open` is called once on that thread and every reload goes
/// through [`PagedBackend::reload`].
pub fn run_backend_with<B, F>(
    path: &Path,
    caps: Caps,
    theme: Theme,
    opts: Options<'_>,
    open: F,
) -> Result<()>
where
    B: PagedBackend,
    F: FnOnce(&Path) -> Result<B> + Send + 'static,
{
    run_with::<B, F>(path, caps, theme, opts, Some(open))
}

fn run_with<B, F>(
    path: &Path,
    mut caps: Caps,
    theme: Theme,
    opts: Options<'_>,
    open: Option<F>,
) -> Result<()>
where
    B: PagedBackend,
    F: FnOnce(&Path) -> Result<B> + Send + 'static,
{
    crate::caps::settle(&mut caps);
    let path = std::fs::canonicalize(path).context("canonicalize")?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Open before taking over the screen so failures print normally.
    let (req_tx, req_rx) = unbounded();
    let (rep_tx, rep_rx) = unbounded();
    std::thread::Builder::new()
        .name(format!("{}-render", B::KIND))
        .spawn(move || worker::<B, F>(req_rx, rep_tx, open))
        .with_context(|| format!("spawn {} render thread", B::KIND))?;
    req_tx.send(Req::Open {
        path: path.clone(),
        gen: 0,
    })?;
    let opened = match rep_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Rep::Opened { gen: 0, result }) => result.map_err(anyhow::Error::msg)?,
        Ok(_) => bail!("unexpected reply from the {} render thread", B::KIND),
        Err(e) => bail!("{} render thread did not answer: {e}", B::KIND),
    };
    let OpenedDoc {
        meta,
        page_hashes,
        status,
        watch,
        line_map,
    } = opened;
    if meta.pages == 0 {
        bail!("{} has no pages", B::KIND);
    }

    // Both sockets feed one channel; the role tag only affects where `ready`
    // and `top` go (PDF has no editor sync, but `--ipc` still accepts commands).
    let (ipc_tx, ipc_rx) = unbounded();
    let mut servers = Vec::new();
    if let Some(sock) = opts.ipc {
        servers.push(ipc::Ipc::listen(sock, Role::Editor, ipc_tx.clone())?);
    }
    if let Some(sock) = opts.control {
        servers.push(ipc::Ipc::listen(sock, Role::Control, ipc_tx.clone())?);
    }

    let (cw, ch) = (caps.cell.0.max(1) as u32, caps.cell.1.max(1) as u32);
    let mut screen = Screen::new(caps.clone(), theme.clone());

    // Live reload: a file event for the main file or any dependency the backend
    // reported triggers a debounced reload. The match set is shared with the
    // watcher callback and replaced by `sync_watch` after every open/reload, so
    // new or removed includes are followed without restarting the watcher.
    let (fs_tx, fs_rx) = unbounded::<()>();
    let watch_files: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    let filter = watch_files.clone();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        let hit = {
            let Ok(files) = filter.lock() else { return };
            ev.paths
                .iter()
                .any(|p| files.iter().any(|watched| watches_path(watched, p)))
        };
        if hit {
            let _ = fs_tx.send(());
        }
    })?;

    let mut app = App {
        path: path.clone(),
        name,
        kind: B::KIND,
        theme,
        meta,
        page_hashes,
        backend_status: status,
        line_map,
        zoom: 0,
        x_frac: 0.0,
        cols: caps.cols,
        rows: caps.rows,
        cell: (cw, ch),
        max_width: if opts.max_width == 0 {
            0
        } else {
            opts.max_width.clamp(8, 400)
        },
        width_override: None,
        starts: Vec::new(),
        page_rows: Vec::new(),
        total: 0,
        top: 0,
        frac: 0,
        follow: false,
        tiles: HashMap::new(),
        pending: HashSet::new(),
        failed: HashSet::new(),
        visible: HashSet::new(),
        placed: HashSet::new(),
        tick: 0,
        gen: 0,
        req_tx,
        rep_rx,
        settle_until: None,
        glide: None,
        cell_dirty: false,
        edit_started: None,
        latency: None,
        last_ms: None,
        message: None,
        prompt: None,
        query: None,
        last_query: None,
        dir_forward: true,
        hits: Vec::new(),
        current_hit: None,
        search_seq: 0,
        search_pending: None,
        search_jump: true,
        hgen: 0,
        servers,
        _ipc_idle: Some(ipc_tx),
        annos: Vec::new(),
        next_anno_seq: 0,
        jump_after: None,
        emitted_top: None,
        watcher,
        watch_files,
        watch_dirs: HashSet::new(),
        out: Vec::new(),
    };
    app.layout();
    app.sync_watch(watch);
    if let Some(n) = opts.page {
        app.goto_page(n, opts.pos);
    }
    if let Some(text) = opts.highlight {
        app.set_highlights(vec![ipc::Mark::new(text)], false);
    }

    crate::screen::enter()?;
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let mut o = std::io::stdout();
        use std::io::Write;
        let _ = o.write_all(b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = o.flush();
        prev_hook(info);
    }));

    let input = Input::spawn()?;

    let result = app
        .paint(&mut screen)
        .and_then(|_| app.event_loop(&mut screen, &input, fs_rx, ipc_rx));
    app.cleanup();
    crate::screen::leave();
    result
}

/// Whether a file-watcher event path refers to the watched file `file`. The
/// watcher records the canonical spelling, but save strategies (temp file +
/// rename, symlinked directories) can report a different one, so a matching
/// file name is also accepted; a false positive only costs one extra reload.
fn watches_path(file: &Path, event: &Path) -> bool {
    file == event || (file.file_name().is_some() && file.file_name() == event.file_name())
}

/// Anchor for a 1-based source line: the first mapped line at or after `line`,
/// or the last anchor once `line` is past all mapped text. `None` when the
/// backend supplies no line map.
fn anchor_for_line(line_map: &[LineAnchor], line: usize) -> Option<LineAnchor> {
    let last = line_map.len().checked_sub(1)?;
    let idx = line_map.partition_point(|a| a.line < line);
    Some(line_map[idx.min(last)])
}

/// 1-based source line at the viewport top `(page, y in page points)` from the
/// backend's anchors: the last anchor at or above the top, or the first anchor
/// when the top is above all text. `None` when the backend supplies no map.
fn line_at_top(line_map: &[LineAnchor], page: usize, y: f32) -> Option<usize> {
    let mut best: Option<LineAnchor> = None;
    for a in line_map {
        if a.page < page || (a.page == page && a.y <= y + 0.5) {
            best = Some(*a);
        }
    }
    let anchor = best.or_else(|| line_map.first().copied())?;
    Some(anchor.line)
}

struct App {
    path: PathBuf,
    name: String,
    /// Short backend name (`PagedBackend::KIND`) for `state.kind`.
    kind: &'static str,
    theme: Theme,
    meta: Meta,
    /// Per-page content hashes from the backend (page-ordered).
    page_hashes: Vec<Option<u64>>,
    /// Backend diagnostics shown in the status line when nothing else is set.
    backend_status: Option<String>,
    /// Source-line anchors from the backend (`PagedBackend::line_map`); empty
    /// for page-only backends such as PDF.
    line_map: Vec<LineAnchor>,
    zoom: usize,
    /// Left edge of the viewport as a fraction of the page width.
    x_frac: f32,
    cols: u16,
    rows: u16,
    cell: (u32, u32),
    /// 0 means auto: fill the panel width. A non-zero value caps the page width.
    max_width: usize,
    /// Manual page width in cells (`+`/`-`); `None` follows the panel.
    width_override: Option<usize>,

    /// Layout: first row of each page, and rows per page.
    starts: Vec<usize>,
    page_rows: Vec<usize>,
    total: usize,
    top: usize,
    /// Sub-row scroll offset in pixels, `0..cell_h`; the page image is moved
    /// by this amount inside its cell with a placement crop.
    frac: u32,
    follow: bool,

    tiles: HashMap<TileKey, Tile>,
    pending: HashSet<TileKey>,
    failed: HashSet<TileKey>,
    visible: HashSet<TileKey>,
    /// Tiles that had a placement in the previous frame.
    placed: HashSet<TileKey>,
    tick: u64,

    gen: u64,
    req_tx: Sender<Req>,
    rep_rx: Receiver<Rep>,
    settle_until: Option<Instant>,
    glide: Option<Glide>,
    /// A resize arrived; the terminal cell size may have changed (font size,
    /// or the pane finally got its real layout). Re-probe when it settles.
    cell_dirty: bool,
    edit_started: Option<Instant>,
    latency: Option<Duration>,
    last_ms: Option<f32>,
    message: Option<String>,

    /// Active `/` prompt (typing) and the committed search.
    prompt: Option<Prompt>,
    query: Option<String>,
    last_query: Option<String>,
    /// Direction of the last committed search: `true` = forward (`/`).
    dir_forward: bool,
    hits: Vec<(usize, Hit)>,
    current_hit: Option<usize>,
    search_seq: u64,
    search_pending: Option<u64>,
    /// Whether a search result should move the viewport (agent `highlight`
    /// without `jump` must not scroll).
    search_jump: bool,
    /// Bumped whenever the highlights baked into tiles become stale, including
    /// agent tint changes.
    hgen: u64,

    servers: Vec<ipc::Ipc>,
    /// Keeps the event channel open when no socket was requested.
    _ipc_idle: Option<Sender<ipc::Event>>,
    /// Agent-requested tinted phrases.
    annos: Vec<Anno>,
    next_anno_seq: u64,
    /// When the first annotation's search reply lands, jump to its first hit.
    jump_after: Option<u64>,
    /// Last source line reported to an editor client (`top`), for dedupe.
    emitted_top: Option<usize>,

    /// File watcher for live reload, kept by the app for its whole lifetime.
    watcher: notify::RecommendedWatcher,
    /// Files whose change triggers a reload (shared with the watcher callback).
    watch_files: Arc<Mutex<HashSet<PathBuf>>>,
    /// Directories currently registered with `watcher`.
    watch_dirs: HashSet<PathBuf>,

    out: Vec<u8>,
}

/// A phrase the agent asked to tint, plus the matches found for it.
struct Anno {
    text: String,
    case: Case,
    color: docmodel::Rgb,
    alpha: f32,
    seq: u64,
    hits: Vec<(usize, Hit)>,
}

impl App {
    fn event_loop(
        &mut self,
        screen: &mut Screen,
        input: &Input,
        fs: Receiver<()>,
        ipc_events: Receiver<ipc::Event>,
    ) -> Result<()> {
        let reps = self.rep_rx.clone();
        let events = input.events.clone();
        let mut reload_at: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let frame = self.glide.as_ref().map(|_| now + GLIDE_FRAME);
            let deadline = [reload_at, self.settle_until, frame]
                .into_iter()
                .flatten()
                .min();
            let timeout = deadline
                .map(|d| d.saturating_duration_since(now))
                .unwrap_or(Duration::from_secs(3600));
            let mut repaint = false;
            let mut quit = false;

            select! {
                recv(events) -> ev => match ev {
                    Ok(ev) => quit |= self.on_input(screen, ev, &mut repaint),
                    Err(_) => return Ok(()),
                },
                recv(fs) -> _ => {
                    reload_at = Some(Instant::now() + DEBOUNCE);
                    self.edit_started.get_or_insert_with(Instant::now);
                },
                recv(reps) -> r => if let Ok(r) = r { repaint |= self.on_done(screen, r); },
                recv(ipc_events) -> m => if let Ok(m) = m { repaint |= self.on_ipc(m); },
                default(timeout) => {},
            }
            while let Ok(ev) = events.try_recv() {
                quit |= self.on_input(screen, ev, &mut repaint);
            }
            while fs.try_recv().is_ok() {
                reload_at = Some(Instant::now() + DEBOUNCE);
                self.edit_started.get_or_insert_with(Instant::now);
            }
            while let Ok(r) = reps.try_recv() {
                repaint |= self.on_done(screen, r);
            }
            while let Ok(m) = ipc_events.try_recv() {
                repaint |= self.on_ipc(m);
            }
            if quit {
                return Ok(());
            }

            if reload_at.is_some_and(|t| t <= Instant::now()) {
                reload_at = None;
                self.request_reload();
            }
            if self.advance_glide() {
                repaint = true;
            }
            if self.settle_until.is_some_and(|t| t <= Instant::now()) {
                self.settle_until = None;
                if self.cell_dirty {
                    self.cell_dirty = false;
                    if let Some(cell) = input.cell(Duration::from_millis(300)) {
                        if cell != (self.cell.0 as u16, self.cell.1 as u16) {
                            let (p, frac) = self.anchor();
                            self.cell = (cell.0 as u32, cell.1 as u32);
                            screen.caps.cell = cell;
                            self.clear_tiles();
                            self.layout();
                            self.restore(p, frac);
                            screen.invalidate();
                        }
                    }
                }
                repaint = true;
            }
            if repaint {
                self.paint(screen)?;
            }
        }
    }

    // ---- geometry ----

    fn view_height(&self) -> usize {
        (self.rows as usize).saturating_sub(1).max(1)
    }

    fn max_top(&self) -> usize {
        self.total.saturating_sub(self.view_height())
    }

    fn max_scroll_px(&self) -> u64 {
        self.max_top() as u64 * self.cell.1 as u64
    }

    fn scroll_px(&self) -> u64 {
        self.top as u64 * self.cell.1 as u64 + self.frac as u64
    }

    fn set_scroll_px(&mut self, px: u64) {
        let ch = self.cell.1.max(1) as u64;
        let px = px.min(self.max_scroll_px());
        self.top = (px / ch) as usize;
        self.frac = (px % ch) as u32;
    }

    /// Page-number gutter: a space, the digits, and a space. Grows with the
    /// page count so a 1000-page document never writes past the terminal edge.
    fn gutter(&self) -> usize {
        gutter_for(self.meta.pages)
    }

    /// Available page width in cells for the current panel size.
    fn panel_cols(&self) -> u16 {
        fit_cols(self.cols, self.meta.pages)
    }

    /// Width that follows the panel (optionally capped by config `max_width`).
    fn auto_cols(&self) -> u16 {
        let avail = self.panel_cols();
        if self.max_width == 0 {
            avail
        } else {
            avail
                .min(self.max_width.min(u16::MAX as usize) as u16)
                .max(8)
        }
    }

    fn page_cols(&self) -> u16 {
        match self.width_override {
            Some(w) => w
                .min(self.panel_cols() as usize)
                .max(8)
                .min(u16::MAX as usize) as u16,
            None => self.auto_cols(),
        }
    }

    /// `+`/`-` adjust the page width manually; `0` returns to panel width.
    fn adjust_width(&mut self, delta: isize, screen: &mut Screen, repaint: &mut bool) {
        let avail = self.panel_cols() as isize;
        let lo = 8.min(avail);
        let base = self.width_override.unwrap_or(self.page_cols() as usize) as isize;
        let next = (base + delta * 4).clamp(lo, avail) as usize;
        if self.width_override == Some(next) {
            return;
        }
        self.set_width_override(Some(next), screen, repaint);
        self.message = Some(format!("width {next} cols (0 = auto)"));
    }

    fn reset_width(&mut self, screen: &mut Screen, repaint: &mut bool) {
        if self.width_override.is_none() {
            return;
        }
        self.set_width_override(None, screen, repaint);
        self.message = Some(format!("width auto ({} cols)", self.auto_cols()));
    }

    fn set_width_override(
        &mut self,
        width: Option<usize>,
        screen: &mut Screen,
        repaint: &mut bool,
    ) {
        let (p, frac) = self.anchor();
        self.glide = None;
        self.width_override = width;
        self.clamp_x();
        self.clear_tiles();
        self.layout();
        self.restore(p, frac);
        screen.invalidate();
        *repaint = true;
    }

    fn px_w(&self) -> u32 {
        self.page_cols() as u32 * self.cell.0.max(1)
    }

    fn scale_of(&self, page: usize) -> f32 {
        let (w, _) = self.meta.sizes[page];
        page_scale(w, self.px_w(), ZOOMS[self.zoom])
    }

    /// Device-pixel x of the page under the left edge of the viewport.
    /// Every page is normalised to `px_w * zoom` pixels wide, so this does
    /// not depend on the page's own width.
    fn x_off(&self) -> u32 {
        let full = self.px_w() as f32 * ZOOMS[self.zoom];
        (self.x_frac * full).round().max(0.0) as u32
    }

    fn max_x_frac(&self) -> f32 {
        (1.0 - 1.0 / ZOOMS[self.zoom]).max(0.0)
    }

    fn clamp_x(&mut self) {
        self.x_frac = self.x_frac.clamp(0.0, self.max_x_frac());
    }

    fn tiles_in_page(&self, page: usize) -> usize {
        self.page_rows[page].div_ceil(TILE_ROWS)
    }

    fn tile_rows(&self, page: usize, idx: usize) -> usize {
        self.page_rows[page]
            .saturating_sub(idx * TILE_ROWS)
            .min(TILE_ROWS)
    }

    fn tile_key(&self, page: usize, row_in_page: usize) -> TileKey {
        let hash = self.page_hashes.get(page).copied().flatten();
        let (gen, page_hash) = tile_version(self.gen, hash);
        TileKey {
            page: page as u32,
            idx: (row_in_page / TILE_ROWS) as u32,
            px_w: self.px_w(),
            cell_h: self.cell.1,
            x: self.x_off(),
            gen,
            page_hash,
            hgen: self.hgen,
        }
    }

    fn layout(&mut self) {
        let g = PageGeometry::build(
            &self.meta.sizes,
            self.px_w(),
            self.cell.1,
            ZOOMS[self.zoom],
        );
        self.starts = g.starts;
        self.page_rows = g.page_rows;
        self.total = g.total;
    }

    fn page_at(&self, row: usize) -> usize {
        match self.starts.binary_search(&row) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    /// `(page, row within page)` when `row` lands on a page (not the gap).
    fn page_row(&self, row: usize) -> Option<(usize, usize)> {
        let p = self.page_at(row);
        let r = row.checked_sub(self.starts[p])?;
        (r < self.page_rows[p]).then_some((p, r))
    }

    /// Anchor as `(page, fraction of page height)`, stable across zoom and
    /// reload (page sizes may change when a document is rebuilt).
    fn anchor(&self) -> (usize, f32) {
        let p = self.page_at(self.top);
        let scale = self.scale_of(p).max(0.01);
        let in_page =
            self.top.saturating_sub(self.starts[p]) as f32 * self.cell.1 as f32 + self.frac as f32;
        let off_pt = in_page / scale;
        (p, (off_pt / self.meta.sizes[p].1).clamp(0.0, 1.0))
    }

    fn restore(&mut self, page: usize, frac: f32) {
        let p = page.min(self.meta.pages - 1);
        let y_pt = frac * self.meta.sizes[p].1;
        let in_page = (y_pt * self.scale_of(p)).round().max(0.0) as u64;
        let px = self.starts[p] as u64 * self.cell.1 as u64 + in_page;
        self.set_scroll_px(px);
    }

    // ---- input ----

    fn on_input(&mut self, screen: &mut Screen, ev: Event, repaint: &mut bool) -> bool {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(screen, k, repaint),
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollDown => self.scroll(3, true, repaint),
                    MouseEventKind::ScrollUp => self.scroll(-3, true, repaint),
                    MouseEventKind::ScrollLeft => {
                        let step = self.page_cols() as isize / 4;
                        self.pan(-step, repaint);
                    }
                    MouseEventKind::ScrollRight => {
                        let step = self.page_cols() as isize / 4;
                        self.pan(step, repaint);
                    }
                    _ => {}
                }
                false
            }
            Event::Resize(..) => {
                self.glide = None;
                let (p, frac) = self.anchor();
                screen.resize();
                self.cols = screen.caps.cols;
                self.rows = screen.caps.rows;
                self.cell = (
                    screen.caps.cell.0.max(1) as u32,
                    screen.caps.cell.1.max(1) as u32,
                );
                self.clamp_x();
                self.clear_tiles();
                self.layout();
                self.restore(p, frac);
                self.settle_until = Some(Instant::now() + SETTLE);
                self.cell_dirty = true;
                screen.invalidate();
                *repaint = true;
                false
            }
            _ => false,
        }
    }

    fn key(&mut self, screen: &mut Screen, k: KeyEvent, repaint: &mut bool) -> bool {
        if self.prompt.is_some() {
            return self.prompt_key(k, repaint);
        }
        if let Some(path) = std::env::var_os("DOCP_TRACE") {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(f, "key {:?} mods={:?}", k.code, k.modifiers);
            }
        }
        let page = self.view_height() as isize;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            // `q` always quits; Esc first backs out of an active search so
            // its highlight can be dismissed without leaving.
            KeyCode::Char('q') => return true,
            KeyCode::Esc => {
                if self.query.is_some() || !self.annos.is_empty() {
                    self.clear_search();
                    self.annos.clear();
                    self.hgen += 1;
                    *repaint = true;
                } else {
                    return true;
                }
            }
            KeyCode::Char('/') => {
                self.prompt = Some(Prompt::new(true));
                *repaint = true;
            }
            KeyCode::Char('?') => {
                self.prompt = Some(Prompt::new(false));
                *repaint = true;
            }
            KeyCode::Char('n') if self.query.is_some() => {
                self.advance_hit(self.dir_forward);
                *repaint = true;
            }
            KeyCode::Char('N') if self.query.is_some() => {
                self.advance_hit(!self.dir_forward);
                *repaint = true;
            }
            KeyCode::Char('c') if ctrl => return true,
            // Option+J/K: terminals without the kitty keyboard protocol report
            // the composed macOS (US) characters with no modifier, so match
            // those as well as a proper Alt+j/k.
            KeyCode::Char('∆') => self.scroll(FAST_STEP, false, repaint),
            KeyCode::Char('˚') => self.scroll(-FAST_STEP, false, repaint),
            KeyCode::Char('j') if alt => self.scroll(FAST_STEP, false, repaint),
            KeyCode::Char('k') if alt => self.scroll(-FAST_STEP, false, repaint),
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Enter => self.scroll(1, true, repaint),
            KeyCode::Char('k') | KeyCode::Up => self.scroll(-1, true, repaint),
            KeyCode::Char('d') => self.scroll(page / 2, false, repaint),
            KeyCode::Char('u') => self.scroll(-(page / 2), false, repaint),
            KeyCode::Char('f') if ctrl => self.scroll(page - 2, false, repaint),
            KeyCode::Char('b') if ctrl => self.scroll(-(page - 2), false, repaint),
            KeyCode::Char(' ') | KeyCode::PageDown => self.scroll(page - 2, false, repaint),
            KeyCode::Char('b') | KeyCode::PageUp => self.scroll(-(page - 2), false, repaint),
            KeyCode::Char('g') | KeyCode::Home => {
                self.glide = None;
                self.set_scroll_px(0);
                self.follow = false;
                *repaint = true;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.glide = None;
                let max = self.max_scroll_px();
                self.set_scroll_px(max);
                self.follow = true;
                *repaint = true;
            }
            KeyCode::Char('h') | KeyCode::Left => {
                let step = self.page_cols() as isize / 4;
                self.pan(-step, repaint);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let step = self.page_cols() as isize / 4;
                self.pan(step, repaint);
            }
            KeyCode::Char('n') | KeyCode::Char(']') => self.turn_page(1, repaint),
            KeyCode::Char('p') | KeyCode::Char('[') => self.turn_page(-1, repaint),
            KeyCode::Char('z') => self.zoom_by(1, screen, repaint),
            KeyCode::Char('Z') => self.zoom_by(-1, screen, repaint),
            KeyCode::Char('+') | KeyCode::Char('=') => self.adjust_width(1, screen, repaint),
            KeyCode::Char('-') | KeyCode::Char('_') => self.adjust_width(-1, screen, repaint),
            KeyCode::Char('0') => self.reset_width(screen, repaint),
            KeyCode::Char(c @ '1'..='9') => {
                let d = c as usize - '0' as usize;
                let p = (self.meta.pages * d / 10).min(self.meta.pages - 1);
                self.glide = None;
                let px = self.starts[p] as u64 * self.cell.1 as u64;
                self.set_scroll_px(px);
                self.follow = false;
                *repaint = true;
            }
            KeyCode::Char('r') if ctrl => {
                screen.invalidate();
                *repaint = true;
            }
            KeyCode::Char('r') => self.request_reload(),
            _ => {}
        }
        false
    }

    // ---- search ----

    fn prompt_key(&mut self, k: KeyEvent, repaint: &mut bool) -> bool {
        let Some(prompt) = self.prompt.as_mut() else {
            return false;
        };
        match prompt.key(k) {
            Step::Continue => *repaint = true,
            Step::Cancel => {
                self.prompt = None;
                *repaint = true;
            }
            Step::Submit(buf) => {
                let forward = prompt.forward;
                self.prompt = None;
                match buf.or_else(|| self.last_query.clone()) {
                    Some(needle) => self.start_search(needle, forward, true),
                    None => self.message = Some("no previous search".into()),
                }
                *repaint = true;
            }
        }
        false
    }

    /// The viewport top as `(page, y in page points)`.
    fn top_pos(&self) -> (usize, f32) {
        let p = self.page_at(self.top);
        let scale = self.scale_of(p).max(0.01);
        let in_page =
            self.top.saturating_sub(self.starts[p]) as f32 * self.cell.1 as f32 + self.frac as f32;
        (p, in_page / scale)
    }

    fn start_search(&mut self, needle: String, forward: bool, jump: bool) {
        self.last_query = Some(needle.clone());
        self.dir_forward = forward;
        self.search_jump = jump;
        self.query = Some(needle.clone());
        self.hits.clear();
        self.current_hit = None;
        self.search_seq += 1;
        self.search_pending = Some(self.search_seq);
        self.hgen += 1;
        self.message = Some(format!("searching {needle} …"));
        let _ = self.req_tx.send(Req::Search {
            seq: self.search_seq,
            needle,
        });
    }

    fn clear_search(&mut self) {
        self.query = None;
        self.hits.clear();
        self.current_hit = None;
        self.search_pending = None;
        self.hgen += 1;
        self.message = None;
    }

    /// Move to the next hit in `forward` direction (wrapping), jumping there.
    fn advance_hit(&mut self, forward: bool) {
        if self.hits.is_empty() {
            return;
        }
        let n = self.hits.len();
        let next = match self.current_hit {
            Some(cur) => {
                if forward {
                    (cur + 1) % n
                } else {
                    (cur + n - 1) % n
                }
            }
            None => {
                let pos = self.top_pos();
                let key = |h: &(usize, Hit)| (h.0, h.1.y0);
                let found = if forward {
                    self.hits.iter().position(|h| key(h) >= pos).unwrap_or(0)
                } else {
                    self.hits
                        .iter()
                        .rposition(|h| key(h) <= pos)
                        .unwrap_or(n - 1)
                };
                found
            }
        };
        let wrapped = match self.current_hit {
            Some(cur) => {
                if forward {
                    next == 0 && cur == n - 1
                } else {
                    next == n - 1 && cur == 0
                }
            }
            None => false,
        };
        self.current_hit = Some(next);
        self.hgen += 1;
        self.jump_to_hit(next);
        if wrapped {
            self.message = Some(if forward {
                "search hit bottom, continuing at top".into()
            } else {
                "search hit top, continuing at bottom".into()
            });
        } else {
            self.message = None;
        }
    }

    fn jump_to_hit(&mut self, idx: usize) {
        let Some((page, hit)) = self.hits.get(idx).copied() else {
            return;
        };
        self.jump_to(page, hit);
    }

    fn jump_to(&mut self, page: usize, hit: Hit) {
        let ch = self.cell.1.max(1) as u64;
        let scale = self.scale_of(page);
        let y_px = (hit.y0.max(0.0) * scale).round().max(0.0) as u64;
        let lead = self.view_height() as u64 * ch / 3;
        let page_px = self.starts[page] as u64 * ch;
        self.glide = None;
        self.follow = false;
        self.set_scroll_px(page_px.saturating_add(y_px).saturating_sub(lead));

        // A zoomed page may show only a slice horizontally; bring the hit
        // into view instead of leaving the jump vertically correct but
        // visually empty.
        let full = self.px_w() as f32 * ZOOMS[self.zoom];
        let margin = self.cell.0 as f32 * 2.0;
        let hx0 = hit.x0 * scale;
        let hx1 = hit.x1 * scale;
        let view_x0 = self.x_frac * full;
        let view_x1 = view_x0 + self.px_w() as f32;
        if hx0 < view_x0 + margin || hx1 > view_x1 - margin {
            self.x_frac = ((hx0 + hx1) / 2.0 - self.px_w() as f32 / 2.0) / full.max(1.0);
            self.clamp_x();
        }
    }

    // ---- agent control ----

    fn server(&self, role: Role) -> Option<&ipc::Ipc> {
        self.servers.iter().find(|s| s.role() == role)
    }

    fn on_ipc(&mut self, ev: ipc::Event) -> bool {
        match ev {
            ipc::Event::Connected { id, role } => {
                if let Some(server) = self.server(role) {
                    server.send_ready(id);
                }
                if role == Role::Editor && !self.line_map.is_empty() {
                    // A fresh editor session has not agreed on a position yet;
                    // repaint so it receives the current top line.
                    self.emitted_top = None;
                    return true;
                }
                false
            }
            ipc::Event::Command { id, role, cmd } => self.on_command(id, role, cmd),
            ipc::Event::Disconnected { .. } => false,
        }
    }

    fn on_command(&mut self, id: ipc::ClientId, role: Role, cmd: Command) -> bool {
        match cmd {
            Command::Goto(Goto::Page { page, pos }) => {
                self.goto_page(page, pos);
                let ack = serde_json::json!({
                    "page": self.page_at(self.top) + 1,
                    "pages": self.meta.pages,
                });
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "goto", ack);
                }
                true
            }
            Command::Goto(Goto::Line { line }) => {
                // Only line-addressed backends (Typst) map source lines; PDF
                // still answers with the error below.
                if let Some((page, landed)) = self.goto_line(line) {
                    let ack = serde_json::json!({
                        "line": landed,
                        "page": page + 1,
                        "pages": self.meta.pages,
                    });
                    if let Some(server) = self.server(role) {
                        server.send_ack(id, "goto", ack);
                    }
                    return true;
                }
                if let Some(server) = self.server(role) {
                    server.send_error(
                        id,
                        "goto line is only supported for Markdown and Typst documents; use goto page",
                    );
                }
                false
            }
            Command::Highlight { marks, jump } => {
                let n = marks.len();
                self.set_highlights(marks, jump);
                if let Some(server) = self.server(role) {
                    server.send_ack(
                        id,
                        "highlight",
                        serde_json::json!({"marks": n, "case": "insensitive"}),
                    );
                }
                true
            }
            Command::Clear => {
                let had = self.query.is_some() || !self.annos.is_empty();
                self.clear_search();
                self.annos.clear();
                self.jump_after = None;
                self.hgen += 1;
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "clear", serde_json::json!({}));
                }
                had
            }
            Command::State => {
                let state = self.state();
                if let Some(server) = self.server(role) {
                    server.send_state(id, state);
                }
                false
            }
            Command::Reload => {
                self.request_reload();
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "reload", serde_json::json!({}));
                }
                false
            }
            Command::Sync { line } => {
                // Editor scroll sync: line-addressed backends follow it; page
                // backends (PDF) ignore it, as before.
                if role == Role::Editor && self.goto_line(line).is_some() {
                    // The editor drove this scroll; never echo it back.
                    self.emitted_top = self.top_line();
                    true
                } else {
                    false
                }
            }
            Command::Close => {
                if role == Role::Editor {
                    if let Some(server) = self.server(role) {
                        server.disconnect(id);
                    }
                }
                false
            }
        }
    }

    /// Put `page` (1-based) at the top, optionally `pos` of the way down it.
    fn goto_page(&mut self, page: usize, pos: Option<f32>) {
        if self.meta.pages == 0 {
            return;
        }
        let p = page.saturating_sub(1).min(self.meta.pages - 1);
        let frac = pos.unwrap_or(0.0).clamp(0.0, 1.0);
        self.glide = None;
        self.follow = false;
        let y_pt = frac * self.meta.sizes[p].1;
        let in_page = (y_pt * self.scale_of(p)).round().max(0.0) as u64;
        let px = self.starts[p] as u64 * self.cell.1 as u64 + in_page;
        self.set_scroll_px(px);
    }

    // ---- line addressing (Typst) ----

    /// Anchor for a 1-based source line: the first mapped line at or after
    /// `line`, or the last anchor once `line` is past all mapped text. `None`
    /// when the backend has no line map.
    fn anchor_for_line(&self, line: usize) -> Option<LineAnchor> {
        anchor_for_line(&self.line_map, line)
    }

    /// Scroll to `line` through the backend's line map. Returns the 0-based
    /// page landed on and the resolved 1-based source line.
    fn goto_line(&mut self, line: usize) -> Option<(usize, usize)> {
        let anchor = self.anchor_for_line(line)?;
        let page_h = self.meta.sizes.get(anchor.page)?.1.max(1.0);
        // Land a little above the line so it is not flush with the top edge.
        let frac = (anchor.y / page_h - 0.05).clamp(0.0, 1.0);
        self.goto_page(anchor.page + 1, Some(frac));
        Some((anchor.page, anchor.line))
    }

    /// 1-based source line at the top of the viewport, when the backend maps
    /// source lines.
    fn top_line(&self) -> Option<usize> {
        let (page, y) = self.top_pos();
        line_at_top(&self.line_map, page, y)
    }

    fn set_highlights(&mut self, marks: Vec<ipc::Mark>, jump: bool) {
        let accent = self.theme.accent();
        self.annos.clear();
        self.jump_after = None;
        let mut first = None;
        for m in marks {
            self.next_anno_seq += 1;
            let seq = self.next_anno_seq;
            first.get_or_insert(seq);
            // PDF text search is case-insensitive in MuPDF; `case` is accepted
            // for protocol symmetry and reported back in the ack.
            let _ = m.case;
            self.annos.push(Anno {
                color: m.tint(accent),
                text: m.text.clone(),
                case: m.case,
                alpha: m.alpha,
                seq,
                hits: Vec::new(),
            });
            let _ = self.req_tx.send(Req::Search {
                seq,
                needle: m.text,
            });
        }
        if jump {
            self.jump_after = first;
        }
        self.hgen += 1;
    }

    fn state(&self) -> serde_json::Value {
        let p = self.page_at(self.top);
        let (_, frac) = self.anchor();
        let mut state = serde_json::json!({
            "v": ipc::V,
            "type": "state",
            "kind": self.kind,
            "file": self.path.display().to_string(),
            "page": p + 1,
            "pages": self.meta.pages,
            "pos": frac,
            "top_row": self.top + 1,
            "view": self.view_height(),
            "zoom": ZOOMS[self.zoom],
            "query": self.query.clone(),
            "hits": self.hits.len(),
            "current": self.current_hit.map(|i| i + 1),
            "highlights": self.annos.iter().map(|a| serde_json::json!({
                "text": a.text,
                "color": a.color.hex(),
                "alpha": a.alpha,
                "hits": a.hits.len(),
            })).collect::<Vec<_>>(),
        });
        // Line-addressed backends (Typst) report the top source line too.
        if let Some(line) = self.top_line() {
            state["line"] = serde_json::json!(line);
        }
        state
    }

    /// Marks to bake into a tile: agent tints first, then the search highlight
    /// so a query stays on top of the wash.
    fn marks_on(&self, page: usize) -> Vec<Mark> {
        let mut out = Vec::new();
        for a in &self.annos {
            for (p, h) in &a.hits {
                if *p == page {
                    out.push(Mark::tint(*h, [a.color.0, a.color.1, a.color.2], a.alpha));
                }
            }
        }
        for (i, (p, h)) in self.hits.iter().enumerate() {
            if *p == page {
                out.push(Mark::search(*h, Some(i) == self.current_hit));
            }
        }
        out
    }

    fn scroll(&mut self, by: isize, animate: bool, repaint: &mut bool) {
        let ch = self.cell.1 as i64;
        let max = self.max_scroll_px() as i64;
        // Retarget from the pending destination so repeated keys accumulate
        // instead of restarting the glide on every press.
        let base = self
            .glide
            .as_ref()
            .map(|g| g.to.round() as i64)
            .unwrap_or(self.scroll_px() as i64);
        let target = (base + by as i64 * ch).clamp(0, max);
        if target == base && self.glide.is_none() {
            return;
        }
        self.follow = target == max && by > 0;
        let target_row = (target as u64 / ch as u64) as usize;
        if animate && by.unsigned_abs() <= GLIDE_MAX_ROWS && self.tiles_ready(target_row) {
            let from = self.scroll_px() as f64;
            let ms = (by.unsigned_abs() as u64 * GLIDE_MS_PER_ROW).clamp(60, 240);
            self.glide = Some(Glide {
                from,
                to: target as f64,
                started: Instant::now(),
                dur: Duration::from_millis(ms),
            });
        } else {
            self.glide = None;
            self.set_scroll_px(target as u64);
        }
        *repaint = true;
    }

    /// Step the scroll animation. Returns true when the view changed.
    fn advance_glide(&mut self) -> bool {
        let Some(g) = &self.glide else {
            return false;
        };
        let t = (g.started.elapsed().as_secs_f32() / g.dur.as_secs_f32()).clamp(0.0, 1.0);
        // Linear keeps the steps evenly spaced; ease-out front-loads a short
        // glide into one frame, which reads as a jump.
        let px = if t >= 1.0 {
            g.to.round() as u64
        } else {
            (g.from + (g.to - g.from) * t as f64).round() as u64
        };
        let before = self.scroll_px();
        self.set_scroll_px(px);
        if t >= 1.0 {
            self.glide = None;
        }
        let after = self.scroll_px();
        if after != before {
            if let Some(path) = std::env::var_os("DOCP_TRACE") {
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = writeln!(f, "glide px={after} row={} frac={}", self.top, self.frac);
                }
            }
        }
        after != before || t >= 1.0
    }

    /// Are all tiles for the viewport at `target` already in the cache?
    fn tiles_ready(&self, target: usize) -> bool {
        let body = self.view_height();
        let end = (target + body).min(self.total);
        if end <= target {
            return true;
        }
        let first = self.page_at(target);
        let last = self.page_at(end - 1);
        for p in first..=last {
            let ps = self.starts[p];
            let pe = ps + self.page_rows[p];
            let lo = target.max(ps);
            let hi = end.min(pe);
            if lo >= hi {
                continue;
            }
            let r0 = lo - ps;
            let r1 = hi - ps;
            for idx in (r0 / TILE_ROWS)..=(r1 - 1) / TILE_ROWS {
                let key = self.tile_key(p, idx * TILE_ROWS);
                if !self.tiles.contains_key(&key) {
                    return false;
                }
            }
        }
        true
    }

    fn turn_page(&mut self, by: isize, repaint: &mut bool) {
        self.glide = None;
        let p = self.page_at(self.top) as isize + by;
        let p = p.clamp(0, self.meta.pages as isize - 1) as usize;
        let px = self.starts[p] as u64 * self.cell.1 as u64;
        if px != self.scroll_px() {
            self.set_scroll_px(px);
            self.follow = false;
            *repaint = true;
        }
    }

    fn pan(&mut self, cols: isize, repaint: &mut bool) {
        if self.max_x_frac() <= 0.0 {
            return;
        }
        let px = cols as f32 * self.cell.0 as f32;
        let full = self.px_w() as f32 * ZOOMS[self.zoom];
        self.x_frac += px / full.max(1.0);
        self.clamp_x();
        *repaint = true;
    }

    fn zoom_by(&mut self, by: isize, screen: &mut Screen, repaint: &mut bool) {
        let zoom = (self.zoom as isize + by).clamp(0, ZOOMS.len() as isize - 1) as usize;
        if zoom == self.zoom {
            return;
        }
        let (p, frac) = self.anchor();
        self.glide = None;
        let center = self.x_frac + 0.5 / ZOOMS[self.zoom];
        self.zoom = zoom;
        self.x_frac = center - 0.5 / ZOOMS[self.zoom];
        self.clamp_x();
        self.clear_tiles();
        self.layout();
        self.restore(p, frac);
        screen.invalidate();
        *repaint = true;
    }

    // ---- rendering ----

    fn request(&mut self, page: usize, idx: usize) {
        if page >= self.meta.pages || idx >= self.tiles_in_page(page) {
            return;
        }
        let key = self.tile_key(page, idx * TILE_ROWS);
        if self.tiles.contains_key(&key)
            || self.pending.contains(&key)
            || self.failed.contains(&key)
        {
            return;
        }
        // One extra row at the bottom so a placement can crop a window
        // shifted down by up to a full cell without running out of image.
        let ch = self.cell.1;
        let rows = self.tile_rows(page, idx);
        let h = rows as u32 * ch + ch;
        let y0 = idx as u32 * TILE_ROWS as u32 * ch;
        self.pending.insert(key);
        let _ = self.req_tx.send(Req::Render {
            key,
            page,
            scale: self.scale_of(page),
            x0: key.x,
            y0,
            w: self.px_w(),
            h,
            marks: self.marks_on(page),
        });
    }

    /// Queue the tiles needed for the current viewport, then a light prefetch.
    fn ensure(&mut self) {
        if self.settle_until.is_some() {
            return;
        }
        let body = self.view_height();
        let top = self.top;
        let end = (top + body).min(self.total);
        if end <= top {
            return;
        }
        let first = self.page_at(top);
        let last = self.page_at(end - 1);
        let mut segs = Vec::new();
        for p in first..=last {
            let ps = self.starts[p];
            let pe = ps + self.page_rows[p];
            let lo = top.max(ps);
            let hi = end.min(pe);
            if lo < hi {
                segs.push((p, lo - ps, hi - ps));
            }
        }
        for &(p, r0, r1) in &segs {
            for idx in (r0 / TILE_ROWS)..=(r1 - 1) / TILE_ROWS {
                self.request(p, idx);
            }
        }

        // One tile each side keeps a slow scroll from showing blanks.
        for &(p, r0, r1) in &segs {
            if r0 >= TILE_ROWS {
                self.request(p, r0 / TILE_ROWS - 1);
            }
            let last_idx = (r1 - 1) / TILE_ROWS;
            self.request(p, last_idx + 1);
            self.request(p, last_idx + 2);
        }

        // Adjacent pages: the next page turn should hit the cache. Skip at
        // deep zoom where a prefetched tile is expensive.
        if ZOOMS[self.zoom] <= 2.0 && self.pending.is_empty() {
            if first > 0 {
                let p = first - 1;
                self.request(p, self.tiles_in_page(p).saturating_sub(1));
            }
            if last + 1 < self.meta.pages {
                self.request(last + 1, 0);
            }
        }
    }

    fn valid(&self, key: TileKey) -> bool {
        let page = key.page as usize;
        page < self.meta.pages
            && (key.idx as usize) < self.tiles_in_page(page)
            && tile_key_current(&key, &self.tile_key(page, key.idx as usize * TILE_ROWS))
    }

    fn on_done(&mut self, screen: &mut Screen, rep: Rep) -> bool {
        match rep {
            Rep::Opened { gen, result } => {
                if gen != self.gen {
                    return false;
                }
                match result {
                    Ok(doc) if doc.meta.pages > 0 => {
                        let OpenedDoc {
                            meta,
                            page_hashes,
                            status,
                            watch,
                            line_map,
                        } = doc;
                        let (p, frac) = self.anchor();
                        self.glide = None;
                        self.meta = meta;
                        self.page_hashes = page_hashes;
                        self.backend_status = status;
                        self.line_map = line_map;
                        self.sync_watch(watch);
                        self.layout();
                        self.restore(p, frac);
                        self.latency = self.edit_started.take().map(|t| t.elapsed());
                        self.message = None;
                        if let Some(needle) = self.query.clone() {
                            // The old hits belonged to the old document.
                            self.start_search(needle, self.dir_forward, self.search_jump);
                        }
                        // Annotations too: new seqs so stale replies are dropped.
                        let marks = std::mem::take(&mut self.annos);
                        if !marks.is_empty() {
                            let marks = marks
                                .into_iter()
                                .map(|a| ipc::Mark {
                                    text: a.text,
                                    case: a.case,
                                    color: Some(a.color),
                                    alpha: a.alpha,
                                })
                                .collect();
                            self.set_highlights(marks, false);
                        }
                        // Drop tiles the new document invalidated; content-hashed
                        // pages that did not change keep their cache entries.
                        self.prune_tiles();
                        screen.invalidate();
                        true
                    }
                    Ok(_) => {
                        self.message = Some(format!("{} has no pages", self.kind));
                        false
                    }
                    Err(e) => {
                        self.message = Some(e);
                        false
                    }
                }
            }
            Rep::Tile {
                key,
                result,
                ms,
                status,
            } => {
                self.pending.remove(&key);
                self.backend_status = status;
                if !self.valid(key) {
                    return false;
                }
                self.last_ms = Some(ms);
                match result {
                    Ok(png) => {
                        if let Some(dir) = std::env::var_os("DOCP_DUMP_RASTER") {
                            let _ = std::fs::write(
                                std::path::Path::new(&dir).join(format!(
                                    "{}-p{}-t{}-x{}-{}.png",
                                    self.kind,
                                    key.page + 1,
                                    key.idx,
                                    key.x,
                                    key.px_w
                                )),
                                &png,
                            );
                        }
                        let page = key.page as usize;
                        let idx = key.idx as usize;
                        let rows = self.tile_rows(page, idx);
                        let cols = self.page_cols();
                        let id = kgp::alloc_id();
                        kgp::transmit_only(&mut self.out, id, &png);
                        let img_h = (rows as u64 + 1) * self.cell.1 as u64;
                        let px = self.px_w() as u64 * img_h;
                        self.tiles.insert(
                            key,
                            Tile {
                                id,
                                cols,
                                used: self.tick,
                                px,
                            },
                        );
                        self.evict();
                        true
                    }
                    Err(e) => {
                        self.failed.insert(key);
                        self.message = Some(e);
                        true
                    }
                }
            }
            Rep::Searched {
                seq,
                result,
                status,
            } => {
                self.backend_status = status;
                if self.search_pending == Some(seq) {
                    self.search_pending = None;
                    match result {
                        Ok(hits) => {
                            self.hits = hits;
                            self.current_hit = None;
                            self.hgen += 1;
                            if self.hits.is_empty() {
                                let q = self.query.as_deref().unwrap_or("").to_string();
                                self.message = Some(format!("pattern not found: {q}"));
                            } else if self.search_jump {
                                self.advance_hit(self.dir_forward);
                            }
                            true
                        }
                        Err(e) => {
                            self.message = Some(e);
                            true
                        }
                    }
                } else {
                    let Some(i) = self.annos.iter().position(|a| a.seq == seq) else {
                        return false;
                    };
                    match result {
                        Ok(hits) => {
                            self.annos[i].hits = hits;
                            self.hgen += 1;
                            if self.jump_after == Some(seq) {
                                self.jump_after = None;
                                if let Some((page, hit)) = self.annos[i].hits.first().copied() {
                                    self.jump_to(page, hit);
                                }
                            }
                            true
                        }
                        Err(e) => {
                            self.message = Some(e);
                            true
                        }
                    }
                }
            }
        }
    }

    fn evict(&mut self) {
        for key in evicted_tiles(&self.tiles, &self.visible, CACHE_TILES, CACHE_PIXELS) {
            if let Some(t) = self.tiles.remove(&key) {
                kgp::delete(&mut self.out, t.id);
            }
        }
    }

    fn clear_tiles(&mut self) {
        for (_, t) in self.tiles.drain() {
            kgp::delete(&mut self.out, t.id);
        }
        self.pending.clear();
        self.failed.clear();
        self.visible.clear();
        self.placed.clear();
    }

    /// Drop cached tiles and in-flight requests invalid under the current
    /// metadata/page hashes. Tiles for content-hashed pages that did not
    /// change keep their cache entry (and terminal image) across a reload.
    fn prune_tiles(&mut self) {
        let stale: Vec<TileKey> = self
            .tiles
            .keys()
            .copied()
            .filter(|k| !self.valid(*k))
            .collect();
        for key in stale {
            if let Some(t) = self.tiles.remove(&key) {
                kgp::delete(&mut self.out, t.id);
            }
        }
        let stale_pending: Vec<TileKey> = self
            .pending
            .iter()
            .copied()
            .filter(|k| !self.valid(*k))
            .collect();
        for key in stale_pending {
            self.pending.remove(&key);
        }
        let stale_failed: Vec<TileKey> = self
            .failed
            .iter()
            .copied()
            .filter(|k| !self.valid(*k))
            .collect();
        for key in stale_failed {
            self.failed.remove(&key);
        }    }

    // ---- watch ----

    /// Keep the file watcher pointed at the main file plus the backend's current
    /// dependencies: unwatch directories no longer needed, watch new ones and
    /// swap the shared match set so the next event reflects the new document.
    fn sync_watch(&mut self, deps: Vec<PathBuf>) {
        let files: HashSet<PathBuf> = std::iter::once(self.path.clone())
            .chain(deps)
            .collect();
        let dirs: HashSet<PathBuf> = files
            .iter()
            .map(|p| {
                p.parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."))
            })
            .collect();
        for dir in self.watch_dirs.difference(&dirs) {
            let _ = self.watcher.unwatch(dir);
        }
        for dir in dirs.difference(&self.watch_dirs) {
            // A dependency in an unreadable directory must not take the
            // watcher down; the main file's directory is watched like the
            // others and its open already proved readable.
            let _ = self.watcher.watch(dir, notify::RecursiveMode::NonRecursive);
        }
        self.watch_dirs = dirs;
        if let Ok(mut guard) = self.watch_files.lock() {
            *guard = files;
        }
    }

    fn request_reload(&mut self) {
        self.gen += 1;
        let _ = self.req_tx.send(Req::Open {
            path: self.path.clone(),
            gen: self.gen,
        });
    }

    // ---- painting ----

    fn paint(&mut self, screen: &mut Screen) -> Result<()> {
        self.top = self.top.min(self.max_top());
        self.ensure();
        let body = self.view_height();
        let ch = self.cell.1;
        let frac = self.frac;
        let gutter = self.gutter();
        let px_w = self.px_w();
        let mut rows = Vec::with_capacity(body);
        let mut tick = self.tick;

        // The image cells are blank; placements (below) draw the page over
        // them. Keeping them blank means a sub-cell scroll changes no text at
        // all — only the placement crops — so frames are tiny.
        for y in 0..body {
            let row = self.top + y;
            let mut s = String::from("\x1b[0m");
            if let Some((p, r)) = self.page_row(row) {
                if r == 0 {
                    let mut a = String::new();
                    docmodel::sgr(
                        &mut a,
                        &Attrs {
                            fg: Some(self.theme.muted()),
                            ..Default::default()
                        },
                    );
                    s.push_str(&a);
                    s.push_str(&format!("{:>width$} ", p + 1, width = self.gutter() - 1));
                    s.push_str("\x1b[0m");
                } else {
                    s.push_str(&" ".repeat(self.gutter()));
                }
                s.push_str(&" ".repeat(self.page_cols() as usize));
            }
            rows.push(s);
        }

        // Place every visible tile, cropped by `frac`. Re-using the same
        // (image id, placement id) replaces the placement in place.
        let end = (self.top + body).min(self.total);
        let mut now = HashSet::new();
        if end > self.top {
            let first = self.page_at(self.top);
            let last = self.page_at(end - 1);
            for p in first..=last {
                let ps = self.starts[p];
                for idx in 0..self.tiles_in_page(p) {
                    let ts = ps + idx * TILE_ROWS;
                    let te = ts + self.tile_rows(p, idx);
                    let lo = ts.max(self.top);
                    let hi = te.min(end);
                    if lo >= hi {
                        continue;
                    }
                    let key = self.tile_key(p, idx * TILE_ROWS);
                    let Some(t) = self.tiles.get_mut(&key) else {
                        continue;
                    };
                    tick += 1;
                    t.used = tick;
                    now.insert(key);
                    let skip = lo - ts;
                    let vis_rows = hi - lo;
                    let src_y = skip as u32 * ch + frac;
                    let src_h = vis_rows as u32 * ch;
                    let screen_row = lo - self.top;
                    let id = t.id;
                    let cols = t.cols;
                    self.out.extend_from_slice(
                        format!("\x1b[{};{}H", screen_row + 1, gutter + 1).as_bytes(),
                    );
                    kgp::place(
                        &mut self.out,
                        id,
                        PLACEMENT,
                        cols,
                        vis_rows as u16,
                        px_w,
                        src_y,
                        src_h,
                    );
                }
            }
        }
        let stale: Vec<TileKey> = self.placed.difference(&now).copied().collect();
        for key in stale {
            if let Some(t) = self.tiles.get(&key) {
                kgp::delete_placement(&mut self.out, t.id, PLACEMENT);
            }
        }
        self.visible = now.clone();
        self.placed = now;
        self.tick = tick;
        self.evict();

        let page = self.page_at(self.top);
        // Editor scroll sync: report the top source line when the backend maps
        // lines, deduped so frames within one screen stay quiet.
        if let Some(line) = self.top_line() {
            if self.emitted_top != Some(line) {
                self.emitted_top = Some(line);
                for server in self.servers.iter().filter(|s| s.role() == Role::Editor) {
                    server.send_top(line, page + 1);
                }
            }
        }
        let max_px = self.max_scroll_px();
        let pct = (self.scroll_px() * 100)
            .checked_div(max_px)
            .unwrap_or(100)
            .min(100) as usize;
        let mut right = format!(
            "p {}/{} · {:.0}% · {}%",
            page + 1,
            self.meta.pages,
            ZOOMS[self.zoom] * 100.0,
            pct
        );
        if let Some(ms) = self.last_ms {
            right.push_str(&format!(" · tile {ms:.0}ms"));
        }
        if self.width_override.is_some() {
            right.push_str(&format!(" · {} cols", self.page_cols()));
        }
        if self.follow {
            right.push_str(" · follow");
        }
        if let Some(l) = self.latency {
            right.push_str(&format!(" · reload {:.0}ms", l.as_secs_f64() * 1000.0));
        }
        if let Some(q) = &self.query {
            let cur = self.current_hit.map(|i| i + 1).unwrap_or(0);
            let mark = if self.dir_forward { '/' } else { '?' };
            right.push_str(&format!(" · {mark}{q} {cur}/{}", self.hits.len()));
        }
        let left = if let Some(p) = &self.prompt {
            format!("{} {}", self.name, p.label())
        } else {
            match (&self.message, &self.backend_status) {
                (Some(m), _) => format!("{} · {m}", self.name),
                (None, Some(s)) => format!("{} · {s}", self.name),
                (None, None) => self.name.clone(),
            }
        };
        screen.paint(
            &Frame {
                rows,
                status_left: left,
                status_right: right,
            },
            &mut self.out,
        )
    }

    fn cleanup(&mut self) {
        let mut out = Vec::new();
        for t in self.tiles.values() {
            kgp::delete(&mut out, t.id);
        }
        use std::io::Write;
        let _ = std::io::stdout().write_all(&out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(page: u32, idx: u32, gen: u64, page_hash: Option<u64>) -> TileKey {
        let (gen, page_hash) = tile_version(gen, page_hash);
        TileKey {
            page,
            idx,
            px_w: 800,
            cell_h: 16,
            x: 0,
            gen,
            page_hash,
            hgen: 0,
        }
    }

    fn tile(id: u32, used: u64, px: u64) -> Tile {
        Tile {
            id,
            cols: 40,
            used,
            px,
        }
    }

    #[test]
    fn gutter_grows_with_page_digits() {
        assert_eq!(gutter_for(1), MIN_GUTTER);
        assert_eq!(gutter_for(9), MIN_GUTTER);
        assert_eq!(gutter_for(999), MIN_GUTTER);
        assert_eq!(gutter_for(1000), 5);
        assert_eq!(gutter_for(10_000), 6);
    }

    #[test]
    fn fit_cols_reserves_gutter_and_right_margin() {
        assert_eq!(fit_cols(80, 1), 80 - (MIN_GUTTER + RIGHT) as u16);
        assert_eq!(fit_cols(80, 10_000), 80 - 7);
        // Narrow terminals bottom out at 8 columns for the page.
        assert_eq!(fit_cols(10, 1), 8);
        assert_eq!(fit_cols(4, 1), 8);
    }

    #[test]
    fn page_scale_is_fit_width_and_zoom() {
        assert_eq!(page_scale(200.0, 400, 1.0), 2.0);
        assert_eq!(page_scale(100.0, 400, 1.0), 4.0);
        assert_eq!(page_scale(200.0, 400, 2.0), 4.0);
        // A zero-width page must not divide by zero or shrink below 1pt.
        assert_eq!(page_scale(0.0, 100, 1.0), 100.0);
    }

    #[test]
    fn page_rows_rounds_up_and_floors_at_one() {
        assert_eq!(page_rows(300.0, 2.0, 20), 30);
        assert_eq!(page_rows(301.0, 2.0, 20), 31);
        assert_eq!(page_rows(1.0, 0.1, 20), 1);
    }

    #[test]
    fn layout_geometry_places_pages_with_gap() {
        let sizes = [(200.0, 300.0), (100.0, 600.0)];
        let g = PageGeometry::build(&sizes, 400, 20, 1.0);
        // Page 0: scale 400/200 = 2, 300*2/20 = 30 rows.
        // Page 1: scale 400/100 = 4, 600*4/20 = 120 rows, after one GAP row.
        assert_eq!(g.starts, vec![0, 31]);
        assert_eq!(g.page_rows, vec![30, 120]);
        assert_eq!(g.total, 151);
    }

    #[test]
    fn layout_zoom_doubles_page_rows() {
        let sizes = [(200.0, 300.0), (100.0, 600.0)];
        let g = PageGeometry::build(&sizes, 400, 20, 2.0);
        assert_eq!(g.starts, vec![0, 61]);
        assert_eq!(g.page_rows, vec![60, 240]);
        assert_eq!(g.total, 301);
    }

    #[test]
    fn tile_version_prefers_page_hash_over_generation() {
        // Unchanged page hash: same key across reloads even with a new gen.
        assert_eq!(tile_version(3, Some(42)), tile_version(4, Some(42)));
        // Changed page hash: new key even within the same generation.
        assert_ne!(tile_version(3, Some(42)), tile_version(3, Some(43)));
        // No hash: generation invalidates everything on reload.
        assert_ne!(tile_version(3, None), tile_version(4, None));
        assert_eq!(tile_version(3, None), tile_version(3, None));
        // Switching hash mode invalidates as well.
        assert_ne!(tile_version(3, None), tile_version(3, Some(42)));
    }

    #[test]
    fn tile_key_invalidation_on_page_hash_change() {
        let cached = key(2, 1, 1, Some(0xabc));
        // Same page content after a reload keeps the cached tile.
        let same = key(2, 1, 2, Some(0xabc));
        assert!(tile_key_current(&cached, &same));
        // Content changed: the tile must be re-rendered.
        let changed = key(2, 1, 2, Some(0xdef));
        assert!(!tile_key_current(&cached, &changed));
        // Backend without content hashes invalidates by generation.
        let pdf_old = key(2, 1, 1, None);
        assert!(!tile_key_current(&pdf_old, &key(2, 1, 2, None)));
        assert!(tile_key_current(&pdf_old, &key(2, 1, 1, None)));
    }

    #[test]
    fn tile_key_invalidates_on_view_and_mark_changes() {
        let base = key(2, 1, 1, Some(7));
        let mut other = base;
        other.hgen = 1;
        assert!(!tile_key_current(&base, &other));
        let mut other = base;
        other.px_w += 1;
        assert!(!tile_key_current(&base, &other));
        let mut other = base;
        other.cell_h += 1;
        assert!(!tile_key_current(&base, &other));
        let mut other = base;
        other.x += 1;
        assert!(!tile_key_current(&base, &other));
        let mut other = base;
        other.page = 3;
        assert!(!tile_key_current(&base, &other));
        let mut other = base;
        other.idx = 2;
        assert!(!tile_key_current(&base, &other));
    }

    #[test]
    fn cache_evicts_least_recently_used_first() {
        let keys: Vec<TileKey> = (0..4).map(|i| key(i, 0, 1, None)).collect();
        let tiles: HashMap<TileKey, Tile> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (*k, tile(i as u32 + 1, i as u64 + 1, 10)))
            .collect();
        let visible = HashSet::new();
        let victims = evicted_tiles(&tiles, &visible, 2, u64::MAX);
        assert_eq!(victims, vec![keys[0], keys[1]]);
    }

    #[test]
    fn cache_never_evicts_visible_tiles() {
        let keys: Vec<TileKey> = (0..4).map(|i| key(i, 0, 1, None)).collect();
        let tiles: HashMap<TileKey, Tile> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (*k, tile(i as u32 + 1, i as u64 + 1, 10)))
            .collect();
        let visible: HashSet<TileKey> = [keys[0]].into_iter().collect();
        let victims = evicted_tiles(&tiles, &visible, 2, u64::MAX);
        assert_eq!(victims, vec![keys[1], keys[2]]);
        // With every tile visible nothing can be evicted even over budget.
        let all: HashSet<TileKey> = keys.iter().copied().collect();
        assert!(evicted_tiles(&tiles, &all, 1, 0).is_empty());
    }

    #[test]
    fn cache_evicts_to_pixel_budget() {
        let keys: Vec<TileKey> = (0..4).map(|i| key(i, 0, 1, None)).collect();
        let pxs = [50, 200, 100, 100];
        let tiles: HashMap<TileKey, Tile> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (*k, tile(i as u32 + 1, i as u64 + 1, pxs[i])))
            .collect();
        let visible = HashSet::new();
        // Total 450 px; evicting the two oldest frees 250 and leaves 200.
        let victims = evicted_tiles(&tiles, &visible, CACHE_TILES, 300);
        assert_eq!(victims, vec![keys[0], keys[1]]);
    }

    #[test]
    fn line_anchors_resolve_goto_and_top_line() {
        let map = [
            LineAnchor {
                line: 1,
                page: 0,
                y: 72.0,
            },
            LineAnchor {
                line: 5,
                page: 0,
                y: 300.0,
            },
            LineAnchor {
                line: 9,
                page: 1,
                y: 80.0,
            },
        ];
        // Exact, interpolated (next label), and past-the-end lookups.
        assert_eq!(anchor_for_line(&map, 1).unwrap().line, 1);
        assert_eq!(anchor_for_line(&map, 3).unwrap().line, 5);
        assert_eq!(anchor_for_line(&map, 99).unwrap().line, 9);
        assert!(anchor_for_line(&[], 1).is_none());

        // Top line: nearest anchor at or above the viewport top.
        assert_eq!(line_at_top(&map, 0, 0.0), Some(1));
        assert_eq!(line_at_top(&map, 0, 299.0), Some(1));
        assert_eq!(line_at_top(&map, 0, 300.0), Some(5));
        assert_eq!(line_at_top(&map, 0, 800.0), Some(5));
        assert_eq!(line_at_top(&map, 1, 80.0), Some(9));
        assert_eq!(line_at_top(&map, 1, 0.0), Some(5));
        assert_eq!(line_at_top(&[], 0, 0.0), None);
    }

    #[test]
    fn watcher_matches_watched_files_by_path_or_name() {
        let watched = Path::new("/docs/main.typ");
        assert!(watches_path(watched, Path::new("/docs/main.typ")));
        // Atomic saves and symlinked dirs can change the spelling.
        assert!(watches_path(watched, Path::new("/private/docs/main.typ")));
        assert!(!watches_path(watched, Path::new("/docs/other.typ")));
        assert!(watches_path(
            Path::new("/docs/img/a.png"),
            Path::new("/docs/img/a.png")
        ));
        assert!(!watches_path(
            Path::new("/docs/img/a.png"),
            Path::new("/docs/img/b.png")
        ));
    }

    #[test]
    fn worker_drives_the_typst_backend() {
        use crate::typstview::TypstBackend;
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("docp-worker-typst-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("main.typ");
        std::fs::write(&path, "= Hi\n\nWorld\n").expect("write source");

        let (req_tx, req_rx) = unbounded();
        let (rep_tx, rep_rx) = unbounded();
        let handle = std::thread::spawn(move || {
            worker::<TypstBackend, fn(&Path) -> Result<TypstBackend>>(req_rx, rep_tx, None)
        });

        let open = |gen: u64| {
            req_tx
                .send(Req::Open {
                    path: path.clone(),
                    gen,
                })
                .unwrap();
            match rep_rx.recv_timeout(Duration::from_secs(30)).unwrap() {
                Rep::Opened { gen: g, result } if g == gen => result.expect("open/reload"),
                _ => panic!("expected open reply for gen {gen}"),
            }
        };

        let doc = open(0);
        assert_eq!(doc.meta.pages, 1);
        assert!(doc.page_hashes[0].is_some());
        assert!(doc.status.is_none());
        assert!(!doc.line_map.is_empty(), "expected source line anchors");
        assert!(
            doc.watch.iter().any(|p| p.ends_with("main.typ")),
            "main source not reported for watching: {:?}",
            doc.watch
        );

        req_tx
            .send(Req::Search {
                seq: 1,
                needle: "World".into(),
            })
            .unwrap();
        match rep_rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            Rep::Searched { seq: 1, result, .. } => assert_eq!(result.unwrap().len(), 1),
            _ => panic!("expected search reply"),
        }

        // A compile error keeps the last good document and reports a status.
        std::fs::write(&path, "= Broken\n#let x = (\n").expect("write broken source");
        let broken = open(1);
        assert_eq!(broken.meta.pages, 1);
        assert_eq!(broken.page_hashes, doc.page_hashes);
        assert!(
            broken.status.as_deref().unwrap_or("").contains("error"),
            "status: {:?}",
            broken.status
        );

        // Fixing it rebuilds and clears the status.
        std::fs::write(&path, "= Fixed\n\n#pagebreak()\n\nWorld\n").expect("write fixed source");
        let fixed = open(2);
        assert_eq!(fixed.meta.pages, 2);
        assert!(fixed.status.is_none(), "status: {:?}", fixed.status);

        drop(req_tx);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal non-PDF backend proving the worker talks to the trait: open,
    /// page hashes, in-place reload and diagnostics.
    struct Fake {
        meta: Meta,
        loads: usize,
    }

    impl PagedBackend for Fake {
        const KIND: &'static str = "fake";

        fn open(_path: &Path) -> Result<Self> {
            Ok(Fake {
                meta: Meta {
                    pages: 2,
                    sizes: vec![(100.0, 200.0), (100.0, 300.0)],
                },
                loads: 1,
            })
        }

        fn meta(&self) -> &Meta {
            &self.meta
        }

        fn page_hash(&self, page: usize) -> Option<u64> {
            Some(page as u64 + 1)
        }

        fn render_band(
            &mut self,
            _page: usize,
            _scale: f32,
            _x0: u32,
            _y0: u32,
            _w: u32,
            _h: u32,
            _marks: &[Mark],
        ) -> Result<RgbaImage> {
            anyhow::bail!("fake backend does not render")
        }

        fn search(&mut self, _needle: &str) -> Result<Vec<(usize, Hit)>> {
            Ok(Vec::new())
        }

        fn reload(&mut self, _path: &Path) -> Result<Meta> {
            self.loads += 1;
            Ok(self.meta.clone())
        }

        fn status(&self) -> Option<String> {
            Some(format!("loads={}", self.loads))
        }
    }

    #[test]
    fn worker_drives_any_backend_through_open_reload_search() {
        let (req_tx, req_rx) = unbounded();
        let (rep_tx, rep_rx) = unbounded();
        let handle = std::thread::spawn(move || {
            worker::<Fake, fn(&Path) -> Result<Fake>>(req_rx, rep_tx, None)
        });

        req_tx
            .send(Req::Open {
                path: PathBuf::from("fake.doc"),
                gen: 0,
            })
            .unwrap();
        let opened = match rep_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Rep::Opened { gen: 0, result } => result.expect("open"),
            _ => panic!("expected open reply"),
        };
        assert_eq!(opened.meta.pages, 2);
        assert_eq!(opened.page_hashes, vec![Some(1), Some(2)]);
        assert_eq!(opened.status.as_deref(), Some("loads=1"));

        req_tx
            .send(Req::Open {
                path: PathBuf::from("fake.doc"),
                gen: 1,
            })
            .unwrap();
        let reopened = match rep_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Rep::Opened { gen: 1, result } => result.expect("reload"),
            _ => panic!("expected reload reply"),
        };
        assert_eq!(reopened.status.as_deref(), Some("loads=2"));

        req_tx
            .send(Req::Search {
                seq: 7,
                needle: "x".into(),
            })
            .unwrap();
        match rep_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Rep::Searched {
                seq: 7,
                result,
                status,
            } => {
                assert!(result.unwrap().is_empty());
                assert_eq!(status.as_deref(), Some("loads=2"));
            }
            _ => panic!("expected search reply"),
        }

        drop(req_tx);
        handle.join().unwrap();
    }
}
