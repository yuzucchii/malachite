#![allow(dead_code)]

use mlc_policy::{AgentId, CategoryId, CommandCtx, PermissionMode};
use std::path::PathBuf;
use std::sync::OnceLock;

pub struct Env {
    pub home: PathBuf,
    pub workdir: PathBuf,
    pub category: CategoryId,
    pub agent: AgentId,
}

/// Sets `MLC_HOME` to a temp dir once per test binary and creates an agent workdir in it.
pub fn env() -> &'static Env {
    static ENV: OnceLock<Env> = OnceLock::new();
    ENV.get_or_init(|| {
        let home = tempfile::tempdir().unwrap().keep();
        // SAFETY: set once, before any test reads MLC_HOME (all go through env()).
        unsafe { std::env::set_var("MLC_HOME", &home) };
        let category = CategoryId::new();
        let agent = AgentId::new();
        let workdir = mlc_protocol::paths::workdir(category, agent);
        std::fs::create_dir_all(&workdir).unwrap();
        Env { home, workdir, category, agent }
    })
}

pub fn ctx(mode: PermissionMode) -> CommandCtx {
    let e = env();
    CommandCtx::new(e.agent, e.category, e.workdir.clone(), mode)
}
