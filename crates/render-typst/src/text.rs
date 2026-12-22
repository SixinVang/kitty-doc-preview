//! Text extraction, search hits, and source/click/outline mapping.
//!
//! Positions are in page points (1/72 inch) with a top-left origin and y
//! growing downwards, matching [`typst::layout::Frame`] and `render_pdf::Hit`
//! semantics.
//!
//! The module walks [`typst::layout::Frame`] items directly for text runs and
//! link rectangles, and delegates source mapping to `typst-ide`'s
//! `jump_from_cursor` / `jump_from_click` so click and cursor mappings stay in
//! sync with Typst's own span handling.

use std::cmp::Ordering;

use typst::foundations::NativeElement;
use typst::layout::{Abs, Frame, FrameItem, Page, PagedDocument, Point, Transform};
use typst::model::{Destination, HeadingElem, Outlinable};
use typst::syntax::{FileId, Source, Span};
use typst::text::TextItem;
use typst::visualize::{Curve, FillRule};
use typst::{World, WorldExt};
use typst_ide::{IdeWorld, Jump};

/// One positioned run of text on a page, rects in page points, top-left origin.
#[derive(Clone, Debug)]
pub struct TextRun {
    pub text: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    /// Source span if available.
    pub span: Option<Span>,
    /// Resolved byte range and file path/vpath if resolvable via world.
    pub source: Option<SourceRange>,
    /// URL target if this run is inside a `Link` item with a URL destination.
    pub link: Option<String>,
}

/// A resolved source location: file path/vpath plus byte range.
#[derive(Clone, Debug)]
pub struct SourceRange {
    pub file: String,
    pub start: usize,
    pub end: usize,
}

/// Text runs on one page.
#[derive(Clone, Debug, Default)]
pub struct PageText {
    pub runs: Vec<TextRun>,
}

impl PageText {
    /// Plain text of the page in reading order (lines separated by `\n`).
    pub fn plain_text(&self) -> String {
        page_plain_text(&self.runs)
    }
}

/// A search hit in page points (same shape as `render_pdf::Hit` semantics).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub page: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// A source cursor target on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct JumpTarget {
    pub page: usize,
    pub x: f32,
    pub y: f32,
}

/// Page click result.
#[derive(Clone, Debug, PartialEq)]
pub enum ClickTarget {
    Source { file: String, offset: usize },
    Url(String),
}

/// A heading entry in the document outline.
#[derive(Clone, Debug)]
pub struct OutlineEntry {
    pub title: String,
    pub level: usize,
    pub page: Option<usize>,
    pub line: Option<usize>,
}

/// A URL link rectangle on a page.
#[derive(Clone, Debug)]
pub struct LinkRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub target: String,
}

/// Walk `FrameItem`s recursively (applying `Group` transforms) to extract
/// positioned text runs.
pub fn extract_page_text(page: &Page, world: Option<&dyn World>) -> PageText {
    let runs = extract_raw_runs(page, world)
        .into_iter()
        .map(|run| TextRun {
            text: run.text,
            x0: run.x0,
            y0: run.y0,
            x1: run.x1,
            y1: run.y1,
            span: run.span,
            source: run.source,
            link: run.link,
        })
        .collect();
    PageText { runs }
}

/// Extract text runs for all pages.
pub fn extract_text(doc: &PagedDocument, world: Option<&dyn World>) -> Vec<PageText> {
    doc.pages
        .iter()
        .map(|page| extract_page_text(page, world))
        .collect()
}

/// Plain text of the full document (for `--cat` fallback / tests).
pub fn document_text(doc: &PagedDocument, world: Option<&dyn World>) -> String {
    let mut out = String::new();
    for page in extract_text(doc, world) {
        out.push_str(&page.plain_text());
    }
    out
}

