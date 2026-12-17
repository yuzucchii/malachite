//! `mlc-vcs-dev`: storage diagnostics for developers (docs/VCS_GC_PLAN.md §0,
//! constraint 6). Not part of `mlc` and not installed with it; plumbing words
//! are fine here.
//!
//! ```text
//! mlc-vcs-dev fsck <repo-dir>                  verify every reachable object
//! mlc-vcs-dev report <repo-dir> [--aggressive] dry-run GC report (changes nothing)
//! mlc-vcs-dev candidates <repo-dir>            ids a GC cycle would condemn now
//! mlc-vcs-dev recover-object <repo-dir> <hex>  bring an object back from cruft
//! ```
//!
//! `<repo-dir>` is a category's `vcs/` directory, e.g.
//! `~/Library/Application Support/malachite/categories/<id>/vcs`. mlcd must
//! not have it open: the tool takes the data dir's `mlcd.lock` (the daemon's
//! lock) for as long as it runs and refuses to start while mlcd holds it.

use mlc_vcs::{GcOptions, ObjectId, Repo, RepoOptions};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: mlc-vcs-dev <fsck|report|candidates|recover-object> <repo-dir> [--aggressive | <hex id>]";
/// The daemon's lock file in the data dir (`mlc_daemon::LOCK_FILE`).
const LOCK_FILE: &str = "mlcd.lock";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mlc-vcs-dev: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) if c != "-h" && c != "--help" => (c.as_str(), r),
        _ => {
            println!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let Some((dir, extra)) = rest.split_first() else { return usage() };
    let dir = PathBuf::from(dir);
    if !dir.join("objects").is_dir() {
        return Err(format!("{} is not a repository (no objects/ directory)", dir.display()));
    }
    let _lock = lock_data_dir(&dir)?;
    let repo = Repo::open_with(&dir, RepoOptions::default()).map_err(|e| e.to_string())?;
    match (cmd, extra) {
        ("fsck", []) => {
            let f = repo.fsck().map_err(|e| e.to_string())?;
            print_json(&f);
            let clean = f.missing.is_empty() && f.corrupt.is_empty();
            Ok(if clean { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        ("report", flags) => {
            let aggressive = match flags {
                [] => false,
                [f] if f == "--aggressive" => true,
                _ => return usage(),
            };
            let r = repo.gc(&GcOptions { aggressive, ..GcOptions::dry_run() }).map_err(|e| e.to_string())?;
            print_json(&r);
            Ok(ExitCode::SUCCESS)
        }
        ("candidates", []) => {
            let ids = repo.gc_candidates(&GcOptions::dry_run()).map_err(|e| e.to_string())?;
            for id in &ids {
                println!("{id}");
            }
            eprintln!("{} candidate(s)", ids.len());
            Ok(ExitCode::SUCCESS)
        }
        ("recover-object", [hex]) => {
            let id = ObjectId::from_hex(hex).ok_or_else(|| format!("not a 64-hex object id: {hex}"))?;
            let n = repo.gc_recover(id).map_err(|e| e.to_string())?;
            if n == 0 {
                println!("{id} is live; nothing to recover");
            } else {
                println!("recovered {n} object(s) (young: reference them before the next-but-one cycle)");
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => usage(),
    }
}

fn usage() -> Result<ExitCode, String> {
    eprintln!("{USAGE}");
    Ok(ExitCode::from(2))
}

fn print_json(v: &impl serde::Serialize) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("cannot print the report: {e}"),
    }
}

/// Take the daemon's lock of the data dir that contains `repo` (the nearest
/// ancestor with `mlcd.lock`), so mlcd cannot have the repository open while
/// we read or write it. Refuses if mlcd holds it. Without a lock file (a
/// repository outside a data dir) only warns.
fn lock_data_dir(repo: &Path) -> Result<Option<File>, String> {
    let abs = repo.canonicalize().map_err(|e| format!("{}: {e}", repo.display()))?;
    let Some(path) = abs.ancestors().map(|a| a.join(LOCK_FILE)).find(|p| p.is_file()) else {
        eprintln!(
            "warning: no {LOCK_FILE} above {}; make sure no mlcd (or other process) has this repository open",
            abs.display()
        );
        return Ok(None);
    };
    let f = File::options().read(true).write(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => {
            let pid = std::fs::read_to_string(&path).unwrap_or_default();
            Err(format!(
                "mlcd is running on this data dir (pid {}, {}); stop it first (it owns the repository)",
                if pid.trim().is_empty() { "unknown" } else { pid.trim() },
                path.display()
            ))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(format!("lock {}: {e}", path.display())),
    }
}
