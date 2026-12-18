//! The file tree and the name / contents search rows (ARCHIVE explorer).
use std::collections::{BTreeMap, HashSet};

use mlc_protocol::GrepHit;
use mlc_protocol::files::FileEntry;

/// A folder of the listing: subfolders by name, files as listing indices
/// (sorted by lowercase name).
#[derive(Default)]
pub(super) struct Folder {
    pub dirs: BTreeMap<String, Folder>,
    files: Vec<usize>,
}

/// One list row: a folder, a file, or a matching line of a file.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Row {
    pub path: String,
    pub file: bool,
    pub expanded: bool,
    /// Contents search: the 1-based line and its text.
    pub hit: Option<(u32, String)>,
}

impl Row {
    fn file(path: &str) -> Row { Row { path: path.to_owned(), file: true, expanded: false, hit: None } }
}

pub(super) fn name(path: &str) -> &str { path.rsplit('/').next().unwrap_or(path) }

pub(super) fn directory(path: &str) -> &str { path.rsplit_once('/').map_or("", |(dir, _)| dir) }

/// Whether any segment of `path` is hidden (starts with `.`).
pub(super) fn is_hidden(path: &str) -> bool { path.split('/').any(|s| s.starts_with('.')) }

/// The row right below an expanded folder row, if it is that folder's child.
pub(super) fn first_child(rows: &[Row], index: usize) -> Option<usize> {
    let parent = rows.get(index)?;
    let child = rows.get(index + 1)?;
    (parent.expanded && directory(&child.path) == parent.path).then_some(index + 1)
}

impl Folder {
    pub fn build(files: &[FileEntry]) -> Self {
        let mut root = Self::default();
        for (i, file) in files.iter().enumerate() {
            let mut folder = &mut root;
            if let Some((parent, _)) = file.path.rsplit_once('/') {
                for segment in parent.split('/') {
                    folder = folder.dirs.entry(segment.into()).or_default();
                }
            }
            folder.files.push(i);
        }
        root.sort_files(files);
        root
    }

    fn sort_files(&mut self, files: &[FileEntry]) {
        self.files.sort_by_cached_key(|i| name(&files[*i].path).to_lowercase());
        for child in self.dirs.values_mut() {
            child.sort_files(files);
        }
    }

    /// Rows of this folder (folders first), descending into the `open` ones.
    pub fn rows(&self, prefix: &str, open: &HashSet<String>, files: &[FileEntry], show_hidden: bool, out: &mut Vec<Row>) {
        for (dir, child) in &self.dirs {
            if !show_hidden && dir.starts_with('.') {
                continue;
            }
            let path = format!("{prefix}{dir}");
            let expanded = open.contains(&path);
            out.push(Row { path: path.clone(), file: false, expanded, hit: None });
            if expanded {
                child.rows(&format!("{path}/"), open, files, show_hidden, out);
            }
        }
        for &i in &self.files {
            let file = &files[i];
            if !show_hidden && name(&file.path).starts_with('.') {
                continue;
            }
            out.push(Row::file(&file.path));
        }
    }
}

/// Every folder of the listing (for "Expand all").
pub(super) fn all_folders(files: &[FileEntry]) -> HashSet<String> {
    files.iter().flat_map(|file| file.path.match_indices('/').map(|(i, _)| file.path[..i].to_owned())).collect()
}

/// Files whose path contains `query` (case-insensitive), across collapsed folders.
pub(super) fn search(files: &[FileEntry], query: &str, show_hidden: bool) -> Vec<Row> {
    let needle = query.to_lowercase();
    files
        .iter()
        .filter(|f| show_hidden || !is_hidden(&f.path))
        .filter(|f| f.path.to_lowercase().contains(&needle))
        .map(|f| Row::file(&f.path))
        .collect()
}

/// Rows for contents-search hits.
pub(super) fn hit_rows(hits: &[GrepHit], show_hidden: bool) -> Vec<Row> {
    hits.iter()
        .filter(|h| show_hidden || !is_hidden(&h.path))
        .map(|h| Row { hit: Some((h.line, h.text.trim().to_owned())), ..Row::file(&h.path) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(paths: &[&str]) -> Vec<FileEntry> { paths.iter().map(|p| FileEntry { path: (*p).into(), size: None }).collect() }

    #[test]
    fn keyboard_cannot_enter_a_filtered_out_child_or_skip_to_the_next_folder() {
        let files = entries(&["src/.env", "tests/z.rs", "tests/a.rs", "web/.config"]);
        let tree = Folder::build(&files);
        let mut rows = Vec::new();
        tree.rows("", &HashSet::from(["src".into(), "tests".into(), "web".into()]), &files, false, &mut rows);
        assert_eq!(first_child(&rows, 0), None);
        assert_eq!(first_child(&rows, 1), Some(2));
        assert_eq!(rows[2].path, "tests/a.rs");
        assert_eq!(first_child(&rows, rows.len() - 1), None);
    }

    #[test]
    fn collapse_and_expand_are_scoped_to_a_directory() {
        let files = entries(&[
            ".github/workflows/check.yml",
            "package.json",
            "prisma/migrations/0001_init/migration.sql",
            "prisma/schema.prisma",
            "src/app/page.tsx",
            "tests/home.test.ts",
        ]);
        let tree = Folder::build(&files);
        let mut rows = Vec::new();
        tree.rows("", &HashSet::from(["prisma".into()]), &files, false, &mut rows);
        let paths = rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>();
        assert_eq!(paths, ["prisma", "prisma/migrations", "prisma/schema.prisma", "src", "tests", "package.json"]);
        assert!(rows[0].expanded && !rows[1].expanded && rows[2].file);
        assert_eq!(all_folders(&files).len(), 8);
    }

    #[test]
    fn names_and_hits_respect_hidden_files() {
        let files = entries(&["crates/mlc-cli/src/main.rs", ".github/workflows/check.yml", "README.md"]);
        assert_eq!(search(&files, "MAIN.RS", true), [Row::file("crates/mlc-cli/src/main.rs")]);
        assert!(search(&files, "workflow", false).is_empty());
        assert_eq!(search(&files, "workflow", true).len(), 1);
        let hits = [
            GrepHit { path: "README.md".into(), line: 3, text: "  Local development  ".into() },
            GrepHit { path: ".github/workflows/check.yml".into(), line: 1, text: "name".into() },
        ];
        let rows = hit_rows(&hits, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hit, Some((3, "Local development".into())));
        assert_eq!((name("a/b/c.rs"), directory("a/b/c.rs"), directory("c.rs")), ("c.rs", "a/b", ""));
    }
}
