//! Typst view: a [`PagedBackend`] over `render_typst` (compile, rasterise,
//! text) driven by the shared paged engine in [`crate::pagedview`].
//!
//! The Typst world roots at the document's own directory; `[typst] font_paths`
//! and `[typst] package_paths` are handed to `TypstEngine`. `[typst] root`
//! cannot move the world root, so a differing value is reported once on stderr
//! and ignored.
//!
//! Live reload: the backend reports the engine's real file dependencies (main
//! source, includes, images) through [`PagedBackend::watch_paths`], so the
//! paged view's watcher follows them and recompiles after its debounce. A
//! failed compile keeps the last good document on screen and surfaces the
//! diagnostics through [`PagedBackend::status`].
//!
//! Line addressing: [`PagedBackend::line_map`] maps source lines to page
//! positions from the text runs' source spans, which powers `docp ctl goto
//! --line` and editor `sync`/`top`. `--line` on open resolves the line with
//! `text::jump_from_cursor` before the view starts, because the render thread
//! owns the live engine.

use crate::caps::Caps;
use crate::config::TypstSection;
use crate::pagedview::{self, LineAnchor, PagedBackend};
use anyhow::{bail, Result};
use docmodel::Theme;
use image::RgbaImage;
use render_pdf::{Hit, Mark, Meta};
use render_typst::raster::{self, BandMark, Raster};
use render_typst::text;
use render_typst::world::{TypstEngine, WorldOptions};
use std::path::{Path, PathBuf};
use typst::World as _;

/// What the CLI hands a Typst preview.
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
    /// `[typst]` section: extra font/package search paths.
    pub typst: TypstSection,
    /// Cap for the page width in cells (0 = fill the panel width).
    pub max_width: usize,
}

/// World options from the `[typst]` config section. System fonts stay on:
/// Typst documents routinely need CJK faces only system fonts provide.
pub(crate) fn world_options(cfg: &TypstSection) -> WorldOptions {
    WorldOptions {
        font_dirs: cfg.font_paths.clone(),
        package_dirs: cfg.package_paths.clone(),
        include_system_fonts: true,
    }
}

/// Warn when `[typst] root` names a directory other than the document's:
/// [`TypstEngine`] always roots at the file's parent, so the setting is
/// ignored. Returns whether a warning was printed.
pub(crate) fn warn_ignored_root(cfg: &TypstSection, file: &Path) -> bool {
    let Some(root) = &cfg.root else {
        return false;
    };
    let dir = file
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let same = match (std::fs::canonicalize(root), std::fs::canonicalize(dir)) {
        (Ok(a), Ok(b)) => a == b,
        _ => root == dir,
    };
    if same {
        return false;
    }
    eprintln!(
        "docp: [typst] root {} ignored: Typst resolves paths relative to the document directory {}",
        root.display(),
        dir.display()
    );
    true
}

/// Run the Typst view.
pub fn run(file: &Path, caps: Caps, theme: Theme, opts: Options) -> Result<()> {
    let world = world_options(&opts.typst);
    warn_ignored_root(&opts.typst, file);

    // `--line` opens on the page that line maps to. The render thread owns the
    // live engine, so a short-lived one resolves the cursor first.
    let mut page = opts.page;
    let mut pos = None;
    if let Some(line) = opts.line {
        if let Some((p, frac)) = line_position(file, &world, line) {
            page = Some(p + 1);
            pos = Some(frac);
        }
    }

    let paged = pagedview::Options {
        page,
        pos,
        highlight: opts.highlight.as_deref(),
        ipc: opts.ipc.as_deref(),
        control: opts.control.as_deref(),
        max_width: opts.max_width,
    };
    pagedview::run_backend_with::<TypstBackend, _>(file, caps, theme, paged, move |path| {
        TypstBackend::open_with(path, &world)
    })
}

