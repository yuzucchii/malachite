//! Regex search over indexed text files, read fresh from disk.

use std::fs;
use std::path::Path;

use memchr::memmem;
use mlc_protocol::GrepHit;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use crate::index::{CodeIndex, MAX_TEXT_BYTES};
use crate::Result;

/// Longest line text returned in a hit (chars).
const MAX_LINE_CHARS: usize = 300;
/// Files processed per parallel batch; results are kept in path order.
const BATCH: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepOptions {
    /// Maximum hits (0 = 100).
    pub limit: usize,
    pub case_insensitive: bool,
    /// Treat the pattern as a literal string instead of a regex.
    pub literal: bool,
    /// Only search files whose path starts with this prefix (e.g. `src/`).
    pub path_prefix: Option<String>,
    /// Max hits per file (0 = unlimited).
    pub max_per_file: usize,
}

impl Default for GrepOptions {
    fn default() -> Self {
        GrepOptions { limit: 100, case_insensitive: false, literal: false, path_prefix: None, max_per_file: 0 }
    }
}

impl CodeIndex {
    /// Search indexed text files with a regex (one hit per matching line, path order).
    /// An invalid regex is retried as a literal string, so `foo(` works.
    pub fn grep(&self, pattern: &str, limit: usize) -> Result<Vec<GrepHit>> {
        self.grep_with(pattern, &GrepOptions { limit, ..GrepOptions::default() })
    }

    pub fn grep_with(&self, pattern: &str, opts: &GrepOptions) -> Result<Vec<GrepHit>> {
        let limit = if opts.limit == 0 { 100 } else { opts.limit };
        if pattern.is_empty() {
            return Ok(Vec::new());
        }
        let build = |p: &str| {
            RegexBuilder::new(p).case_insensitive(opts.case_insensitive).multi_line(true).build()
        };
        let re = if opts.literal {
            build(&regex::escape(pattern))?
        } else {
            match build(pattern) {
                Ok(re) => re,
                Err(_) => build(&regex::escape(pattern))?,
            }
        };
        // Literal prefilter: skip files that cannot match without running the regex.
        let literal = opts.literal || regex::escape(pattern) == pattern;
        let finder = (literal && !opts.case_insensitive).then(|| memmem::Finder::new(pattern.as_bytes()));

        let data = self.data();
        let prefix = opts.path_prefix.as_deref().map(|p| self.normalize_rel(p));
        let files: Vec<&str> = data
            .files
            .iter()
            .filter(|f| f.text && f.size <= MAX_TEXT_BYTES)
            .filter(|f| prefix.as_deref().is_none_or(|p| f.path.starts_with(p)))
            .map(|f| f.path.as_str())
            .collect();
        let root = self.root();
        let per_file = if opts.max_per_file == 0 { limit } else { opts.max_per_file.min(limit) };
        let mut out = Vec::new();
        for chunk in files.chunks(BATCH) {
            let results: Vec<Vec<GrepHit>> = chunk
                .par_iter()
                .map(|path| grep_file(root, path, &re, finder.as_ref(), per_file))
                .collect();
            for r in results {
                out.extend(r);
            }
            if out.len() >= limit {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
    }
}

fn grep_file(root: &Path, rel: &str, re: &Regex, finder: Option<&memmem::Finder<'_>>, max: usize) -> Vec<GrepHit> {
    let Some(buf) = read(&root.join(rel)) else { return Vec::new() };
    let buf: &[u8] = &buf;
    if let Some(f) = finder
        && f.find(buf).is_none() {
            return Vec::new();
        }
    let mut hits = Vec::new();
    let mut pos = 0usize;
    let mut line_no = 1u32;
    let mut counted_to = 0usize;
    while pos <= buf.len() {
        let Some(m) = re.find_at(buf, pos) else { break };
        let start = m.start();
        line_no += memchr::memchr_iter(b'\n', &buf[counted_to..start]).count() as u32;
        counted_to = start;
        let line_start = memchr::memrchr(b'\n', &buf[..start]).map_or(0, |i| i + 1);
        let line_end = memchr::memchr(b'\n', &buf[start..]).map_or(buf.len(), |i| start + i);
        let mut text = String::from_utf8_lossy(&buf[line_start..line_end]).trim_end_matches('\r').to_string();
        if text.chars().count() > MAX_LINE_CHARS {
            text = text.chars().take(MAX_LINE_CHARS).collect::<String>();
            text.push('…');
        }
        hits.push(GrepHit { path: rel.to_string(), line: line_no, text });
        if hits.len() >= max {
            break;
        }
        // Continue after this line (one hit per line).
        pos = line_end + 1;
    }
    hits
}

fn read(path: &Path) -> Option<Vec<u8>> {
    // Plain reads rather than mmap: files may be truncated concurrently by agents,
    // and a faulting map would take the daemon down.
    fs::read(path).ok()
}
