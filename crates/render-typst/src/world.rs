//! Thin custom Typst [`typst::World`] implementation and compile/session layer.
//!
//! The world is rooted at the main source file's parent directory. The main
//! source lives in memory and is updated through [`TypstWorld::set_main_text`]
//! or overlays; other sources and binary files are read from disk relative to
//! the root, with a per-world cache that [`TypstWorld::refresh`] drops.
//!
//! Fonts come from [`typst_kit::fonts::FontSearcher`]: embedded fonts are always
//! included, system fonts are opt-out via [`WorldOptions`], and extra font
//! directories/files are scanned per world. Font scans and the standard
//! library are cached, so opening a document never rescans default fonts.
//!
//! Packages are local-only (the `typst-kit` `packages` feature is off): a
//! package file ID is resolved against [`WorldOptions::package_dirs`] using the
//! `<dir>/<namespace>/<name>/<version>` layout, and otherwise reported as
//! [`typst::diag::PackageError::NotFound`]. Nothing is downloaded from the
//! network.
//!
//! [`TypstEngine`] wraps a world with the last-good [`PagedDocument`], page
//! content hashes, warnings and a concise diagnostic status, so a failed
//! recompile keeps rendering the previous document.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Context, Result};
use typst::diag::{FileError, FileResult, PackageError, Severity, SourceDiagnostic, Warned};
use typst::foundations::{Bytes, Datetime};
use typst::layout::{Page, PagedDocument};
use typst::syntax::package::PackageSpec;
use typst::syntax::{FileId, Source, Span, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_ide::IdeWorld;
use typst_kit::fonts::{FontSearcher, Fonts};

/// Configuration for opening a [`TypstWorld`] or [`TypstEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldOptions {
    /// Extra font directories or individual font files (from `[typst] font_paths`).
    pub font_dirs: Vec<PathBuf>,
    /// Local package roots laid out as `<root>/<namespace>/<name>/<version>`
    /// (from `[typst] package_paths`). Best effort; no network access is used.
    pub package_dirs: Vec<PathBuf>,
    /// Whether to include system-installed fonts (default: true).
    pub include_system_fonts: bool,
}

impl Default for WorldOptions {
    fn default() -> Self {
        Self {
            font_dirs: Vec::new(),
            package_dirs: Vec::new(),
            include_system_fonts: true,
        }
    }
}

/// A successful compilation and its formatted warnings.
#[derive(Debug)]
pub struct Compiled {
    /// The laid-out document.
    pub doc: PagedDocument,
    /// Formatted warning messages (empty if there were no warnings).
    pub warnings: Vec<String>,
}

/// A failed compilation with formatted error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileFailure {
    /// Formatted error diagnostics, one per line.
    pub diagnostics: Vec<String>,
    /// The first error line, concise enough for a status bar.
    pub status: String,
}

impl fmt::Display for CompileFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.diagnostics.is_empty() {
            f.write_str(&self.status)
        } else {
            f.write_str(&self.diagnostics.join("\n"))
        }
    }
}

impl std::error::Error for CompileFailure {}

/// A Typst world rooted at the main source file's parent directory.
pub struct TypstWorld {
    /// Real directory relative paths resolve against.
    root: PathBuf,
    /// Absolute, lexically normalized main source path.
    main_path: PathBuf,
    /// Main source kept in memory for incremental reparse.
    main: Source,
    /// Font metadata matching `fonts.fonts` indices.
    book: LazyHash<FontBook>,
    /// Lazy font slots; kept alive for the lifetime of the world.
    fonts: Arc<Fonts>,
    /// Local package roots, best effort.
    package_dirs: Vec<PathBuf>,
    /// Cached non-main sources read from disk (or overlays).
    sources: Mutex<HashMap<FileId, Source>>,
    /// Cached non-main binary files read from disk.
    bytes: Mutex<HashMap<FileId, Bytes>>,
    /// In-memory source overrides keyed by normalized real path.
    overlays: Mutex<HashMap<PathBuf, String>>,
    /// Real files requested through `source`/`file` since the last refresh.
    dependencies: Mutex<Vec<PathBuf>>,
}