/// Search over extracted text runs. Matches may span run boundaries within a
/// line; one `Hit` is returned per match, ordered by page, then y, then x.
///
/// `case_sensitive` is honored literally (the caller applies smartcase by
/// passing `true` when the needle contains an uppercase letter).
pub fn search(
    doc: &PagedDocument,
    world: Option<&dyn World>,
    needle: &str,
    case_sensitive: bool,
) -> Vec<Hit> {
    if needle.is_empty() {
        return Vec::new();
    }

    let mut hits = Vec::new();
    for (page_idx, page) in doc.pages.iter().enumerate() {
        let runs = extract_raw_runs(page, world);
        if runs.is_empty() {
            continue;
        }
        for line in group_lines(&runs) {
            let line_text = build_line_text(&runs, &line);
            if line_text.text.is_empty() {
                continue;
            }

            let lowered;
            let (haystack, orig_map): (&str, Option<&[usize]>) = if case_sensitive {
                (&line_text.text, None)
            } else {
                lowered = lowercase_with_map(&line_text.text);
                (&lowered.0, Some(lowered.1.as_slice()))
            };
            let lowered_needle;
            let needle_ref = if case_sensitive {
                needle
            } else {
                lowered_needle = needle.to_lowercase();
                lowered_needle.as_str()
            };

            let mut cursor = 0usize;
            while cursor <= haystack.len() {
                let Some(rel) = haystack[cursor..].find(needle_ref) else {
                    break;
                };
                let mstart = cursor + rel;
                let mend = mstart + needle_ref.len();
                let (orig_start, orig_end) = match orig_map {
                    Some(map) => (
                        *map.get(mstart).unwrap_or(&line_text.text.len()),
                        *map.get(mend).unwrap_or(&line_text.text.len()),
                    ),
                    None => (mstart, mend),
                };
                if let Some((x0, y0, x1, y1)) = match_rect(&runs, &line_text, orig_start, orig_end)
                {
                    hits.push(Hit {
                        page: page_idx,
                        x0,
                        y0,
                        x1,
                        y1,
                    });
                }
                cursor = if mend > cursor { mend } else { cursor + 1 };
            }
        }
    }

    hits.sort_by(|a, b| {
        a.page
            .cmp(&b.page)
            .then_with(|| cmp_f32(a.y0, b.y0))
            .then_with(|| cmp_f32(a.x0, b.x0))
    });
    hits
}

/// Source cursor -> page position(s) via `typst_ide::jump_from_cursor`.
///
/// `line` is 1-based; `col` is a byte offset within the line (defaults to 0,
/// the start of the line). When `col` is 0 and the line starts with markup
/// (e.g. `= Heading`), the line is scanned forward for its first mapped text.
pub fn jump_from_cursor<W: IdeWorld>(
    _world: &W,
    doc: &PagedDocument,
    source: &Source,
    line: usize,
    col: usize,
) -> Vec<JumpTarget> {
    let text = source.text();
    let line_idx = line.saturating_sub(1);
    let line_start = source
        .lines()
        .line_to_byte(line_idx)
        .unwrap_or(text.len())
        .min(text.len());
    let line_end = source
        .lines()
        .line_to_byte(line_idx + 1)
        .unwrap_or(text.len())
        .min(text.len());

    let mut cursor = line_start.saturating_add(col).min(text.len());
    while cursor > line_start && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }

    let mut positions = typst_ide::jump_from_cursor(doc, source, cursor);
    if positions.is_empty() && col == 0 {
        let mut scan = line_start;
        while scan < line_end {
            positions = typst_ide::jump_from_cursor(doc, source, scan);
            if !positions.is_empty() {
                break;
            }
            scan += text[scan..].chars().next().map_or(1, |c| c.len_utf8());
        }
    }

    positions
        .into_iter()
        .map(|pos| JumpTarget {
            page: pos.page.get().saturating_sub(1),
            x: pos.point.x.to_pt() as f32,
            y: pos.point.y.to_pt() as f32,
        })
        .collect()
}

