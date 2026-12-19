//! Where shelves live on disk and how files are placed there (docs/specs/skills.md section 3.1).
//!
//! ```text
//! <data>/skills/<agent-id>/<name>/…          the pinned tree (read-only)
//! <data>/skills/<agent-id>/.staging/<id>/…   clone / copy staging, deleted at the end of the call and on daemon start
//! ```
//! Nothing here reads a record or decides a state: it is paths, safe joins, atomic placement and removal.

use mlc_protocol::skills::{valid_skill_name, SHELF_DIR};
use mlc_protocol::AgentId;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const STAGING_DIR: &str = ".staging";

/// `<data>/skills`
pub fn skills_root(data_dir: &Path) -> PathBuf { data_dir.join(SHELF_DIR) }

/// `<data>/skills/<agent-id>`
pub fn shelf_root(data_dir: &Path, agent: AgentId) -> PathBuf { skills_root(data_dir).join(agent.to_string()) }

/// `<data>/skills/<agent-id>/<name>`; the name must be a valid skill name (it is a directory name).
pub fn skill_dir(data_dir: &Path, agent: AgentId, name: &str) -> Result<PathBuf, String> {
    if !valid_skill_name(name) {
        return Err(format!("`{}` is not a valid skill name", crate::text::clean_line(name, 40)));
    }
    Ok(shelf_root(data_dir, agent).join(name))
}

/// `<data>/skills/<agent-id>/.staging`
pub fn staging_root(data_dir: &Path, agent: AgentId) -> PathBuf { shelf_root(data_dir, agent).join(STAGING_DIR) }

/// A fresh staging directory `<…>/.staging/<id>` (created). `id` is `[A-Za-z0-9]{1,40}` (a ulid).
pub fn new_staging_dir(data_dir: &Path, agent: AgentId, id: &str) -> io::Result<PathBuf> {
    if id.is_empty() || id.len() > 40 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad staging id"));
    }
    let p = staging_root(data_dir, agent).join(id);
    std::fs::create_dir_all(&p)?;
    Ok(p)
}

/// Is `path` (after lexical normalisation) inside `<data>/skills`? Used to refuse agent file access to the shelves.
pub fn is_in_shelves(data_dir: &Path, path: &Path) -> bool {
    let root = skills_root(data_dir);
    let mut norm = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                norm.pop();
            }
            std::path::Component::CurDir => {}
            c => norm.push(c.as_os_str()),
        }
    }
    norm.starts_with(&root)
}

/// Remove a tree that may have been sealed read-only: directories are made writable first, a symlink is removed
/// itself and never followed. Missing paths are fine.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let md = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !md.file_type().is_dir() {
        return std::fs::remove_file(path);
    }
    make_writable(path)?;
    std::fs::remove_dir_all(path)
}

fn make_writable(dir: &Path) -> io::Result<()> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            make_writable(&e.path())?;
        }
    }
    Ok(())
}

/// Move a finished (sealed) skill tree from staging to its place. An existing directory at `to` is removed first
/// (the caller decided that replacing is legal: a `Loaded` skill never is). The tree is sealed again afterwards.
pub fn install_dir(staged: &Path, to: &Path) -> io::Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    remove_tree(to)?;
    // moving a directory between parents needs write permission on the directory itself on some systems
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o755))?;
    let r = std::fs::rename(staged, to);
    let seal_at = if r.is_ok() { to } else { staged };
    let _ = std::fs::set_permissions(seal_at, std::fs::Permissions::from_mode(0o555));
    r
}

/// Remove an agent's whole shelf directory (`forget_agent`).
pub fn remove_shelf(data_dir: &Path, agent: AgentId) -> io::Result<()> { remove_tree(&shelf_root(data_dir, agent)) }

/// Remove every `.staging` directory of every shelf (daemon start). Returns how many staging directories were removed.
pub fn clear_all_staging(data_dir: &Path) -> io::Result<usize> {
    let root = skills_root(data_dir);
    let mut n = 0;
    let rd = match std::fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    for agent in rd.flatten() {
        if !agent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let st = agent.path().join(STAGING_DIR);
        if std::fs::symlink_metadata(&st).is_ok() {
            remove_tree(&st)?;
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_per_agent_and_validate_names() {
        let d = Path::new("/data");
        let (a, b) = (AgentId::new(), AgentId::new());
        assert_ne!(shelf_root(d, a), shelf_root(d, b));
        assert!(skill_dir(d, a, "pdf-tools").unwrap().starts_with(shelf_root(d, a)));
        for bad in ["../x", "a/b", "", ".staging", "A", ".."] {
            assert!(skill_dir(d, a, bad).is_err(), "{bad}");
        }
        assert!(new_staging_dir(Path::new("/nonexistent-data"), a, "../x").is_err());
    }

    #[test]
    fn shelf_detection_is_lexical_and_strict() {
        let d = Path::new("/data");
        assert!(is_in_shelves(d, Path::new("/data/skills/ag/x/SKILL.md")));
        assert!(is_in_shelves(d, Path::new("/data/work/../skills/ag")));
        assert!(!is_in_shelves(d, Path::new("/data/skills-other/x")));
        assert!(!is_in_shelves(d, Path::new("/data/work/skills")));
    }

    #[test]
    fn remove_tree_handles_sealed_dirs_and_does_not_follow_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let victim = t.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "keep").unwrap();
        let tree = t.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/f"), "x").unwrap();
        std::os::unix::fs::symlink(&victim, tree.join("a/link")).unwrap();
        crate::copy::seal(&tree).unwrap();
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        assert!(victim.join("keep.txt").exists(), "the symlink target must survive");
        remove_tree(&tree).unwrap();
        // a path that is itself a symlink: removed, target kept
        std::os::unix::fs::symlink(&victim, t.path().join("l2")).unwrap();
        remove_tree(&t.path().join("l2")).unwrap();
        assert!(victim.exists());
    }

    #[test]
    fn install_replaces_and_reseals() {
        let t = tempfile::tempdir().unwrap();
        let a = AgentId::new();
        let st = new_staging_dir(t.path(), a, "01ABC").unwrap();
        let staged = st.join("out/pdf");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("SKILL.md"), "v2").unwrap();
        crate::copy::seal(&staged).unwrap();
        let to = skill_dir(t.path(), a, "pdf").unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("old"), "v1").unwrap();
        crate::copy::seal(&to).unwrap();
        install_dir(&staged, &to).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("SKILL.md")).unwrap(), "v2");
        assert!(!to.join("old").exists());
        assert_eq!(std::fs::metadata(&to).unwrap().permissions().mode() & 0o777, 0o555);
        assert_eq!(clear_all_staging(t.path()).unwrap(), 1);
        assert!(!staging_root(t.path(), a).exists());
        remove_shelf(t.path(), a).unwrap();
        assert!(!shelf_root(t.path(), a).exists());
    }
}