/// Cached standard library shared by every world in the process.
fn builtin_library() -> &'static LazyHash<Library> {
    static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
    LIBRARY.get_or_init(|| LazyHash::new(Library::builder().build()))
}

/// Cached fonts for the default configuration (system + embedded).
static SYSTEM_FONTS: OnceLock<Arc<Fonts>> = OnceLock::new();
/// Cached fonts for embedded-only configuration.
static EMBEDDED_FONTS: OnceLock<Arc<Fonts>> = OnceLock::new();

fn load_fonts(opts: &WorldOptions) -> Arc<Fonts> {
    if !opts.font_dirs.is_empty() {
        // Extra font paths are per-world: font files may change on disk and the
        // default `OnceLock` cache cannot key on an open-ended path list.
        return Arc::new(search_fonts(opts.include_system_fonts, &opts.font_dirs));
    }
    if opts.include_system_fonts {
        SYSTEM_FONTS
            .get_or_init(|| Arc::new(search_fonts(true, &[])))
            .clone()
    } else {
        EMBEDDED_FONTS
            .get_or_init(|| Arc::new(search_fonts(false, &[])))
            .clone()
    }
}

fn search_fonts(include_system_fonts: bool, font_dirs: &[PathBuf]) -> Fonts {
    let mut searcher = FontSearcher::new();
    searcher.include_system_fonts(include_system_fonts);
    searcher.include_embedded_fonts(true);
    let dirs = font_scan_dirs(font_dirs);
    if dirs.is_empty() {
        searcher.search()
    } else {
        searcher.search_with(dirs)
    }
}