/// Page click -> source file/byte offset or URL via `typst_ide::jump_from_click`.
///
/// `page` is 0-based and `x`/`y` are in page points with a top-left origin.
/// Internal document jumps (`Jump::Position`, e.g. footnote references) are
/// not represented by [`ClickTarget`] and yield `None`.
pub fn jump_from_click<W: IdeWorld>(
    world: &W,
    doc: &PagedDocument,
    page: usize,
    x: f32,
    y: f32,
) -> Option<ClickTarget> {
    let page_obj = doc.pages.get(page)?;
    let click = Point::new(Abs::pt(f64::from(x)), Abs::pt(f64::from(y)));
    let jump = typst_ide::jump_from_click(world, doc, &page_obj.frame, click)?;
    Some(match jump {
        Jump::File(id, offset) => ClickTarget::Source {
            file: file_display(id),
            offset,
        },
        Jump::Url(url) => ClickTarget::Url(url.to_string()),
        Jump::Position(_) => return None,
    })
}

/// Document outline (headings) from the introspector.
///
/// `page` is a 0-based page index and `line` is a 1-based source line when the
/// heading has a resolvable source span.
pub fn outline<W: IdeWorld>(world: &W, doc: &PagedDocument) -> Vec<OutlineEntry> {
    let selector = HeadingElem::ELEM.select();
    let mut entries: Vec<((usize, f32, f32), OutlineEntry)> = Vec::new();

    for elem in doc.introspector.query(&selector).iter() {
        let Some(heading) = elem.to_packed::<HeadingElem>() else {
            continue;
        };
        if !heading.outlined() {
            continue;
        }

        let position = elem.location().map(|loc| doc.introspector.position(loc));
        let page = position.map(|pos| pos.page.get().saturating_sub(1));
        let line = heading
            .span()
            .id()
            .zip(world.range(heading.span()))
            .and_then(|(id, range)| {
                let source = world.source(id).ok()?;
                source.lines().byte_to_line(range.start).map(|l| l + 1)
            });

        let sort_key = match position {
            Some(pos) => (
                pos.page.get().saturating_sub(1),
                pos.point.y.to_pt() as f32,
                pos.point.x.to_pt() as f32,
            ),
            None => (usize::MAX, 0.0, 0.0),
        };
        entries.push((
            sort_key,
            OutlineEntry {
                title: heading.body().plain_text().to_string(),
                level: heading.level().get(),
                page,
                line,
            },
        ));
    }

    entries.sort_by(|a, b| {
        a.0 .0
            .cmp(&b.0 .0)
            .then_with(|| cmp_f32(a.0 .1, b.0 .1))
            .then_with(|| cmp_f32(a.0 .2, b.0 .2))
    });
    entries.into_iter().map(|(_, entry)| entry).collect()
}

/// Links on a page (URL destination rects in points), extracted from
/// `FrameItem::Link`.
///
/// Only URL destinations are returned; internal position/location links are
/// skipped because they cannot be represented as a target string here.
pub fn page_links(page: &Page) -> Vec<LinkRect> {
    fn walk(frame: &Frame, map: &Affine, out: &mut Vec<LinkRect>) {
        for (pos, item) in frame.items() {
            match item {
                FrameItem::Group(group) => {
                    let child = map.then(&group_affine(*pos, group.transform));
                    walk(&group.frame, &child, out);
                }
                FrameItem::Link(Destination::Url(url), size) => {
                    let (x0, y0, x1, y1) = map.map_rect(
                        pos.x.to_pt(),
                        pos.y.to_pt(),
                        pos.x.to_pt() + size.x.to_pt(),
                        pos.y.to_pt() + size.y.to_pt(),
                    );
                    out.push(LinkRect {
                        x0,
                        y0,
                        x1,
                        y1,
                        target: url.to_string(),
                    });
                }
                _ => {}
            }
        }
    }

    let mut out = Vec::new();
    walk(&page.frame, &Affine::identity(), &mut out);
    out.sort_by(|a, b| cmp_f32(a.y0, b.y0).then_with(|| cmp_f32(a.x0, b.x0)));
    out
}

