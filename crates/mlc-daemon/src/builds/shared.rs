//! Builds that other agents use too (docs/specs/build-store.md §3). Agents of a project read, link to and run what lies in
//! each other's working copies, so whoever names a path there, or has a link that leads there, is served like the agent the
//! folder belongs to.
//!
//! * A [`Guest`] is an agent whose command or tool came for something in the working copy of another. While it works, nothing
//!   of that copy is packed or deleted ([`user`]), and its use counts as one of the agent's own.
//! * Where the links in a working copy lead is looked up again when its agent did something ([`look_at_links`]): before
//!   anything is packed, and once a minute. A folder was used last when its agent, or one whose copy links to it, was.

use super::{Mine, at_work, last_used, leads_into, only_looks, unpack};
use crate::core::Core;
use mlc_agent::AgentCtx;
use mlc_agent::fs::real_path;
use mlc_protocol::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// A file a command names is read for paths up to this size.
const SCRIPT: u64 = 1 << 20;

/// `who` uses something in the working copy of another agent until this is dropped, and after that while it works.
pub(super) struct Guest {
    host: Arc<Mine>,
    who: AgentId,
}

impl Guest {
    fn new(core: &Core, host: AgentId, who: AgentId) -> Self {
        let host = core.mine(host);
        *host.guests.lock().entry(who).or_default() += 1;
        Self { host, who }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        *self.host.used.lock() = now_ms();
        if let Some(n) = self.host.guests.lock().get_mut(&self.who) {
            *n -= 1;
        }
    }
}

/// Whose files are at `path` (without links in it), in a working copy or a cargo target dir.
fn owner_of(core: &Core, path: &Path) -> Option<AgentId> {
    let mut parts = path.strip_prefix(real_path(&core.cfg.data_dir).join("categories")).ok()?.components().skip(1);
    let kind = parts.next()?;
    let id = parts.next()?.as_os_str().to_str()?.parse().ok()?;
    (kind == Component::Normal("work".as_ref()) || kind == Component::Normal("target".as_ref())).then_some(id)
}

/// One lies in the other, or they are the same.
fn meet(a: &Path, b: &Path) -> bool { a.starts_with(b) || b.starts_with(a) }

/// Every packed folder, with its place without links, by the agent it belongs to.
pub(super) fn all_packed(core: &Core) -> Vec<(AgentId, PathBuf, PathBuf)> {
    let agents: Vec<(AgentId, Arc<Mine>)> = core.builds.agents.lock().iter().map(|(id, m)| (*id, m.clone())).collect();
    agents.iter().flat_map(|(id, m)| m.packed.lock().iter().map(|f| (*id, f.clone(), real_path(f))).collect::<Vec<_>>()).collect()
}

/// The paths that `command` names, as far as its text says.
#[derive(Default)]
pub(super) struct Named {
    /// Without links in them.
    pub paths: Vec<PathBuf>,
    /// With a `*` or the like, from the last folder that has none.
    patterns: Vec<PathBuf>,
    /// Agents with a path in their files that could not be worked out (`$DIR/<id>/…`), or that a script says.
    owners: BTreeSet<AgentId>,
}

/// The agents whose folder a text names: `…/<id>` or `<id>/…`.
fn owners_in(text: &str) -> impl Iterator<Item = AgentId> {
    let bytes = text.as_bytes();
    let ends = |i: usize| bytes.get(i).is_none_or(|b| !b.is_ascii_alphanumeric());
    const LEN: usize = 26;
    (0..bytes.len().saturating_sub(LEN - 1)).filter_map(move |i| {
        let after = i + LEN;
        let whole = (i == 0 || ends(i - 1)) && ends(after);
        let in_path = || (i > 0 && bytes[i - 1] == b'/') || bytes.get(after) == Some(&b'/');
        (whole && in_path()).then(|| text.get(i..after)?.parse().ok()).flatten()
    })
}

