//! End-to-end: `docp --cat` prints a Typst document's extracted text, and a
//! compile error fails the command with a readable message on stderr.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

fn run_cat(source: &str) -> Output {
    // Each test gets its own file: tests run in parallel.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!("docp-typst-cat-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("main.typ");
    std::fs::write(&path, source).expect("write typst source");

    let out = Command::new(env!("CARGO_BIN_EXE_docp"))
        .arg("--cat")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("run docp");
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[test]
fn cat_prints_typst_document_text() {
    let out = run_cat("= Hello\n\nWorld\n");
    assert!(
        out.status.success(),
        "docp --cat failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Hello"), "no heading text in: {stdout:?}");
    assert!(stdout.contains("World"), "no body text in: {stdout:?}");
}

#[test]
fn cat_reports_typst_compile_errors() {
    let out = run_cat("= Broken\n#let x = (\n");
    assert!(
        !out.status.success(),
        "expected a non-zero exit, got stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error"), "no compile error on stderr: {stderr:?}");
}