/// Page and fraction of the page height for a 1-based source line, through
/// `text::jump_from_cursor`. `None` when the document does not compile or the
/// line maps to no text.
fn line_position(file: &Path, world_opts: &WorldOptions, line: usize) -> Option<(usize, f32)> {
    let engine = TypstEngine::open(file, world_opts).ok()?;
    let world = engine.world();
    let source = world.source(world.main()).ok()?;
    let target = text::jump_from_cursor(world, engine.doc(), &source, line, 0)
        .into_iter()
        .next()?;
    let page_h = engine.page_sizes().get(target.page)?.1.max(1.0);
    // Land a little above the line so it is not flush with the top edge.
    let frac = (target.y / page_h - 0.05).clamp(0.0, 1.0);
    Some((target.page, frac))
}

/// Typst implementation of [`PagedBackend`]: a compile session plus a cached
/// page rasteriser, both living on the render thread.
pub struct TypstBackend {
    engine: TypstEngine,
    raster: Raster,
    meta: Meta,
    /// Source line anchors for the last good document (see [`PagedBackend::line_map`]).
    line_map: Vec<LineAnchor>,
    /// Files to watch for live reload: the last good document's dependencies,
    /// widened with anything a failed compile touched.
    watch: Vec<PathBuf>,
}

fn meta_of(engine: &TypstEngine) -> Meta {
    let sizes = engine.page_sizes();
    Meta {
        pages: sizes.len(),
        sizes,
    }
}

impl TypstBackend {
    /// Open `path` with explicit world options (the `[typst]` config paths).
    pub fn open_with(path: &Path, config: &WorldOptions) -> Result<Self> {
        let engine = TypstEngine::open(path, config)?;
        let meta = meta_of(&engine);
        if meta.pages == 0 {
            bail!("{} has no pages", path.display());
        }
        Ok(Self {
            line_map: line_anchors(&engine),
            watch: engine.dependencies(),
            engine,
            raster: Raster::new(),
            meta,
        })
    }
}

/// Convert a backend mark (page points, top-left origin) to the rasteriser's
/// band mark, keeping the current-hit flag and any tint.
fn band_mark(mark: &Mark) -> BandMark {
    BandMark {
        x0: mark.hit.x0,
        y0: mark.hit.y0,
        x1: mark.hit.x1,
        y1: mark.hit.y1,
        current: mark.current,
        tint: mark.tint,
    }
}

/// Source-line anchors from the text runs' source spans: a run in the main
/// file maps its 1-based line to the run's page and top y. One anchor per line
/// (the first in reading order), sorted by line.
fn line_anchors(engine: &TypstEngine) -> Vec<LineAnchor> {
    let world = engine.world();
    let main = world.main();
    let Ok(source) = world.source(main) else {
        return Vec::new();
    };
    let main_file = main.vpath().as_rootless_path().display().to_string();
    let mut anchors: Vec<LineAnchor> = Vec::new();
    for (page, page_text) in text::extract_text(engine.doc(), Some(world)).iter().enumerate() {
        for run in &page_text.runs {
            let Some(src) = &run.source else {
                continue;
            };
            if src.file != main_file {
                continue;
            }
            let Some(line) = source.lines().byte_to_line(src.start) else {
                continue;
            };
            anchors.push(LineAnchor {
                line: line + 1,
                page,
                y: run.y0,
            });
        }
    }
    anchors.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.page.cmp(&b.page))
            .then_with(|| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
    });
    anchors.dedup_by_key(|a| a.line);
    anchors
}

impl PagedBackend for TypstBackend {
    const KIND: &'static str = "typst";

    fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, &WorldOptions::default())
    }

    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn page_hash(&self, page: usize) -> Option<u64> {
        self.engine.page_hash(page)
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
        let Some(page_obj) = self.engine.pages().get(page) else {
            bail!("page {} out of range ({} pages)", page + 1, self.meta.pages);
        };
        if w == 0 || h == 0 {
            bail!("empty band {w}x{h}");
        }
        // typst-render has no band entry point: `Raster` renders the page once
        // (cached by page hash + scale) and crops it. Clip the request to the
        // page raster first, then pad back to the requested size with white so
        // a viewport reaching past the page edge keeps its tile geometry.
        let (page_w, page_h) = raster::page_pixel_size(page_obj, scale);
        let x1 = (u64::from(x0) + u64::from(w)).min(u64::from(page_w)) as u32;
        let y1 = (u64::from(y0) + u64::from(h)).min(u64::from(page_h)) as u32;
        let clipped = x0 < x1 && y0 < y1;
        let band_marks: Vec<BandMark> = marks.iter().map(band_mark).collect();
        let mut img = if clipped {
            self.raster
                .render_band(page_obj, scale, x0, y0, x1 - x0, y1 - y0, &band_marks)?
        } else {
            RgbaImage::new(0, 0)
        };
        if img.width() != w || img.height() != h {
            // The clipped band starts at the requested origin, so it pastes at
            // (0, 0); everything beyond the page edge stays white like PDF.
            let mut padded = RgbaImage::from_pixel(w, h, image::Rgba([255, 255, 255, 255]));
            if clipped {
                image::imageops::overlay(&mut padded, &img, 0, 0);
            }
            img = padded;
        }
        Ok(img)
    }

    fn search(&mut self, needle: &str) -> Result<Vec<(usize, Hit)>> {
        // Smartcase: any uppercase character in the needle makes it exact.
        let case_sensitive = needle.chars().any(char::is_uppercase);
        let world: &dyn typst::World = self.engine.world();
        let hits = text::search(self.engine.doc(), Some(world), needle, case_sensitive);
        Ok(hits
            .into_iter()
            .map(|h| {
                (
                    h.page,
                    Hit {
                        x0: h.x0,
                        y0: h.y0,
                        x1: h.x1,
                        y1: h.y1,
                    },
                )
            })
            .collect())
    }

    fn reload(&mut self, _path: &Path) -> Result<Meta> {
        if self.engine.reload() {
            self.meta = meta_of(&self.engine);
            self.line_map = line_anchors(&self.engine);
            self.watch = self.engine.dependencies();
        } else {
            // The engine kept its last good document, so the page metadata,
            // line map and rendering stay consistent with the screen. Widen the
            // watch list with whatever the broken source touched (a freshly
            // added include, say) without dropping the last good dependencies;
            // a source overlaid on different text would distort the cached
            // line map, so it is not rebuilt until the compile succeeds.
            for path in self.engine.dependencies() {
                if !self.watch.contains(&path) {
                    self.watch.push(path);
                }
            }
        }
        // The metadata is returned either way so the view keeps its state and
        // anchors; `status()` carries the diagnostics of a failed compile.
        Ok(self.meta.clone())
    }

    fn status(&self) -> Option<String> {
        self.engine.diagnostics()
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        self.watch.clone()
    }

    fn line_map(&self) -> Vec<LineAnchor> {
        self.line_map.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// Unique temp directory per call: tests run in parallel.
    fn temp_dir(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("docp-typst-{}-{tag}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Open a backend on a fresh `main.typ` with the default world options.
    fn open(source: &str) -> (PathBuf, TypstBackend) {
        let dir = temp_dir("view");
        let path = dir.join("main.typ");
        std::fs::write(&path, source).expect("write main.typ");
        let backend = TypstBackend::open_with(&path, &WorldOptions::default()).expect("open typst");
        (path, backend)
    }

    #[test]
    fn meta_reports_pages_and_a4_sizes() {
        let (_path, backend) = open("= Hello\n\nWorld\n");
        assert_eq!(<TypstBackend as PagedBackend>::KIND, "typst");
        let meta = backend.meta();
        assert_eq!(meta.pages, 1);
        let (w, h) = meta.sizes[0];
        // Default Typst page is A4: 210 x 297 mm ≈ 595.3 x 841.9 pt.
        assert!((590.0..=600.0).contains(&w), "width {w}");
        assert!((835.0..=850.0).contains(&h), "height {h}");
    }

    #[test]
    fn render_band_matches_requested_size_and_is_opaque() {
        let (_path, mut backend) = open("= Hello\n\nWorld\n");
        let scale = 150.0 / 72.0;
        let page = &backend.engine.pages()[0];
        let (pw, ph) = raster::page_pixel_size(page, scale);

        // Whole page at 150 DPI: exact size, opaque, and some ink on it.
        let img = backend
            .render_band(0, scale, 0, 0, pw, ph, &[])
            .expect("full band");
        assert_eq!((img.width(), img.height()), (pw, ph));
        assert!(img.pixels().all(|p| p.0[3] == 255), "not opaque");
        assert!(
            img.pixels().any(|p| p.0[0] < 128),
            "expected dark text pixels"
        );

        // Extending past the page edge pads with white instead of failing.
        let past = backend
            .render_band(0, scale, 0, ph.saturating_sub(4), pw, 64, &[])
            .expect("band past the bottom edge");
        assert_eq!((past.width(), past.height()), (pw, 64));
        assert!(past.pixels().all(|p| p.0[3] == 255));
        assert!(
            past.get_pixel(0, 63).0 == [255, 255, 255, 255],
            "area past the page should be white"
        );

        // A band completely outside the page is still a valid white tile.
        let outside = backend
            .render_band(0, scale, pw + 10, ph + 10, 32, 16, &[])
            .expect("band outside the page");
        assert_eq!((outside.width(), outside.height()), (32, 16));
        assert!(outside.pixels().all(|p| p.0 == [255, 255, 255, 255]));

        // Page index validation survives.
        assert!(backend.render_band(9, scale, 0, 0, 8, 8, &[]).is_err());
    }

    #[test]
    fn marks_tint_without_changing_geometry() {
        let (_path, mut backend) = open("= Hello\n\nWorld\n");
        let scale = 150.0 / 72.0;
        let page = &backend.engine.pages()[0];
        let (pw, ph) = raster::page_pixel_size(page, scale);
        let plain = backend
            .render_band(0, scale, 0, 0, pw, ph, &[])
            .expect("plain band");

        let hit = Hit {
            x0: 0.0,
            y0: 0.0,
            x1: 60.0,
            y1: 60.0,
        };
        let tinted = backend
            .render_band(
                0,
                scale,
                0,
                0,
                pw,
                ph,
                &[Mark::tint(hit, [255, 0, 0], 0.5), Mark::search(hit, true)],
            )
            .expect("marked band");
        assert_eq!((tinted.width(), tinted.height()), (pw, ph));
        // The mark region now carries the wash: red channel rises, green falls.
        let before = plain.get_pixel(4, 4).0;
        let after = tinted.get_pixel(4, 4).0;
        assert_ne!(before, after, "mark was not blended");
        assert!(after[0] >= before[0] && after[1] <= before[1], "{before:?} -> {after:?}");
        // Below the mark rect the pixels are untouched.
        let y = (80.0 * scale) as u32;
        assert_eq!(plain.get_pixel(4, y), tinted.get_pixel(4, y));
    }

    #[test]
    fn page_hash_changes_after_edit() {
        let (path, mut backend) = open("= Hello\n\nWorld\n");
        let before = backend.page_hash(0).expect("page 0 hash");
        assert_eq!(backend.meta().pages, 1);

        // Editing page 0's text changes its hash.
        std::fs::write(&path, "= Hello\n\nWorld, edited\n").expect("rewrite main.typ");
        backend.reload(&path).expect("reload");
        assert_ne!(backend.page_hash(0), Some(before));
        assert_eq!(backend.meta().pages, 1);
        let edited = backend.page_hash(0).expect("page 0 hash");

        // Appending a page keeps page 0's hash (its tiles stay cached) and
        // adds a hash for the new page.
        std::fs::write(&path, "= Hello\n\nWorld, edited\n\n#pagebreak()\n\nSecond page\n")
            .expect("rewrite main.typ");
        let meta = backend.reload(&path).expect("reload");
        assert_eq!(meta.pages, 2);
        assert_eq!(backend.meta().pages, 2);
        assert_eq!(backend.page_hash(0), Some(edited));
        assert!(backend.page_hash(1).is_some());
        assert!(backend.status().is_none(), "clean recompile has no status");
    }

    #[test]
    fn search_finds_hits_with_smartcase() {
        let (_path, mut backend) = open("= Hello\n\nWorld\n\nWorld again\n");
        let hits = backend.search("World").expect("search");
        assert_eq!(hits.len(), 2, "{hits:?}");
        for (page, hit) in &hits {
            assert_eq!(*page, 0);
            assert!(hit.x1 > hit.x0 && hit.y1 > hit.y0, "{hit:?}");
        }
        // Lowercase needle is case-insensitive; an uppercase one is exact.
        assert_eq!(backend.search("hello").expect("search").len(), 1);
        assert_eq!(backend.search("Hello").expect("search").len(), 1);
        assert!(backend.search("HELLO").expect("search").is_empty());
        assert!(backend.search("").expect("empty search").is_empty());
    }

    #[test]
    fn reload_keeps_last_good_document_on_compile_error() {
        let (path, mut backend) = open("= Hello\n\nWorld\n");
        let good_hash = backend.page_hash(0);
        let good_meta = backend.meta().clone();
        let good_map = backend.line_map();
        assert!(backend.status().is_none());

        std::fs::write(&path, "= Broken\n#let x = (\n").expect("write broken source");
        let meta = backend.reload(&path).expect("reload reports, does not fail");
        assert_eq!(meta.pages, good_meta.pages);
        assert_eq!(backend.meta().sizes, good_meta.sizes);
        assert_eq!(backend.page_hash(0), good_hash);
        assert_eq!(backend.line_map(), good_map, "line map drifted on failure");
        let status = backend.status().expect("compile error status");
        assert!(status.contains("error"), "status: {status}");
        // The last good document still renders and searches.
        assert!(backend.search("World").expect("search").len() == 1);
        let img = backend
            .render_band(0, 1.0, 0, 0, 64, 64, &[])
            .expect("render last good page");
        assert_eq!((img.width(), img.height()), (64, 64));

        std::fs::write(&path, "= Fixed\n\n#pagebreak()\n\nWorld\n").expect("fix source");
        let meta = backend.reload(&path).expect("reload");
        assert_eq!(meta.pages, 2);
        assert!(backend.status().is_none(), "status: {:?}", backend.status());
    }

    #[test]
    fn watch_paths_follow_includes() {
        let dir = temp_dir("inc");
        let main = dir.join("main.typ");
        let inc = dir.join("inc.typ");
        std::fs::write(&main, "= Main\n\n#include \"inc.typ\"\n").expect("write main");
        std::fs::write(&inc, "= Included\n\nfrom the include\n").expect("write include");
        let mut backend =
            TypstBackend::open_with(&main, &WorldOptions::default()).expect("open with include");
        let deps = backend.watch_paths();
        assert!(
            deps.iter().any(|p| p.ends_with("inc.typ")),
            "include not reported: {deps:?}"
        );
        assert!(backend.search("Included").expect("search").len() == 1);

        // Editing the include is picked up by reload and shown.
        std::fs::write(&inc, "= Edited\n\nchanged body\n").expect("edit include");
        backend.reload(&main).expect("reload");
        assert!(backend.search("Edited").expect("search").len() == 1);
        assert!(backend.search("Included").expect("search").is_empty());

        // Dropping the include removes it from the watch list.
        std::fs::write(&main, "= Main\n\nno include\n").expect("rewrite main");
        backend.reload(&main).expect("reload");
        let deps = backend.watch_paths();
        assert!(
            !deps.iter().any(|p| p.ends_with("inc.typ")),
            "stale include still watched: {deps:?}"
        );

        // A broken include stays watched while it is being fixed, so the fix
        // triggers another reload.
        std::fs::write(&main, "= Main\n\n#include \"inc.typ\"\n").expect("rewrite main");
        backend.reload(&main).expect("reload");
        std::fs::write(&inc, "= Broken\n#let x = (\n").expect("break include");
        backend.reload(&main).expect("reload reports");
        assert!(backend.status().is_some());
        let deps = backend.watch_paths();
        assert!(
            deps.iter().any(|p| p.ends_with("inc.typ")),
            "broken include dropped from watch list: {deps:?}"
        );
    }

    #[test]
    fn package_paths_from_config_reach_the_world() {
        let dir = temp_dir("pkg");
        let repo = dir.join("packages");
        let pkg = repo.join("local").join("pkg").join("0.1.0");
        std::fs::create_dir_all(&pkg).expect("create package dir");
        std::fs::write(
            pkg.join("typst.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nentrypoint = \"lib.typ\"\n",
        )
        .expect("write manifest");
        std::fs::write(pkg.join("lib.typ"), "#let greeting() = [Hello from package]\n")
            .expect("write package");
        let main = dir.join("main.typ");
        std::fs::write(&main, "#import \"@local/pkg:0.1.0\": greeting\n#greeting()\n")
            .expect("write main");

        // Without the configured package dir the import cannot resolve.
        assert!(TypstEngine::open(&main, &WorldOptions::default()).is_err());

        let cfg = TypstSection {
            package_paths: vec![repo],
            ..Default::default()
        };
        let world_opts = world_options(&cfg);
        let engine = TypstEngine::open(&main, &world_opts).expect("open with package path");
        let text = text::document_text(engine.doc(), Some(engine.world()));
        assert!(text.contains("Hello from package"), "text: {text:?}");
    }

    #[test]
    fn world_options_carry_font_and_package_paths() {
        let cfg = TypstSection {
            font_paths: vec![PathBuf::from("/tmp/fonts"), PathBuf::from("/tmp/a.ttf")],
            package_paths: vec![PathBuf::from("/tmp/packages")],
            root: Some(PathBuf::from("/tmp/docs")),
        };
        let opts = world_options(&cfg);
        assert_eq!(opts.font_dirs, cfg.font_paths);
        assert_eq!(opts.package_dirs, cfg.package_paths);
        assert!(opts.include_system_fonts);
    }

    #[test]
    fn line_map_and_line_position_follow_source_lines() {
        let source = "= First\n\nOne\n\n#pagebreak()\n\n= Second\n\nTwo\n";
        let (path, backend) = open(source);
        let map = backend.line_map();
        assert!(!map.is_empty());
        assert!(
            map.windows(2).all(|w| w[0].line < w[1].line),
            "anchors not unique/sorted: {map:?}"
        );
        let page_of = |line: usize| map.iter().find(|a| a.line == line).map(|a| a.page);
        assert_eq!(page_of(1), Some(0), "{map:?}");
        assert_eq!(page_of(3), Some(0), "{map:?}");
        assert_eq!(page_of(7), Some(1), "{map:?}");
        assert_eq!(page_of(9), Some(1), "{map:?}");

        // `--line` resolves through jump_from_cursor to the same page.
        let (page, frac) = line_position(&path, &WorldOptions::default(), 7).expect("line 7");
        assert_eq!(page, 1);
        assert!((0.0..=1.0).contains(&frac), "frac {frac}");
    }

    #[test]
    fn warn_ignored_root_reports_only_a_differing_root() {
        let dir = temp_dir("root");
        let file = dir.join("main.typ");
        std::fs::write(&file, "= Hello\n").expect("write");
        let same = TypstSection {
            root: Some(dir.clone()),
            ..Default::default()
        };
        assert!(!warn_ignored_root(&same, &file));
        let other = TypstSection {
            root: Some(temp_dir("other-root")),
            ..Default::default()
        };
        assert!(warn_ignored_root(&other, &file));
        assert!(!warn_ignored_root(&TypstSection::default(), &file));
    }
}
