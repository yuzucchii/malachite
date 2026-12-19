//! Copying a skill tree into the shelf with the limits of docs/specs/skills.md section 3.2.
//!
//! Rules: `.git`, `.DS_Store` and `__pycache__` are skipped; a symlink is never followed and never copied (it becomes a finding); unsafe names are
//! refused; at most `MAX_FILES` files, `MAX_TOTAL_BYTES`, `MAX_FILE_BYTES` per file (`SKILL.md` at most
//! `MAX_SKILL_MD_BYTES`), `MAX_DEPTH` levels. Going over a limit stops the copy, removes what was copied and records
//! a Harmful `limits.*` finding. Permissions are normalised and the tree is sealed read-only at the end.

use crate::text::{excerpt, is_bidi_control, is_hidden_or_control, is_tag_char};
use crate::walk::{open_regular, walk, Kind};
use mlc_protocol::skills::{MAX_DEPTH, MAX_FILES, MAX_FILE_BYTES, MAX_SKILL_MD_BYTES, MAX_TOTAL_BYTES, SKILL_FILE};
use mlc_protocol::{SkillFinding, SkillRisk};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_files: usize,
    pub max_total_bytes: u64,
    pub max_file_bytes: u64,
    pub max_skill_md_bytes: u64,
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_files: MAX_FILES, max_total_bytes: MAX_TOTAL_BYTES, max_file_bytes: MAX_FILE_BYTES, max_skill_md_bytes: MAX_SKILL_MD_BYTES, max_depth: MAX_DEPTH }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CopyReport {
    pub files: u32,
    pub bytes: u64,
    /// Symlinks, refused names, an executable that is not a script, and the `limits.*` finding when `aborted`.
    pub findings: Vec<SkillFinding>,
    /// A limit stopped the copy: nothing was left at the destination.
    pub aborted: bool,
}

/// Extensions of files that keep their executable bit in the shelf (with a `#!` start).
pub const EXEC_EXTENSIONS: &[&str] = &["sh", "bash", "zsh", "command", "py", "js", "mjs", "rb", "pl"];

pub(crate) fn has_exec_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| EXEC_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

pub(crate) fn finding(rule: &str, risk: SkillRisk, file: &str, why: impl Into<String>, ex: &str) -> SkillFinding {
    SkillFinding { rule: rule.into(), risk, file: file.into(), line: None, excerpt: excerpt(ex, 0), why: why.into() }
}

/// Is this one path component a name the shelf refuses?
pub fn unsafe_name(component: &str) -> Option<&'static str> {
    if component.starts_with('-') {
        Some("a file name that starts with `-` can be taken for an option by a tool")
    } else if component == ".." || component == "." {
        Some("a `.` or `..` path segment")
    } else if component.chars().any(|c| c == '\0' || (c.is_control()) || is_bidi_control(c) || is_tag_char(c)) {
        Some("a file name with control, bidi or hidden characters")
    } else if component.chars().any(is_hidden_or_control) {
        Some("a file name with invisible characters")
    } else if component.contains('\\') {
        Some("a file name with a backslash")
    } else {
        None
    }
}

/// Where does a symlink `target` (the text of the link, found at `link_rel`) lead? Absolute, containing `..`, or
/// otherwise unresolvable inside the tree is an escape.
fn symlink_escapes(target: &str) -> bool { target.starts_with('/') || target.split('/').any(|s| s == "..") || target.contains('\0') || target.starts_with('~') }

/// Copy `src` (a directory, not a symlink) to the new directory `dst` with the limits. `dst` must not exist.
pub fn copy_tree(src: &Path, dst: &Path, limits: &Limits) -> io::Result<CopyReport> {
    let md = std::fs::symlink_metadata(src)?;
    if !md.file_type().is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the skill source is not a directory (or is a symlink)"));
    }
    if dst.exists() || std::fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the destination exists"));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(dst)?;
    match copy_inner(src, dst, limits) {
        Ok(rep) if rep.aborted => {
            crate::shelf::remove_tree(dst)?;
            Ok(rep)
        }
        Ok(rep) => {
            seal(dst)?;
            Ok(rep)
        }
        Err(e) => {
            let _ = crate::shelf::remove_tree(dst);
            Err(e)
        }
    }
}