// --- Internal extraction -------------------------------------------------

/// A glyph's rectangle in page coordinates plus its byte range in the run text.
#[derive(Clone, Debug)]
struct GlyphBox {
    start: usize,
    end: usize,
    x0: f32,
    x1: f32,
}

/// Internal text run retaining per-glyph x extents for precise search hits.
#[derive(Clone, Debug)]
struct RawRun {
    text: String,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    span: Option<Span>,
    source: Option<SourceRange>,
    link: Option<String>,
    glyphs: Vec<GlyphBox>,
}

fn extract_raw_runs(page: &Page, world: Option<&dyn World>) -> Vec<RawRun> {
    let mut runs = Vec::new();
    let mut links = Vec::new();
    let mut clips = Vec::new();
    walk_frame(
        &page.frame,
        &Affine::identity(),
        &mut clips,
        &mut links,
        &mut runs,
        world,
    );
    assign_links(&mut runs, &links);
    runs
}

/// 2D affine transform in point units: `(x, y) -> (sx*x + kx*y + tx,
/// ky*x + sy*y + ty)`.
#[derive(Clone, Copy, Debug)]
struct Affine {
    sx: f64,
    kx: f64,
    ky: f64,
    sy: f64,
    tx: f64,
    ty: f64,
}

impl Affine {
    fn identity() -> Self {
        Self {
            sx: 1.0,
            kx: 0.0,
            ky: 0.0,
            sy: 1.0,
            tx: 0.0,
            ty: 0.0,
        }
    }

    fn map(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.sx * x + self.kx * y + self.tx,
            self.ky * x + self.sy * y + self.ty,
        )
    }

    /// Compose `self` after `child`: maps child-local coords to page coords.
    fn then(&self, child: &Affine) -> Affine {
        Affine {
            sx: self.sx * child.sx + self.kx * child.ky,
            kx: self.sx * child.kx + self.kx * child.sy,
            ky: self.ky * child.sx + self.sy * child.ky,
            sy: self.ky * child.kx + self.sy * child.sy,
            tx: self.sx * child.tx + self.kx * child.ty + self.tx,
            ty: self.ky * child.tx + self.sy * child.ty + self.ty,
        }
    }

    fn inverse(&self) -> Option<Affine> {
        let det = self.sx * self.sy - self.kx * self.ky;
        if det.abs() < 1e-12 {
            return None;
        }
        let inv = 1.0 / det;
        let sx = self.sy * inv;
        let kx = -self.kx * inv;
        let ky = -self.ky * inv;
        let sy = self.sx * inv;
        Some(Affine {
            sx,
            kx,
            ky,
            sy,
            tx: -(sx * self.tx + kx * self.ty),
            ty: -(ky * self.tx + sy * self.ty),
        })
    }

    fn map_rect(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> (f32, f32, f32, f32) {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
            let (px, py) = self.map(x, y);
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        (min_x as f32, min_y as f32, max_x as f32, max_y as f32)
    }
}

/// Map a group's child-frame coordinates into its parent frame: apply the
/// group transform, then add the group's item position.
fn group_affine(pos: Point, transform: Transform) -> Affine {
    let zero = Point::zero().transform(transform);
    let unit_x = Point::new(Abs::pt(1.0), Abs::zero()).transform(transform);
    let unit_y = Point::new(Abs::zero(), Abs::pt(1.0)).transform(transform);
    Affine {
        sx: (unit_x.x - zero.x).to_pt(),
        kx: (unit_y.x - zero.x).to_pt(),
        ky: (unit_x.y - zero.y).to_pt(),
        sy: (unit_y.y - zero.y).to_pt(),
        tx: zero.x.to_pt() + pos.x.to_pt(),
        ty: zero.y.to_pt() + pos.y.to_pt(),
    }
}

