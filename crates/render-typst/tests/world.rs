//! Tests for the Typst world, compilation, caching and session engine.

use std::path::{Path, PathBuf};

use render_typst::world::{TypstEngine, TypstWorld, WorldOptions};
use typst::World;

fn embedded_options() -> WorldOptions {
    WorldOptions {
        include_system_fonts: false,
        ..WorldOptions::default()
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "docp-render-typst-world-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

fn assert_pt(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-3,
        "expected {expected}pt, got {actual}pt"
    );
}

#[test]
fn compiles_simple_document_with_expected_size_and_stable_hash() {
    let dir = TempDir::new("simple");
    let main = dir.join("main.typ");
    write(
        &main,
        "#set page(width: 200pt, height: 300pt)\n\n= Hello\n\nHello, world.\n",
    );

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    assert_eq!(engine.pages().len(), 1);
    let sizes = engine.page_sizes();
    assert_eq!(sizes.len(), 1);
    assert_pt(sizes[0].0, 200.0);
    assert_pt(sizes[0].1, 300.0);
    assert!(
        engine.diagnostics().is_none(),
        "unexpected diagnostics: {:?}",
        engine.diagnostics()
    );
    assert!(engine.warnings().is_empty());
    assert_eq!(engine.world().root(), dir.path());
    assert_eq!(engine.world().main_path(), main.as_path());
    assert_eq!(engine.world().main(), engine.world().main());
    let deps = engine.dependencies();
    assert!(deps.contains(&main), "deps missing main: {deps:?}");

    let hash = engine.page_hash(0).expect("page 0 hash");
    assert_eq!(engine.page_hash(1), None);

    // Reloading unchanged sources keeps the page hash stable.
    assert!(engine.reload());
    assert_eq!(engine.page_hash(0), Some(hash));
    assert!(engine.diagnostics().is_none());
    assert!(engine.dependencies().contains(&main));
}

#[test]
fn editing_source_changes_page_hash_and_overlay_round_trips() {
    let dir = TempDir::new("edit");
    let main = dir.join("main.typ");
    write(&main, "= One\n\nFirst version.\n");

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    let base_hash = engine.page_hash(0).unwrap();

    // An in-memory overlay changes layout without touching the file on disk.
    engine.set_overlay(&main, "= Two\n\nSecond version with more words.\n".into());
    let overlay_hash = engine.page_hash(0).unwrap();
    assert_ne!(overlay_hash, base_hash);
    assert!(engine.diagnostics().is_none());
    assert!(engine.warnings().is_empty());

    // Reload keeps the overlay.
    assert!(engine.reload());
    assert_eq!(engine.page_hash(0), Some(overlay_hash));

    // Clearing overlays reloads the unchanged disk file.
    engine.clear_overlays();
    let disk_text = std::fs::read_to_string(&main).unwrap();
    let source = engine
        .world()
        .source(engine.world().main())
        .expect("main source");
    assert_eq!(source.text(), disk_text);
    assert_ne!(engine.page_hash(0), Some(overlay_hash));
    assert!(engine.diagnostics().is_none());
    let restored_hash = engine.page_hash(0).unwrap();

    // Editing the file on disk is picked up by reload.
    write(&main, "= Three\n\nChanged on disk.\n");
    assert!(engine.reload());
    let disk_hash = engine.page_hash(0).unwrap();
    assert_ne!(disk_hash, restored_hash);
    assert!(engine.diagnostics().is_none());
}

#[test]
fn included_source_changes_and_overlays_are_detected() {
    let dir = TempDir::new("include");
    let main = dir.join("main.typ");
    let chapter = dir.join("chapter.typ");
    write(&main, "#include \"chapter.typ\"\n");
    write(&chapter, "= Chapter A\n\nOriginal chapter text.\n");

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    let deps = engine.dependencies();
    assert!(deps.contains(&main), "deps missing main: {deps:?}");
    assert!(deps.contains(&chapter), "deps missing chapter: {deps:?}");
    let hash_a = engine.page_hash(0).unwrap();

    // Disk edit of an included file is picked up after reload.
    write(
        &chapter,
        "= Chapter B\n\nA completely different chapter body.\n",
    );
    assert!(engine.reload());
    let hash_b = engine.page_hash(0).unwrap();
    assert_ne!(hash_b, hash_a);
    assert!(engine.dependencies().contains(&chapter));
    assert!(engine.diagnostics().is_none());

    // Overlay of an included file overrides disk until cleared.
    engine.set_overlay(
        &chapter,
        "= Overlaid\n\nOverlay-only chapter text.\n".into(),
    );
    let hash_overlay = engine.page_hash(0).unwrap();
    assert_ne!(hash_overlay, hash_b);
    assert!(engine.reload());
    assert_eq!(engine.page_hash(0), Some(hash_overlay));

    engine.clear_overlays();
    assert_eq!(engine.page_hash(0), Some(hash_b));
}

#[test]
fn image_dependency_change_is_detected() {
    let dir = TempDir::new("image");
    let main = dir.join("main.typ");
    let image_path = dir.join("pic.png");
    write(
        &main,
        "#set page(width: 100pt, height: 100pt)\n\n#image(\"pic.png\", width: 40pt)\n",
    );
    image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]))
        .save(&image_path)
        .unwrap();

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    let deps = engine.dependencies();
    assert!(deps.contains(&image_path), "deps missing image: {deps:?}");
    let hash_red = engine.page_hash(0).unwrap();

    // Replacing the image bytes changes the page content hash.
    image::RgbaImage::from_pixel(6, 6, image::Rgba([0, 128, 255, 255]))
        .save(&image_path)
        .unwrap();
    assert!(engine.reload());
    let hash_blue = engine.page_hash(0).unwrap();
    assert_ne!(hash_blue, hash_red);
    assert!(engine.dependencies().contains(&image_path));
    assert!(engine.diagnostics().is_none());
}

