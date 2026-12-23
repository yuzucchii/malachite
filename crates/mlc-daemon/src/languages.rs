//! What is known about languages and their tools (`mlc_buildstore::presets`; docs/specs/build-store.md §1): the shipped
//! presets, the owner's in `<data>/languages` and the learned ones; what of them is in the environment of agents' commands;
//! and `mlc storage languages`.

use crate::core::{Core, RpcResult, blocking};
use mlc_buildstore::kinds::{self, Is};
use mlc_buildstore::presets::{Checked, Loaded, Origin, Preset, parse};
use mlc_buildstore::{Kind, Presets};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl Core {
    /// The presets as their files are now.
    pub(crate) fn presets(&self) -> Arc<Presets> {
        let dir = self.cfg.languages_dir();
        let mut held = self.builds.presets.lock();
        match &*held {
            Some(p) if !p.stale(&dir) => p.clone(),
            _ => {
                let p = Arc::new(Presets::load(&dir));
                for (file, why) in p.problems() {
                    tracing::warn!("{} is not used: {why}", file.display());
                }
                held.insert(p).clone()
            }
        }
    }
}

// ───────────────────────────────── the environment of commands ─────────────────────────────────

/// What makes tools frugal without changing what they make, for a command of `agent`. What the user set stays.
pub(crate) fn frugal_env(core: &Core, agent: AgentId, env: &mut Vec<(String, String)>) {
    add(env, core.presets().settings(crate::workflow::room::employs(core, agent), &|_| false));
}

/// The caches agents share in the sandbox, and the compiler launchers that need one of them: outside of the sandbox tools
/// keep to the user's own.
pub(crate) fn shared_env(core: &Core, agent: AgentId, env: &mut Vec<(String, String)>) {
    let presets = core.presets();
    let caches = presets.shared_caches(&core.cfg.sandbox_state_dir().join("cache"));
    env.extend(caches.into_iter().filter(|(n, _)| !env.iter().any(|(e, _)| e == n)).collect::<Vec<_>>());
    add(env, presets.settings(crate::workflow::room::employs(core, agent), &|program| crate::env::on_path(program).is_some()));
}

fn add(env: &mut Vec<(String, String)>, settings: Vec<(String, String)>) {
    for (name, value) in settings {
        if std::env::var_os(&name).is_none() && !env.iter().any(|(e, _)| *e == name) {
            env.push((name, value));
        }
    }
}

// ───────────────────────────────── requests ─────────────────────────────────

pub(crate) async fn handle(core: &Arc<Core>, req: LanguagesRequest) -> RpcResult<Response> {
    let core = core.clone();
    blocking(move || answer(&core, req)).await.map(Response::Languages)
}

fn answer(core: &Core, req: LanguagesRequest) -> RpcResult<Languages> {
    let bad = |e: String| RpcError::new(ErrorCode::BadRequest, e);
    let mut measure = false;
    let mut out = Languages::default();
    match req {
        LanguagesRequest::List { measure: m } => measure = m,
        LanguagesRequest::Show { name } => {
            let p = core.presets();
            let l = p.get(&name).ok_or_else(|| unknown(&p, &name))?;
            out.languages.push(tell(core, l, false));
            out.text = Some(l.text.clone());
        }
        LanguagesRequest::Check { text, folder, agent } => {
            let preset = read(&text, agent).map_err(bad)?;
            if let Some(folder) = folder {
                // An agent asks about its own copy only.
                if let Some(a) = agent
                    && !mlc_agent::fs::real_path(&folder).starts_with(mlc_agent::fs::real_path(&core.agent_info(a)?.workdir))
                {
                    return Err(bad(format!("{} is not in your working copy", folder.display())));
                }
                out.found = found(&preset, &folder);
            }
            out.languages.push(tell(core, &Loaded { preset, origin: Origin::Own, text, file: None }, false));
        }
        LanguagesRequest::Add { text, agent } => {
            let preset = read(&text, agent).map_err(bad)?;
            let file = core.cfg.languages_dir().join(format!("{}.toml", preset.name));
            if agent.is_some() {
                // What is known holds for the builds of every agent.
                let theirs = |what: String| Err(RpcError::new(ErrorCode::Conflict, format!("{what}, and only the owner changes it. Leave it out or choose another name, or tell the owner what should be in it.")));
                match core.presets().knows(&preset) {
                    Some((l, Some(k))) => return theirs(format!("the preset {} already says what `{}` is", l.preset.name, k.path)),
                    Some((l, None)) => return theirs(format!("a preset {} is there already", l.preset.name)),
                    None if file.exists() => return theirs(format!("{} is there already", file.display())),
                    None => {}
                }
            }
            std::fs::create_dir_all(core.cfg.languages_dir()).and_then(|()| std::fs::write(&file, text)).map_err(|e| RpcError::internal(format!("{}: {e}", file.display())))?;
            core.builds.look_again();
            let p = core.presets();
            out.languages.extend(p.get(&preset.name).map(|l| tell(core, l, false)));
        }
        LanguagesRequest::Remove { name } => {
            let p = core.presets();
            let l = p.get(&name).ok_or_else(|| unknown(&p, &name))?;
            let Some(file) = &l.file else {
                return Err(bad(format!("{} comes with Malachite. A file of your own named {}.toml in {} goes before it.", l.preset.title, l.preset.name, core.cfg.languages_dir().display())));
            };
            std::fs::remove_file(file).map_err(|e| RpcError::internal(format!("{}: {e}", file.display())))?;
        }
    }
    let p = core.presets();
    if out.languages.is_empty() {
        out.languages = p.all().iter().map(|l| tell(core, l, measure)).collect();
    }
    out.folder = core.cfg.languages_dir();
    out.problems = p.problems().iter().map(|(f, e)| format!("{} is not used: {e}", f.display())).collect();
    Ok(out)
}