fn is_pattern(part: &str) -> bool { part.contains(['*', '?', '[', '{']) }

/// `pattern` with its links worked out up to the first part that stands for several names.
fn real_pattern(pattern: &Path) -> PathBuf {
    let parts: Vec<Component> = pattern.components().collect();
    let plain = parts.iter().take_while(|c| !c.as_os_str().to_str().is_some_and(is_pattern)).count();
    real_path(&parts[..plain].iter().collect::<PathBuf>()).join(parts[plain..].iter().collect::<PathBuf>())
}

pub(super) fn named(command: &str, cwd: &Path) -> Named {
    let parsed = mlc_policy::parse::parse_full(command);
    let looks = only_looks(&parsed);
    let mut words: HashSet<&str> = command.split(|c: char| c.is_whitespace() || "'\"`;|&()<>=:,".contains(c)).collect();
    let mut bases = vec![cwd.to_path_buf()];
    for c in &parsed.commands {
        if c.name() == "cd"
            && let Some(to) = c.args().iter().find(|a| !a.starts_with('-'))
        {
            let to = bases[bases.len() - 1].join(to);
            bases.push(to);
        }
        let whole = c.args().iter().chain([&c.program]).chain(c.redirects.iter().map(|r| &r.target)).chain(c.env.iter().map(|(_, v)| v));
        words.extend(whole.flat_map(|w| w.split(['=', ':', ',']).chain([w.as_str()])));
    }
    words.retain(|w| !w.is_empty() && !w.starts_with('-') && !w.contains(['$', '\0', '\n']));
    let mut out = Named { owners: owners_in(command).collect(), paths: vec![real_path(cwd)], ..Default::default() };
    for base in &bases {
        for w in &words {
            let path = base.join(w);
            if is_pattern(w) {
                out.patterns.push(real_pattern(&path));
                continue;
            }
            let path = real_path(&path);
            let Ok(md) = path.symlink_metadata() else {
                out.paths.push(path);
                continue;
            };
            // A script says for itself where it goes.
            if !looks && md.is_file() && md.len() <= SCRIPT
                && let Ok(text) = std::fs::read(&path)
            {
                out.owners.extend(owners_in(&String::from_utf8_lossy(&text)));
            }
            out.paths.push(path);
        }
    }
    out
}

/// `ctx.agent` is about to run `command`: what it needs of the builds of other agents is there when this returns.
pub(super) async fn enter(core: &Arc<Core>, ctx: &AgentCtx, command: &str, cwd: Option<&Path>, named: &Named) -> anyhow::Result<Vec<Guest>> {
    let me = ctx.agent;
    let mut hosts = named.owners.clone();
    hosts.extend(named.paths.iter().filter_map(|p| owner_of(core, p)));
    // Only who is or was an agent has builds.
    hosts.retain(|h| *h != me && (core.builds.agents.lock().contains_key(h) || core.agent_info(*h).is_ok()));
    // First known as somebody who uses them, then asked what is packed: whoever packs one just now sees the first or is seen.
    let mut guests: BTreeMap<AgentId, Guest> = hosts.into_iter().map(|h| (h, Guest::new(core, h, me))).collect();
    let packed: Vec<_> = all_packed(core).into_iter().filter(|(owner, ..)| *owner != me).collect();
    if packed.is_empty() {
        return Ok(guests.into_values().collect());
    }
    let links = if only_looks(&mlc_policy::parse::parse_full(command)) { Arc::default() } else { links_of(core, me).await };
    let mut wanted: BTreeMap<AgentId, HashSet<PathBuf>> = BTreeMap::new();
    for host in guests.keys() {
        let folders: HashSet<PathBuf> = packed.iter().filter(|(o, ..)| o == host).map(|(_, f, _)| f.clone()).collect();
        if folders.is_empty() {
            continue;
        }
        // (That of an agent that is gone is where its folders are.)
        let copy = core.agent_info(*host).map_or_else(|_| core.cfg.data_dir.clone(), |i| i.workdir);
        wanted.entry(*host).or_default().extend(super::needs(command, cwd, &copy, &folders, &named.paths));
    }
    for (owner, folder, real) in &packed {
        // `../*` lists what is in each of them.
        let pattern = |p: &PathBuf| leads_into(p, real) || leads_into(&p.join("*/*"), real);
        if links.iter().any(|l| meet(l, real)) || named.patterns.iter().any(pattern) {
            wanted.entry(*owner).or_default().insert(folder.clone());
        }
    }
    for (owner, folders) in wanted {
        if folders.is_empty() {
            continue;
        }
        guests.entry(owner).or_insert_with(|| Guest::new(core, owner, me));
        // No gate is kept while the next is waited for: they stay because their guest works.
        fetch(core, owner, &folders.into_iter().collect::<Vec<_>>()).await?;
    }
    Ok(guests.into_values().collect())
}