#[test]
fn page_count_and_size_changes_are_reflected() {
    let dir = TempDir::new("pages");
    let main = dir.join("main.typ");
    write(
        &main,
        "#set page(width: 100pt, height: 100pt)\n= One\n\n#pagebreak()\n\nTwo\n",
    );

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    assert_eq!(engine.pages().len(), 2);
    assert_eq!(engine.page_sizes().len(), 2);
    for (w, h) in engine.page_sizes() {
        assert_pt(w, 100.0);
        assert_pt(h, 100.0);
    }
    assert!(engine.page_hash(1).is_some());
    assert!(engine.page_hash(2).is_none());
    let first_hash = engine.page_hash(0).unwrap();

    engine.set_overlay(
        &main,
        "#set page(width: 300pt, height: 400pt)\n\n= Single page\n".into(),
    );
    assert_eq!(engine.pages().len(), 1);
    let sizes = engine.page_sizes();
    assert_eq!(sizes.len(), 1);
    assert_pt(sizes[0].0, 300.0);
    assert_pt(sizes[0].1, 400.0);
    assert!(engine.page_hash(1).is_none());
    assert_ne!(engine.page_hash(0).unwrap(), first_hash);
    assert!(engine.diagnostics().is_none());
}

#[test]
fn syntax_error_keeps_last_good_document_and_reports_diagnostics() {
    let dir = TempDir::new("syntax-error");
    let main = dir.join("main.typ");
    write(&main, "= Good\n\n#let answer = 42\n\nAnswer: #answer.\n");

    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    let good_hash = engine.page_hash(0).unwrap();

    write(&main, "= Broken\n\n#let x = (1 +\n");
    assert!(!engine.reload());
    assert_eq!(engine.pages().len(), 1);
    assert_eq!(engine.page_hash(0), Some(good_hash));

    let diagnostics = engine.diagnostics().expect("diagnostics set on failure");
    assert!(
        diagnostics.contains("error"),
        "expected error status, got {diagnostics:?}"
    );
    assert!(
        diagnostics.contains("main.typ:"),
        "expected file:line:col location, got {diagnostics:?}"
    );
    assert!(engine.warnings().is_empty());

    write(&main, "= Fixed\n\nNow the document is valid again.\n");
    assert!(engine.reload());
    assert!(engine.diagnostics().is_none());
    assert_ne!(engine.page_hash(0), Some(good_hash));
}

#[test]
fn missing_included_file_is_reported_on_open_and_reload() {
    let dir = TempDir::new("missing");
    let main = dir.join("main.typ");
    write(&main, "#include \"missing.typ\"\n");

    let err = TypstEngine::open(&main, &embedded_options()).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("missing.typ") || message.contains("file not found"),
        "unexpected open error: {message}"
    );

    let world = TypstWorld::new(&main, &embedded_options()).unwrap();
    let failure = world.compile().unwrap_err();
    assert!(!failure.diagnostics.is_empty());
    assert!(failure.status.contains("error") || failure.status.contains("missing.typ"));
    let all = failure.diagnostics.join("\n");
    assert!(
        all.contains("missing.typ") || all.contains("file not found"),
        "unexpected diagnostics: {all}"
    );

    // A document that becomes broken keeps its last good output.
    let good_main = dir.join("good.typ");
    write(&good_main, "= Fine\n\nContent.\n");
    let mut engine = TypstEngine::open(&good_main, &embedded_options()).unwrap();
    let good_hash = engine.page_hash(0).unwrap();
    engine.set_overlay(&good_main, "#include \"missing.typ\"\n".into());
    assert_eq!(engine.page_hash(0), Some(good_hash));
    assert!(engine.diagnostics().is_some());
}