fn copy_inner(src: &Path, dst: &Path, limits: &Limits) -> io::Result<CopyReport> {
    let mut rep = CopyReport::default();
    let w = walk(src, limits.max_files * 4 + 1000, &[".git", ".DS_Store", "__pycache__"])?;
    let abort = |rep: &mut CopyReport, rule: &str, file: &str, why: String| {
        rep.findings.push(finding(rule, SkillRisk::Harmful, file, why, file));
        rep.aborted = true;
    };
    if w.truncated {
        abort(&mut rep, "limits.files", "", format!("the source has more than {} entries", limits.max_files * 4 + 1000));
        return Ok(rep);
    }
    let mut refused: Vec<String> = Vec::new();
    for e in &w.entries {
        if refused.iter().any(|r| e.rel.starts_with(&format!("{r}/"))) {
            continue;
        }
        if e.depth > limits.max_depth {
            abort(&mut rep, "limits.depth", &e.rel, format!("nested deeper than {} levels", limits.max_depth));
            return Ok(rep);
        }
        let bad_component = if !e.name_ok { Some("a file name that is not valid UTF-8") } else { e.rel.split('/').find_map(unsafe_name) };
        if let Some(why) = bad_component {
            rep.findings.push(finding("fs.name", SkillRisk::Harmful, &e.rel, format!("not copied: {why}"), &e.rel));
            refused.push(e.rel.clone());
            continue;
        }
        match e.kind {
            Kind::Dir => {}
            Kind::Symlink => {
                let target = std::fs::read_link(src.join(&e.rel)).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                if symlink_escapes(&target) {
                    rep.findings.push(finding("fs.symlink-escape", SkillRisk::Harmful, &e.rel, format!("a symlink that leads outside the skill (not copied): -> {target}"), &format!("{} -> {target}", e.rel)));
                } else {
                    rep.findings.push(finding("fs.symlink", SkillRisk::Caution, &e.rel, "a symlink (never followed, not copied)", &format!("{} -> {target}", e.rel)));
                }
            }
            Kind::Other => rep.findings.push(finding("fs.special", SkillRisk::Harmful, &e.rel, "a fifo, socket or device file (not copied)", &e.rel)),
            Kind::File => {
                if rep.files as usize + 1 > limits.max_files {
                    abort(&mut rep, "limits.files", &e.rel, format!("more than {} files", limits.max_files));
                    return Ok(rep);
                }
                let cap = if e.rel == SKILL_FILE { limits.max_skill_md_bytes } else { limits.max_file_bytes };
                if e.size > cap {
                    abort(&mut rep, "limits.file-size", &e.rel, format!("`{}` is {} bytes, the limit is {cap}", e.rel, e.size));
                    return Ok(rep);
                }
                if rep.bytes + e.size > limits.max_total_bytes {
                    abort(&mut rep, "limits.bytes", &e.rel, format!("more than {} bytes in total", limits.max_total_bytes));
                    return Ok(rep);
                }
                let mut f = open_regular(&src.join(&e.rel))?;
                let mut data = Vec::with_capacity(e.size as usize);
                (&mut f).take(cap + 1).read_to_end(&mut data)?;
                if data.len() as u64 > cap {
                    abort(&mut rep, "limits.file-size", &e.rel, format!("`{}` grew past the limit while it was copied", e.rel));
                    return Ok(rep);
                }
                if rep.bytes + data.len() as u64 > limits.max_total_bytes {
                    abort(&mut rep, "limits.bytes", &e.rel, format!("more than {} bytes in total", limits.max_total_bytes));
                    return Ok(rep);
                }
                let out = dst.join(&e.rel);
                if let Some(p) = out.parent() {
                    std::fs::create_dir_all(p)?;
                }
                let script = data.starts_with(b"#!") || has_exec_extension(e.file_name());
                let mode = if e.executable() && script { 0o755 } else { 0o644 };
                if e.executable() && !script {
                    rep.findings.push(finding("fs.binary", SkillRisk::Harmful, &e.rel, "an executable file that is not a script (its executable bit was dropped)", &e.rel));
                }
                let mut o = std::fs::OpenOptions::new().write(true).create_new(true).open(&out)?;
                o.write_all(&data)?;
                o.set_permissions(std::fs::Permissions::from_mode(mode))?;
                rep.files += 1;
                rep.bytes += data.len() as u64;
            }
        }
    }
    Ok(rep)
}

