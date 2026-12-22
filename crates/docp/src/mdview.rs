//! Markdown view: hybrid rendering (text + pixels), live reload, anchored
//! scrolling, block-level diffing.

use crate::caps::Caps;
use crate::input::Input;
use crate::ipc::{self, Case, Command, Goto, Role};
use crate::screen::{Frame, Screen};
use crate::search::{self, Prompt, Step};
use crate::{clipboard, docparse, links, srcmap};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use docmodel::{Attrs, Cell, Line, Rgb, Row, Theme};
use notify::Watcher;
use render_md::raster::{self, Cell as PixelCell};
use render_md::{doc, pele, svgflat, text};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use xxhash_rust::xxh3::{xxh3_64, Xxh3};

const DEBOUNCE: Duration = Duration::from_millis(15);
const SETTLE: Duration = Duration::from_millis(80);
const MARK: Duration = Duration::from_millis(1500);
/// Minimum gap between `top` messages sent to an attached editor.
const EMIT_MIN: Duration = Duration::from_millis(33);

const GUTTER: usize = 2;

/// A character position in the laid-out document: layout row (not screen row)
/// and display column inside the text area (left gutter excluded).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pos {
    row: usize,
    col: usize,
}

/// Mouse text selection. Rows are absolute layout rows, so scrolling keeps
/// the highlight attached to the text.
#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: Pos,
    cursor: Pos,
    dragging: bool,
}

impl Selection {
    /// Anchor and cursor in document order.
    fn ordered(&self) -> (Pos, Pos) {
        if (self.anchor.row, self.anchor.col) <= (self.cursor.row, self.cursor.col) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Selected display-column range `[from, to)` on `row`, clamped to
    /// `width`. The cell under the cursor is included.
    fn range_on(&self, row: usize, width: usize) -> Option<(usize, usize)> {
        let (a, b) = self.ordered();
        if row < a.row || row > b.row {
            return None;
        }
        let from = if row == a.row { a.col } else { 0 };
        let to = if row == b.row { b.col + 1 } else { width };
        let to = to.min(width);
        (to > from).then_some((from, to))
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.cursor
    }
}

/// One search hit in layout coordinates.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Found {
    row: usize,
    from: usize,
    to: usize,
}

struct Find {
    query: String,
    /// Direction of the committed search (`true` = `/`).
    forward: bool,
    case: Case,
    matches: Vec<Found>,
    current: Option<usize>,
}

/// A phrase the agent (or the CLI) asked to tint. Rendered as a wash over the
/// text background, so the text itself keeps its own colours.
struct Anno {
    text: String,
    case: Case,
    color: Rgb,
    alpha: f32,
    matches: Vec<Found>,
}

struct Flat {
    svg: Arc<String>,
    w: f64,
    h: f64,
    hash: u64,
}

enum Diagram {
    Pending,
    Ready(Arc<Flat>),
    Failed(String),
}

struct Media {
    id: u32,
    cols: u16,
    rows: u16,
    placed: (u16, u16),
}

/// A block image from the document, tiled to stay under the placeholder
/// row limit.
struct ImgBlock {
    tiles: Vec<Media>,
}

enum Job {
    Heading(raster::Heading),
    Diagram(Arc<Flat>, u16),
    /// A typeset formula: SVG geometry in em plus the width it may use.
    Math(Arc<Flat>, u16),
    /// A local Markdown image. Decoding is kept off the main thread so a big
    /// file full of screenshots does not stall the first frame.
    LocalImage {
        path: PathBuf,
        cols: u16,
        cell: PixelCell,
    },
    /// A Markdown image behind an `http(s):` URL. The payload is carried along
    /// once downloaded so a resize can re-lay it out without another request.
    RemoteImage {
        url: String,
        data: Option<Arc<Vec<u8>>>,
        cols: u16,
        cell: PixelCell,
    },
}

enum Outcome {
    Raster(Result<raster::Raster, String>),
    /// A local document image, already laid out and tile-encoded off-thread.
    BlockImage(Result<render_img::Layout, String>),
    Image {
        url: String,
        layout: Result<render_img::Layout, String>,
        data: Option<Arc<Vec<u8>>>,
    },
}

struct Done {
    key: u64,
    result: Outcome,
}

pub struct App {
    path: PathBuf,
    name: String,
    src_hash: Option<u64>,
    doc: doc::Doc,
    theme: Theme,
    graphics: bool,
    cell: PixelCell,
    cols: u16,
    rows: u16,
    /// 0 means auto: fill the panel width. A non-zero value caps the column.
    max_width: usize,
    /// Manual content width in cells (`+`/`-`); `None` follows the panel.
    width_override: Option<usize>,

    top: usize,
    follow: bool,
    /// Dense rows for the whole document. Blocks outside the loaded window
    /// are kept as blank `heights[i]`-row placeholders so absolute row numbers
    /// (and therefore scrolling) stay stable.
    layout: Vec<Row>,
    starts: Vec<usize>,
    /// Rows each block occupies: measured once it has been laid out, estimated
    /// from its parsed node before that.
    heights: Vec<usize>,
    /// Whether `layout` holds a block's real rows instead of placeholders.
    loaded: Vec<bool>,
    /// Rows must be discarded wholesale (width, cell size or content change).
    blocks_stale: bool,
    text_cache: HashMap<(u64, usize), Arc<Vec<Line>>>,

    pele: pele::Pele,
    pele_tags: HashMap<u64, (u64, u32)>,
    diagrams: HashMap<(u64, u32), Diagram>,
    /// Typeset formulas, keyed by source and ink color. Layout (the expensive
    /// part before rasterization) is reused across repaints and resizes.
    maths: HashMap<u64, Result<Arc<Flat>, String>>,
    media: HashMap<u64, Media>,
    img_blocks: HashMap<u64, ImgBlock>,
    /// Payloads of remote images, keyed by URL, so a resize (or a second
    /// reference to the same URL) re-lays out without another download.
    remote_bytes: HashMap<String, Arc<Vec<u8>>>,
    /// URLs that failed to fetch/decode; not retried while the view lives.
    remote_failed: HashSet<String>,
    /// Local image block keys that failed to decode; not retried either.
    failed_images: HashSet<u64>,
    pending: HashSet<u64>,
    wanted: HashSet<u64>,
    /// Media key produced by each loaded block, by block index.
    stale: HashMap<usize, u64>,
    done_tx: Sender<Done>,

    changed: HashMap<usize, Instant>,
    settle_until: Option<Instant>,
    /// A resize arrived; re-probe the cell when it settles (font size changes
    /// and a pane's first real layout both alter it).
    cell_dirty: bool,
    edit_started: Option<Instant>,
    latency: Option<Duration>,
    message: Option<String>,
    /// When a transient status message ("copied …") expires.
    message_until: Option<Instant>,

    /// Mouse text selection in layout coordinates.
    selection: Option<Selection>,
    /// Last mouse position, so `o` can follow the link under the pointer.
    mouse: Option<Pos>,

    /// Active `/` prompt (typing) and the committed search.
    prompt: Option<Prompt>,
    find: Option<Find>,

    /// Where link navigation came from: (path, top) pairs, newest last.
    history: Vec<(PathBuf, usize)>,
    /// The file `--ipc` was started for; editor sync only applies to it.
    ipc_root: Option<PathBuf>,

    /// Filesystem watcher, retargeted when a link opens another file.
    watcher: notify::RecommendedWatcher,
    watched_dir: PathBuf,

    /// Editor sync: byte↔line map of the last parse.
    lines: srcmap::LineMap,
    /// Editor-sync and/or agent-control servers.
    servers: Vec<ipc::Ipc>,
    /// Keeps the event channel open when no socket was requested.
    ipc_idle: Option<Sender<ipc::Event>>,
    /// Agent-requested tinted phrases, drawn under the search highlight.
    annos: Vec<Anno>,
    /// A control client asked for a reload; the event loop owns the screen.
    want_reload: bool,
    /// The top row was set by the editor; do not echo it back.
    ipc_scroll: bool,
    /// The top changed locally and owes the editor a `top` message.
    top_dirty: bool,
    seen_top: usize,
    emitted: Option<usize>,
    emit_at: Option<Instant>,
    last_emit: Option<Instant>,

    out: Vec<u8>,
}

/// Interaction options parsed from the CLI.
pub struct Options<'a> {
    pub max_width: usize,
    /// Source line to scroll to on open (1-based).
    pub line: Option<usize>,
    /// Phrase to tint on open.
    pub highlight: Option<&'a str>,
    /// Editor scroll-sync socket (Neovim).
    pub ipc: Option<&'a Path>,
    /// Agent control socket (`docp ctl`).
    pub control: Option<&'a Path>,
}

pub fn run(path: &Path, mut caps: Caps, theme: Theme, opts: Options<'_>) -> anyhow::Result<()> {
    let max_width = opts.max_width;
    crate::caps::settle(&mut caps);
    // The embedded syntax dump is ~1.4 MB compressed; decompress it off the
    // main thread so the first visible code block does not stall frame one.
    std::thread::spawn(render_md::highlight::preload);
    let path = std::fs::canonicalize(path)?;
    render_md::fonts::warm_system();
    let (pele_tx, pele_rx) = unbounded();
    let pele = pele::Pele::spawn(pele_tx);

    let (done_tx, done_rx) = unbounded();
    let (fs_tx, fs_rx) = unbounded::<Vec<PathBuf>>();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let _ = fs_tx.send(ev.paths);
        }
    })?;
    let (cw, ch) = (caps.cell.0.max(1) as u32, caps.cell.1.max(1) as u32);
    let mut screen = Screen::new(caps.clone(), theme.clone());
    let mut app = App {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.clone(),
        src_hash: None,
        doc: doc::Doc { blocks: Vec::new() },
        theme,
        graphics: caps.graphics && std::env::var_os("DOCP_NO_GRAPHICS").is_none(),
        cell: PixelCell { w: cw, h: ch },
        cols: caps.cols,
        rows: caps.rows,
        max_width: if max_width == 0 {
            0
        } else {
            max_width.clamp(20, 400)
        },
        width_override: None,
        top: 0,
        follow: false,
        layout: Vec::new(),
        starts: Vec::new(),
        heights: Vec::new(),
        loaded: Vec::new(),
        blocks_stale: false,
        text_cache: HashMap::new(),
        pele,
        pele_tags: HashMap::new(),
        diagrams: HashMap::new(),
        maths: HashMap::new(),
        media: HashMap::new(),
        img_blocks: HashMap::new(),
        remote_bytes: HashMap::new(),
        remote_failed: HashSet::new(),
        failed_images: HashSet::new(),
        pending: HashSet::new(),
        wanted: HashSet::new(),
        stale: HashMap::new(),
        done_tx,
        changed: HashMap::new(),
        settle_until: None,
        cell_dirty: false,
        edit_started: Some(Instant::now()),
        latency: None,
        message: None,
        message_until: None,
        selection: None,
        mouse: None,
        prompt: None,
        find: None,
        history: Vec::new(),
        ipc_root: Some(path.clone()),
        watcher,
        watched_dir: PathBuf::new(),
        lines: srcmap::LineMap::default(),
        servers: Vec::new(),
        ipc_idle: None,
        annos: Vec::new(),
        want_reload: false,
        ipc_scroll: false,
        top_dirty: false,
        seen_top: 0,
        emitted: None,
        emit_at: None,
        last_emit: None,
        out: Vec::new(),
    };

    // Both sockets feed one channel; the role tag decides whether a message is
    // editor scroll sync or an agent command.
    let (ipc_tx, ipc_rx) = unbounded();
    if let Some(sock) = opts.ipc {
        app.servers
            .push(ipc::Ipc::listen(sock, Role::Editor, ipc_tx.clone())?);
    }
    if let Some(sock) = opts.control {
        app.servers
            .push(ipc::Ipc::listen(sock, Role::Control, ipc_tx.clone())?);
    }
    // Keep a sender alive so `select!` never observes a disconnected receiver
    // and spins when no socket was requested.
    app.ipc_idle = Some(ipc_tx);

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

    app.watch_dir(path.parent());

    app.reload(&mut screen);
    if let Some(line) = opts.line {
        app.goto_line(line);
    }
    if let Some(text) = opts.highlight {
        app.set_highlights(vec![ipc::Mark::new(text)]);
    }
    let result = app.event_loop(&mut screen, &input, fs_rx, pele_rx, done_rx, ipc_rx);
    app.cleanup();
    crate::screen::leave();
    result
}