/// Turn extra font paths (files or directories) into directories that
/// `fontdb`/`typst-kit` can scan.
///
/// `FontSearcher::search_with` only walks directories, so an individual font
/// file degrades to its parent directory (which may include sibling fonts).
/// Missing paths are ignored.
fn font_scan_dirs(font_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for path in font_dirs {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let dir = if meta.is_dir() {
            path.clone()
        } else {
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                Some(_) => PathBuf::from("."),
                None => continue,
            }
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Compare two real paths, tolerating a symlinked spelling difference (for
/// example `/tmp` vs `/private/tmp` on macOS).
fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Make `path` absolute and lexically normalized without touching the file
/// system (so symlinked temp directories keep the caller's spelling).
fn normalize_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl TypstWorld {
    /// Open a world for `path`.
    ///
    /// The root is `path`'s parent directory and the main source is read from
    /// disk into memory. Returns an error if the main source cannot be read.
    pub fn new(path: &Path, opts: &WorldOptions) -> Result<Self> {
        let main_path = normalize_path(path);
        let filename = main_path
            .file_name()
            .ok_or_else(|| anyhow!("main source path has no file name: {}", main_path.display()))?;
        let root = main_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let text = std::fs::read_to_string(&main_path)
            .with_context(|| format!("failed to read main source {}", main_path.display()))?;
        let id = FileId::new(None, VirtualPath::new(filename));
        let main = Source::new(id, text);
        let fonts = load_fonts(opts);
        let book = LazyHash::new(fonts.book.clone());
        Ok(Self {
            root,
            main_path,
            main,
            book,
            fonts,
            package_dirs: opts.package_dirs.clone(),
            sources: Mutex::new(HashMap::new()),
            bytes: Mutex::new(HashMap::new()),
            overlays: Mutex::new(HashMap::new()),
            dependencies: Mutex::new(Vec::new()),
        })
    }

    /// The directory relative includes and files resolve against.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The main source path (absolute and lexically normalized).
    pub fn main_path(&self) -> &Path {
        &self.main_path
    }

    /// Override a source path with in-memory text (for example an unsaved
    /// editor buffer). The main source is updated directly through
    /// [`Source::replace`]; other files are served from the overlay on the next
    /// compile. Paths are normalized against the process working directory.
    pub fn set_overlay(&mut self, path: &Path, text: String) {
        let key = normalize_path(path);
        let key = if paths_match(&key, &self.main_path) {
            self.main.replace(&text);
            self.main_path.clone()
        } else {
            key
        };
        self.sources.lock().unwrap().clear();
        self.bytes.lock().unwrap().clear();
        let mut overlays = self.overlays.lock().unwrap();
        overlays.retain(|existing, _| !paths_match(existing, &key));
        overlays.insert(key, text);
    }

    /// Drop all source overlays. The main source keeps its last in-memory text
    /// until [`refresh`](Self::refresh) re-reads it from disk.
    pub fn clear_overlays(&mut self) {
        self.overlays.lock().unwrap().clear();
        self.sources.lock().unwrap().clear();
        self.bytes.lock().unwrap().clear();
    }

    /// Drop cached real-file sources/bytes and dependencies, and re-read the
    /// main source from disk unless it is overlaid (via [`set_overlay`] or
    /// [`set_main_text`]). Fonts and the library stay cached.
    pub fn refresh(&mut self) -> Result<()> {
        let overlaid = self
            .overlays
            .lock()
            .unwrap()
            .keys()
            .any(|key| paths_match(key, &self.main_path));
        // Read the main file before dropping caches so a failed refresh leaves
        // the world (and its dependencies) unchanged.
        let disk_main = if overlaid {
            None
        } else {
            Some(std::fs::read_to_string(&self.main_path).with_context(|| {
                format!("failed to read main source {}", self.main_path.display())
            })?)
        };
        self.sources.lock().unwrap().clear();
        self.bytes.lock().unwrap().clear();
        self.dependencies.lock().unwrap().clear();
        if let Some(text) = disk_main {
            self.main.replace(&text);
        }
        Ok(())
    }

    /// Replace the main source text in memory.
    ///
    /// The main source is marked as in-memory, so [`refresh`](Self::refresh)
    /// keeps this text instead of re-reading the file from disk until
    /// [`clear_overlays`](Self::clear_overlays) is called.
    pub fn set_main_text(&mut self, text: String) {
        self.main.replace(&text);
        self.overlays
            .lock()
            .unwrap()
            .insert(self.main_path.clone(), text);
        self.sources.lock().unwrap().clear();
    }

    /// Real files requested through `source`/`file` since the last refresh,
    /// in first-request order (for file watchers).
    pub fn dependencies(&self) -> Vec<PathBuf> {
        self.dependencies.lock().unwrap().clone()
    }

    /// Compile the current world state into a [`PagedDocument`].
    ///
    /// On failure, all formatted error diagnostics are returned; warnings are
    /// returned alongside a successful document. A failed compile never
    /// mutates the world.
    pub fn compile(&self) -> Result<Compiled, CompileFailure> {
        let Warned { output, warnings } = typst::compile::<PagedDocument>(self);
        let warnings = format_diagnostics(self, warnings.as_slice());
        match output {
            Ok(doc) => Ok(Compiled { doc, warnings }),
            Err(errors) => {
                let diagnostics = format_diagnostics(self, errors.as_slice());
                let status = diagnostics
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "compilation failed".to_string());
                Err(CompileFailure {
                    diagnostics,
                    status,
                })
            }
        }
    }

    fn resolve_path(&self, id: FileId) -> FileResult<PathBuf> {
        if let Some(spec) = id.package() {
            let base = self
                .package_root(spec)
                .ok_or_else(|| FileError::Package(PackageError::NotFound(spec.clone())))?;
            return id
                .vpath()
                .resolve(&base)
                .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()));
        }
        id.vpath()
            .resolve(&self.root)
            .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()))
    }

    fn package_root(&self, spec: &PackageSpec) -> Option<PathBuf> {
        self.package_dirs.iter().find_map(|base| {
            let dir = base
                .join(spec.namespace.as_str())
                .join(spec.name.as_str())
                .join(spec.version.to_string());
            dir.is_dir().then_some(dir)
        })
    }

    fn overlay_text(&self, path: &Path) -> Option<String> {
        let overlays = self.overlays.lock().unwrap();
        if let Some(text) = overlays.get(path) {
            return Some(text.clone());
        }
        overlays
            .iter()
            .find(|(key, _)| paths_match(key, path))
            .map(|(_, text)| text.clone())
    }

    fn record_dependency(&self, path: &Path) {
        let mut deps = self.dependencies.lock().unwrap();
        if !deps.iter().any(|seen| seen == path) {
            deps.push(path.to_path_buf());
        }
    }
}