struct ClipRef<'a> {
    curve: &'a Curve,
    to_local: Affine,
}

fn walk_frame<'a>(
    frame: &'a Frame,
    map: &Affine,
    clips: &mut Vec<ClipRef<'a>>,
    links: &mut Vec<LinkRect>,
    runs: &mut Vec<RawRun>,
    world: Option<&dyn World>,
) {
    for (pos, item) in frame.items() {
        match item {
            FrameItem::Group(group) => {
                let child_map = map.then(&group_affine(*pos, group.transform));
                let pushed = match &group.clip {
                    Some(curve) => match child_map.inverse() {
                        Some(to_local) => {
                            clips.push(ClipRef { curve, to_local });
                            true
                        }
                        None => false,
                    },
                    None => false,
                };
                walk_frame(&group.frame, &child_map, clips, links, runs, world);
                if pushed {
                    clips.pop();
                }
            }
            FrameItem::Text(text) => {
                if let Some(run) = raw_run(text, *pos, map, clips, world) {
                    runs.push(run);
                }
            }
            FrameItem::Link(Destination::Url(url), size) => {
                let (x0, y0, x1, y1) = map.map_rect(
                    pos.x.to_pt(),
                    pos.y.to_pt(),
                    pos.x.to_pt() + size.x.to_pt(),
                    pos.y.to_pt() + size.y.to_pt(),
                );
                links.push(LinkRect {
                    x0,
                    y0,
                    x1,
                    y1,
                    target: url.to_string(),
                });
            }
            _ => {}
        }
    }
}

