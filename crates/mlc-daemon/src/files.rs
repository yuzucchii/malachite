//! GUI port: read-only project files for the Files explorer and the terminal's
//! file view (`ListFiles`, `ReadFile`, `Outline`; contracts in `mlc_protocol::files`).
//!
//! * Files come from the category's VCS, not the project root: `branch: None`
//!   (or blank, or `main`) is `main`, the snapshot every agent starts from;
//!   `Some(b)` is the head of branch `b` (an agent's branch). So a client sees
//!   exactly what agents see, `.gitignore`d files never appear, and nothing is
//!   read from the user's project root.
//! * Credential locations are left out of listings and refused by reads, with
//!   the agents' rule (a `.ssh`, `.aws` or `.gnupg` component, `Library/Keychains`)
//!   plus [`Core::is_secret`]'s locations (policy secret dirs, the auth dir, the
//!   database) for where the file sits under the root.
//! * `Outline` answers from the code index, which follows the project root
//!   (the same files `Grep` searches): a file only on an agent's branch has no outline.
//! * All VCS and index work runs on the blocking pool.

use crate::core::{Core, RpcResult, blocking, index_err, vcs_err};
use mlc_agent::fs::real_path;
use mlc_protocol::files::{FileContents, FileEntry, contents_from_bytes, normalize_rel_path};
use mlc_protocol::*;
use mlc_vcs::{EntryKind, MAIN_BRANCH, VcsError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::ListFiles { category, branch } => list_files(core, category, branch).await.map(Response::Files),
        Request::ReadFile { category, path, branch, max_bytes } => {
            read_file(core, category, &path, branch, max_bytes).await.map(Response::FileContents)
        }
        Request::Outline { category, path } => outline(core, category, &path).await.map(Response::Symbols),
        other => Err(RpcError::internal(format!("not a files request: {other:?}"))),
    }
}

/// The branch to read: `None` for `main` (also blank and `"main"`), as the
/// answers report it.
fn branch_of(branch: Option<String>) -> Option<String> {
    branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty() && b != MAIN_BRANCH)
}

/// `path` as a project-relative path, or the explorer's `BadRequest`.
fn rel_path(path: &str) -> RpcResult<String> {
    normalize_rel_path(path).ok_or_else(|| RpcError::bad_request(format!("not a project-relative path: {path:?}")))
}

fn secret_refused(rel: &str) -> RpcError {
    RpcError::new(ErrorCode::PermissionDenied, format!("reading {rel} is not allowed (credential location)"))
}

async fn list_files(core: &Arc<Core>, category: CategoryId, branch: Option<String>) -> RpcResult<Vec<FileEntry>> {
    let cat = core.category(category)?;
    let rt = core.cat_rt(category)?;
    let branch = branch_of(branch).unwrap_or_else(|| MAIN_BRANCH.to_string());
    let secrets = SecretFilter::new(core, &cat.root);
    blocking(move || {
        let head = rt.repo.head(&branch).map_err(vcs_err)?;
        let tree = rt.repo.flat_tree(&head).map_err(vcs_err)?; // empty for an empty branch
        let store = rt.repo.store();
        Ok(tree
            .into_iter()
            .filter(|(path, meta)| meta.kind != EntryKind::Dir && !secrets.is_secret(path))
            // The size is the blob's length, read from its record header (no decompression).
            .map(|(path, meta)| FileEntry { size: store.body_len(&meta.hash).ok(), path })
            .collect())
    })
    .await
}

async fn read_file(core: &Arc<Core>, category: CategoryId, path: &str, branch: Option<String>, max_bytes: Option<u64>) -> RpcResult<FileContents> {
    let rel = rel_path(path)?;
    let cat = core.category(category)?;
    let rt = core.cat_rt(category)?;
    if SecretFilter::new(core, &cat.root).is_secret(&rel) || core.is_secret(&cat.root.join(&rel)) {
        return Err(secret_refused(&rel));
    }
    let branch = branch_of(branch);
    // `Some(0)` would answer nothing at all: treat it as "the default cap".
    let max_bytes = max_bytes.filter(|&n| n > 0);
    blocking(move || {
        let name = branch.as_deref().unwrap_or(MAIN_BRANCH);
        let head = rt.repo.head(name).map_err(vcs_err)?;
        let bytes = match rt.repo.read_file(&head, &rel) {
            Ok(b) => b,
            // Mapped here: `vcs_err` would turn a path that contains a word like
            // "tree" into "this change is no longer available".
            Err(VcsError::NotFound(_)) => {
                return Err(RpcError::new(ErrorCode::NotFound, format!("`{rel}` is not a file on {}", branch_label(name))));
            }
            Err(e) => return Err(vcs_err(e)),
        };
        Ok(contents_from_bytes(rel, branch, &bytes, max_bytes))
    })
    .await
}