impl World for TypstWorld {
    fn library(&self) -> &LazyHash<Library> {
        builtin_library()
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main.id()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main.id() {
            self.record_dependency(&self.main_path);
            return Ok(self.main.clone());
        }
        let path = self.resolve_path(id)?;
        self.record_dependency(&path);
        if let Some(text) = self.overlay_text(&path) {
            return Ok(Source::new(id, text));
        }
        if let Some(cached) = self.sources.lock().unwrap().get(&id) {
            return Ok(cached.clone());
        }
        let text = std::fs::read_to_string(&path).map_err(|err| FileError::from_io(err, &path))?;
        let source = Source::new(id, text);
        self.sources.lock().unwrap().insert(id, source.clone());
        Ok(source)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id == self.main.id() {
            self.record_dependency(&self.main_path);
            return Ok(Bytes::new(self.main.text().as_bytes().to_vec()));
        }
        let path = self.resolve_path(id)?;
        self.record_dependency(&path);
        if let Some(cached) = self.bytes.lock().unwrap().get(&id) {
            return Ok(cached.clone());
        }
        let data = std::fs::read(&path).map_err(|err| FileError::from_io(err, &path))?;
        let bytes = Bytes::new(data);
        self.bytes.lock().unwrap().insert(id, bytes.clone());
        Ok(bytes)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.fonts.get(index).and_then(|slot| slot.get())
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        None
    }
}

impl IdeWorld for TypstWorld {
    fn upcast(&self) -> &dyn World {
        self
    }
}

/// Format Typst diagnostics as concise `file:line:col: severity: message`
/// lines, resolving line/column through the world's sources where possible.
pub fn format_diagnostics(world: &TypstWorld, diagnostics: &[SourceDiagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diag| format_diagnostic(world, diag))
        .collect()
}

fn format_diagnostic(world: &TypstWorld, diag: &SourceDiagnostic) -> String {
    let severity = match diag.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let mut line = String::new();
    if let Some(location) = diagnostic_location(world, diag.span) {
        line.push_str(&location);
        line.push_str(": ");
    }
    line.push_str(severity);
    line.push_str(": ");
    line.push_str(&diag.message);
    for hint in &diag.hints {
        line.push_str("; hint: ");
        line.push_str(hint);
    }
    line
}

fn diagnostic_location(world: &TypstWorld, span: Span) -> Option<String> {
    let id = span.id()?;
    let source = world.source(id).ok()?;
    let range = source.range(span)?;
    let (line, column) = source.lines().byte_to_line_column(range.start)?;
    Some(format!(
        "{}:{}:{}",
        display_file_id(id),
        line + 1,
        column + 1
    ))
}

fn display_file_id(id: FileId) -> String {
    match id.package() {
        Some(spec) => format!("{}/{}", spec, id.vpath().as_rootless_path().display()),
        None => id.vpath().as_rootless_path().display().to_string(),
    }
}

/// Session wrapper around a [`TypstWorld`] that keeps the last good document,
/// its page hashes, warnings and a concise diagnostics status.
pub struct TypstEngine {
    world: TypstWorld,
    doc: PagedDocument,
    page_hashes: Vec<u64>,
    warnings: Vec<String>,
    diagnostics: Option<String>,
}

impl fmt::Debug for TypstEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypstEngine")
            .field("main_path", &self.world.main_path())
            .field("pages", &self.doc.pages.len())
            .field("diagnostics", &self.diagnostics)
            .finish()
    }
}

