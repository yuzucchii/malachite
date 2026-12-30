//! Language servers for agents (docs/specs/lsp.md): rust-analyzer and sourcekit-lsp, one per agent and project folder,
//! on the agent's working copy and in the same sandbox as its commands (rust-analyzer runs build scripts and macros).
//! A server nobody asked for ten minutes is stopped, and at most [`MAX_SERVERS`] run at once.

use crate::core::Core;
use anyhow::{Result, anyhow, bail};
use mlc_agent::{AgentCtx, CodeQuery};
use mlc_lsp::{Server, path_of, uri};
use mlc_protocol::subzero::{LifetimeKind, ProcOwner, Spawned, report_spawn, tag_env_here};
use mlc_protocol::AgentId;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(600);
const MAX_SERVERS: usize = 6;
const START_WAIT: Duration = Duration::from_secs(60);
/// Loading a project and checking it the first time compiles its dependencies.
const BUSY_WAIT: Duration = Duration::from_secs(240);
const ASK_WAIT: Duration = Duration::from_secs(60);
const CALM: Duration = Duration::from_millis(1500);
const MAX_RESULTS: usize = 100;
/// On macOS SourceKit is an XPC service, which no process under `sandbox-exec` can use: Swift's server runs outside the
/// sandbox or not at all, and the owner says which (docs/specs/lsp.md §3).
pub const SWIFT_OUTSIDE_SANDBOX: &str = "lsp.swift_outside_sandbox";

fn swift_allowed_outside(core: &Core) -> bool {
    matches!(core.store.get_setting(SWIFT_OUTSIDE_SANDBOX), Ok(Some(v)) if v == Value::Bool(true) || v.as_str() == Some("true"))
}

/// Does the server of `language` run in the sandbox? An error when it may not run at all.
fn sandboxed(core: &Core, language: Language) -> Result<bool> {
    // On Linux it is an ordinary program, and nothing of an agent runs outside there.
    if cfg!(target_os = "linux") {
        return Ok(true);
    }
    if !core.cfg.sandbox {
        return Ok(false);
    }
    if language != Language::Swift {
        return Ok(true);
    }
    if !swift_allowed_outside(core) {
        bail!(
            "Swift's language server is off: it cannot work inside the sandbox. The owner can let it run outside with `mlc setting {SWIFT_OUTSIDE_SANDBOX} true`. Until then, build with `swift build` to see errors."
        );
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    Swift,
}

impl Language {
    fn of(path: &Path) -> Option<Language> {
        match path.extension()?.to_str()? {
            "rs" => Some(Language::Rust),
            "swift" => Some(Language::Swift),
            _ => None,
        }
    }

    /// Files that mark the folder of a project.
    fn markers(self) -> &'static [&'static str] {
        match self {
            Language::Rust => &["Cargo.toml"],
            Language::Swift => &["Package.swift", "buildServer.json", "compile_commands.json"],
        }
    }

    fn server(self) -> &'static str {
        match self {
            Language::Rust => "rust-analyzer",
            Language::Swift => "sourcekit-lsp",
        }
    }
}

type Key = (AgentId, Language, PathBuf);

struct Running {
    server: Arc<Server>,
    used: Instant,
}

#[derive(Default)]
pub struct State {
    running: parking_lot::Mutex<HashMap<Key, Running>>,
    /// One start at a time: two calls of a turn must not start two servers.
    starting: tokio::sync::Mutex<()>,
}

impl State {
    pub(crate) fn stop(&self) { self.running.lock().clear(); }

    fn reap(&self) { self.running.lock().retain(|_, r| r.server.is_open() && (r.used.elapsed() < IDLE || Arc::strong_count(&r.server) > 1)); }
}

/// Stop servers nobody uses.
pub(crate) fn start(core: &Arc<Core>) {
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let Some(core) = weak.upgrade().filter(|c| !c.is_shutting_down()) else { return };
            core.lsp.reap();
        }
    });
}

/// Is there a Rust or Swift project at the top of the working copy or one folder down?
pub(crate) fn offered(workdir: &Path) -> bool {
    let has = |dir: &Path| [Language::Rust, Language::Swift].iter().flat_map(|l| l.markers()).any(|m| dir.join(m).is_file());
    has(workdir) || std::fs::read_dir(workdir).is_ok_and(|d| d.flatten().take(200).any(|e| e.file_type().is_ok_and(|t| t.is_dir()) && has(&e.path())))
}

