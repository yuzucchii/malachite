//! CodeIndex end-to-end: refresh, incremental correctness, snapshot, search, grep,
//! outline, repo map, watch.

use std::fs;
use std::sync::mpsc;
use std::time::Duration;

use mlc_index::{CodeIndex, GrepOptions, SymbolKind, estimate_tokens};
use tempfile::TempDir;

struct Fixture {
    _home: TempDir,
    root: TempDir,
    idx_dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        // The index never touches `mlc_protocol::paths`; the index dir lives in a temp
        // "home" so nothing is written outside temp dirs.
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let idx_dir = home.path().join("index");
        Fixture { _home: home, root, idx_dir }
    }
    fn write(&self, rel: &str, content: &str) {
        let p = self.root.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
    fn open(&self) -> CodeIndex {
        CodeIndex::open(&self.idx_dir, self.root.path()).unwrap()
    }
}

fn sample_project(fx: &Fixture) {
    fx.write(
        "src/parser.rs",
        "pub struct Parser { pos: usize }\nimpl Parser {\n    pub fn parse(&mut self) -> Ast { todo() }\n    pub fn parse_expr(&mut self) {}\n}\npub fn parse(input: &str) -> Ast { Parser::new().parse() }\n",
    );
    fx.write("src/ast.rs", "pub enum Ast { Num(i64), Add(Box<Ast>, Box<Ast>) }\npub fn do_parse_thing() {}\n");
    fx.write(
        "src/main.rs",
        "mod parser;\nmod ast;\nuse parser::Parser;\nfn main() { let ast = parser::parse(\"1+2\"); let p = Parser { pos: 0 }; }\n",
    );
    fx.write("web/app.ts", "import { parse } from './p';\nexport class ParseService { run() { return parse(); } }\nexport const unparsedField = 1;\n");
    fx.write("tools/gen.py", "class Generator:\n    def generate(self):\n        pass\n\ndef parse_args():\n    pass\n");
    fx.write("cmd/main.go", "package main\n\nfunc ParseFlags() {}\n\nfunc main() {}\n");
    fx.write("lib/util.c", "int parse_int(const char *s) { return 0; }\n");
    fx.write("README.md", "# Demo\nThis parses things.\n");
    fx.write(".gitignore", "build/\n*.log\n");
    fx.write("build/out.rs", "pub fn ignored_build_fn() {}\n");
    fx.write("debug.log", "parse parse parse\n");
    fx.write(".hidden/secret.rs", "pub fn hidden_fn() {}\n");
    fx.write("node_modules/dep/index.js", "function depFn() {}\n");
}

#[test]
fn refresh_indexes_project_respecting_ignores() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    assert_eq!(idx.stats().files, 0);
    let report = idx.refresh_report().unwrap();
    let files = idx.files();
    eprintln!("{files:?}");
    assert!(files.contains(&"src/parser.rs".to_string()));
    assert!(files.contains(&"README.md".to_string()));
    assert!(files.contains(&".gitignore".to_string()) || !files.iter().any(|f| f.starts_with('.')));
    assert!(!files.iter().any(|f| f.starts_with("build/")), "gitignored dir indexed");
    assert!(!files.iter().any(|f| f.ends_with(".log")), "gitignored file indexed");
    assert!(!files.iter().any(|f| f.starts_with(".hidden")), "hidden dir indexed");
    assert!(!files.iter().any(|f| f.contains("node_modules")));
    assert_eq!(report.added, files.len() as u64);
    assert_eq!(report.stats.files, files.len() as u64);
    assert!(report.stats.symbols >= 15, "{:?}", report.stats);
    assert!(report.stats.last_indexed_ms > 0);
    assert!(fx.idx_dir.join(mlc_index::SNAPSHOT_FILE).exists());
}