fn unknown(p: &Presets, name: &str) -> RpcError {
    let names: Vec<&str> = p.all().iter().map(|l| l.preset.name.as_str()).collect();
    RpcError::new(ErrorCode::NotFound, format!("nothing is known about `{name}`; there is {}", names.join(", ")))
}

/// [`parse`], and what an agent may not decide: that something can be deleted, and what other agents' commands are told.
fn read(text: &str, agent: Option<AgentId>) -> Result<Preset, String> {
    let p = parse(text)?;
    if agent.is_some() && (!p.settings.is_empty() || !p.caches.is_empty() || p.folders.iter().any(|k| k.again.is_some())) {
        return Err("from an agent a preset only names folders: without `again`, [[setting]] and [[cache]]. Those let builds be deleted or change the commands of every agent, so tell the owner what you would write there, and why.".into());
    }
    Ok(p)
}

/// What a preset would call what in this folder.
fn found(preset: &Preset, folder: &Path) -> Vec<LanguageFolder> {
    let one = Presets::only(preset.clone());
    // A folder that was learned in one project is found by its place alone.
    let project = preset.folders.iter().find_map(|k| k.only_in.clone()).unwrap_or_default();
    let all = kinds::find(folder, &one, &project, &|_| false);
    all.into_iter().map(|(p, k)| LanguageFolder { path: p.strip_prefix(folder).unwrap_or(&p).display().to_string(), again: k.again.clone().filter(|_| k.deletable(&p)), is: word(k.is) }).collect()
}

fn word(is: Is) -> String {
    match is {
        Is::Build => "build",
        Is::Dependencies => "dependencies",
        Is::Cache => "cache",
        Is::Result => "result",
    }
    .into()
}

fn tell(core: &Core, l: &Loaded, measure: bool) -> LanguagePreset {
    let p = &l.preset;
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let bytes = |dirs: &[PathBuf]| measure.then(|| dirs.iter().map(|d| mlc_buildstore::sizes(d).1).sum());
    let folder = |k: &Kind| LanguageFolder { path: k.path.clone(), is: word(k.is), again: k.again.clone() };
    LanguagePreset {
        name: p.name.clone(),
        title: p.title.clone(),
        covers: p.covers.clone(),
        origin: match l.origin {
            Origin::Shipped => PresetOrigin::Shipped,
            Origin::Own => PresetOrigin::Own,
            Origin::Learned => PresetOrigin::Learned,
        },
        checked: match p.checked {
            Checked::Run => format!("tried with {}", p.checked_with.as_deref().unwrap_or_default()),
            Checked::Documentation => "from the tool's documentation".into(),
            Checked::Learned => "learned from commands".into(),
            Checked::No => "not checked".into(),
        },
        note: p.note.clone(),
        folders: p.folders.iter().map(folder).collect(),
        caches: p
            .caches
            .iter()
            .map(|c| {
                let places = c.there(&home);
                let shared = c.agents.as_ref().map(|a| core.cfg.sandbox_state_dir().join("cache").join(a));
                LanguageCache { name: c.name.clone(), bytes: bytes(&places), agents_bytes: shared.filter(|s| s.is_dir()).and_then(|s| bytes(&[s])), places, clean: c.clean.clone() }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_cache_is_where_the_sandbox_already_puts_it() {
        let state = Path::new("/state");
        let sandbox = mlc_policy::sandbox::tool_env(&mlc_policy::ExecRequest { state_dir: Some(state.into()), workdir: "/w".into(), ..Default::default() });
        let mut both = 0;
        let shared = Presets::shipped().shared_caches(&state.join("cache"));
        for (name, value) in &shared {
            if let Some((_, theirs)) = sandbox.iter().find(|(n, _)| n == name) {
                assert_eq!(value, theirs, "{name}");
                both += 1;
            } else {
                // A tool that read one name before and another now is given both.
                assert!(!sandbox.iter().any(|(_, v)| v == value), "{name} is the other name of a folder the sandbox gives");
            }
        }
        assert!(both >= 10, "{both}");
    }

    #[test]
    fn an_agent_names_folders_and_nothing_else() {
        let agent = Some(AgentId::new());
        let with = |rest: &str| format!("name = \"kc\"\ntitle = \"KC\"\nproject = [\"kc.toml\"]\n[[folder]]\npath = \"out\"\nis = \"build\"\n{rest}");
        assert!(read(&with(""), agent).is_ok());
        // What is said to only speed up would be deleted, so it needs `again`, which is not theirs to say.
        assert!(read(&with("speed = [\"**\"]"), agent).is_err() && read(&with("speed = [\"**\"]\nagain = \"kc\""), agent).is_err());
        for rest in ["again = \"kc build\"", "[[setting]]\nname = \"KC_FAST\"\nvalue = \"1\"\nwhy = \"\"", "[[cache]]\nname = \"c\"\nenv = \"KC_CACHE\"\nagents = \"kc\""] {
            assert!(read(&with(rest), agent).unwrap_err().contains("tell the owner"), "{rest}");
            assert!(read(&with(rest), None).is_ok(), "{rest}");
        }
    }

    #[test]
    fn what_is_set_already_stays() {
        let mut env = vec![("MLCT_A".to_string(), "mine".to_string())];
        add(&mut env, vec![("MLCT_A".into(), "0".into()), ("MLCT_B".into(), "1".into()), ("PATH".into(), "x".into())]);
        assert_eq!(env, [("MLCT_A".to_string(), "mine".to_string()), ("MLCT_B".into(), "1".into())]);
    }
}