fn raw_run(
    text: &TextItem,
    pos: Point,
    map: &Affine,
    clips: &[ClipRef<'_>],
    world: Option<&dyn World>,
) -> Option<RawRun> {
    if text.glyphs.is_empty() {
        return None;
    }

    let size = text.size.to_pt();
    let base_x = pos.x.to_pt();
    let base_y = pos.y.to_pt();
    let mut cursor = 0.0f64;
    let mut glyphs = Vec::with_capacity(text.glyphs.len());
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut span: Option<Span> = None;

    for glyph in &text.glyphs {
        let advance = glyph.x_advance.at(text.size).to_pt();
        let (x0, y0, x1, y1) = map.map_rect(
            base_x + cursor,
            base_y - size,
            base_x + cursor + advance,
            base_y,
        );
        glyphs.push(GlyphBox {
            start: usize::from(glyph.range.start),
            end: usize::from(glyph.range.end),
            x0,
            x1,
        });
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
        cursor += advance;

        if span.is_none() {
            let glyph_span = glyph.span.0;
            if !glyph_span.is_detached() {
                span = Some(glyph_span);
            }
        }
    }

    if !min_x.is_finite() || !max_x.is_finite() {
        return None;
    }

    if !clips.is_empty() {
        let cx = (min_x + max_x) * 0.5;
        let cy = (min_y + max_y) * 0.5;
        for clip in clips {
            let (lx, ly) = clip.to_local.map(f64::from(cx), f64::from(cy));
            if !clip
                .curve
                .contains(FillRule::NonZero, Point::new(Abs::pt(lx), Abs::pt(ly)))
            {
                return None;
            }
        }
    }

    let source = match (span, world) {
        (Some(s), Some(w)) => resolve_source(w, s),
        _ => None,
    };

    Some(RawRun {
        text: text.text.to_string(),
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
        span,
        source,
        link: None,
        glyphs,
    })
}

fn resolve_source(world: &dyn World, span: Span) -> Option<SourceRange> {
    let id = span.id()?;
    let range = world.range(span)?;
    Some(SourceRange {
        file: file_display(id),
        start: range.start,
        end: range.end,
    })
}

fn file_display(id: FileId) -> String {
    let path = id.vpath().as_rootless_path().display().to_string();
    match id.package() {
        Some(package) => format!("{package}/{path}"),
        None => path,
    }
}

fn assign_links(runs: &mut [RawRun], links: &[LinkRect]) {
    if links.is_empty() {
        return;
    }
    for run in runs {
        let cx = (run.x0 + run.x1) * 0.5;
        let cy = (run.y0 + run.y1) * 0.5;
        let mut best: Option<(f32, &str)> = None;
        for link in links {
            if cx >= link.x0 && cx <= link.x1 && cy >= link.y0 && cy <= link.y1 {
                let area = (link.x1 - link.x0) * (link.y1 - link.y0);
                if best.map_or(true, |(best_area, _)| area < best_area) {
                    best = Some((area, link.target.as_str()));
                }
            }
        }
        if let Some((_, target)) = best {
            run.link = Some(target.to_string());
        }
    }
}

// --- Line assembly and search helpers ------------------------------------

trait RunView {
    fn run_text(&self) -> &str;
    fn rect(&self) -> (f32, f32, f32, f32);
}

impl RunView for TextRun {
    fn run_text(&self) -> &str {
        &self.text
    }
    fn rect(&self) -> (f32, f32, f32, f32) {
        (self.x0, self.y0, self.x1, self.y1)
    }
}

impl RunView for RawRun {
    fn run_text(&self) -> &str {
        &self.text
    }
    fn rect(&self) -> (f32, f32, f32, f32) {
        (self.x0, self.y0, self.x1, self.y1)
    }
}

fn cmp_f32(a: f32, b: f32) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

/// Cluster runs into lines by vertical overlap, then order each line by x and
/// lines top-to-bottom.
fn group_lines<T: RunView>(runs: &[T]) -> Vec<Vec<usize>> {
    struct Line {
        y0: f32,
        y1: f32,
        runs: Vec<usize>,
    }

    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by(|&a, &b| {
        let ra = runs[a].rect();
        let rb = runs[b].rect();
        cmp_f32(ra.1, rb.1).then_with(|| cmp_f32(ra.0, rb.0))
    });

    let mut lines: Vec<Line> = Vec::new();
    for idx in order {
        let (_, y0, _, y1) = runs[idx].rect();
        let h = (y1 - y0).max(0.01);
        let mut best: Option<(usize, f32)> = None;
        for (li, line) in lines.iter().enumerate() {
            let lh = (line.y1 - line.y0).max(0.01);
            let min_h = h.min(lh);
            let overlap = line.y1.min(y1) - line.y0.max(y0);
            if overlap >= 0.5 * min_h {
                let ratio = overlap / min_h;
                if best.map_or(true, |(_, best_ratio)| ratio > best_ratio) {
                    best = Some((li, ratio));
                }
            }
        }
        match best {
            Some((li, _)) => {
                let line = &mut lines[li];
                line.y0 = line.y0.min(y0);
                line.y1 = line.y1.max(y1);
                line.runs.push(idx);
            }
            None => lines.push(Line {
                y0,
                y1,
                runs: vec![idx],
            }),
        }
    }

    for line in &mut lines {
        line.runs
            .sort_by(|&a, &b| cmp_f32(runs[a].rect().0, runs[b].rect().0));
    }
    lines.sort_by(|a, b| {
        let ax = a.runs.first().map_or(0.0, |&i| runs[i].rect().0);
        let bx = b.runs.first().map_or(0.0, |&i| runs[i].rect().0);
        cmp_f32(a.y0, b.y0).then_with(|| cmp_f32(ax, bx))
    });
    lines.into_iter().map(|line| line.runs).collect()
}

struct LinePart {
    start: usize,
    end: usize,
    run: usize,
}

struct LineText {
    text: String,
    parts: Vec<LinePart>,
}

fn build_line_text<T: RunView>(runs: &[T], line: &[usize]) -> LineText {
    let mut text = String::new();
    let mut parts = Vec::new();
    let mut prev: Option<(f32, f32, f32)> = None;

    for &idx in line {
        let run = &runs[idx];
        let rt = run.run_text();
        let (x0, y0, x1, y1) = run.rect();
        if let Some((px1, py0, py1)) = prev {
            let h = ((y1 - y0).abs()).min((py1 - py0).abs()).max(1.0);
            let gap = x0 - px1;
            let starts_ws = rt.chars().next().map_or(false, char::is_whitespace);
            let ends_ws = text.chars().last().map_or(true, char::is_whitespace);
            if gap > 0.25 * h && !ends_ws && !starts_ws {
                text.push(' ');
            }
        }
        let start = text.len();
        text.push_str(rt);
        let end = text.len();
        if end > start {
            parts.push(LinePart {
                start,
                end,
                run: idx,
            });
        }
        prev = Some((x1, y0, y1));
    }

    LineText { text, parts }
}

fn page_plain_text(runs: &[TextRun]) -> String {
    let mut out = String::new();
    if runs.is_empty() {
        return out;
    }
    for line in group_lines(runs) {
        let line_text = build_line_text(runs, &line);
        out.push_str(&line_text.text);
        out.push('\n');
    }
    out
}

/// Lowercase `s` char by char, returning a map from each lowered byte offset to
/// its original byte offset (with a trailing sentinel for `s.len()`).
fn lowercase_with_map(s: &str) -> (String, Vec<usize>) {
    let mut lower = String::with_capacity(s.len());
    let mut map = Vec::with_capacity(s.len() + 1);
    for (idx, ch) in s.char_indices() {
        let before = lower.len();
        lower.extend(ch.to_lowercase());
        let produced = lower.len() - before;
        for _ in 0..produced {
            map.push(idx);
        }
    }
    map.push(s.len());
    (lower, map)
}

fn match_rect(
    runs: &[RawRun],
    line: &LineText,
    start: usize,
    end: usize,
) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;

    for part in &line.parts {
        if part.end <= start || part.start >= end {
            continue;
        }
        let run = &runs[part.run];
        let local_start = start.max(part.start) - part.start;
        let local_end = end.min(part.end) - part.start;
        let a = local_start.min(run.text.len());
        let b = local_end.min(run.text.len());
        if b <= a {
            continue;
        }
        let (gx0, gx1) = glyph_x_range(run, a, b);
        min_x = min_x.min(gx0);
        max_x = max_x.max(gx1);
        min_y = min_y.min(run.y0);
        max_y = max_y.max(run.y1);
        any = true;
    }

    any.then_some((min_x, min_y, max_x, max_y))
}

