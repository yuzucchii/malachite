//! Real-repo timing check. Run with:
//! `cargo test -p mlc-index --release --test gpui_bench -- --ignored --nocapture`

use std::path::Path;
use std::time::Instant;

use mlc_index::CodeIndex;

#[test]
#[ignore = "indexes the large local gpui checkout; run manually"]
fn index_gpui_checkout() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../gpui");
    if !root.exists() {
        eprintln!("gpui checkout not found at {}; skipping", root.display());
        return;
    }
    let home = tempfile::TempDir::new().unwrap();
    // SAFETY: single-threaded at this point; only points MLC_HOME at a temp dir.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let idx_dir = home.path().join("index");

    let t = Instant::now();
    let idx = CodeIndex::open(&idx_dir, &root).unwrap();
    let report = idx.refresh_report().unwrap();
    let cold = t.elapsed();
    eprintln!(
        "cold index: {:?}  files={} symbols={} bytes={} (walk+hash+parse+save)",
        cold, report.stats.files, report.stats.symbols, report.stats.bytes
    );
    let snap = std::fs::metadata(idx_dir.join(mlc_index::SNAPSHOT_FILE)).unwrap().len();
    eprintln!("snapshot size: {} KiB", snap / 1024);

    let t = Instant::now();
    let r = idx.refresh_report().unwrap();
    eprintln!("warm refresh (same handle): {:?} unchanged={} hashed={}", t.elapsed(), r.unchanged, r.hashed);
    assert!(!r.changed());

    let t = Instant::now();
    let warm = CodeIndex::open(&idx_dir, &root).unwrap();
    let warm_open = t.elapsed();
    eprintln!("warm open (snapshot load): {warm_open:?}  files={}", warm.stats().files);
    assert_eq!(warm.stats().files, report.stats.files);

    let t = Instant::now();
    let r = warm.refresh_report().unwrap();
    eprintln!("warm refresh after reopen: {:?} unchanged={} hashed={}", t.elapsed(), r.unchanged, r.hashed);

    for q in ["Window", "AppContext", "render", "px", "WindowContext::new", "flx", "uniform_list"] {
        // first call also builds per-thread matchers
        let _ = warm.search_symbols(q, 20);
        let t = Instant::now();
        let hits = warm.search_symbols(q, 20);
        let el = t.elapsed();
        let top: Vec<String> = hits.iter().take(3).map(|h| format!("{}:{} {}", h.path, h.line, h.name)).collect();
        eprintln!("search {q:>20}: {el:?}  top={top:?}");
    }
    let t = Instant::now();
    let f = warm.search_files("window.rs", 5);
    eprintln!("file search: {:?} top={:?}", t.elapsed(), f.first().map(|h| &h.path));

    let t = Instant::now();
    let g = warm.grep(r"fn\s+new_window", 50).unwrap();
    eprintln!("grep: {:?} hits={}", t.elapsed(), g.len());

    let t = Instant::now();
    let m = warm.repo_map(4000, Some("text input focus handling"));
    eprintln!("repo_map(4000): {:?} tokens={} shown={}/{}", t.elapsed(), m.tokens, m.files_shown, m.files_total);
    eprintln!("{}", &m.text[..m.text.len().min(2500)]);
    assert!(m.tokens <= 4000);
}