#[test]
fn incremental_refresh_is_correct() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    let r1 = idx.refresh_report().unwrap();
    let n = r1.stats.files;

    // No changes: nothing re-parsed.
    let r2 = idx.refresh_report().unwrap();
    assert!(!r2.changed(), "{r2:?}");
    assert_eq!(r2.unchanged, n);
    assert_eq!(r2.stats.files, n);

    // Modify one file, add one, delete one.
    fx.write("src/ast.rs", "pub enum Ast { Num(i64) }\npub fn brand_new_function() {}\n");
    fx.write("src/extra.rs", "pub struct ExtraThing;\n");
    fs::remove_file(fx.root.path().join("lib/util.c")).unwrap();
    let r3 = idx.refresh_report().unwrap();
    assert_eq!((r3.added, r3.modified, r3.removed), (1, 1, 1), "{r3:?}");
    assert_eq!(r3.stats.files, n);
    assert!(idx.search_symbols("brand_new_function", 5).iter().any(|h| h.path == "src/ast.rs"));
    assert!(!idx.search_symbols("do_parse_thing", 5).iter().any(|h| h.name == "do_parse_thing"));
    assert!(idx.search_symbols("parse_int", 5).iter().all(|h| h.name != "parse_int"));
    assert_eq!(idx.search_symbols("ExtraThing", 1)[0].path, "src/extra.rs");

    // Touch without content change: hashed but not re-parsed / not "changed".
    let content = fs::read_to_string(fx.root.path().join("src/main.rs")).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fx.write("src/main.rs", &content);
    let r4 = idx.refresh_report().unwrap();
    assert!(!r4.changed(), "{r4:?}");

    // Same size, different content, immediately: must still be detected (racy mtime rule).
    fx.write("src/extra.rs", "pub struct ExtraThinG;\n");
    let r5 = idx.refresh_report().unwrap();
    assert_eq!(r5.modified, 1, "{r5:?}");
    assert_eq!(idx.search_symbols("ExtraThinG", 1)[0].name, "ExtraThinG");

    // refresh_paths: targeted update, deletion, and new file.
    fx.write("src/extra.rs", "pub struct Renamed;\n");
    fx.write("src/newer.rs", "pub fn newer_fn() {}\n");
    fx.write("build/ignored2.rs", "pub fn nope() {}\n");
    fs::remove_file(fx.root.path().join("README.md")).unwrap();
    let r6 = idx
        .refresh_paths(&["src/extra.rs", "src/newer.rs", "README.md", "build/ignored2.rs"])
        .unwrap();
    assert_eq!((r6.added, r6.modified, r6.removed), (1, 1, 1), "{r6:?}");
    assert!(!idx.contains("build/ignored2.rs"));
    assert!(idx.contains("src/newer.rs"));
    assert!(!idx.contains("README.md"));

    // A full refresh agrees with the targeted one.
    let r7 = idx.refresh_report().unwrap();
    assert!(!r7.changed(), "{r7:?}");
}

#[test]
fn snapshot_roundtrip_warm_open() {
    let fx = Fixture::new();
    sample_project(&fx);
    let stats = fx.open().refresh().unwrap();
    let idx = fx.open();
    assert_eq!(idx.stats(), stats);
    assert_eq!(idx.search_symbols("Parser", 1)[0].name, "Parser");
    // Warm refresh after reopen does not re-hash anything (files are old enough? they are
    // brand new here, so they may be re-hashed, but must not count as changed).
    let r = idx.refresh_report().unwrap();
    assert!(!r.changed(), "{r:?}");

    // Corrupt snapshot → starts empty, no error.
    fs::write(fx.idx_dir.join(mlc_index::SNAPSHOT_FILE), b"garbage").unwrap();
    let idx = fx.open();
    assert_eq!(idx.stats().files, 0);
    idx.refresh().unwrap();
    assert!(idx.stats().files > 0);
}