fn branch_label(branch: &str) -> String {
    if branch == MAIN_BRANCH { MAIN_BRANCH.to_string() } else { format!("branch {branch}") }
}

async fn outline(core: &Arc<Core>, category: CategoryId, path: &str) -> RpcResult<Vec<SymbolHit>> {
    let rel = rel_path(path)?;
    let cat = core.category(category)?;
    let rt = core.cat_rt(category)?;
    if SecretFilter::new(core, &cat.root).is_secret(&rel) || core.is_secret(&cat.root.join(&rel)) {
        return Err(secret_refused(&rel));
    }
    blocking(move || rt.index()?.outline(&rel).map_err(index_err)).await
}

/// Credential locations among one project's files, prepared once per request
/// so a listing costs no file-system calls per file.
struct SecretFilter {
    /// The project root as recorded and as resolved.
    roots: Vec<PathBuf>,
    /// Secret dirs (policy + the auth dir), as given and as resolved.
    dirs: Vec<PathBuf>,
    /// The database path (and its `-wal`/`-shm` siblings), as given and as resolved.
    dbs: Vec<String>,
}

impl SecretFilter {
    fn new(core: &Core, root: &Path) -> Self {
        fn both(p: PathBuf) -> [PathBuf; 2] {
            let real = real_path(&p);
            [p, real]
        }
        let mut dirs = mlc_policy::secret_dirs();
        dirs.push(core.cfg.auth_dir());
        let mut dirs: Vec<PathBuf> = dirs.into_iter().flat_map(both).collect();
        dirs.sort();
        dirs.dedup();
        let mut roots = both(root.to_path_buf()).to_vec();
        roots.dedup();
        let mut dbs: Vec<String> = both(core.cfg.db_path()).iter().map(|p| p.to_string_lossy().into_owned()).collect();
        dbs.dedup();
        Self { roots, dirs, dbs }
    }

    fn is_secret(&self, rel: &str) -> bool {
        self.roots.iter().any(|root| {
            let abs = root.join(rel);
            if agent_rule(&abs) || self.dirs.iter().any(|d| abs.starts_with(d)) {
                return true;
            }
            let s = abs.to_string_lossy();
            self.dbs.iter().any(|db| s == db.as_str() || s.strip_prefix(db.as_str()).is_some_and(|rest| rest.starts_with('-')))
        })
    }
}

/// The agents' file tools' rule (`mlc-agent` tools.rs): credential directories
/// anywhere in the path.
pub(crate) fn agent_rule(p: &Path) -> bool {
    [".ssh", ".aws", ".gnupg"].iter().any(|d| p.components().any(|c| c.as_os_str() == *d))
        || p.to_string_lossy().contains("Library/Keychains")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_default_to_main() {
        assert_eq!(branch_of(None), None);
        assert_eq!(branch_of(Some("  ".into())), None);
        assert_eq!(branch_of(Some("main".into())), None);
        assert_eq!(branch_of(Some(" agent/a-1234 ".into())).as_deref(), Some("agent/a-1234"));
    }

    #[test]
    fn agent_rule_matches_components_only() {
        assert!(agent_rule(Path::new("/p/.ssh/id_rsa")));
        assert!(agent_rule(Path::new("/p/x/.aws/credentials")));
        assert!(agent_rule(Path::new("/Users/me/Library/Keychains/login.keychain-db")));
        assert!(!agent_rule(Path::new("/p/docs/ssh.md")));
        assert!(!agent_rule(Path::new("/p/.sshrc")));
    }
}