/// The packed `folders` of `owner` are there when this returns.
pub(super) async fn fetch(core: &Arc<Core>, owner: AgentId, folders: &[PathBuf]) -> anyhow::Result<()> {
    let mine = core.mine(owner);
    let _wanted = super::Wanted::new(&mine);
    unpack(core, owner, &mine, Some(folders)).await.map(drop)
}

/// `who` looks at `path` with a tool, in whoever's files it is.
pub(super) fn visit(core: &Core, who: AgentId, path: &Path) -> Option<Guest> {
    let host = owner_of(core, &real_path(path)).filter(|h| *h != who && core.agent_info(*h).is_ok())?;
    Some(Guest::new(core, host, who))
}

/// `pattern` below `base`, with the links in it worked out.
pub(super) fn below(base: &Path, pattern: &str) -> PathBuf { real_pattern(&base.join(pattern)) }

// ───────────────────────────────── links ─────────────────────────────────

/// Where the links in the working copy of `agent` lead in those of others, as they were found last.
async fn links_of(core: &Arc<Core>, agent: AgentId) -> Arc<BTreeSet<PathBuf>> {
    let known = || core.mine(agent).links.lock().as_ref().map(|(_, l)| l.clone());
    if let Some(l) = known() {
        return l;
    }
    let c = core.clone();
    let _ = crate::core::blocking(move || c.agent_info(agent).map(|i| look_at_links(&c, &[i]))).await;
    known().unwrap_or_default()
}

/// Look where the links of these agents lead; of one that did nothing since, it is known.
pub(super) fn look_at_links(core: &Core, agents: &[AgentInfo]) {
    for info in agents {
        let (mine, at) = (core.mine(info.id), last_used(core, info));
        if mine.links.lock().as_ref().is_some_and(|(t, _)| *t == at) {
            continue;
        }
        let mut out = BTreeSet::new();
        let mut stack = vec![info.workdir.clone()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    Ok(t) if t.is_symlink() && std::fs::read_link(e.path()).is_ok_and(|to| leaves(&info.workdir, &dir, &to)) => {
                        let to = real_path(&e.path());
                        if owner_of(core, &to).is_some_and(|o| o != info.id) {
                            out.insert(to);
                        }
                    }
                    _ => {}
                }
            }
        }
        *mine.links.lock() = Some((at, Arc::new(out)));
    }
}

/// Does a link in `dir`, below `root`, lead out of `root`? (One that leads to another link leads where that one does, which
/// is looked at itself.)
fn leaves(root: &Path, dir: &Path, to: &Path) -> bool {
    let mut at = dir.to_path_buf();
    for part in to.components() {
        match part {
            Component::ParentDir => {
                at.pop();
            }
            Component::CurDir => {}
            part => at.push(part),
        }
    }
    !at.starts_with(root)
}