#[test]
fn search_ranking_sanity() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    idx.refresh().unwrap();
    let hits = idx.search_symbols("parse", 20);
    for h in &hits {
        eprintln!("{:>5} {:?} {} {} {:?}", h.score, h.kind, h.name, h.path, h.scope);
    }
    assert!(hits.len() >= 5);
    // Exact name matches come first.
    assert_eq!(hits[0].name, "parse");
    assert_eq!(hits[1].name, "parse");
    // Prefix matches beat mid-word matches.
    let pos = |n: &str| hits.iter().position(|h| h.name == n).unwrap_or(usize::MAX);
    assert!(pos("parse_expr") < pos("do_parse_thing"));
    assert!(pos("parse_args") < pos("do_parse_thing"));
    assert!(pos("Parser") < pos("unparsedField"));
    // Scores are non-increasing.
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));

    // Qualified search.
    let q = idx.search_symbols("Parser::parse", 5);
    assert_eq!(q[0].name, "parse");
    assert_eq!(q[0].scope.as_deref(), Some("impl Parser"));
    let q = idx.search_symbols("Generator.generate", 3);
    assert_eq!(q[0].name, "generate");

    // Fuzzy.
    let f = idx.search_symbols("prsflg", 3);
    assert_eq!(f[0].name, "ParseFlags");

    // Limit and empty query.
    assert_eq!(idx.search_symbols("p", 3).len(), 3);
    assert!(idx.search_symbols("   ", 10).is_empty());

    // File search.
    let files = idx.search_files("parser", 3);
    assert_eq!(files[0].path, "src/parser.rs");
}

#[test]
fn grep_finds_lines() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    idx.refresh().unwrap();
    let hits = idx.grep(r"fn \w+\(", 100).unwrap();
    assert!(hits.iter().any(|h| h.path == "src/parser.rs" && h.line == 3 && h.text.contains("pub fn parse(&mut self)")));
    assert!(hits.iter().all(|h| !h.path.ends_with(".log")));
    // Sorted by path, one hit per line.
    let mut keys: Vec<(String, u32)> = hits.iter().map(|h| (h.path.clone(), h.line)).collect();
    let sorted = {
        let mut k = keys.clone();
        k.sort();
        k
    };
    assert_eq!(keys, sorted);
    keys.dedup();
    assert_eq!(keys.len(), hits.len());

    // Literal fallback for invalid regex.
    let lit = idx.grep("parse(", 10).unwrap();
    assert!(lit.iter().any(|h| h.path == "src/main.rs"));
    // Limit.
    assert_eq!(idx.grep("pub", 2).unwrap().len(), 2);
    // Options: case-insensitive + prefix.
    let opts = GrepOptions { case_insensitive: true, path_prefix: Some("web/".into()), ..Default::default() };
    let ci = idx.grep_with("PARSESERVICE", &opts).unwrap();
    assert_eq!(ci.len(), 1);
    assert_eq!(ci[0].path, "web/app.ts");
    assert_eq!(ci[0].line, 2);
    // Multi-line anchors.
    let anchored = idx.grep("^pub fn", 100).unwrap();
    assert!(anchored.iter().any(|h| h.path == "src/ast.rs" && h.line == 2));
    // Reads current disk contents.
    fx.write("src/ast.rs", "pub fn zzz_fresh() {}\n");
    assert_eq!(idx.grep("zzz_fresh", 10).unwrap().len(), 1);
}

#[test]
fn outline_lists_file_symbols() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    idx.refresh().unwrap();
    let o = idx.outline("src/parser.rs").unwrap();
    let names: Vec<&str> = o.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["Parser", "pos", "parse", "parse_expr", "parse"]);
    assert_eq!(o[2].kind, SymbolKind::Method);
    assert_eq!(o[4].kind, SymbolKind::Function);
    // Path normalization.
    assert_eq!(idx.outline("./src/parser.rs").unwrap().len(), 5);
    let abs = idx.root().join("src/parser.rs");
    assert_eq!(idx.outline(abs.to_str().unwrap()).unwrap().len(), 5);
    assert!(idx.outline("nope.rs").is_err());
    let text = idx.outline_text("src/parser.rs").unwrap();
    eprintln!("{text}");
    assert!(text.contains("impl Parser"));
    assert!(text.contains("pub fn parse_expr(&mut self)"));
}