#[test]
fn warnings_are_captured_without_failing_compile() {
    let dir = TempDir::new("warnings");
    let main = dir.join("main.typ");
    write(
        &main,
        "#set text(font: \"Definitely Not A Real Font\")\n\n= Warning test\n\nBody.\n",
    );

    let engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    assert!(!engine.warnings().is_empty(), "expected a warning");
    let warnings = engine.warnings().join("\n");
    assert!(
        warnings.contains("unknown font family") && warnings.contains("warning"),
        "unexpected warnings: {warnings}"
    );
    let status = engine
        .diagnostics()
        .expect("warnings visible in diagnostics");
    assert!(status.contains("warning"), "unexpected status: {status}");
    assert_eq!(engine.pages().len(), 1);
}

#[test]
fn set_main_text_survives_refresh_until_overlays_clear() {
    let dir = TempDir::new("main-text");
    let main = dir.join("main.typ");
    write(&main, "= Disk\n");

    let mut world = TypstWorld::new(&main, &embedded_options()).unwrap();
    world.set_main_text("= Memory\n\nChanged in memory.\n".into());
    world.refresh().unwrap();
    assert_eq!(
        world.source(world.main()).unwrap().text(),
        "= Memory\n\nChanged in memory.\n"
    );

    world.clear_overlays();
    world.refresh().unwrap();
    assert_eq!(world.source(world.main()).unwrap().text(), "= Disk\n");
}

#[test]
fn overlay_accepts_a_canonicalized_spelling_of_the_source_path() {
    let dir = TempDir::new("canonical-overlay");
    let main = dir.join("main.typ");
    write(&main, "= One\n\nFirst version.\n");
    let mut engine = TypstEngine::open(&main, &embedded_options()).unwrap();
    let base_hash = engine.page_hash(0).unwrap();

    let canonical = std::fs::canonicalize(&main).unwrap();
    if canonical == main {
        return;
    }
    engine.set_overlay(&canonical, "= Two\n\nSecond version.\n".into());
    assert_ne!(engine.page_hash(0), Some(base_hash));
    assert!(engine.reload());
    assert_ne!(engine.page_hash(0), Some(base_hash));
}

fn system_font_candidate() -> Option<PathBuf> {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Supplemental/Courier New.ttf",
        "/Library/Fonts/Arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ];
    CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

#[test]
fn custom_font_dir_and_file_paths_are_scanned() {
    let Some(source_font) = system_font_candidate() else {
        eprintln!("skipping custom font test: no system font fixture found");
        return;
    };
    let dir = TempDir::new("custom-fonts");
    let fonts_dir = dir.join("fonts");
    std::fs::create_dir_all(&fonts_dir).unwrap();
    let copied = fonts_dir.join("copied.ttf");
    std::fs::copy(&source_font, &copied).unwrap();

    let main = dir.join("main.typ");
    write(&main, "= Font test\n\nBody text.\n");

    let base = TypstWorld::new(&main, &embedded_options()).unwrap();
    let base_families = base.book().families().count();

    let dir_opts = WorldOptions {
        font_dirs: vec![fonts_dir.clone()],
        include_system_fonts: false,
        ..WorldOptions::default()
    };
    let dir_world = TypstWorld::new(&main, &dir_opts).unwrap();
    assert!(
        dir_world.book().families().count() > base_families,
        "custom font directory did not add fonts"
    );

    // A direct font file path degrades to its parent directory scan.
    let file_opts = WorldOptions {
        font_dirs: vec![copied.clone()],
        include_system_fonts: false,
        ..WorldOptions::default()
    };
    let file_world = TypstWorld::new(&main, &file_opts).unwrap();
    assert!(
        file_world.book().families().count() > base_families,
        "custom font file path did not add fonts"
    );

    // Missing extra font paths are ignored rather than failing world setup.
    let missing_opts = WorldOptions {
        font_dirs: vec![dir.join("does-not-exist")],
        include_system_fonts: false,
        ..WorldOptions::default()
    };
    let missing_world = TypstWorld::new(&main, &missing_opts).unwrap();
    assert_eq!(missing_world.book().families().count(), base_families);
}

#[test]
fn package_imports_report_not_found_without_network() {
    let dir = TempDir::new("package");
    let main = dir.join("main.typ");
    write(&main, "#import \"@preview/nonexistent:0.1.0\": *\n\n= Hi\n");

    let world = TypstWorld::new(&main, &embedded_options()).unwrap();
    let failure = world.compile().unwrap_err();
    let all = failure.diagnostics.join("\n");
    assert!(
        all.contains("package") || all.contains("preview") || all.contains("not found"),
        "unexpected package diagnostics: {all}"
    );
}