/// Horizontal page extent of bytes `[a, b)` within a run, interpolating inside
/// multi-byte glyphs and falling back to the run rect if no glyph matches.
fn glyph_x_range(run: &RawRun, a: usize, b: usize) -> (f32, f32) {
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for glyph in &run.glyphs {
        if glyph.end <= a || glyph.start >= b {
            continue;
        }
        let len = glyph.end.saturating_sub(glyph.start).max(1) as f32;
        let left_frac = if a <= glyph.start {
            0.0
        } else {
            ((a - glyph.start) as f32 / len).clamp(0.0, 1.0)
        };
        let right_frac = if b >= glyph.end {
            1.0
        } else {
            ((b - glyph.start) as f32 / len).clamp(0.0, 1.0)
        };
        let gx0 = glyph.x0 + (glyph.x1 - glyph.x0) * left_frac;
        let gx1 = glyph.x0 + (glyph.x1 - glyph.x0) * right_frac;
        lo = lo.min(gx0);
        hi = hi.max(gx1);
    }
    if lo.is_finite() && hi.is_finite() && hi > lo {
        return (lo, hi);
    }
    let total = run.text.len().max(1) as f32;
    let f0 = (a as f32 / total).clamp(0.0, 1.0);
    let f1 = (b as f32 / total).clamp(0.0, 1.0);
    let width = run.x1 - run.x0;
    (run.x0 + width * f0, run.x0 + width * f1)
}