#[test]
fn repo_map_respects_budget_and_focus() {
    let fx = Fixture::new();
    sample_project(&fx);
    // Add bulk so that small budgets must truncate.
    for i in 0..60 {
        fx.write(
            &format!("pkg/mod{i}/file{i}.rs"),
            &format!("pub struct Thing{i};\nimpl Thing{i} {{ pub fn method_{i}(&self) {{}} }}\npub fn helper_{i}() {{}}\n"),
        );
    }
    let idx = fx.open();
    idx.refresh().unwrap();
    for budget in [0u32, 5, 20, 50, 100, 300, 1000, 5000, 100_000] {
        let m = idx.repo_map(budget, None);
        assert!(m.tokens <= budget, "budget {budget}: {} tokens", m.tokens);
        assert_eq!(m.tokens, estimate_tokens(&m.text));
    }
    let big = idx.repo_map(100_000, None);
    eprintln!("{}", &big.text[..big.text.len().min(1500)]);
    assert_eq!(big.files_shown, big.files_total);
    assert!(big.text.contains("Directories"));
    assert!(big.text.contains("impl Parser:"));
    assert!(big.text.contains("pub fn parse_expr(&mut self)"));

    // Centrality: Parser/parse are referenced from other files, so parser.rs ranks above
    // an unreferenced leaf module without focus.
    let m = idx.repo_map(100_000, None);
    let p_parser = m.text.find("src/parser.rs:").unwrap();
    let p_leaf = m.text.find("pkg/mod7/file7.rs").unwrap();
    assert!(p_parser < p_leaf);

    // Focus pulls the relevant file to the top even under a tight budget.
    let m = idx.repo_map(150, Some("fix the Generator in gen.py"));
    eprintln!("{}", m.text);
    assert!(m.tokens <= 150);
    assert!(m.text.contains("tools/gen.py"), "{}", m.text);
    let m = idx.repo_map(400, Some("Thing42 method"));
    let first_file = m.text.lines().find(|l| l.ends_with(':') && l.contains('/')).unwrap();
    assert_eq!(first_file, "pkg/mod42/file42.rs:", "{}", m.text);
}

#[test]
fn watch_picks_up_changes() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    idx.refresh().unwrap();
    let (tx, rx) = mpsc::channel();
    let watcher = idx
        .watch_with(Duration::from_millis(100), move |r| {
            let _ = tx.send(r.clone());
        })
        .unwrap();
    // FSEvents may need a moment to start delivering.
    std::thread::sleep(Duration::from_millis(300));
    fx.write("src/watched.rs", "pub fn watched_fn() {}\n");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut seen = false;
    while std::time::Instant::now() < deadline {
        if rx.recv_timeout(Duration::from_millis(200)).is_ok() && idx.contains("src/watched.rs") {
            seen = true;
            break;
        }
    }
    assert!(seen, "watcher did not index the new file");
    assert_eq!(idx.search_symbols("watched_fn", 1)[0].path, "src/watched.rs");

    fs::remove_file(fx.root.path().join("src/watched.rs")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline && idx.contains("src/watched.rs") {
        let _ = rx.recv_timeout(Duration::from_millis(200));
    }
    assert!(!idx.contains("src/watched.rs"), "watcher did not drop the deleted file");
    watcher.stop();
}

#[tokio::test]
async fn refresh_async_works() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    let stats = idx.refresh_async().await.unwrap();
    assert!(stats.files > 5);
}

#[test]
fn binary_and_large_files_are_not_parsed() {
    let fx = Fixture::new();
    fx.write("src/a.rs", "pub fn a() {}\n");
    let bin = fx.root.path().join("img.rs");
    fs::write(&bin, b"pub fn not_really() {}\x00\x01\x02").unwrap();
    let idx = fx.open();
    idx.refresh().unwrap();
    assert!(idx.contains("img.rs"));
    assert!(idx.search_symbols("not_really", 5).is_empty());
    assert!(idx.grep("not_really", 5).unwrap().is_empty());
}