impl App {
    fn event_loop(
        &mut self,
        screen: &mut Screen,
        input: &Input,
        fs: Receiver<Vec<PathBuf>>,
        pele: Receiver<pele::Response>,
        done: Receiver<Done>,
        ipc_events: Receiver<ipc::Event>,
    ) -> anyhow::Result<()> {
        let events = input.events.clone();
        let mut reload_at: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let deadline = [
                reload_at,
                self.settle_until,
                self.next_mark_expiry(),
                self.emit_at,
                self.message_until,
            ]
            .into_iter()
            .flatten()
            .min();
            let timeout = deadline
                .map(|d| d.saturating_duration_since(now))
                .unwrap_or(Duration::from_secs(3600));
            let mut relayout = false;
            let mut repaint = false;
            let mut quit = false;

            select! {
                recv(events) -> ev => match ev {
                    Ok(ev) => quit |= self.on_input(screen, ev, &mut relayout, &mut repaint),
                    Err(_) => return Ok(()),
                },
                recv(fs) -> ev => if let Ok(paths) = ev {
                    if self.touched(&paths) {
                        reload_at = Some(Instant::now() + DEBOUNCE);
                        self.edit_started.get_or_insert_with(Instant::now);
                    }
                },
                recv(pele) -> r => if let Ok(r) = r { self.on_pele(r); relayout = true; },
                recv(done) -> d => if let Ok(d) = d { relayout |= self.on_done(d); },
                recv(ipc_events) -> m => if let Ok(m) = m {
                    self.on_ipc(m, &mut repaint);
                },
                default(timeout) => {},
            }
            while let Ok(ev) = events.try_recv() {
                quit |= self.on_input(screen, ev, &mut relayout, &mut repaint);
            }
            while let Ok(paths) = fs.try_recv() {
                if self.touched(&paths) {
                    reload_at = Some(Instant::now() + DEBOUNCE);
                }
            }
            while let Ok(r) = pele.try_recv() {
                self.on_pele(r);
                relayout = true;
            }
            while let Ok(d) = done.try_recv() {
                relayout |= self.on_done(d);
            }
            while let Ok(m) = ipc_events.try_recv() {
                self.on_ipc(m, &mut repaint);
            }
            if quit {
                return Ok(());
            }

            if self.want_reload {
                self.want_reload = false;
                self.reload(screen);
                relayout = true;
            }

            let now = Instant::now();
            // Any top change from local input is owed to the editor; changes
            // the editor asked for (`ipc_scroll`) never bounce back.
            if self.top != self.seen_top {
                self.seen_top = self.top;
                if !self.ipc_scroll {
                    self.top_dirty = true;
                }
            }
            if self.top_dirty || self.emit_at.is_some_and(|t| t <= now) {
                self.flush_top();
            }
            if self.message_until.is_some_and(|t| t <= now) {
                self.message_until = None;
                self.message = None;
                repaint = true;
            }
            if reload_at.is_some_and(|t| t <= now) {
                reload_at = None;
                self.reload(screen);
                repaint = true;
            }
            if self.settle_until.is_some_and(|t| t <= now) {
                self.settle_until = None;
                if self.cell_dirty {
                    self.cell_dirty = false;
                    if let Some(cell) = input.cell(Duration::from_millis(300)) {
                        if (cell.0 as u32, cell.1 as u32) != (self.cell.w, self.cell.h) {
                            self.cell = PixelCell {
                                w: cell.0 as u32,
                                h: cell.1 as u32,
                            };
                            screen.caps.cell = cell;
                            screen.invalidate();
                            self.blocks_stale = true;
                        }
                    }
                }
                relayout = true;
            }
            let before = self.changed.len();
            self.changed.retain(|_, t| now.duration_since(*t) < MARK);
            repaint |= self.changed.len() != before;

            if relayout || self.blocks_stale {
                self.relayout_keep_anchor(screen);
                repaint = true;
            }
            if repaint {
                self.paint(screen)?;
            }
        }
    }

    fn next_mark_expiry(&self) -> Option<Instant> {
        self.changed.values().min().map(|t| *t + MARK)
    }

    /// Available text width in cells for the current panel size.
    fn panel_width(&self) -> usize {
        (self.cols as usize).saturating_sub(GUTTER + 2).max(10)
    }

    /// Width that follows the panel (optionally capped by config `max_width`).
    fn auto_width(&self) -> usize {
        let avail = self.panel_width();
        if self.max_width == 0 {
            avail
        } else {
            avail.min(self.max_width).max(10)
        }
    }

    fn content_width(&self) -> usize {
        match self.width_override {
            Some(w) => w.min(self.panel_width()).max(10),
            None => self.auto_width(),
        }
    }

    /// `+`/`-` adjust the text column manually; `0` returns to panel width.
    fn adjust_width(&mut self, delta: isize, repaint: &mut bool) {
        let avail = self.panel_width();
        let base = self.width_override.unwrap_or_else(|| self.content_width());
        let lo = 20.min(avail) as isize;
        let next = (base as isize + delta * 4).clamp(lo, avail as isize) as usize;
        if self.width_override == Some(next) {
            return;
        }
        self.width_override = Some(next);
        self.blocks_stale = true;
        self.selection = None;
        self.flash(format!("width {next} cols (0 = auto, panel {avail})"));
        *repaint = true;
    }

    fn reset_width(&mut self, repaint: &mut bool) {
        if self.width_override.is_none() {
            return;
        }
        self.width_override = None;
        self.blocks_stale = true;
        self.selection = None;
        self.flash(format!("width auto ({} cols)", self.auto_width()));
        *repaint = true;
    }

    fn view_height(&self) -> usize {
        (self.rows as usize).saturating_sub(1).max(1)
    }

    fn max_top(&self) -> usize {
        self.layout.len().saturating_sub(self.view_height())
    }

    // ---- input ----

    fn on_input(
        &mut self,
        screen: &mut Screen,
        ev: Event,
        relayout: &mut bool,
        repaint: &mut bool,
    ) -> bool {
        // Local input takes over from the editor.
        if matches!(ev, Event::Key(_) | Event::Mouse(_)) {
            self.ipc_scroll = false;
        }
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(screen, k, repaint),
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollDown => self.scroll(3, repaint),
                    MouseEventKind::ScrollUp => self.scroll(-3, repaint),
                    MouseEventKind::Down(MouseButton::Left) => {
                        if m.row as usize >= self.view_height() {
                            return false; // status bar
                        }
                        let pos = self.pos_at(m.row, m.column);
                        self.mouse = Some(pos);
                        self.selection = Some(Selection {
                            anchor: pos,
                            cursor: pos,
                            dragging: true,
                        });
                        *repaint = true;
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        let pos = self.pos_at(m.row, m.column);
                        self.mouse = Some(pos);
                        if let Some(sel) = &mut self.selection {
                            if sel.cursor != pos {
                                sel.cursor = pos;
                                *repaint = true;
                            }
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if m.row as usize >= self.view_height() {
                            return false; // status bar
                        }
                        let pos = self.pos_at(m.row, m.column);
                        self.mouse = Some(pos);
                        if let Some(mut sel) = self.selection {
                            if sel.dragging {
                                sel.dragging = false;
                                if sel.is_empty() {
                                    self.selection = None;
                                    // A click (not a drag) on a link follows it.
                                    self.follow_at(screen, pos, repaint);
                                } else {
                                    self.selection = Some(sel);
                                    // Releasing the drag is the copy gesture;
                                    // `y` copies again after scrolling.
                                    self.copy_selection();
                                }
                                *repaint = true;
                            } else {
                                self.selection = Some(sel);
                            }
                        }
                    }
                    _ => {}
                }
                false
            }
            Event::Resize(..) => {
                screen.resize();
                self.cols = screen.caps.cols;
                self.rows = screen.caps.rows;
                let (cw, ch) = (
                    screen.caps.cell.0.max(1) as u32,
                    screen.caps.cell.1.max(1) as u32,
                );
                self.cell = PixelCell { w: cw, h: ch };
                self.settle_until = Some(Instant::now() + SETTLE);
                self.cell_dirty = true;
                self.selection = None;
                self.blocks_stale = true;
                *relayout = true;
                false
            }
            _ => false,
        }
    }

    fn key(&mut self, screen: &mut Screen, k: KeyEvent, repaint: &mut bool) -> bool {
        if self.prompt.is_some() {
            return self.prompt_key(k, repaint);
        }
        let page = self.view_height() as isize;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc if self.selection.is_some() => {
                self.selection = None;
                *repaint = true;
            }
            KeyCode::Char('+') | KeyCode::Char('=') => self.adjust_width(1, repaint),
            KeyCode::Char('-') | KeyCode::Char('_') => self.adjust_width(-1, repaint),
            KeyCode::Char('0') => self.reset_width(repaint),
            KeyCode::Char('q') => return true,
            // Esc backs out one level: prompt (handled above), selection,
            // search highlight, then quit.
            KeyCode::Esc => {
                if self.find.is_some() {
                    self.clear_search();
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
            KeyCode::Char('n') if self.find.is_some() => {
                self.advance_find(self.find.as_ref().is_some_and(|f| f.forward));
                *repaint = true;
            }
            KeyCode::Char('N') if self.find.is_some() => {
                self.advance_find(self.find.as_ref().is_some_and(|f| !f.forward));
                *repaint = true;
            }
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Char('y') => {
                self.copy_selection();
                *repaint = true;
            }
            KeyCode::Char('o') => {
                let pos = self.selection.map(|s| s.anchor).or(self.mouse);
                let followed = pos.is_some_and(|pos| self.follow_at(screen, pos, repaint));
                if !followed {
                    self.flash("no link under the cursor".into());
                    *repaint = true;
                }
            }
            KeyCode::Backspace => self.back(screen, repaint),
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Enter => self.scroll(1, repaint),
            KeyCode::Char('k') | KeyCode::Up => self.scroll(-1, repaint),
            KeyCode::Char('d') => self.scroll(page / 2, repaint),
            KeyCode::Char('u') => self.scroll(-page / 2, repaint),
            KeyCode::Char('f') if ctrl => self.scroll(page - 2, repaint),
            KeyCode::Char('b') if ctrl => self.scroll(-(page - 2), repaint),
            KeyCode::Char(' ') | KeyCode::PageDown => self.scroll(page - 2, repaint),
            KeyCode::Char('b') | KeyCode::PageUp => self.scroll(-(page - 2), repaint),
            KeyCode::Char('g') | KeyCode::Home => {
                self.top = 0;
                self.follow = false;
                *repaint = true;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.top = self.max_top();
                self.follow = true;
                *repaint = true;
            }
            KeyCode::Char(']') => self.jump_heading(true, repaint),
            KeyCode::Char('[') => self.jump_heading(false, repaint),
            KeyCode::Char('r') if ctrl => {
                *repaint = true;
            }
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
                match buf.or_else(|| self.find.as_ref().map(|f| f.query.clone())) {
                    Some(needle) => self.start_search(needle, forward),
                    None => self.flash("no previous search".into()),
                }
                *repaint = true;
            }
        }
        false
    }

    fn start_search(&mut self, needle: String, forward: bool) {
        self.find = Some(Find {
            query: needle,
            forward,
            case: Case::Smart,
            matches: Vec::new(),
            current: None,
        });
        self.recompute_matches();
        self.advance_find(forward);
    }

    fn clear_search(&mut self) {
        self.find = None;
    }

    /// Re-derive hit rows after a relayout or reload. The current hit is kept
    /// when the same `(row, column)` still matches.
    fn recompute_matches(&mut self) {
        if self.find.is_none() {
            return;
        }
        // Search needs every line, including blocks scrolled out of memory.
        self.ensure_all();
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let needle = find.query.clone();
        let current = find
            .current
            .and_then(|i| find.matches.get(i))
            .map(|m| (m.row, m.from));
        let mut matches = Vec::new();
        for (row, r) in self.layout.iter().enumerate() {
            let Row::Text(line) = r else {
                continue;
            };
            for (from, to) in search::find_in_line_case(line, &needle, find.case) {
                matches.push(Found { row, from, to });
            }
        }
        find.matches = matches;
        find.current = current.and_then(|p| find.matches.iter().position(|m| (m.row, m.from) == p));
        self.prune_blocks();
    }

    /// Select and jump to the next hit in `forward` direction, wrapping.
    fn advance_find(&mut self, forward: bool) {
        let top = self.top;
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let n = find.matches.len();
        if n == 0 {
            let query = find.query.clone();
            self.flash(format!("pattern not found: {query}"));
            return;
        }
        let mut wrapped = false;
        let next = match find.current {
            Some(cur) => {
                let next = if forward {
                    (cur + 1) % n
                } else {
                    (cur + n - 1) % n
                };
                wrapped = (forward && next == 0) || (!forward && next == n - 1);
                next
            }
            None => {
                if forward {
                    match find.matches.iter().position(|m| m.row >= top) {
                        Some(i) => i,
                        None => {
                            wrapped = true;
                            0
                        }
                    }
                } else {
                    match find.matches.iter().rposition(|m| m.row <= top) {
                        Some(i) => i,
                        None => {
                            wrapped = true;
                            n - 1
                        }
                    }
                }
            }
        };
        find.current = Some(next);
        let row = find.matches[next].row;
        let lead = self.view_height() / 3;
        self.top = row.saturating_sub(lead).min(self.max_top());
        self.follow = false;
        if wrapped {
            self.flash(if forward {
                "search hit bottom, continuing at top".into()
            } else {
                "search hit top, continuing at bottom".into()
            });
        }
    }

    fn scroll(&mut self, by: isize, repaint: &mut bool) {
        let max = self.max_top();
        let top = (self.top as isize + by).clamp(0, max as isize) as usize;
        if top != self.top {
            self.top = top;
            *repaint = true;
        }
        self.follow = self.top == max && by > 0;
    }

    // ---- selection ----

    /// Map a mouse cell to a document position. The gutter is not selectable
    /// and positions past the text column clamp to the content width.
    fn pos_at(&self, screen_row: u16, screen_col: u16) -> Pos {
        let screen_row = (screen_row as usize).min(self.view_height().saturating_sub(1));
        let row = (self.top + screen_row).min(self.layout.len().saturating_sub(1));
        let col = (screen_col as usize)
            .saturating_sub(GUTTER)
            .min(self.content_width());
        Pos { row, col }
    }

    fn selection_text(&mut self) -> Option<String> {
        let sel = self.selection?;
        if sel.is_empty() {
            return None;
        }
        let (a, b) = sel.ordered();
        self.ensure_rows(a.row, b.row);
        let width = self.content_width();
        let mut lines = Vec::new();
        for row in a.row..=b.row {
            let Some((from, to)) = sel.range_on(row, width) else {
                continue;
            };
            let text = match self.layout.get(row) {
                Some(Row::Text(line)) => text_between(line, from, to),
                // Images and placeholders contribute no text.
                _ => String::new(),
            };
            lines.push(text.trim_end().to_string());
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            return None;
        }
        Some(lines.join("\n"))
    }

    fn copy_selection(&mut self) {
        let Some(text) = self.selection_text() else {
            return;
        };
        clipboard::copy(&text, &mut self.out);
        let chars = text.chars().count();
        self.message = Some(format!("copied {chars} chars"));
        self.message_until = Some(Instant::now() + Duration::from_millis(2000));
    }

    fn jump_heading(&mut self, forward: bool, repaint: &mut bool) {
        let heads: Vec<usize> = self
            .doc
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| matches!(b.node, doc::Node::Heading { .. }))
            .filter_map(|(i, _)| self.starts.get(i).copied())
            .collect();
        let target = if forward {
            heads.into_iter().find(|&r| r > self.top)
        } else {
            heads.into_iter().rev().find(|&r| r < self.top)
        };
        if let Some(t) = target {
            self.top = t.min(self.max_top());
            self.follow = false;
            *repaint = true;
        }
    }

    // ---- document ----

    /// Watch the directory holding the current document.
    fn watch_dir(&mut self, dir: Option<&Path>) {
        let dir = dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        if self.watched_dir == dir {
            return;
        }
        if !self.watched_dir.as_os_str().is_empty() {
            let _ = self.watcher.unwatch(&self.watched_dir);
        }
        if self
            .watcher
            .watch(&dir, notify::RecursiveMode::NonRecursive)
            .is_ok()
        {
            self.watched_dir = dir;
        }
    }

    /// Whether a filesystem event concerns the document on screen.
    fn touched(&self, paths: &[PathBuf]) -> bool {
        paths.iter().any(|p| {
            p == &self.path || (p.file_name().is_some() && p.file_name() == self.path.file_name())
        })
    }

    /// A transient status-line message.
    fn flash(&mut self, msg: String) {
        self.message = Some(msg);
        self.message_until = Some(Instant::now() + Duration::from_secs(3));
    }

    // ---- links ----

    /// The link of the cell under a document position, if any.
    fn link_at(&self, pos: Pos) -> Option<String> {
        let Row::Text(line) = self.layout.get(pos.row)? else {
            return None;
        };
        let mut col = 0usize;
        for cell in &line.cells {
            let width = docmodel::display_width(&cell.text);
            if pos.col >= col && pos.col < col + width {
                return cell.url.clone();
            }
            col += width;
        }
        None
    }

    /// Follow the link under `pos`; returns false when there is none.
    fn follow_at(&mut self, screen: &mut Screen, pos: Pos, repaint: &mut bool) -> bool {
        let Some(dest) = self.link_at(pos) else {
            return false;
        };
        self.follow(screen, &dest, repaint);
        true
    }

    /// Follow a link destination: an in-document anchor, another Markdown
    /// file (navigates in place) or anything else (handed to the OS).
    fn follow(&mut self, screen: &mut Screen, dest: &str, repaint: &mut bool) {
        *repaint = true;
        let base = self.path.parent().map(Path::to_path_buf);
        match links::classify(dest, base.as_deref()) {
            links::Target::Anchor(anchor) => {
                if anchor.is_empty() {
                    self.top = 0;
                    self.follow = false;
                } else if !self.jump_anchor(&anchor) {
                    self.flash(format!("no heading #{anchor}"));
                }
            }
            links::Target::External(url) => match links::open_external(&url) {
                Ok(()) => self.flash(format!("opened {url}")),
                Err(e) => self.flash(format!("can't open {url}: {e}")),
            },
            links::Target::File { path, anchor } => {
                if !path.exists() {
                    self.flash(format!("no such file: {}", path.display()));
                    return;
                }
                if !links::is_markdown(&path) {
                    match links::open_external(&path.to_string_lossy()) {
                        Ok(()) => self.flash(format!("opened {}", path.display())),
                        Err(e) => self.flash(format!("can't open {}: {e}", path.display())),
                    }
                    return;
                }
                if path != self.path {
                    self.history.push((self.path.clone(), self.top));
                }
                self.open_path(screen, path, anchor, None);
            }
        }
    }

    /// Scroll to the heading whose anchor (or literal title) is `frag`.
    fn jump_anchor(&mut self, frag: &str) -> bool {
        let hit = self.doc.blocks.iter().enumerate().find_map(|(i, b)| {
            let doc::Node::Heading { anchor, spans, .. } = &b.node else {
                return None;
            };
            anchor_matches(anchor, &doc::plain(spans), frag).then_some(i)
        });
        let Some(i) = hit else {
            return false;
        };
        let start = self.starts.get(i).copied().unwrap_or(0);
        self.top = start.min(self.max_top());
        self.follow = false;
        true
    }

    /// Open a Markdown file in this pane, optionally at `anchor` or `top`.
    fn open_path(
        &mut self,
        screen: &mut Screen,
        path: PathBuf,
        anchor: Option<String>,
        top: Option<usize>,
    ) {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if path == self.path {
            if let Some(a) = anchor {
                if !self.jump_anchor(&a) {
                    self.flash(format!("no heading #{a}"));
                }
            } else if let Some(top) = top {
                self.top = top.min(self.max_top());
            }
            return;
        }
        // Free the previous document's pixel state before reusing the pane.
        for m in self.media.values() {
            kgp::delete(&mut self.out, m.id);
        }
        for block in self.img_blocks.values() {
            for m in &block.tiles {
                kgp::delete(&mut self.out, m.id);
            }
        }
        self.media.clear();
        self.img_blocks.clear();
        self.remote_bytes.clear();
        self.remote_failed.clear();
        self.diagrams.clear();
        self.maths.clear();
        self.pele_tags.clear();
        self.pending.clear();
        self.wanted.clear();
        self.stale.clear();
        self.text_cache.clear();
        self.changed.clear();
        self.layout.clear();
        self.starts.clear();
        self.heights.clear();
        self.loaded.clear();
        self.doc = doc::Doc { blocks: Vec::new() };
        self.selection = None;
        self.mouse = None;
        self.follow = false;
        self.top = 0;
        self.path = path.clone();
        self.name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.src_hash = None;
        self.watch_dir(path.parent());
        self.reload(screen);
        if let Some(top) = top {
            self.top = top.min(self.max_top());
        }
        if let Some(a) = anchor {
            if !self.jump_anchor(&a) {
                self.flash(format!("no heading #{a}"));
            }
        }
        // The editor still edits the original file; do not report this one.
        self.seen_top = self.top;
        self.top_dirty = false;
    }

    fn back(&mut self, screen: &mut Screen, repaint: &mut bool) {
        *repaint = true;
        match self.history.pop() {
            Some((path, top)) => self.open_path(screen, path, None, Some(top)),
            None => self.flash("no previous document".into()),
        }
    }

    /// Rewrite link cells for both the terminal and navigation: anchors stay
    /// as `#fragment`, relative paths become absolute `file:` URLs.
    fn localize_links(&self, lines: &mut [Line]) {
        let base = self.path.parent();
        for line in lines {
            for cell in &mut line.cells {
                if let Some(url) = cell.url.take() {
                    cell.url = links::localize(&url, base);
                }
            }
        }
    }

    fn reload(&mut self, screen: &mut Screen) {
        let src = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) => {
                self.message = Some(format!("can't read: {e}"));
                self.message_until = None;
                self.edit_started = None;
                let _ = self.paint(screen);
                return;
            }
        };
        self.message = None;
        self.message_until = None;
        let hash = xxh3_64(src.as_bytes());
        if self.src_hash == Some(hash) {
            self.edit_started = None;
            return;
        }
        let first = self.src_hash.is_none();
        self.src_hash = Some(hash);
        self.lines = srcmap::LineMap::new(&src);
        let new = docparse::parse(&self.path, &src);

        let at_bottom = !first && (self.follow || (self.top > 0 && self.top >= self.max_top()));
        let (anchor_block, offset) = self.anchor();
        let anchor_hash = self.doc.blocks.get(anchor_block).map(|b| b.hash);
        let old: HashSet<u64> = self.doc.blocks.iter().map(|b| b.hash).collect();

        let now = Instant::now();
        self.changed.clear();
        if !first {
            for (i, b) in new.blocks.iter().enumerate() {
                if !old.contains(&b.hash) {
                    self.changed.insert(i, now);
                }
            }
        }
        let new_anchor = anchor_hash
            .and_then(|h| {
                new.blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| b.hash == h)
                    .min_by_key(|(i, _)| i.abs_diff(anchor_block))
                    .map(|(i, _)| i)
            })
            .unwrap_or(anchor_block.min(new.blocks.len().saturating_sub(1)));
        self.doc = new;
        self.selection = None;
        self.blocks_stale = true;
        self.relayout(screen);
        self.restore_anchor(new_anchor, offset);
        if at_bottom {
            self.top = self.max_top();
            self.follow = true;
        }
        // Reloading must not push a `top` back at the editor: the save came
        // from there, and it re-sends its line if it wants to re-anchor.
        self.seen_top = self.top;
        self.top_dirty = false;
        let _ = self.paint(screen);
    }

    fn anchor(&self) -> (usize, usize) {
        if self.layout.get(self.top).is_none() {
            return (0, 0);
        }
        let block = self.block_at(self.top);
        let start = self.starts.get(block).copied().unwrap_or(0);
        (block, self.top.saturating_sub(start))
    }

    /// Which block a layout row belongs to.
    fn block_at(&self, row: usize) -> usize {
        match self.starts.binary_search(&row) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    fn restore_anchor(&mut self, block: usize, offset: usize) {
        let start = self.starts.get(block).copied().unwrap_or(0);
        let end = self
            .starts
            .get(block + 1)
            .copied()
            .unwrap_or(self.layout.len());
        let top = start + offset.min(end.saturating_sub(start + 1));
        self.top = top.min(self.max_top());
    }

    fn relayout_keep_anchor(&mut self, screen: &mut Screen) {
        let follow = self.follow;
        let (b, o) = self.anchor();
        self.relayout(screen);
        self.restore_anchor(b, o);
        if follow {
            self.top = self.max_top();
        }
        self.seen_top = self.top;
    }

    // ---- layout ----
    //
    // Only the blocks around the viewport are laid out. Every other block
    // keeps its measured (or estimated) height as blank placeholder rows, so a
    // large document opens and scrolls without rendering the whole file — and
    // without keeping every heading raster or image tile in memory.

    fn relayout(&mut self, _screen: &mut Screen) {
        let width = self.content_width();
        if self.blocks_stale || self.heights.len() != self.doc.blocks.len() {
            self.reset_blocks(width);
        }
        self.ensure_window(true);
        // Search and agent tints need every line; they lazily pull the whole
        // document through the text layouter (and prune it back afterwards).
        self.recompute_matches();
        self.recompute_annos();
        self.prune_blocks();
    }

    /// Discard every block's rows and rebuild heights from estimates. Called
    /// on reload, resize and cell/font changes; `ensure_window` then re-lays
    /// out whatever is visible.
    fn reset_blocks(&mut self, width: usize) {
        self.blocks_stale = false;
        self.free_media();
        self.stale.clear();
        self.pending.clear();
        self.wanted.clear();
        self.failed_images.clear();
        self.text_cache.clear();
        self.diagrams.clear();
        self.maths.clear();
        self.pele_tags.clear();
        let graphics = self.graphics;
        self.heights = self
            .doc
            .blocks
            .iter()
            .map(|b| estimate_rows(&b.node, width, graphics))
            .collect();
        self.loaded = vec![false; self.heights.len()];
        self.layout.clear();
        self.starts.clear();
        let mut row = 0;
        for i in 0..self.doc.blocks.len() {
            let gap = self.gap(i);
            self.layout
                .extend(std::iter::repeat_with(|| Row::Text(Line::default())).take(gap));
            row += gap;
            self.starts.push(row);
            let h = self.heights[i];
            self.layout
                .extend(std::iter::repeat_with(|| Row::Text(Line::default())).take(h));
            row += h;
        }
    }

    /// Blank separator rows before block `i`.
    fn gap(&self, i: usize) -> usize {
        if i == 0 {
            0
        } else if matches!(self.doc.blocks[i].node, doc::Node::Heading { .. }) {
            // Headings get extra air above them so sections read apart.
            2
        } else {
            1
        }
    }

    fn total_rows(&self) -> usize {
        match (self.starts.last(), self.heights.last()) {
            (Some(start), Some(h)) => start + h,
            _ => 0,
        }
    }

    /// Lay out the blocks around the viewport and free the far ones. With
    /// `rebuild`, blocks that are already loaded are laid out again (a raster
    /// landed, or a reload/resize changed what they should look like).
    fn ensure_window(&mut self, rebuild: bool) {
        let n = self.doc.blocks.len();
        if n == 0 {
            self.layout.clear();
            self.starts.clear();
            self.loaded.clear();
            self.heights.clear();
            return;
        }
        if self.heights.len() != n || self.loaded.len() != n {
            self.reset_blocks(self.content_width());
        }
        let width = self.content_width();
        let h = self.view_height();
        let total = self.total_rows();
        self.top = self.top.min(total.saturating_sub(h));
        let (anchor_block, anchor_off) = self.anchor();
        let last_row = self.top + h;
        let first = self.block_at(self.top);
        let last = self.block_at((last_row + h).min(total.saturating_sub(1)));
        for i in first..=last {
            if rebuild || !self.loaded[i] {
                self.load_block(i, width);
            }
        }
        // Everything more than a few screens away is dropped from memory.
        let keep_lo = self.top.saturating_sub(h * 3);
        let keep_hi = (last_row + h * 3).min(total.saturating_sub(1));
        let keep_first = self.block_at(keep_lo);
        let keep_last = self.block_at(keep_hi);
        for i in 0..n {
            if self.loaded[i] && (i < keep_first || i > keep_last) {
                self.unload_block(i);
            }
        }
        self.prune_blocks();
        self.restore_anchor(anchor_block, anchor_off);
    }

    /// Lay out every block (search and highlights need all lines). Heights stay
    /// measured afterwards, so hits keep their absolute rows even when their
    /// block is unloaded again.
    fn ensure_all(&mut self) {
        self.prepare_blocks();
        let width = self.content_width();
        for i in 0..self.doc.blocks.len() {
            // Pixel blocks carry no searchable text; decoding every image in a
            // large document just to scan it would defeat the point.
            if !self.loaded[i] && !self.is_pixel_block(i) {
                self.load_block(i, width);
            }
        }
    }

    /// Whether a block renders as pixels, so it contributes no text to a scan.
    fn is_pixel_block(&self, i: usize) -> bool {
        if !self.graphics {
            return false;
        }
        match &self.doc.blocks[i].node {
            doc::Node::Mermaid(_) | doc::Node::Math { .. } | doc::Node::Image { .. } => true,
            doc::Node::Heading { level, spans, .. } => {
                *level <= 2 && !doc::plain(spans).trim().is_empty()
            }
            _ => false,
        }
    }

    /// Make sure the blocks covering rows `[first, last]` are laid out.
    fn ensure_rows(&mut self, first: usize, last: usize) {
        self.prepare_blocks();
        if self.doc.blocks.is_empty() || self.layout.is_empty() {
            return;
        }
        let width = self.content_width();
        let first = first.min(self.layout.len() - 1);
        let last = last.min(self.layout.len() - 1);
        for i in self.block_at(first)..=self.block_at(last) {
            if !self.loaded[i] {
                self.load_block(i, width);
            }
        }
    }

    /// Reset per-block state when the document changed under us (a test or a
    /// direct `doc` swap) instead of panicking on a length mismatch.
    fn prepare_blocks(&mut self) {
        if self.heights.len() != self.doc.blocks.len() || self.loaded.len() != self.doc.blocks.len()
        {
            self.reset_blocks(self.content_width());
        }
    }

    fn load_block(&mut self, i: usize, width: usize) {
        let mut stale = HashMap::new();
        let mut used_text = HashSet::new();
        let mut used_diagrams = HashSet::new();
        let mut used_maths = HashSet::new();
        let mut used_images = HashSet::new();
        let rows = self.block_rows(
            i,
            width,
            &mut stale,
            &mut used_text,
            &mut used_diagrams,
            &mut used_maths,
            &mut used_images,
        );
        self.stale.extend(stale);
        self.set_block_rows(i, rows);
    }

    /// Replace block `i`'s slots, shifting the rows below (and `top`, when the
    /// block sits above or across the viewport top) when its height changed.
    fn set_block_rows(&mut self, i: usize, rows: Vec<Row>) {
        let start = self.starts[i];
        let old = self.heights[i];
        let new = rows.len();

        if new == old {
            self.layout[start..start + old].clone_from_slice(&rows);
        } else {
            self.layout.splice(start..start + old, rows);
            self.heights[i] = new;
            let delta = new as isize - old as isize;
            if start < self.top {
                self.top = (self.top as isize + delta).max(0) as usize;
            }
            for s in &mut self.starts[i + 1..] {
                *s = (*s as isize + delta).max(0) as usize;
            }
        }
        self.loaded[i] = true;
    }

    /// Drop a block's rows but keep its measured height, so every row below
    /// stays at the same absolute position.
    fn unload_block(&mut self, i: usize) {
        if !self.loaded[i] {
            return;
        }
        let start = self.starts[i];
        let h = self.heights[i];
        for r in &mut self.layout[start..start + h] {
            *r = Row::Text(Line::default());
        }
        self.loaded[i] = false;
    }

    /// Free text and pixel state that only loaded blocks reference.
    fn prune_blocks(&mut self) {
        let loaded = &self.loaded;
        let mut hashes = HashSet::new();
        for (i, b) in self.doc.blocks.iter().enumerate() {
            if loaded.get(i).copied().unwrap_or(false) {
                hashes.insert(b.hash);
            }
        }
        self.text_cache.retain(|(h, _), _| hashes.contains(h));
        // Typeset formulas and diagram SVGs are only kept for loaded blocks.
        let width = self.content_width();
        let max_css = if self.graphics {
            Some(pele::layout_width(
                (width as u32 * self.cell.w) as f64,
                raster::diagram_scale(self.cell),
            ))
        } else {
            None
        };
        let mut live_maths = HashSet::new();
        let mut live_diagrams = HashSet::new();
        for (i, b) in self.doc.blocks.iter().enumerate() {
            if !loaded.get(i).copied().unwrap_or(false) {
                continue;
            }
            match &b.node {
                doc::Node::Math { tex } => {
                    let mut h = Xxh3::new();
                    ("math", tex, self.theme.fg).hash(&mut h);
                    live_maths.insert(h.digest());
                }
                doc::Node::Mermaid(_) => {
                    if let Some(max_css) = max_css {
                        live_diagrams.insert((b.hash, max_css));
                    }
                }
                _ => {}
            }
        }
        self.maths.retain(|k, _| live_maths.contains(k));
        self.diagrams
            .retain(|k, d| live_diagrams.contains(k) || matches!(d, Diagram::Pending));
        self.stale
            .retain(|i, _| loaded.get(*i).copied().unwrap_or(false));
        let keep: HashSet<u64> = self.stale.values().copied().collect();
        let mut dropped_blocks = Vec::new();
        self.img_blocks.retain(|k, b| {
            let live = keep.contains(k);
            if !live {
                dropped_blocks.push(b.tiles.iter().map(|m| m.id).collect::<Vec<_>>());
            }
            live
        });
        for ids in dropped_blocks {
            for id in ids {
                kgp::delete(&mut self.out, id);
            }
        }
        let mut freed = Vec::new();
        self.media.retain(|k, m| {
            let live = keep.contains(k);
            if !live {
                freed.push(m.id);
            }
            live
        });
        for id in freed {
            kgp::delete(&mut self.out, id);
        }
    }

    /// Free every transmitted tile (reload and resize start from scratch).
    fn free_media(&mut self) {
        let mut out = std::mem::take(&mut self.out);
        for m in self.media.values() {
            kgp::delete(&mut out, m.id);
        }
        for block in self.img_blocks.values() {
            for m in &block.tiles {
                kgp::delete(&mut out, m.id);
            }
        }
        self.media.clear();
        self.img_blocks.clear();
        self.out = out;
    }

    #[allow(clippy::too_many_arguments)]
    fn block_rows(
        &mut self,
        i: usize,
        width: usize,
        stale: &mut HashMap<usize, u64>,
        used_text: &mut HashSet<(u64, usize)>,
        used_diagrams: &mut HashSet<(u64, u32)>,
        used_maths: &mut HashSet<u64>,
        used_images: &mut HashSet<u64>,
    ) -> Vec<Row> {
        let block = &self.doc.blocks[i];
        let hash = block.hash;
        let kind = match &block.node {
            doc::Node::Heading { level, spans, .. } if *level <= 2 && self.graphics => {
                Kind::Heading(*level, doc::plain(spans))
            }
            doc::Node::Mermaid(src) if self.graphics => Kind::Mermaid(src.clone()),
            doc::Node::Math { tex } if self.graphics => Kind::Math(tex.clone()),
            doc::Node::Image { url } if self.graphics => Kind::Image(url.clone()),
            _ => Kind::Text,
        };
        match kind {
            Kind::Heading(level, text) => {
                if text.trim().is_empty() {
                    return self.text_rows(i, width, used_text);
                }
                let spec = raster::layout_heading(&text, level, self.cell, width as u16);
                let mut h = Xxh3::new();
                ("heading", &spec.lines, spec.level, self.cell, self.theme.fg).hash(&mut h);
                let key = h.digest();
                let ident = i;
                if self.media.contains_key(&key) {
                    stale.insert(ident, key);
                    return self.image_rows(key, width);
                }
                let rows = spec.rows();
                self.want(key, Job::Heading(spec));
                if let Some(&old) = self
                    .stale
                    .get(&ident)
                    .filter(|k| self.media.contains_key(k))
                {
                    stale.insert(ident, old);
                    return self.image_rows(old, width);
                }
                // Reserve the final height so the image lands without a jump.
                let mut out = self.text_rows(i, width, used_text);
                out.truncate(rows as usize);
                while out.len() < rows as usize {
                    out.push(Row::Text(Line::default()));
                }
                out
            }
            Kind::Mermaid(src) => {
                let ident = i;
                let scale = raster::diagram_scale(self.cell);
                let max_css = pele::layout_width((width as u32 * self.cell.w) as f64, scale);
                let dkey = (hash, max_css);
                used_diagrams.insert(dkey);
                let mut error = None;
                match self.diagrams.get(&dkey) {
                    None => {
                        if self.settle_until.is_none() {
                            self.request_pele(dkey, src);
                        }
                    }
                    Some(Diagram::Pending) => {}
                    Some(Diagram::Ready(flat)) => {
                        let flat = flat.clone();
                        let (cols, rows, _) =
                            raster::diagram_cells(flat.w, flat.h, self.cell, width as u16);
                        let mut h = Xxh3::new();
                        ("diagram", flat.hash, cols, rows, self.cell).hash(&mut h);
                        let key = h.digest();
                        if self.media.contains_key(&key) {
                            stale.insert(ident, key);
                            return self.image_rows(key, width);
                        }
                        self.want(key, Job::Diagram(flat, width as u16));
                    }
                    Some(Diagram::Failed(e)) => error = Some(e.clone()),
                }
                let mut out = match self.stale.get(&ident) {
                    Some(&old) if self.media.contains_key(&old) => {
                        stale.insert(ident, old);
                        self.image_rows(old, width)
                    }
                    _ => {
                        let mut rows = self.text_rows(i, width, used_text);
                        for r in &mut rows {
                            if let Row::Text(l) = r {
                                for c in &mut l.cells {
                                    c.attrs.fg = Some(self.theme.muted());
                                }
                            }
                        }
                        rows
                    }
                };
                if let Some(e) = error {
                    let mut l = Line::default();
                    l.cells.push(Cell {
                        text: format!("✗ {e}"),
                        attrs: Attrs {
                            fg: Some(self.theme.red()),
                            ..Default::default()
                        },
                        url: None,
                    });
                    out.push(Row::Text(l));
                }
                out
            }
            Kind::Math(src) => {
                let ident = i;
                let fg = self.theme.fg;
                let mut h = Xxh3::new();
                ("math", &src, fg).hash(&mut h);
                let mkey = h.digest();
                used_maths.insert(mkey);
                self.maths.entry(mkey).or_insert_with(|| {
                    render_md::math::render(&src, true, fg).map(|f| {
                        let hash = xxh3_64(f.svg.as_bytes());
                        Arc::new(Flat {
                            svg: Arc::new(f.svg),
                            w: f.w,
                            h: f.h,
                            hash,
                        })
                    })
                });
                let error = match self.maths.get(&mkey).cloned().unwrap() {
                    Ok(flat) => {
                        let (cols, rows, _) =
                            raster::math_cells(flat.w, flat.h, self.cell, width as u16);
                        let mut h = Xxh3::new();
                        ("math-img", flat.hash, cols, rows, self.cell).hash(&mut h);
                        let key = h.digest();
                        if self.media.contains_key(&key) {
                            stale.insert(ident, key);
                            return self.image_rows(key, width);
                        }
                        self.want(key, Job::Math(flat, width as u16));
                        if let Some(&old) = self
                            .stale
                            .get(&ident)
                            .filter(|k| self.media.contains_key(k))
                        {
                            stale.insert(ident, old);
                            return self.image_rows(old, width);
                        }
                        // Reserve the final height so nothing jumps when the
                        // raster lands: the plain-text approximation fills it.
                        let mut out = self.text_rows(i, width, used_text);
                        out.truncate(rows as usize);
                        while out.len() < rows as usize {
                            out.push(Row::Text(Line::default()));
                        }
                        return out;
                    }
                    Err(e) => e,
                };
                let mut out = self.text_rows(i, width, used_text);
                for r in &mut out {
                    if let Row::Text(l) = r {
                        for c in &mut l.cells {
                            c.attrs.fg = Some(self.theme.muted());
                        }
                    }
                }
                let mut l = Line::default();
                l.cells.push(Cell {
                    text: format!("✗ {error}"),
                    attrs: Attrs {
                        fg: Some(self.theme.red()),
                        ..Default::default()
                    },
                    url: None,
                });
                out.push(Row::Text(l));
                out
            }
            Kind::Image(url) => {
                let ident = i;
                let block = if render_img::is_remote(&url) {
                    self.remote_image_block(&url, width, used_images)
                } else {
                    self.load_image_block(&url, width, hash, used_images)
                };
                match block {
                    Some(key) => {
                        stale.insert(ident, key);
                        self.image_rows(key, width)
                    }
                    None => self.text_rows(i, width, used_text),
                }
            }
            Kind::Text => self.text_rows(i, width, used_text),
        }
    }

    /// Decode/lay out a markdown image block (cached by url + width + cell).
    /// Returns the media key.
    fn load_image_block(
        &mut self,
        url: &str,
        width: usize,
        block_hash: u64,
        used: &mut HashSet<u64>,
    ) -> Option<u64> {
        let path = self.resolve(url)?;
        let data_hash = std::fs::metadata(&path).ok().map(|m| {
            let len = m.len();
            let time = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            xxh3_64(format!("{}{}", len, time).as_bytes())
        })?;
        let mut h = Xxh3::new();
        ("mdimg", &path, data_hash, width, self.cell, block_hash).hash(&mut h);
        let key = h.digest();
        used.insert(key);
        if self.img_blocks.contains_key(&key) {
            return Some(key);
        }
        if self.failed_images.contains(&key) || self.settle_until.is_some() {
            return None;
        }
        // Decoding a screenshot takes tens of milliseconds; do it on the pool
        // so only the images actually in view are ever decoded.
        self.want(
            key,
            Job::LocalImage {
                path,
                cols: width as u16,
                cell: self.cell,
            },
        );
        None
    }

    /// Fetch (once per URL) and lay out a remote image block. The work runs
    /// on the raster pool; the block appears when `on_done` delivers it.
    /// Returns the media key when it is already available.
    fn remote_image_block(
        &mut self,
        url: &str,
        width: usize,
        used: &mut HashSet<u64>,
    ) -> Option<u64> {
        if self.remote_failed.contains(url) {
            return None;
        }
        let mut h = Xxh3::new();
        ("mdimg-url", url, width, self.cell).hash(&mut h);
        let key = h.digest();
        used.insert(key);
        if self.img_blocks.contains_key(&key) {
            return Some(key);
        }
        if self.settle_until.is_some() {
            return None;
        }
        let data = self.remote_bytes.get(url).cloned();
        self.want(
            key,
            Job::RemoteImage {
                url: url.to_string(),
                data,
                cols: width as u16,
                cell: self.cell,
            },
        );
        None
    }

    fn resolve(&self, url: &str) -> Option<PathBuf> {
        if links::is_external(url) {
            return None;
        }
        let (target, _) = links::split(url);
        let path = links::resolve(target, self.path.parent());
        path.exists().then_some(path)
    }

    fn text_rows(&mut self, i: usize, width: usize, used: &mut HashSet<(u64, usize)>) -> Vec<Row> {
        let block = &self.doc.blocks[i];
        let key = (block.hash, width);
        used.insert(key);
        let lines = match self.text_cache.get(&key) {
            Some(l) => l.clone(),
            None => {
                let ctx = text::Ctx { theme: &self.theme };
                let mut l = ctx.node(&block.node, width);
                // Resolve links once, against this document's directory; the
                // cache is cleared when a link opens another file.
                self.localize_links(&mut l);
                let l = Arc::new(l);
                self.text_cache.insert(key, l.clone());
                l
            }
        };
        lines.iter().cloned().map(Row::Text).collect()
    }

    /// Rows for a transmitted image, rescaling its placement in the terminal
    /// when it is wider than the space it has now.
    fn image_rows(&mut self, key: u64, width: usize) -> Vec<Row> {
        // Block images are tiled; the first tile key maps to the block.
        if let Some(block) = self.img_blocks.get_mut(&key) {
            let mut out = Vec::new();
            for m in &mut block.tiles {
                let cols = m.cols.min(width as u16).max(1);
                let rows = if cols == m.cols {
                    m.rows
                } else {
                    ((m.rows as u32 * cols as u32).div_ceil(m.cols as u32)).max(1) as u16
                };
                if m.placed != (cols, rows) {
                    kgp::replace_placement(&mut self.out, m.id, cols, rows);
                    m.placed = (cols, rows);
                }
                out.extend((0..rows).map(|row| Row::Image {
                    id: m.id,
                    row,
                    cols,
                }));
            }
            return out;
        }
        let Some(img) = self.media.get_mut(&key) else {
            return Vec::new();
        };
        let cols = img.cols.min(width as u16).max(1);
        let rows = if cols == img.cols {
            img.rows
        } else {
            ((img.rows as u32 * cols as u32).div_ceil(img.cols as u32)).max(1) as u16
        };
        if img.placed != (cols, rows) {
            kgp::replace_placement(&mut self.out, img.id, cols, rows);
            img.placed = (cols, rows);
        }
        let id = img.id;
        (0..rows).map(|row| Row::Image { id, row, cols }).collect()
    }

    fn request_pele(&mut self, dkey: (u64, u32), src: String) {
        let mut h = Xxh3::new();
        dkey.hash(&mut h);
        let tag = h.digest();
        self.pele_tags.insert(tag, dkey);
        self.diagrams.insert(dkey, Diagram::Pending);
        self.pele.request(pele::Request {
            tag,
            source: src,
            max_width: dkey.1 as f64,
        });
    }

    fn on_pele(&mut self, r: pele::Response) {
        let Some(dkey) = self.pele_tags.remove(&r.tag) else {
            return;
        };
        let state = match r.result {
            Ok(svg) => {
                let flat = svgflat::flatten(&svg.svg, &self.theme);
                let hash = xxh3_64(flat.as_bytes());
                Diagram::Ready(Arc::new(Flat {
                    svg: Arc::new(flat),
                    w: svg.width,
                    h: svg.height,
                    hash,
                }))
            }
            Err(e) => Diagram::Failed(e.message),
        };
        self.diagrams.insert(dkey, state);
    }

    fn want(&mut self, key: u64, job: Job) {
        self.wanted.insert(key);
        if self.pending.contains(&key) || self.settle_until.is_some() {
            return;
        }
        self.pending.insert(key);
        let tx = self.done_tx.clone();
        let fg = self.theme.fg;
        let cell = self.cell;
        rayon::spawn(move || {
            let result = match job {
                Job::Heading(spec) => {
                    Outcome::Raster(raster::heading(&spec, fg, cell).map_err(|e| e.to_string()))
                }
                Job::Diagram(flat, cols) => {
                    Outcome::Raster(raster::diagram(&flat.svg, flat.w, flat.h, cell, cols))
                }
                Job::Math(flat, cols) => {
                    Outcome::Raster(raster::math(&flat.svg, flat.w, flat.h, cell, cols))
                }
                Job::LocalImage { path, cols, cell } => Outcome::BlockImage(
                    render_img::load(&path)
                        .map_err(|e| format!("decode {}: {e:#}", path.display()))
                        .and_then(|img| {
                            render_img::layout(&img, (cell.w, cell.h), cols)
                                .map_err(|e| e.to_string())
                        }),
                ),
                Job::RemoteImage {
                    url,
                    data,
                    cols,
                    cell,
                } => {
                    let (bytes, fetched) = match data {
                        Some(bytes) => (Ok(bytes), false),
                        None => (render_img::fetch::download(&url).map(Arc::new), true),
                    };
                    let layout = match &bytes {
                        Ok(bytes) => render_img::load_bytes(bytes)
                            .map_err(|e| format!("decode {url}: {e:#}"))
                            .and_then(|img| {
                                render_img::layout(&img, (cell.w, cell.h), cols)
                                    .map_err(|e| e.to_string())
                            }),
                        Err(e) => Err(format!("{e:#}")),
                    };
                    Outcome::Image {
                        url,
                        layout,
                        data: bytes.ok().filter(|_| fetched),
                    }
                }
            };
            let _ = tx.send(Done { key, result });
        });
    }

    /// Returns true when the layout needs to change.
    fn on_done(&mut self, d: Done) -> bool {
        self.pending.remove(&d.key);
        // Cache downloaded bytes even when the layout was dropped (a resize
        // or a document switch won the race), so the retry hits the cache.
        if let Outcome::Image {
            url,
            data: Some(bytes),
            ..
        } = &d.result
        {
            self.remote_bytes.insert(url.clone(), bytes.clone());
        }
        if !self.wanted.contains(&d.key) {
            return false;
        }
        match d.result {
            Outcome::Raster(Ok(r)) => {
                if let Some(dir) = std::env::var_os("DOCP_DUMP_RASTER") {
                    let _ = std::fs::write(
                        std::path::Path::new(&dir)
                            .join(format!("{:x}-{}x{}.png", d.key, r.cols, r.rows)),
                        &r.png,
                    );
                }
                let id = kgp::alloc_id();
                kgp::transmit(&mut self.out, id, &r.png, r.cols, r.rows);
                self.media.insert(
                    d.key,
                    Media {
                        id,
                        cols: r.cols,
                        rows: r.rows,
                        placed: (r.cols, r.rows),
                    },
                );
            }
            Outcome::Raster(Err(e)) => {
                self.message = Some(format!("render failed: {e}"));
                self.message_until = None;
            }
            Outcome::BlockImage(Ok(lay)) => {
                self.adopt_block_image(d.key, lay);
            }
            Outcome::BlockImage(Err(e)) => {
                self.failed_images.insert(d.key);
                self.message = Some(format!("image failed: {e}"));
                self.message_until = None;
            }
            Outcome::Image {
                layout: Ok(lay), ..
            } => {
                self.adopt_block_image(d.key, lay);
            }
            Outcome::Image {
                url,
                layout: Err(e),
                ..
            } => {
                self.remote_failed.insert(url.clone());
                self.message = Some(format!("image failed: {e}"));
                self.message_until = None;
            }
        }
        true
    }

    fn adopt_block_image(&mut self, key: u64, lay: render_img::Layout) {
        let tiles = lay
            .tiles
            .iter()
            .map(|t| Media {
                id: kgp::alloc_id(),
                cols: t.cols,
                rows: t.rows,
                placed: (t.cols, t.rows),
            })
            .collect::<Vec<_>>();
        for (t, m) in lay.tiles.iter().zip(tiles.iter()) {
            kgp::transmit(&mut self.out, m.id, &t.png, m.cols, m.rows);
        }
        self.img_blocks.insert(key, ImgBlock { tiles });
    }

    // ---- editor sync ----

    /// First source line (1-based) of the block at the top of the viewport.
    fn top_line(&self) -> usize {
        let block = self.block_at(self.top.min(self.layout.len().saturating_sub(1)));
        srcmap::block_line(&self.doc.blocks, &self.lines, block)
    }

    fn on_ipc(&mut self, ev: ipc::Event, repaint: &mut bool) {
        match ev {
            ipc::Event::Connected { id, role } => {
                if let Some(server) = self.server(role) {
                    server.send_ready(id);
                }
                // A new editor session has not agreed on a position yet.
                self.emitted = None;
                self.emit_at = None;
            }
            ipc::Event::Command { id, role, cmd } => {
                self.on_command(id, role, cmd, repaint);
            }
            ipc::Event::Disconnected { .. } => {
                self.emitted = None;
                self.emit_at = None;
            }
        }
        // The IPC message may have changed the top; do not treat it as local.
        self.seen_top = self.top;
    }

    fn server(&self, role: Role) -> Option<&ipc::Ipc> {
        self.servers.iter().find(|s| s.role() == role)
    }

    fn on_command(&mut self, id: ipc::ClientId, role: Role, cmd: Command, repaint: &mut bool) {
        match cmd {
            Command::Sync { line } => {
                if role == Role::Editor && self.ipc_root.as_ref() == Some(&self.path) {
                    *repaint |= self.apply_sync(line);
                }
            }
            Command::Goto(Goto::Line { line }) => {
                *repaint |= self.goto_line(line);
                let ack = serde_json::json!({
                    "line": self.top_line(),
                    "row": self.top + 1,
                });
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "goto", ack);
                }
            }
            Command::Goto(Goto::Page { .. }) => {
                if let Some(server) = self.server(role) {
                    server.send_error(
                        id,
                        "goto page is only supported for PDF documents; use goto line",
                    );
                }
            }
            Command::Highlight { marks, jump } => {
                self.set_highlights(marks);
                if jump {
                    self.jump_to_highlight();
                }
                *repaint = true;
                let hits: usize = self.annos.iter().map(|a| a.matches.len()).sum();
                let ack = serde_json::json!({
                    "hits": hits,
                    "marks": self.annos.len(),
                });
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "highlight", ack);
                }
            }
            Command::Clear => {
                let had = self.find.is_some() || !self.annos.is_empty();
                self.clear_search();
                self.annos.clear();
                *repaint |= had;
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "clear", serde_json::json!({}));
                }
            }
            Command::State => {
                let state = self.state();
                if let Some(server) = self.server(role) {
                    server.send_state(id, state);
                }
            }
            Command::Reload => {
                self.want_reload = true;
                if let Some(server) = self.server(role) {
                    server.send_ack(id, "reload", serde_json::json!({}));
                }
            }
            Command::Close => {
                if role == Role::Editor {
                    if let Some(server) = self.server(role) {
                        server.disconnect(id);
                    }
                }
            }
        }
    }

    /// Scroll to the block containing `line` (1-based). Block granularity is
    /// the same approximation the editor sync uses.
    fn goto_line(&mut self, line: usize) -> bool {
        if self.doc.blocks.is_empty() {
            return false;
        }
        let block = srcmap::line_block(
            &self.doc.blocks,
            &self.lines,
            line.clamp(1, self.lines.line_count()),
        );
        let row = self
            .starts
            .get(block)
            .copied()
            .unwrap_or(0)
            .min(self.max_top());
        let changed = row != self.top;
        self.top = row;
        self.follow = false;
        changed
    }

    fn set_highlights(&mut self, marks: Vec<ipc::Mark>) {
        let accent = self.theme.accent();
        self.annos = marks
            .into_iter()
            .map(|m| Anno {
                color: m.tint(accent),
                text: m.text,
                case: m.case,
                alpha: m.alpha,
                matches: Vec::new(),
            })
            .collect();
        self.recompute_annos();
    }

    fn recompute_annos(&mut self) {
        if self.annos.is_empty() {
            return;
        }
        self.ensure_all();
        for anno in &mut self.annos {
            anno.matches.clear();
            for (row, r) in self.layout.iter().enumerate() {
                let Row::Text(line) = r else {
                    continue;
                };
                for (from, to) in search::find_in_line_case(line, &anno.text, anno.case) {
                    anno.matches.push(Found { row, from, to });
                }
            }
        }
        self.prune_blocks();
    }

    /// Move to the first annotated match, keeping a third of a screen of lead.
    fn jump_to_highlight(&mut self) {
        let Some(row) = self
            .annos
            .iter()
            .find_map(|a| a.matches.first().map(|m| m.row))
        else {
            return;
        };
        let lead = self.view_height() / 3;
        self.top = row.saturating_sub(lead).min(self.max_top());
        self.follow = false;
    }

    fn state(&self) -> serde_json::Value {
        let total = self.layout.len().max(1);
        let percent = if self.layout.len() <= self.view_height() {
            100
        } else {
            (self.top + self.view_height()).min(total) * 100 / total
        };
        serde_json::json!({
            "v": ipc::V,
            "type": "state",
            "kind": "markdown",
            "file": self.path.display().to_string(),
            "line": self.top_line(),
            "row": self.top + 1,
            "rows": self.layout.len(),
            "view": self.view_height(),
            "percent": percent,
            "query": self.find.as_ref().map(|f| f.query.clone()),
            "hits": self.find.as_ref().map(|f| f.matches.len()).unwrap_or(0),
            "highlights": self.annos.iter().map(|a| serde_json::json!({
                "text": a.text,
                "color": a.color.hex(),
                "alpha": a.alpha,
                "hits": a.matches.len(),
            })).collect::<Vec<_>>(),
        })
    }

    /// Jump to the block containing an editor line. Returns true on a change.
    fn apply_sync(&mut self, line: usize) -> bool {
        let changed = self.goto_line(line);
        // The editor drove this scroll; never echo it back.
        self.ipc_scroll = true;
        self.top_dirty = false;
        self.emit_at = None;
        changed
    }

    /// Send the top block's source line, throttled and deduplicated.
    fn flush_top(&mut self) {
        self.emit_at = None;
        // The editor edits `ipc_root`; after following a link elsewhere,
        // reporting this document's lines would only confuse it.
        if self.ipc_root.as_ref() != Some(&self.path) {
            self.top_dirty = false;
            return;
        }
        if !self.servers.iter().any(|s| s.role() == Role::Editor)
            || self.ipc_scroll
            || !self.top_dirty
        {
            return;
        }
        let line = self.top_line();
        if self.emitted == Some(line) {
            self.top_dirty = false;
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_emit {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < EMIT_MIN {
                self.emit_at = Some(now + (EMIT_MIN - elapsed));
                return;
            }
        }
        let block = self.block_at(self.top.min(self.layout.len().saturating_sub(1)));
        for server in self.servers.iter().filter(|s| s.role() == Role::Editor) {
            server.send_top(line, block + 1);
        }
        self.emitted = Some(line);
        self.last_emit = Some(now);
        self.top_dirty = false;
    }

    // ---- painting ----

    fn paint(&mut self, screen: &mut Screen) -> anyhow::Result<()> {
        self.ensure_window(false);
        let h = self.view_height();
        self.top = self.top.min(self.max_top());
        let width = self.content_width();
        let selection = self.selection;
        let sel_bg = Theme::mix(self.theme.bg, self.theme.accent(), 0.30);
        let hit_bg = Theme::mix(self.theme.bg, self.theme.yellow(), 0.32);
        let cur_bg = Theme::mix(self.theme.bg, self.theme.yellow(), 0.62);
        let find = self.find.as_ref();
        let annos = &self.annos;
        let now = Instant::now();
        let mut rows = Vec::with_capacity(h);
        for y in 0..h {
            // Never inherit SGR from the previous row: a stale background
            // would be composited over any image on this row.
            let mut s = String::from("\x1b[0m");
            if let Some(row) = self.layout.get(self.top + y) {
                let block = self.block_at(self.top + y);
                let marked = self
                    .changed
                    .get(&block)
                    .is_some_and(|t| now.duration_since(*t) < MARK);
                if marked {
                    let mut a = String::new();
                    docmodel::sgr(
                        &mut a,
                        &Attrs {
                            fg: Some(self.theme.accent()),
                            ..Default::default()
                        },
                    );
                    s.push_str(&a);
                    s.push_str("▎ \x1b[0m");
                } else {
                    s.push_str("  ");
                }
                match row {
                    Row::Text(line) => {
                        let sel = selection.and_then(|s| s.range_on(self.top + y, width));
                        let mut hits = Vec::new();
                        if let Some(f) = find {
                            for (i, m) in f.matches.iter().enumerate() {
                                if m.row == self.top + y {
                                    hits.push((m.from, m.to, Some(i) == f.current));
                                }
                            }
                        }
                        let mut marks = Vec::new();
                        for a in annos {
                            let bg = self.theme.bg.mix(a.color, a.alpha);
                            for m in &a.matches {
                                if m.row == self.top + y {
                                    marks.push((m.from, m.to, bg));
                                }
                            }
                        }
                        if sel.is_some() || !hits.is_empty() || !marks.is_empty() {
                            search::painted_line(
                                line, width, sel, &hits, &marks, sel_bg, hit_bg, cur_bg,
                            )
                            .encode_into(&mut s, width);
                        } else {
                            line.encode_into(&mut s, width);
                        }
                    }
                    Row::Image { id, row, cols } => {
                        s.push_str(&kgp::placeholder_row(*id, *row, *cols))
                    }
                }
            }
            rows.push(s);
        }

        let total = self.layout.len().max(1);
        let pct = if self.layout.len() <= self.view_height() {
            100
        } else {
            (self.top + self.view_height()).min(total) * 100 / total
        };
        let mut right = format!("{pct}%");
        if self.follow {
            right.push_str(" · follow");
        }
        if !self.graphics {
            right.push_str(" · text only");
        }
        if let Some(l) = self.latency {
            right.push_str(&format!(" · {:.1}ms", l.as_secs_f64() * 1000.0));
        }
        if let Some(f) = &self.find {
            let cur = f.current.map(|i| i + 1).unwrap_or(0);
            let mark = if f.forward { '/' } else { '?' };
            right.push_str(&format!(" · {mark}{} {cur}/{}", f.query, f.matches.len()));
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
        )?;

        let busy = !self.pending.is_empty()
            || self
                .diagrams
                .values()
                .any(|d| matches!(d, Diagram::Pending));
        if !busy && self.settle_until.is_none() {
            if let Some(t) = self.edit_started.take() {
                self.latency = Some(t.elapsed());
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        let mut out = Vec::new();
        for m in self.media.values() {
            kgp::delete(&mut out, m.id);
        }
        for block in self.img_blocks.values() {
            for m in &block.tiles {
                kgp::delete(&mut out, m.id);
            }
        }
        use std::io::Write;
        let _ = std::io::stdout().write_all(&out);
    }
}

enum Kind {
    Heading(u8, String),
    Mermaid(String),
    Math(String),
    Image(String),
    Text,
}

/// Approximate height of a block, in rows, before it has been laid out. Only
/// used for blocks outside the visible window; a block's real height replaces
/// the estimate as soon as it is loaded.
fn estimate_rows(node: &doc::Node, width: usize, graphics: bool) -> usize {
    let width = width.max(1);
    fn fit(cols: usize, width: usize) -> usize {
        cols.div_ceil(width).max(1)
    }
    fn spans_width(spans: &[doc::Span]) -> usize {
        spans.iter().map(|s| docmodel::display_width(&s.text)).sum()
    }
    fn nodes_rows(nodes: &[doc::Node], width: usize, graphics: bool) -> usize {
        nodes
            .iter()
            .map(|n| estimate_rows(n, width, graphics))
            .sum()
    }
    fn items_rows(items: &[doc::Item], width: usize, graphics: bool) -> usize {
        items
            .iter()
            .map(|it| nodes_rows(&it.children, width, graphics))
            .sum()
    }
    let rows = match node {
        doc::Node::Heading { spans, .. } | doc::Node::Para(spans) => fit(spans_width(spans), width),
        doc::Node::Image { .. } => {
            if graphics {
                8
            } else {
                1
            }
        }
        doc::Node::Code { text, .. } => text.lines().count().max(1),
        doc::Node::Mermaid(_) => {
            if graphics {
                10
            } else {
                fit(20, width)
            }
        }
        doc::Node::Math { .. } => {
            if graphics {
                3
            } else {
                1
            }
        }
        doc::Node::Quote { children, .. } => nodes_rows(children, width, graphics),
        doc::Node::List { items, .. } => items_rows(items, width, graphics),
        doc::Node::Definition { body, .. } => 1 + nodes_rows(body, width, graphics),
        doc::Node::Frontmatter(meta) => meta.len() + 2,
        doc::Node::Rule => 1,
        doc::Node::Table { head, rows, .. } => head.len() + rows.len() + 1,
        doc::Node::Html(html) => html.lines().count().max(1),
    };
    rows.max(1)
}

/// Whether a heading (already slugified `anchor` plus its plain title)
/// matches a link fragment. GitHub strips a `user-content-` prefix on
/// duplicate anchors, and hand-written anchors often use the raw title.
fn anchor_matches(anchor: &str, title: &str, frag: &str) -> bool {
    let raw = frag.trim();
    let raw = raw.strip_prefix("user-content-").unwrap_or(raw);
    let slug = doc::slugify(raw);
    anchor.eq_ignore_ascii_case(raw)
        || (!slug.is_empty() && anchor == slug)
        || title.trim().eq_ignore_ascii_case(raw)
}

/// Text in display columns `[from, to)` of `line`.
fn text_between(line: &Line, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for cell in &line.cells {
        for ch in cell.text.chars() {
            let start = col;
            col += docmodel::char_cols(ch);
            if start >= from && start < to {
                out.push(ch);
            }
        }
    }
    out
}

/// `line` with display columns `[from, to)` painted in `bg`. Trailing blank
/// cells inside the range are included so multi-line selections read as one
/// block instead of ragged text lines.
#[cfg(test)]
fn selection_line(line: &Line, from: usize, to: usize, width: usize, bg: Rgb) -> Line {
    search::painted_line(line, width, Some((from, to)), &[], &[], bg, bg, bg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_image_paths() {
        // resolve() is exercised through the app in integration; the path
        // logic itself is covered by render-img.
        let s = "![x](a.png)";
        let d = doc::parse(s);
        assert!(matches!(&d.blocks[0].node, doc::Node::Image { url } if url == "a.png"));
    }

    fn line(text: &str) -> Line {
        let mut l = Line::default();
        l.cells.push(Cell::new(text, Attrs::default()));
        l
    }

    #[test]
    fn anchors_match_slugs_titles_and_user_content_prefixes() {
        assert!(anchor_matches("install", "Install", "install"));
        assert!(anchor_matches("install", "Install", "Install"));
        assert!(anchor_matches("install", "Install", "user-content-install"));
        assert!(anchor_matches("install", "Install", "Install "));
        assert!(anchor_matches("54-编辑器", "5.4 编辑器", "5.4 编辑器"));
        assert!(!anchor_matches("install", "Install", "installing"));
    }

    #[test]
    fn link_at_finds_the_cell_under_a_column() {
        let mut line = line("see ");
        line.cells.push(Cell {
            text: "docs".into(),
            attrs: Attrs::default(),
            url: Some("file:///tmp/docs.md".into()),
        });
        let mut app = test_app();
        app.layout = vec![Row::Text(line)];
        assert_eq!(
            app.link_at(Pos { row: 0, col: 4 }).as_deref(),
            Some("file:///tmp/docs.md")
        );
        assert_eq!(app.link_at(Pos { row: 0, col: 2 }), None);
        assert_eq!(app.link_at(Pos { row: 0, col: 20 }), None);
        assert_eq!(app.link_at(Pos { row: 5, col: 0 }), None);
    }

    #[test]
    fn internal_anchors_stay_out_of_osc8() {
        let app = test_app();
        let mut lines = vec![line("a")];
        lines[0].cells[0].url = Some("#install".into());
        app.localize_links(&mut lines);
        assert_eq!(lines[0].cells[0].url.as_deref(), Some("#install"));
        let mut s = String::new();
        lines[0].encode_into(&mut s, 10);
        assert!(!s.contains("\x1b]8;;#"), "{s:?}");
    }

    #[test]
    fn relative_links_become_absolute_file_urls() {
        let mut app = test_app();
        app.path = PathBuf::from("/tmp/docs/notes.md");
        let mut lines = vec![line("a")];
        lines[0].cells[0].url = Some("../ARCH.md#54-rex".into());
        app.localize_links(&mut lines);
        let url = lines[0].cells[0].url.clone().unwrap();
        assert!(url.starts_with("file:///tmp/"), "{url}");
        assert!(url.ends_with("ARCH.md#54-rex"), "{url}");
        assert!(url.contains("/tmp/ARCH.md"), "{url}");
    }

    fn test_app() -> App {
        test_app_done().0
    }

    /// An app plus the receiver its background jobs report to.
    fn test_app_done() -> (App, Receiver<Done>) {
        let dir = std::env::temp_dir();
        let (fs_tx, _fs_rx) = unbounded::<Vec<PathBuf>>();
        let watcher = notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
            let _ = fs_tx.send(Vec::new());
        })
        .unwrap();
        let (done_tx, done_rx) = unbounded();
        let (pele_tx, _pele_rx) = unbounded();
        let app = App {
            name: "notes.md".into(),
            path: dir.join("notes.md"),
            src_hash: None,
            doc: doc::Doc { blocks: Vec::new() },
            theme: Theme::dark_default(),
            graphics: false,
            cell: PixelCell { w: 8, h: 16 },
            cols: 80,
            rows: 24,
            max_width: 0,
            width_override: None,
            top: 0,
            follow: false,
            layout: Vec::new(),
            starts: Vec::new(),
            heights: Vec::new(),
            loaded: Vec::new(),
            blocks_stale: false,
            text_cache: HashMap::new(),
            pele: pele::Pele::spawn(pele_tx),
            pele_tags: HashMap::new(),
            diagrams: HashMap::new(),
            maths: HashMap::new(),
            media: HashMap::new(),
            img_blocks: HashMap::new(),
            remote_bytes: HashMap::new(),
            remote_failed: HashSet::new(),
            failed_images: HashSet::new(),
            pending: HashSet::new(),
            wanted: HashSet::new(),
            stale: HashMap::new(),
            done_tx,
            changed: HashMap::new(),
            settle_until: None,
            cell_dirty: false,
            edit_started: None,
            latency: None,
            message: None,
            message_until: None,
            selection: None,
            mouse: None,
            prompt: None,
            find: None,
            history: Vec::new(),
            ipc_root: None,
            watcher,
            watched_dir: PathBuf::new(),
            lines: srcmap::LineMap::default(),
            servers: Vec::new(),
            ipc_idle: None,
            annos: Vec::new(),
            want_reload: false,
            ipc_scroll: false,
            top_dirty: false,
            seen_top: 0,
            emitted: None,
            emit_at: None,
            last_emit: None,
            out: Vec::new(),
        };
        (app, done_rx)
    }

    fn test_screen() -> Screen {
        let theme = Theme::dark_default();
        let caps = Caps {
            rows: 24,
            cols: 80,
            cell: (8, 16),
            graphics: true,
            placeholders: true,
            file_transfer: false,
            terminal_theme: theme.clone(),
        };
        Screen::new(caps, theme)
    }

    #[test]
    fn math_block_reserves_its_raster_height() {
        let mut app = test_app();
        app.graphics = true;
        app.doc = doc::parse("$$\n\\frac{a}{b} = \\sqrt{c}\n$$\n");
        let mut screen = test_screen();
        app.relayout(&mut screen);
        assert_eq!(app.maths.len(), 1, "formula was typeset once");
        let flat = app.maths.values().next().unwrap().as_ref().unwrap().clone();
        let width = app.content_width() as u16;
        let (_, rows, _) = raster::math_cells(flat.w, flat.h, app.cell, width);
        assert!(rows > 0);
        assert_eq!(
            app.layout.len(),
            rows as usize,
            "the pending raster keeps its final height"
        );
    }

    #[test]
    fn only_blocks_near_the_viewport_are_laid_out() {
        let mut src = String::new();
        for i in 0..500 {
            src.push_str(&format!("paragraph {i}\n\n"));
        }
        let mut app = test_app();
        app.doc = doc::parse(&src);
        let mut screen = test_screen();
        app.relayout(&mut screen);
        assert_eq!(app.doc.blocks.len(), 500);
        let loaded = app.loaded.iter().filter(|l| **l).count();
        assert!(loaded < 100, "laid out {loaded} blocks at open");
        assert!(app.layout.len() > 500, "the document keeps its full height");

        // Jumping to the end releases the blocks that scrolled away.
        app.top = app.max_top();
        app.ensure_window(false);
        assert!(!app.loaded[0], "the top block should be unloaded");
        assert!(app.loaded[499], "the last block should be loaded");
    }

    #[test]
    fn image_blocks_decode_off_thread_then_land_in_the_layout() {
        // 1x1 transparent PNG.
        const PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 252, 207,
            192, 80, 15, 0, 4, 133, 1, 128, 132, 169, 140, 33, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let dir = std::env::temp_dir().join(format!("docp-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), PNG).unwrap();
        let path = dir.join("notes.md");
        let src = "![shot](shot.png)\n";
        std::fs::write(&path, src).unwrap();

        let (mut app, done) = test_app_done();
        app.graphics = true;
        app.path = path;
        app.doc = doc::parse(src);
        let mut screen = test_screen();
        app.relayout(&mut screen);
        assert!(app.img_blocks.is_empty(), "decode must not run inline");

        // The pool reports back; the next relayout adopts the tiles.
        let d = done.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(app.on_done(d));
        app.relayout(&mut screen);
        assert_eq!(
            app.img_blocks.len(),
            1,
            "image block was adopted: {:?}",
            app.message
        );
        assert!(
            app.layout.iter().any(|r| matches!(r, Row::Image { .. })),
            "image rows replaced the text placeholder"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn math_block_without_graphics_is_unicode_text() {
        let mut app = test_app();
        app.graphics = false;
        app.doc = doc::parse("$$\n\\frac{a}{b}\n$$\n");
        let mut screen = test_screen();
        app.relayout(&mut screen);
        assert!(app.maths.is_empty());
        let text: String = app
            .layout
            .iter()
            .flat_map(|r| match r {
                Row::Text(l) => l.cells.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
                Row::Image { .. } => Vec::new(),
            })
            .collect();
        assert!(text.contains("a/b"), "{text}");
    }

    fn search_layout(needles: &[usize]) -> Vec<Row> {
        (0..10)
            .map(|i| {
                Row::Text(line(if needles.contains(&i) {
                    "needle here"
                } else {
                    "haystack"
                }))
            })
            .collect()
    }

    #[test]
    fn search_jumps_forward_through_hits_and_wraps() {
        let mut app = test_app();
        app.rows = 4; // 3 body rows
        app.layout = search_layout(&[1, 5, 8]);
        app.start_search("needle".into(), true);
        let find = app.find.as_ref().unwrap();
        assert_eq!(find.matches.len(), 3);
        assert_eq!(find.current, Some(0));
        assert_eq!(app.top, 0);

        app.advance_find(true);
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));
        assert_eq!(app.top, 4);

        app.advance_find(true);
        assert_eq!(app.find.as_ref().unwrap().current, Some(2));
        assert_eq!(app.top, 7);

        app.advance_find(true);
        assert_eq!(app.find.as_ref().unwrap().current, Some(0));
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("bottom"));
    }

    #[test]
    fn search_backward_starts_at_or_before_the_top_and_wraps() {
        let mut app = test_app();
        app.rows = 4;
        app.layout = search_layout(&[1, 5, 8]);
        app.top = 7;
        app.start_search("needle".into(), false);
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));
        assert_eq!(app.top, 4);

        app.advance_find(false);
        assert_eq!(app.find.as_ref().unwrap().current, Some(0));
        assert_eq!(app.top, 0);

        app.advance_find(false);
        assert_eq!(app.find.as_ref().unwrap().current, Some(2));
        assert!(app.message.as_deref().unwrap_or_default().contains("top"));
    }

    #[test]
    fn relayout_keeps_the_current_hit_when_it_still_matches() {
        let mut app = test_app();
        app.rows = 4;
        app.layout = search_layout(&[1, 5, 8]);
        app.start_search("needle".into(), true);
        app.advance_find(true);
        assert_eq!(app.find.as_ref().unwrap().current, Some(1));

        app.layout = search_layout(&[1, 4, 5, 8]);
        app.recompute_matches();
        let find = app.find.as_ref().unwrap();
        assert_eq!(find.matches.len(), 4);
        assert_eq!(find.current, Some(2)); // row 5, now the third hit
    }

    #[test]
    fn empty_search_results_flash_pattern_not_found() {
        let mut app = test_app();
        app.layout = search_layout(&[]);
        app.start_search("needle".into(), true);
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("pattern not found"));
    }

    #[test]
    fn selection_range_includes_cursor_cell_and_clamps() {
        let sel = Selection {
            anchor: Pos { row: 2, col: 3 },
            cursor: Pos { row: 2, col: 5 },
            dragging: false,
        };
        assert_eq!(sel.range_on(2, 80), Some((3, 6)));
        assert_eq!(sel.range_on(1, 80), None);
        let sel = Selection {
            anchor: Pos { row: 1, col: 0 },
            cursor: Pos { row: 3, col: 200 },
            dragging: false,
        };
        assert_eq!(sel.range_on(2, 40), Some((0, 40)));
        assert_eq!(sel.range_on(3, 40), Some((0, 40)));
    }

    #[test]
    fn selection_text_clips_display_columns() {
        let l = line("ab中文cd");
        // Columns: a0 b1 中2-3 文4-5 c6 d7
        assert_eq!(text_between(&l, 1, 4), "b中");
        assert_eq!(text_between(&l, 2, 5), "中文");
        assert_eq!(text_between(&l, 6, 20), "cd");
    }

    #[test]
    fn selection_line_tints_only_selected_columns() {
        let bg = Rgb(10, 20, 30);
        let out = selection_line(&line("abcd"), 1, 3, 80, bg);
        let texts: Vec<&str> = out.cells.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["a", "bc", "d"]);
        assert_eq!(out.cells[1].attrs.bg, Some(bg));
        assert_eq!(out.cells[0].attrs.bg, None);
    }

    #[test]
    fn selection_line_pads_blank_cells_to_the_cursor() {
        let bg = Rgb(10, 20, 30);
        let out = selection_line(&line("ab"), 0, 6, 80, bg);
        assert_eq!(out.width(), 6);
        assert_eq!(out.cells.last().unwrap().text, "    ");
        assert_eq!(out.cells.last().unwrap().attrs.bg, Some(bg));
    }
}