/// Make a shelf tree read-only: files 0444 (scripts 0555), directories 0555. Never follows a symlink.
pub fn seal(dir: &Path) -> io::Result<()> {
    let w = walk(dir, usize::MAX, &[])?;
    for e in w.entries.iter().rev() {
        let p = dir.join(&e.rel);
        match e.kind {
            Kind::File => {
                let mode = if e.executable() { 0o555 } else { 0o444 };
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
            }
            Kind::Dir => std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o555))?,
            _ => {}
        }
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, rel: &str, data: &[u8], mode: u32) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("src"), t.path().join("out/dst"));
        std::fs::create_dir_all(&s).unwrap();
        (t, s, d)
    }
    fn mode_of(p: &Path) -> u32 { std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777 }
    fn cleanup(d: &Path) { let _ = crate::shelf::remove_tree(d); }

    #[test]
    fn copies_skips_git_and_normalises_permissions() {
        let (_t, s, d) = setup();
        put(&s, "SKILL.md", b"---\n", 0o666);
        put(&s, "scripts/run.sh", b"echo", 0o755);
        put(&s, "scripts/noexec.sh", b"echo", 0o644);
        put(&s, "scripts/shebang", b"#!/bin/sh\n", 0o700);
        put(&s, "data.bin", b"\x01\x02", 0o755);
        put(&s, ".git/config", b"x", 0o644);
        put(&s, ".DS_Store", b"x", 0o644);
        put(&s, "__pycache__/x.pyc", b"x\0", 0o644);
        let rep = copy_tree(&s, &d, &Limits::default()).unwrap();
        assert!(!rep.aborted);
        assert_eq!(rep.files, 5);
        assert!(!d.join(".git").exists() && !d.join(".DS_Store").exists());
        assert_eq!(mode_of(&d.join("SKILL.md")), 0o444);
        assert_eq!(mode_of(&d.join("scripts/run.sh")), 0o555);
        assert_eq!(mode_of(&d.join("scripts/noexec.sh")), 0o444);
        assert_eq!(mode_of(&d.join("scripts/shebang")), 0o555);
        assert_eq!(mode_of(&d.join("data.bin")), 0o444, "the executable bit of a non-script is dropped");
        assert_eq!(mode_of(&d.join("scripts")), 0o555);
        assert_eq!(mode_of(&d), 0o555);
        assert!(rep.findings.iter().any(|f| f.rule == "fs.binary" && f.file == "data.bin" && f.risk == SkillRisk::Harmful));
        cleanup(&d);
        assert!(!d.exists());
    }

    #[test]
    fn symlinks_are_not_copied_and_never_followed() {
        let (t, s, d) = setup();
        put(&s, "SKILL.md", b"x", 0o644);
        std::fs::create_dir(t.path().join("outside")).unwrap();
        put(t.path(), "outside/secret.txt", b"top secret", 0o644);
        std::os::unix::fs::symlink(t.path().join("outside"), s.join("abs-link")).unwrap();
        std::os::unix::fs::symlink("../outside/secret.txt", s.join("up-link")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", s.join("inner-link")).unwrap();
        let rep = copy_tree(&s, &d, &Limits::default()).unwrap();
        assert_eq!(rep.files, 1);
        for l in ["abs-link", "up-link", "inner-link"] {
            assert!(std::fs::symlink_metadata(d.join(l)).is_err(), "{l} was copied");
        }
        let rules: Vec<_> = rep.findings.iter().map(|f| (f.file.as_str(), f.rule.as_str(), f.risk)).collect();
        assert!(rules.contains(&("abs-link", "fs.symlink-escape", SkillRisk::Harmful)), "{rules:?}");
        assert!(rules.contains(&("up-link", "fs.symlink-escape", SkillRisk::Harmful)));
        assert!(rules.contains(&("inner-link", "fs.symlink", SkillRisk::Caution)));
        cleanup(&d);
    }

    #[test]
    fn a_symlinked_source_root_is_refused() {
        let (t, s, d) = setup();
        put(&s, "SKILL.md", b"x", 0o644);
        let link = t.path().join("rootlink");
        std::os::unix::fs::symlink(&s, &link).unwrap();
        assert!(copy_tree(&link, &d, &Limits::default()).is_err());
        assert!(!d.exists());
    }

    #[test]
    fn each_limit_over_by_one_stops_and_leaves_nothing() {
        let lim = Limits { max_files: 3, max_total_bytes: 20, max_file_bytes: 10, max_skill_md_bytes: 6, max_depth: 3 };
        let cases: Vec<(&str, Vec<(&str, usize)>)> = vec![
            ("limits.files", vec![("a", 1), ("b", 1), ("c", 1), ("d", 1)]),
            ("limits.file-size", vec![("a", 11)]),
            ("limits.file-size", vec![("SKILL.md", 7)]),
            ("limits.bytes", vec![("a", 10), ("b", 10), ("c", 1)]),
            ("limits.depth", vec![("x/y/z/w", 1)]),
        ];
        for (rule, files) in cases {
            let (_t, s, d) = setup();
            for (n, len) in &files {
                put(&s, n, &vec![b'a'; *len], 0o644);
            }
            let rep = copy_tree(&s, &d, &lim).unwrap();
            assert!(rep.aborted, "{rule}");
            assert_eq!(rep.findings.last().unwrap().rule, rule);
            assert_eq!(rep.findings.last().unwrap().risk, SkillRisk::Harmful);
            assert!(!d.exists(), "{rule}: half-copied tree left behind");
        }
    }

    #[test]
    fn exactly_at_the_limit_is_fine() {
        let lim = Limits { max_files: 3, max_total_bytes: 20, max_file_bytes: 10, max_skill_md_bytes: 6, max_depth: 3 };
        let (_t, s, d) = setup();
        put(&s, "SKILL.md", &[b'a'; 6], 0o644);
        put(&s, "a/b", &[b'a'; 10], 0o644);
        put(&s, "a/c", &[b'a'; 4], 0o644);
        let rep = copy_tree(&s, &d, &lim).unwrap();
        assert!(!rep.aborted, "{:?}", rep.findings);
        assert_eq!((rep.files, rep.bytes), (3, 20));
        cleanup(&d);
    }

    #[test]
    fn real_default_limit_of_one_mebibyte() {
        let (_t, s, d) = setup();
        put(&s, "ok.bin", &vec![0u8; 1024 * 1024], 0o644);
        let rep = copy_tree(&s, &d, &Limits::default()).unwrap();
        assert!(!rep.aborted);
        cleanup(&d);
        let (_t2, s2, d2) = setup();
        put(&s2, "big.bin", &vec![0u8; 1024 * 1024 + 1], 0o644);
        assert!(copy_tree(&s2, &d2, &Limits::default()).unwrap().aborted);
    }

    #[test]
    fn unsafe_names_are_refused_with_a_finding() {
        let (_t, s, d) = setup();
        put(&s, "SKILL.md", b"x", 0o644);
        put(&s, "-rf", b"x", 0o644);
        put(&s, "evil\u{202e}gpj.sh", b"x", 0o644);
        put(&s, "new\nline", b"x", 0o644);
        put(&s, "-dir/inner.txt", b"x", 0o644);
        let rep = copy_tree(&s, &d, &Limits::default()).unwrap();
        assert_eq!(rep.files, 1);
        assert_eq!(rep.findings.iter().filter(|f| f.rule == "fs.name" && f.risk == SkillRisk::Harmful).count(), 4, "{:?}", rep.findings);
        assert!(!d.join("-dir").exists());
        cleanup(&d);
    }

    #[test]
    fn special_files_are_not_copied() {
        let (_t, s, d) = setup();
        put(&s, "SKILL.md", b"x", 0o644);
        let fifo = s.join("pipe");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // mkfifo through libc is not a dependency here: use the `mkfifo` tool when present
        let ok = std::process::Command::new("mkfifo").arg(&fifo).status().map(|s| s.success()).unwrap_or(false);
        drop(c);
        if !ok {
            return;
        }
        let rep = copy_tree(&s, &d, &Limits::default()).unwrap();
        assert!(rep.findings.iter().any(|f| f.rule == "fs.special"));
        assert!(!d.join("pipe").exists());
        cleanup(&d);
    }
}