/// The project folder of `file`: for Rust the outermost `Cargo.toml` inside the working copy (the workspace), for
/// Swift the nearest marker.
fn root_of(workdir: &Path, file: &Path, language: Language) -> Option<PathBuf> {
    let mut found = file.ancestors().skip(1).take_while(|d| d.starts_with(workdir)).filter(|d| language.markers().iter().any(|m| d.join(m).is_file()));
    match language {
        Language::Rust => found.last(),
        Language::Swift => found.next(),
    }
    .map(Path::to_path_buf)
}

/// Where the server is, asked in the sandbox's own `PATH`, from the project folder (a `rust-toolchain` file counts).
async fn locate(language: Language, root: &Path) -> Result<PathBuf> {
    let (var, ask, install): (_, &[&str], _) = match language {
        Language::Rust => ("MLC_RUST_ANALYZER", &["rustup", "which", "rust-analyzer"], "rustup component add rust-analyzer"),
        Language::Swift => ("MLC_SOURCEKIT_LSP", &["xcrun", "--find", "sourcekit-lsp"], "install Xcode or a Swift toolchain"),
    };
    if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Ok(p.into());
    }
    let path = tokio::task::spawn_blocking(mlc_policy::sandbox::login_path).await?.or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let which = |name: &str| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file());
    if let Some(tool) = which(ask[0]) {
        let out = tokio::time::timeout(Duration::from_secs(20), tokio::process::Command::new(tool).args(&ask[1..]).current_dir(root).env("PATH", &path).kill_on_drop(true).output()).await;
        if let Ok(Ok(out)) = out
            && out.status.success()
        {
            let found = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if found.is_file() {
                return Ok(found);
            }
        }
    } else if let Some(found) = which(language.server()) {
        return Ok(found);
    }
    bail!("{} is not installed on this computer. The owner can add it: {install}.", language.server())
}

