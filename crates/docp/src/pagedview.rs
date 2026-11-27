//! PDF view: paged layout at fit-width, viewport tile rasterisation, page
//! navigation, zoom and live reload.
//!
//! Layout is pure geometry (page sizes in points + zoom); pixels arrive later
//! as tiles from a dedicated render thread that owns the non-`Sync` MuPDF
//! document. Only the visible tiles (plus a small prefetch) are rasterised,
//! and the cache is bounded by both tile count and decoded pixel area. The
//! cell size is re-synced after resizes: a tile's pixel aspect must match its
//! c*r placement or the terminal letterboxes it (visible as background bands).

use crate::caps::Caps;
use crate::input::Input;
use crate::ipc::{self, Case, Command, Goto, Role};
use crate::screen::{Frame, Screen};
use crate::search::{Prompt, Step};
use anyhow::{bail, Context, Result};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use docmodel::{Attrs, Theme};
use notify::Watcher;
use render_pdf::{Hit, Mark, Meta, Pdf};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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

/// Identifies one raster tile. `px_w` covers zoom + cell width; `cell_h`
/// covers the tile's pixel height.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct TileKey {
    page: u32,
    idx: u32,
    px_w: u32,
    cell_h: u32,
    /// Horizontal offset into the page, in device pixels at the current scale.
    x: u32,
    /// Document generation; bumps on reload so tiles from the old file are
    /// never shown against the new one.
    gen: u64,
    /// Highlight generation; bumps when search hits or the current hit
    /// change, because highlights are baked into the rasterised tile.
    hgen: u64,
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
        result: Result<Meta, String>,
    },
    Tile {
        key: TileKey,
        result: Result<Vec<u8>, String>,
        ms: f32,
    },
    Searched {
        seq: u64,
        result: Result<Vec<(usize, Hit)>, String>,
    },
}

/// The render thread owns the document and answers open and tile requests.
fn worker(rx: Receiver<Req>, tx: Sender<Rep>) {
    let mut pdf: Option<Pdf> = None;
    while let Ok(req) = rx.recv() {
        match req {
            Req::Open { path, gen } => {
                let result = Pdf::open(&path)
                    .map(|p| {
                        let meta = p.meta().clone();
                        pdf = Some(p);
                        meta
                    })
                    .map_err(|e| format!("{e:#}"));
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
                let result = match pdf.as_mut() {
                    Some(p) => p
                        .render_band(page, scale, x0, y0, w, h, &marks)
                        .and_then(|img| render_img::encode_png(&img)),
                    None => Err(anyhow::anyhow!("document is not open")),
                }
                .map_err(|e| format!("{e:#}"));
                let ms = start.elapsed().as_secs_f32() * 1000.0;
                let _ = tx.send(Rep::Tile { key, result, ms });
            }
            Req::Search { seq, needle } => {
                let result = match pdf.as_mut() {
                    Some(p) => p.search(&needle).map_err(|e| format!("{e:#}")),
                    None => Err("document is not open".to_string()),
                };
                let _ = tx.send(Rep::Searched { seq, result });
            }
        }
    }
}

/// Interaction options parsed from the CLI.
pub struct Options<'a> {
    /// 1-based page to open on.
    pub page: Option<usize>,
    /// Phrase to tint on open.
    pub highlight: Option<&'a str>,
    /// Editor scroll-sync socket (accepted for symmetry; PDF has no sync).
    pub ipc: Option<&'a Path>,
    /// Agent control socket (`docp ctl`).
    pub control: Option<&'a Path>,
}

pub fn run(path: &Path, mut caps: Caps, theme: Theme, opts: Options<'_>) -> Result<()> {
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
        .name("pdf-render".into())
        .spawn(move || worker(req_rx, rep_tx))
        .context("spawn pdf render thread")?;
    req_tx.send(Req::Open {
        path: path.clone(),
        gen: 0,
    })?;
    let meta = match rep_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Rep::Opened { gen: 0, result }) => result.map_err(anyhow::Error::msg)?,
        Ok(_) => bail!("unexpected reply from the pdf render thread"),
        Err(e) => bail!("pdf render thread did not answer: {e}"),
    };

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
    let mut app = App {
        path: path.clone(),
        name,
        theme,
        meta,
        zoom: 0,
        x_frac: 0.0,
        cols: caps.cols,
        rows: caps.rows,
        cell: (cw, ch),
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
        out: Vec::new(),
    };
    app.layout();
    if let Some(n) = opts.page {
        app.goto_page(n, None);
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

    let (fs_tx, fs_rx) = unbounded::<()>();
    let file = path.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            if ev
                .paths
                .iter()
                .any(|p| p == &file || p.file_name() == file.file_name())
            {
                let _ = fs_tx.send(());
            }
        }
    })?;
    watcher.watch(
        path.parent().unwrap_or(Path::new(".")),
        notify::RecursiveMode::NonRecursive,
    )?;

    let result = app
        .paint(&mut screen)
        .and_then(|_| app.event_loop(&mut screen, &input, fs_rx, ipc_rx));
    app.cleanup();
    crate::screen::leave();
    result
}

