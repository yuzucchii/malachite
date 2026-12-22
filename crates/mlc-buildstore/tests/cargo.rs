//! The real tool: after packing and unpacking, cargo finds nothing to do.

use mlc_buildstore::{Job, Store, kinds};
use std::path::Path;
use std::process::Command;

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// `cargo build` in `project`: what it says it did.
fn build(project: &Path) -> String {
    let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    c.args(["build", "--offline", "-v"]).current_dir(project);
    // What the cargo that runs this test tells its children is not about this project.
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("CARGO_") && k != "CARGO_HOME") {
        c.env_remove(k);
    }
    let out = c.env_remove("RUSTC_WRAPPER").output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{text}");
    text
}

#[test]
fn cargo_has_nothing_to_do_after_unpacking() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let project = root.join("p");
    write(&project.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ndep = { path = \"dep\" }\n[workspace]\n");
    write(&project.join("src/main.rs"), "fn main() { println!(\"{}{}\", dep::f(), include_str!(concat!(env!(\"OUT_DIR\"), \"/x\"))) }\n");
    // Without a `rerun-if-changed` cargo compares the times of all files of the package.
    write(&project.join("build.rs"), "fn main() { std::fs::write(std::path::Path::new(&std::env::var(\"OUT_DIR\").unwrap()).join(\"x\"), \"x\").unwrap() }\n");
    write(&project.join("dep/Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    write(&project.join("dep/src/lib.rs"), "pub fn f() -> u32 { 42 }\n");
    assert!(build(&project).contains("Compiling app"));
    let settled = build(&project);
    assert!(!settled.contains("Compiling") && settled.contains("Fresh app"), "{settled}");

    let store = Store::open(&root.join("store")).unwrap();
    let rust = kinds::shipped().iter().find(|k| k.language == "rust").unwrap();
    let target = project.join("target");
    for (leave_out, level) in [(Vec::new(), 3), (rust.speed.clone(), 10)] {
        let job = Job { folder: &target, owner: "a", project: "p", language: "rust", level, leave_out: &leave_out, threads: 2, used_ms: 0 };
        let packed = store.pack(&job, &|_| true).unwrap();
        store.swap(&packed, &|_| true).unwrap();
        assert!(!target.exists());
        store.unpack(&target, 4).unwrap().unwrap();
        let again = build(&project);
        assert!(!again.contains("Compiling") && !again.contains("Running") && again.contains("Fresh app") && again.contains("Fresh dep"), "{again}");
        store.settle().unwrap();
    }
    // The last pack was without it; cargo makes the empty folder when it starts.
    assert_eq!(std::fs::read_dir(target.join("debug/incremental")).unwrap().count(), 0);
    let out = Command::new(target.join("debug/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42x\n");
}