#[test]
fn refresh_paths_drops_files_under_a_removed_dir() {
    let fx = Fixture::new();
    fx.write("a.rs", "pub fn alpha() {}\n");
    fx.write("sub/b.rs", "pub fn bee_symbol() {}\n");
    fx.write("sub/deep/c.rs", "pub fn sea() {}\n");
    let idx = fx.open();
    idx.refresh().unwrap();
    assert_eq!(idx.files(), vec!["a.rs", "sub/b.rs", "sub/deep/c.rs"]);
    // moved out of the root: only the old directory path is reported
    let outside = TempDir::new().unwrap();
    fs::rename(fx.root.path().join("sub"), outside.path().join("sub")).unwrap();
    let report = idx.refresh_paths(&[fx.root.path().join("sub")]).unwrap();
    assert_eq!(report.removed, 2);
    assert_eq!(idx.files(), vec!["a.rs"]);
    assert!(idx.search_symbols("bee_symbol", 5).iter().all(|h| h.path != "sub/b.rs"));
}

#[test]
fn watch_handles_dir_moved_out_of_root() {
    let fx = Fixture::new();
    fx.write("a.rs", "pub fn alpha() {}\n");
    fx.write("sub/b.rs", "pub fn bee_symbol() {}\n");
    fx.write("sub/deep/c.rs", "pub fn sea() {}\n");
    let idx = fx.open();
    idx.refresh().unwrap();
    let (tx, rx) = mpsc::channel();
    let _w = idx
        .watch_with(Duration::from_millis(50), move |_| {
            let _ = tx.send(());
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let outside = TempDir::new().unwrap();
    fs::rename(fx.root.path().join("sub"), outside.path().join("sub")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while idx.files() != vec!["a.rs"] && std::time::Instant::now() < deadline {
        let _ = rx.recv_timeout(Duration::from_millis(200));
    }
    assert_eq!(idx.files(), vec!["a.rs"]);
}

#[test]
fn fork_indexes_another_checkout_without_persisting() {
    let fx = Fixture::new();
    sample_project(&fx);
    let idx = fx.open();
    idx.refresh().unwrap();
    // a second checkout of the same project (like an agent's working copy)
    let work = TempDir::new().unwrap();
    for f in idx.files() {
        let dst = work.path().join(&f);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(fx.root.path().join(&f), dst).unwrap();
    }
    fs::write(work.path().join("src/fresh.rs"), "pub fn brand_new_marker_fn() {}\n").unwrap();
    fs::write(work.path().join("src/ast.rs"), "pub enum Ast { Num(i64) }\npub fn changed_in_fork() {}\n").unwrap();
    let snapshot = fx.idx_dir.join(mlc_index::SNAPSHOT_FILE);
    let before = fs::read(&snapshot).unwrap();

    let fork = idx.fork(work.path()).unwrap();
    let report = fork.refresh_report().unwrap();
    assert_eq!(report.added, 1);
    assert_eq!(report.modified, 1);
    assert!(fork.search_symbols("brand_new_marker_fn", 5).iter().any(|h| h.path == "src/fresh.rs"));
    let g = fork.grep("changed_in_fork", 10).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].path, "src/ast.rs");
    assert!(fork.outline("src/fresh.rs").unwrap().iter().any(|s| s.name == "brand_new_marker_fn"));
    // the base index is untouched (memory and snapshot)
    assert!(idx.search_symbols("brand_new_marker_fn", 5).iter().all(|h| h.path != "src/fresh.rs"));
    assert!(idx.grep("changed_in_fork", 10).unwrap().is_empty());
    fork.refresh_paths(&[work.path().join("src/fresh.rs")]).unwrap();
    assert_eq!(fs::read(&snapshot).unwrap(), before);
    assert!(!work.path().join(mlc_index::SNAPSHOT_FILE).exists());
}