struct App {
    path: PathBuf,
    name: String,
    theme: Theme,
    meta: Meta,
    zoom: usize,
    /// Left edge of the viewport as a fraction of the page width.
    x_frac: f32,
    cols: u16,
    rows: u16,
    cell: (u32, u32),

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
        (self.meta.pages.to_string().len() + 1).max(MIN_GUTTER)
    }

    fn page_cols(&self) -> u16 {
        self.cols
            .saturating_sub((self.gutter() + RIGHT) as u16)
            .max(8)
    }

    fn px_w(&self) -> u32 {
        self.page_cols() as u32 * self.cell.0.max(1)
    }

    fn scale_of(&self, page: usize) -> f32 {
        let (w, _) = self.meta.sizes[page];
        self.px_w() as f32 / w.max(1.0) * ZOOMS[self.zoom]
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

    fn page_rows_at(&self, page: usize) -> usize {
        let (_, h) = self.meta.sizes[page];
        (h * self.scale_of(page) / self.cell.1.max(1) as f32)
            .ceil()
            .max(1.0) as usize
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
        TileKey {
            page: page as u32,
            idx: (row_in_page / TILE_ROWS) as u32,
            px_w: self.px_w(),
            cell_h: self.cell.1,
            x: self.x_off(),
            gen: self.gen,
            hgen: self.hgen,
        }
    }

    fn layout(&mut self) {
        self.starts.clear();
        self.page_rows.clear();
        let mut y = 0;
        for p in 0..self.meta.pages {
            self.starts.push(y);
            let rows = self.page_rows_at(p);
            self.page_rows.push(rows);
            y += rows;
            if p + 1 < self.meta.pages {
                y += GAP;
            }
        }
        self.total = y;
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
            Command::Goto(Goto::Line { .. }) => {
                if let Some(server) = self.server(role) {
                    server.send_error(
                        id,
                        "goto line is only supported for Markdown documents; use goto page",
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
            Command::Sync { .. } => false,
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
        serde_json::json!({
            "v": ipc::V,
            "type": "state",
            "kind": "pdf",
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
        })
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
        key.gen == self.gen
            && key.hgen == self.hgen
            && key.px_w == self.px_w()
            && key.cell_h == self.cell.1
            && key.x == self.x_off()
            && (key.page as usize) < self.meta.pages
            && (key.idx as usize) < self.tiles_in_page(key.page as usize)
    }

    fn on_done(&mut self, screen: &mut Screen, rep: Rep) -> bool {
        match rep {
            Rep::Opened { gen, result } => {
                if gen != self.gen {
                    return false;
                }
                match result {
                    Ok(meta) if meta.pages > 0 => {
                        let (p, frac) = self.anchor();
                        self.glide = None;
                        self.meta = meta;
                        self.clear_tiles();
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
                        screen.invalidate();
                        true
                    }
                    Ok(_) => {
                        self.message = Some("pdf has no pages".into());
                        false
                    }
                    Err(e) => {
                        self.message = Some(e);
                        false
                    }
                }
            }
            Rep::Tile { key, result, ms } => {
                self.pending.remove(&key);
                if !self.valid(key) {
                    return false;
                }
                self.last_ms = Some(ms);
                match result {
                    Ok(png) => {
                        if let Some(dir) = std::env::var_os("DOCP_DUMP_RASTER") {
                            let _ = std::fs::write(
                                std::path::Path::new(&dir).join(format!(
                                    "pdf-p{}-t{}-x{}-{}.png",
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
            Rep::Searched { seq, result } => {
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
        let mut px: u64 = self.tiles.values().map(|t| t.px).sum();
        while self.tiles.len() > CACHE_TILES || px > CACHE_PIXELS {
            let victim = self
                .tiles
                .iter()
                .filter(|(k, _)| !self.visible.contains(*k))
                .min_by_key(|(_, t)| t.used)
                .map(|(k, t)| (*k, t.id, t.px));
            let Some((key, id, freed)) = victim else {
                break;
            };
            px = px.saturating_sub(freed);
            self.tiles.remove(&key);
            kgp::delete(&mut self.out, id);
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

    // ---- watch ----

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
            match &self.message {
                Some(m) => format!("{} · {m}", self.name),
                None => self.name.clone(),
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