impl TypstEngine {
    /// Open and compile `path`. Fails if the file cannot be read or the first
    /// compile fails; the returned error contains the formatted diagnostics.
    pub fn open(path: &Path, opts: &WorldOptions) -> Result<Self> {
        let world = TypstWorld::new(path, opts)?;
        let compiled = world
            .compile()
            .map_err(|failure| anyhow!("failed to compile {}:\n{}", path.display(), failure))?;
        let page_hashes = compute_page_hashes(&compiled.doc);
        let diagnostics = concise_status(&[], &compiled.warnings);
        Ok(Self {
            world,
            doc: compiled.doc,
            page_hashes,
            warnings: compiled.warnings,
            diagnostics,
        })
    }

    /// Re-read files and recompile.
    ///
    /// On failure the previous document and page hashes are kept and
    /// [`diagnostics`](Self::diagnostics) describes the latest error. Returns
    /// `true` if a new document was compiled (even if its content is
    /// unchanged), `false` if the reload failed and the last good document is
    /// still in place.
    pub fn reload(&mut self) -> bool {
        if let Err(err) = self.world.refresh() {
            self.warnings.clear();
            self.diagnostics = Some(format!("{err:#}"));
            return false;
        }
        match self.world.compile() {
            Ok(compiled) => {
                self.page_hashes = compute_page_hashes(&compiled.doc);
                self.doc = compiled.doc;
                self.diagnostics = concise_status(&[], &compiled.warnings);
                self.warnings = compiled.warnings;
                true
            }
            Err(failure) => {
                self.warnings.clear();
                self.diagnostics = Some(concise_failure_status(&failure));
                false
            }
        }
    }

    /// The last good laid-out document.
    pub fn doc(&self) -> &PagedDocument {
        &self.doc
    }

    /// The last good pages.
    pub fn pages(&self) -> &[Page] {
        &self.doc.pages
    }

    /// Page dimensions in points as `(width, height)`.
    pub fn page_sizes(&self) -> Vec<(f32, f32)> {
        self.doc
            .pages
            .iter()
            .map(|page| {
                (
                    page.frame.width().to_pt() as f32,
                    page.frame.height().to_pt() as f32,
                )
            })
            .collect()
    }

    /// `xxh3` hash of a page (size and content), stable across recompiles of
    /// identical content in the same process.
    pub fn page_hash(&self, page: usize) -> Option<u64> {
        self.page_hashes.get(page).copied()
    }

    /// `Some(concise status)` on the latest compile error or warnings; `None`
    /// if the latest compile was clean.
    pub fn diagnostics(&self) -> Option<String> {
        self.diagnostics.clone()
    }

    /// Formatted warnings from the latest successful compile.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The underlying world (for text mapping and `typst-ide` lookups).
    pub fn world(&self) -> &TypstWorld {
        &self.world
    }

    /// Real files accessed during the latest compile (for file watchers).
    pub fn dependencies(&self) -> Vec<PathBuf> {
        self.world.dependencies()
    }

    /// Override a source path and recompile. On failure the last good document
    /// is kept and diagnostics are set.
    pub fn set_overlay(&mut self, path: &Path, text: String) {
        self.world.set_overlay(path, text);
        let _ = self.reload();
    }

    /// Drop all overlays and recompile (re-reading the main source from disk).
    pub fn clear_overlays(&mut self) {
        self.world.clear_overlays();
        let _ = self.reload();
    }
}

fn compute_page_hashes(doc: &PagedDocument) -> Vec<u64> {
    doc.pages.iter().map(hash_page).collect()
}

fn hash_page(page: &Page) -> u64 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    page.hash(&mut hasher);
    hasher.digest()
}

fn concise_status(errors: &[String], warnings: &[String]) -> Option<String> {
    let first = |list: &[String]| -> Option<String> {
        let first = list.first()?;
        Some(if list.len() > 1 {
            format!("{first} (+{} more)", list.len() - 1)
        } else {
            first.clone()
        })
    };
    first(errors).or_else(|| first(warnings))
}

fn concise_failure_status(failure: &CompileFailure) -> String {
    concise_status(&failure.diagnostics, &[]).unwrap_or_else(|| failure.status.clone())
}