/// The other agent that works and uses `folder` of `owner` (`None`: anything of it): it came for something there, or its own
/// working copy has a link to it.
pub(super) fn user(core: &Core, owner: AgentId, folder: Option<&Path>) -> Option<AgentId> {
    let mine = core.mine(owner);
    let known: Vec<(AgentId, usize)> = mine.guests.lock().iter().map(|(w, n)| (*w, *n)).collect();
    for (who, runs) in known {
        if runs > 0 || at_work(core, who) {
            return Some(who);
        }
        let mut guests = mine.guests.lock();
        if guests.get(&who) == Some(&0) {
            guests.remove(&who);
        }
    }
    linked(core, owner, folder).into_iter().find(|who| at_work(core, *who))
}

/// The name of [`user`], for a sentence.
pub(super) fn user_name(core: &Core, owner: AgentId, folder: Option<&Path>) -> Option<String> {
    user(core, owner, folder).map(|w| core.agent_info(w).map_or_else(|_| "another agent".into(), |i| i.spec.name))
}

/// The other agents whose working copies have a link to `folder` of `owner`.
fn linked(core: &Core, owner: AgentId, folder: Option<&Path>) -> Vec<AgentId> {
    let agents: Vec<(AgentId, Arc<Mine>)> = core.builds.agents.lock().iter().filter(|(id, _)| **id != owner).map(|(id, m)| (*id, m.clone())).collect();
    let folder = folder.map(real_path);
    let leads = |l: &PathBuf| folder.as_ref().map_or_else(|| owner_of(core, l) == Some(owner), |f| meet(l, f));
    agents.into_iter().filter(|(_, m)| m.links.lock().as_ref().is_some_and(|(_, l)| l.iter().any(leads))).map(|(id, _)| id).collect()
}

/// When an agent whose working copy links to `folder` was last active.
pub(super) fn linked_use(core: &Core, owner: AgentId, folder: &Path) -> Millis {
    linked(core, owner, Some(folder)).into_iter().filter_map(|w| core.agent_info(w).ok()).map(|i| last_used(core, &i)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_names_the_folders_of_agents() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let (ta, tb) = (a.to_string(), b.to_string());
        let found = |t: &str| owners_in(t).collect::<Vec<_>>();
        assert_eq!(found(&format!("node '/x y/work/{ta}/server.js' ../{tb}")), [a, b]);
        assert_eq!(found(&format!("cd work && cat {ta}/x")), [a]);
        assert!(found(&format!("mlc send {ta} hello; echo x{ta}/y ü/{}", &ta[1..])).is_empty());
    }

    #[test]
    fn what_a_command_names_is_found_through_links_and_after_cd() {
        let t = tempfile::tempdir().unwrap();
        let root = real_path(t.path());
        std::fs::create_dir_all(root.join("mine")).unwrap();
        std::fs::create_dir_all(root.join("theirs/web")).unwrap();
        std::os::unix::fs::symlink("../theirs/gone", root.join("mine/mods")).unwrap();
        let names = |cmd: &str, path: &str| named(cmd, &root.join("mine")).paths.contains(&root.join(path));
        assert!(names("cat mods/x.js", "theirs/gone/x.js"), "also a link to nothing");
        assert!(names("tool --dir=mods", "theirs/gone"));
        assert!(names("X=mods tool", "theirs/gone"));
        assert!(names("cd ../theirs && ls web", "theirs/web"));
        assert!(names("tool > \"../theirs/a b\"", "theirs/a b"));
        assert_eq!(named("ls ../theirs/*/x", &root.join("mine")).patterns, [root.join("theirs/*/x")]);
    }

    #[test]
    fn only_a_link_out_of_the_copy_is_followed() {
        let out = |to: &str| leaves(Path::new("/w/a"), Path::new("/w/a/node_modules/.bin"), Path::new(to));
        assert!(!out("../x/cli.js") && !out("/w/a/b") && !out("../../../a/b"));
        assert!(out("../../../b/x") && out("/w/b"));
    }
}