async fn server_for(core: &Arc<Core>, ctx: &AgentCtx, language: Language, root: &Path) -> Result<Arc<Server>> {
    let key: Key = (ctx.agent, language, root.to_path_buf());
    let _one = core.lsp.starting.lock().await;
    // Asked on every call: switching the setting off ends what runs outside.
    let inside = sandboxed(core, language).inspect_err(|_| core.lsp.running.lock().retain(|k, _| k.1 != language))?;
    core.lsp.reap();
    if let Some(r) = core.lsp.running.lock().get_mut(&key) {
        r.used = Instant::now();
        return Ok(r.server.clone());
    }
    let binary = locate(language, root).await?;
    let (env, mut writable) = crate::env::exec_env(core, ctx);
    for d in &writable {
        tokio::fs::create_dir_all(d).await?;
    }
    writable.push(ctx.workdir.clone());
    let request = mlc_policy::ExecRequest {
        workdir: ctx.workdir.clone(),
        cwd: root.to_path_buf(),
        allow_network: core.cfg.allow_network,
        extra_write_paths: writable,
        env: env.clone(),
        deny_unix_sockets: vec![core.cfg.socket.clone()],
        secret_paths: vec![core.cfg.auth_dir(), core.cfg.db_path(), core.cfg.skills_dir()],
        state_dir: Some(core.cfg.sandbox_state_dir()),
        ..Default::default()
    };
    let owner = ProcOwner::Agent(ctx.agent);
    let path = tokio::task::spawn_blocking(mlc_policy::sandbox::login_path).await.ok().flatten();
    let make = || -> Result<tokio::process::Command> {
        let mut cmd = if inside {
            crate::env::enclosed_program(&request, &binary)?
        } else {
            tokio::process::Command::new(&binary)
        };
        cmd.current_dir(root).env_clear();
        for k in ["PATH", "HOME", "USER", "LANG", "TMPDIR", "RUSTUP_HOME", "CARGO_HOME", "DEVELOPER_DIR"] {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        if let Some(path) = &path {
            cmd.env("PATH", path);
        }
        if inside {
            cmd.envs(mlc_policy::sandbox::tool_env(&request)).envs(env.iter().map(|(k, v)| (k, v)));
        }
        for (k, v) in tag_env_here(&owner, LifetimeKind::Lease, None, Some("lsp")) {
            cmd.env(k, v);
        }
        Server::prepare(&mut cmd);
        Ok(cmd)
    };
    let options = match language {
        // The server watches the files itself: the agent edits them with tools the server is not told about.
        Language::Rust => json!({ "files": { "watcher": "server" } }),
        Language::Swift => json!({ "backgroundIndexing": true }),
    };
    let (child, said) = crate::env::start_enclosed(make).await.map_err(|e| anyhow!("the language server could not be started: {e}"))?;
    let server = Arc::new(Server::attach(child, &said, root, options, START_WAIT).await?);
    if server.pid() > 0 {
        report_spawn(Spawned { pid: server.pid(), owner, lifetime: LifetimeKind::Lease, deadline_ms: None, signature: Some("lsp".into()) });
    }
    let mut running = core.lsp.running.lock();
    while running.len() >= MAX_SERVERS {
        let Some(oldest) = running.iter().min_by_key(|(_, r)| r.used).map(|(k, _)| k.clone()) else { break };
        running.remove(&oldest);
    }
    running.insert(key, Running { server: server.clone(), used: Instant::now() });
    Ok(server)
}

/// Read `path` and the other open documents again.
async fn refresh(server: &Server, core: &Core, path: &Path, language: Language) -> Result<String> {
    let id = match language {
        Language::Rust => "rust",
        Language::Swift => "swift",
    };
    let mut all = server.documents().await;
    all.retain(|p| p != path);
    all.push(path.to_path_buf());
    let mut wanted = String::new();
    for p in all {
        if core.is_secret(&p) {
            continue;
        }
        match tokio::fs::read_to_string(&p).await {
            Ok(text) => {
                if p == path {
                    wanted = text.clone();
                }
                server.sync(&p, id, text).await?;
            }
            Err(e) if p == path => bail!("cannot read the file: {e}"),
            Err(_) => {}
        }
    }
    Ok(wanted)
}

/// The column (in UTF-16 units, as the protocol counts) of `symbol` as a whole word in line `line` (1-based).
fn column(text: &str, line: u32, symbol: &str) -> Result<u32> {
    let content = text.lines().nth(line.saturating_sub(1) as usize).ok_or_else(|| anyhow!("the file has no line {line}"))?;
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let at = content
        .match_indices(symbol)
        .find(|(i, m)| !content[..*i].chars().next_back().is_some_and(word) && !content[i + m.len()..].chars().next().is_some_and(word))
        .map(|(i, _)| i)
        .ok_or_else(|| anyhow!("line {line} has no `{symbol}`: {}", content.trim()))?;
    Ok(content[..at].encode_utf16().count() as u32)
}

fn shown(workdir: &Path, path: &Path) -> String { path.strip_prefix(workdir).unwrap_or(path).display().to_string() }

/// `path:line: text` for every location of a definition or reference answer.
async fn locations(core: &Core, workdir: &Path, answer: &Value) -> String {
    let list: Vec<&Value> = match answer {
        Value::Array(a) => a.iter().collect(),
        Value::Null => vec![],
        one => vec![one],
    };
    let mut lines = Vec::new();
    for l in list.iter().take(MAX_RESULTS) {
        let Some(path) = l["uri"].as_str().or_else(|| l["targetUri"].as_str()).and_then(path_of) else { continue };
        let at = l.pointer("/range/start/line").or_else(|| l.pointer("/targetSelectionRange/start/line")).and_then(Value::as_u64).unwrap_or(0) as usize;
        let text = if core.is_secret(&path) { String::new() } else { tokio::fs::read_to_string(&path).await.unwrap_or_default() };
        let content: String = text.lines().nth(at).unwrap_or("").trim().chars().take(200).collect();
        lines.push(format!("{}:{}: {content}", shown(workdir, &path), at + 1));
    }
    if list.len() > MAX_RESULTS {
        lines.push(format!("… and {} more", list.len() - MAX_RESULTS));
    }
    lines.join("\n")
}

fn hover_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(hover_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n"),
        Value::Object(o) => o.get("value").map(hover_text).unwrap_or_default(),
        _ => String::new(),
    }
}

