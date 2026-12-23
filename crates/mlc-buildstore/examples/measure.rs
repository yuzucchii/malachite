//! The numbers of docs/specs/build-store.md, on real build folders. Give it copies: `store` takes the folders away.
//!
//! ```sh
//! cargo run -p mlc-buildstore --example measure -- cut <folder>…                   # piece and frame sizes, levels
//! cargo run -p mlc-buildstore --example measure -- estimate <folder>…              # what the app would say
//! cargo run -p mlc-buildstore --example measure -- store <dir> <level> <folder>…   # pack all, unpack all
//! ```

use mlc_buildstore::cut::{Sizes, pieces};
use mlc_buildstore::{Folder, Job, Presets, Step, Store, estimate};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn mb(n: u64) -> f64 { n as f64 / 1e6 }

fn files(p: &Path, out: &mut Vec<PathBuf>) {
    let mut all: Vec<_> = std::fs::read_dir(p).unwrap().map(|e| e.unwrap()).collect();
    all.sort_by_key(|e| e.file_name());
    for e in all {
        let t = e.file_type().unwrap();
        if t.is_dir() {
            files(&e.path(), out);
        } else if t.is_file() {
            out.push(e.path());
        }
    }
}

fn cut(folders: &[String]) {
    let mut all = Vec::new();
    for f in folders {
        files(Path::new(f), &mut all);
    }
    let len: u64 = all.iter().map(|p| p.metadata().unwrap().len()).sum();
    println!("{} files, {:.0} MB", all.len(), mb(len));
    for (avg, frame, level) in [(16, 1024, 3), (32, 1024, 3), (64, 1024, 3), (128, 1024, 3), (256, 1024, 3), (64, 0, 3), (64, 256, 3), (64, 4096, 3), (64, 1024, 1), (64, 1024, 6), (64, 1024, 10), (64, 1024, 15), (64, 1024, 19)] {
        let t = Instant::now();
        let (mut seen, mut n, mut distinct, mut small, mut frames) = (HashSet::new(), 0u64, 0u64, 0u64, Vec::new());
        let mut filling: Vec<u8> = Vec::new();
        let mut flush = |frames: &mut Vec<Vec<u8>>| {
            small += frames.par_iter().map(|f| zstd::bulk::compress(f, level).unwrap().len() as u64).sum::<u64>();
            frames.clear();
        };
        for p in &all {
            let data = std::fs::read(p).unwrap();
            for x in pieces(&data, Sizes::around(avg << 10)) {
                n += 1;
                if seen.insert(blake3::hash(x)) {
                    distinct += x.len() as u64;
                    filling.extend_from_slice(x);
                    if filling.len() >= frame << 10 {
                        frames.push(std::mem::take(&mut filling));
                    }
                }
            }
            if frames.len() >= 64 {
                flush(&mut frames);
            }
        }
        frames.push(filling);
        flush(&mut frames);
        println!("pieces of {avg:3} KB, frames of {frame:4} KB, level {level:2}: {n:7} pieces, distinct {:5.0} MB, packed {:5.0} MB ({:.2}x), {:.1} s", mb(distinct), mb(small), len as f64 / small as f64, t.elapsed().as_secs_f64());
    }
}

/// The most memory this program had.
fn peak() -> f64 {
    // SAFETY: zeros are a valid rusage, and the call only writes into it.
    let mut r: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) };
    mb(r.ru_maxrss as u64)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cores = std::thread::available_parallelism().unwrap().get();
    match args[0].as_str() {
        "cut" => cut(&args[1..]),
        "estimate" => {
            let speed = Presets::shipped().cargo().unwrap().speed.clone();
            let folders: Vec<Folder> = args[1..].iter().map(|p| Folder { path: Path::new(p), speed: &speed }).collect();
            for budget in [32u64, 64, 128, 256] {
                let t = Instant::now();
                let s = estimate(&folders, budget << 20, (3, 10), cores / 2).unwrap();
                println!("{:.0} MB read of {:.0}: balanced {:.0} MB, small {:.0} MB, {:.1} s", mb(s.read), mb(s.len), mb(s.fast), mb(s.small), t.elapsed().as_secs_f64());
            }
        }
        "store" => {
            let store = Store::open(Path::new(&args[1])).unwrap();
            let level = args[2].parse().unwrap();
            for f in &args[3..] {
                let t = Instant::now();
                let last = parking_lot::Mutex::new(Vec::new());
                let go = |s: Step| {
                    if s != Step::Working {
                        last.lock().push(format!("{s:?} {:.1}", t.elapsed().as_secs_f64()));
                    }
                    true
                };
                let p = store.pack(&Job { folder: Path::new(f), owner: "x", project: "p", language: "rust", level, leave_out: &[], again: true, threads: cores / 2, used_ms: 0 }, &go).unwrap();
                store.swap(&p, &go).unwrap();
                println!("pack {f}: {:.0} MB (on disk {:.0}) added {:.0} MB, {:.1} s ({}), peak {:.0} MB", mb(p.len), mb(p.freed), mb(p.added), t.elapsed().as_secs_f64(), last.lock().join(", "), peak());
            }
            let all = store.totals().unwrap();
            println!("{all:?}\n{:.0} MB in place of {:.0}: {:.2}x", mb(all.disk), mb(all.freed), all.freed as f64 / all.disk as f64);
            for f in &args[3..] {
                let t = Instant::now();
                store.unpack(Path::new(f), cores).unwrap().unwrap();
                println!("unpack {f}: {:.1} s, peak {:.0} MB", t.elapsed().as_secs_f64(), peak());
            }
            let t = Instant::now();
            store.settle().unwrap();
            println!("settle {:.1} s, {:?}", t.elapsed().as_secs_f64(), store.totals().unwrap());
        }
        other => panic!("{other}?"),
    }
}