fn diagnostic_lines(file: &str, list: &[Value]) -> String {
    let mut sorted: Vec<&Value> = list.iter().collect();
    sorted.sort_by_key(|d| (d["severity"].as_u64().unwrap_or(1), d.pointer("/range/start/line").and_then(Value::as_u64)));
    let mut out: Vec<String> = sorted
        .iter()
        .take(MAX_RESULTS)
        .map(|d| {
            let level = match d["severity"].as_u64() {
                Some(2) => "warning",
                Some(3) => "info",
                Some(4) => "hint",
                _ => "error",
            };
            let line = d.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) + 1;
            let column = d.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0) + 1;
            format!("{file}:{line}:{column}: {level}: {}", d["message"].as_str().unwrap_or(""))
        })
        .collect();
    out.dedup();
    out.join("\n")
}

pub(crate) async fn query(core: &Arc<Core>, ctx: &AgentCtx, path: &Path, query: CodeQuery) -> Result<String> {
    let language = Language::of(path).ok_or_else(|| anyhow!("only .rs and .swift files have a language server here"))?;
    // Through links: the server must not be pointed outside the working copy.
    let (workdir, file) = (tokio::fs::canonicalize(&ctx.workdir).await?, tokio::fs::canonicalize(path).await.map_err(|e| anyhow!("cannot read the file: {e}"))?);
    if !file.starts_with(&workdir) {
        bail!("the file is not in your working copy");
    }
    let root = root_of(&workdir, &file, language).ok_or_else(|| anyhow!("no {} above this file", language.markers().join(" or ")))?;
    // A packed build comes back, and stays while the server works on it.
    let _uses = crate::builds::enter(core, ctx, "cargo check", Some(&root)).await?;
    let server = server_for(core, ctx, language, &root).await?;
    let text = refresh(&server, core, &file, language).await?;
    let done = server.settle(CALM, BUSY_WAIT).await;
    if !server.is_open() {
        core.lsp.reap();
        bail!("{}: {}", language.server(), server.closed());
    }
    let note = if done { "" } else { "\n(The server is still working: this may be incomplete. Ask again in a while.)" };
    let name = shown(&workdir, &file);
    let at = |line: u32, symbol: &str| -> Result<Value> {
        Ok(json!({ "textDocument": { "uri": uri(&file) }, "position": { "line": line - 1, "character": column(&text, line, symbol)? } }))
    };
    let answer = match query {
        CodeQuery::Diagnostics => {
            let mut list = server.published(&file);
            if server.pulls_diagnostics() {
                let pulled = server.request("textDocument/diagnostic", json!({ "textDocument": { "uri": uri(&file) } }), ASK_WAIT).await?;
                for d in pulled["items"].as_array().into_iter().flatten() {
                    if !list.contains(d) {
                        list.push(d.clone());
                    }
                }
            }
            if list.is_empty() { format!("No errors or warnings in {name}.") } else { diagnostic_lines(&name, &list) }
        }
        CodeQuery::Definition { line, symbol } => {
            let found = locations(core, &workdir, &server.request("textDocument/definition", at(line, &symbol)?, ASK_WAIT).await?).await;
            if found.is_empty() { format!("No definition found for `{symbol}`.") } else { found }
        }
        CodeQuery::References { line, symbol } => {
            let mut params = at(line, &symbol)?;
            params["context"] = json!({ "includeDeclaration": true });
            let found = locations(core, &workdir, &server.request("textDocument/references", params, ASK_WAIT).await?).await;
            if found.is_empty() { format!("No references found for `{symbol}`.") } else { found }
        }
        CodeQuery::Hover { line, symbol } => {
            let answer = server.request("textDocument/hover", at(line, &symbol)?, ASK_WAIT).await?;
            let found = hover_text(&answer["contents"]);
            if found.is_empty() { format!("Nothing is known about `{symbol}` there.") } else { found }
        }
    };
    if let Some(r) = core.lsp.running.lock().get_mut(&(ctx.agent, language, root)) {
        r.used = Instant::now();
    }
    Ok(format!("{answer}{note}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symbol_is_found_as_a_word() {
        assert_eq!(column("let ab = a + b;", 1, "a").unwrap(), 9);
        assert_eq!(column("x\n  \"ü\" foo()", 2, "foo").unwrap(), 6);
        assert!(column("foobar", 1, "foo").is_err());
    }
}
