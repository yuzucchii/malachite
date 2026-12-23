//! `mlc storage builds`: how much disk the builds of agents take, and how much the owner lets them; `mlc storage languages`:
//! what is known about the tools that make them (docs/specs/build-store.md).

use crate::commands::{Ctx, confirm};
use crate::format::{ago, table};
use crate::lifetime::{Kind, one_shot_deadline};
use crate::room::{resolve_agent, resolve_category, unexpected};
use crate::style::*;
use crate::watch::need;
use crate::{out, out_json};
use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};
use mlc_client::Client;
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

/// Compressing every build of a large project takes minutes.
const LONG: Duration = Duration::from_secs(60 * 60);

#[derive(Subcommand, Debug)]
pub enum KeptCmd {
    /// Builds of agents: what they take, what compressing saved, and how much space they may take.
    ///
    /// A build nobody uses is compressed, and what several builds have in common is kept once. It is restored before the
    /// next command of its agent that needs it. Only a deleted build takes no space at all.
    Builds {
        #[command(subcommand)]
        cmd: Option<BuildsCmd>,
    },
    /// What Malachite knows about languages and their tools: which folders are builds, how they come back, where caches are.
    ///
    /// One file per language comes with Malachite. A file of your own goes before it, for any language. What no file knows is
    /// learned from what commands of agents build, and written as such a file that you can read, change or delete.
    Languages {
        /// How large the caches outside of projects are, and how each tool clears its own. Malachite never touches them.
        #[arg(long)]
        caches: bool,
        #[command(subcommand)]
        cmd: Option<LanguagesCmd>,
    },
}

#[derive(Subcommand, Debug)]
pub enum LanguagesCmd {
    /// The languages, in a list.
    List,
    /// The file of one language, to read or to start your own from.
    Show { name: String },
    /// Is this file right? With --in: what would it find in a project?
    Check {
        /// The file; "-" reads standard input.
        file: String,
        /// A project to try it on. Nothing in it is changed.
        #[arg(long = "in", value_name = "FOLDER")]
        folder: Option<PathBuf>,
    },
    /// Check a file and use it from now on, in the place of the one that has its name.
    Add {
        /// The file; "-" reads standard input.
        file: String,
    },
    /// Remove a file of yours or a learned one. What comes with Malachite holds again.
    Remove { name: String },
}

#[derive(Subcommand, Debug)]
pub enum BuildsCmd {
    /// What each level would use on this Mac, estimated from a sample of the real files.
    Estimate,
    /// Choose the level, and details of it; for everything, one language or one project.
    #[command(after_help = LEVELS)]
    Set(SetArgs),
    /// Compress the builds of agents at rest now (of one agent, or of all).
    Compress { agent: Option<String> },
    /// Bring compressed builds back, for a terminal or the Finder (agents get theirs by themselves). They stay for an hour at least.
    ///
    /// Without a name everything comes back, also what was kept of an agent that is gone. Do that before you go back to a
    /// version of Malachite that does not know compressed builds.
    Restore {
        /// An agent, or a folder: what is compressed in it, at it or around it.
        what: Option<String>,
    },
    /// Delete the builds of agents at rest. They are built again when needed; finished results stay.
    Delete {
        #[arg(required = true)]
        agents: Vec<String>,
        /// Do not ask.
        #[arg(short, long)]
        yes: bool,
    },
}

const LEVELS: &str = "\
Levels:
  fastest   nothing is compressed: no agent ever waits for a build
  balanced  compressed after an hour without use; nothing is deleted (the default)
  small     compressed as soon as the agent rests, more tightly, without the parts that only speed up the next build
  smallest  deleted when the agent stops: only finished results stay, and the agent builds again when it goes on

Examples:
  mlc storage builds set small
  mlc storage builds set --limit 20            all builds together at most 20 GB; the oldest unused are deleted first
  mlc storage builds set fastest --language rust
  mlc storage builds set --project Demo --compress-after 10 --delete-after 14
  mlc storage builds set --project Demo --clear";

#[derive(Args, Debug, Default)]
pub struct SetArgs {
    /// fastest, balanced, small or smallest.
    pub level: Option<BuildLevel>,
    /// Only builds of this language (`mlc storage languages` names them).
    #[arg(long, conflicts_with = "project")]
    pub language: Option<String>,
    /// Only builds in this project.
    #[arg(long)]
    pub project: Option<String>,
    /// All builds together take at most this many GB; "none" for no limit. Deletes the builds unused the longest.
    #[arg(long, value_parser = number, conflicts_with_all = ["language", "project"])]
    pub limit: Option<Choice>,
    /// Compress after this many minutes without use; "level" for what the level says.
    #[arg(long, value_parser = number, value_name = "MINUTES")]
    pub compress_after: Option<Choice>,
    /// Delete after this many days without use; "never".
    #[arg(long, value_parser = number, value_name = "DAYS")]
    pub delete_after: Option<Choice>,
    /// How tightly: 1 (fast) to 19 (small, very slow); "level" for what the level says.
    #[arg(long, value_parser = number)]
    pub compression: Option<Choice>,
    /// Forget what was chosen here (for the language, the project, or everything).
    #[arg(long, conflicts_with_all = ["level", "limit", "compress_after", "delete_after", "compression"])]
    pub clear: bool,
}

/// A number, or a word that takes the choice back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice(pub Option<u32>);

fn number(s: &str) -> Result<Choice, String> {
    match s.to_lowercase().as_str() {
        "none" | "never" | "level" | "default" => Ok(Choice(None)),
        n => n.parse().map(|n| Choice(Some(n))).map_err(|_| "say a whole number, or none, never or level to take the choice back".into()),
    }
}

pub fn kind(cmd: &KeptCmd) -> Kind {
    match cmd {
        KeptCmd::Builds { cmd: None | Some(BuildsCmd::Set(_)) } | KeptCmd::Languages { caches: false, .. } => Kind::OneShot(one_shot_deadline()),
        _ => Kind::OneShot(LONG),
    }
}

/// Commands that change something are the owner's, but an agent may add what it knows about a language.
pub fn owners(cmd: &KeptCmd) -> bool {
    match cmd {
        KeptCmd::Builds { cmd } => !matches!(cmd, None | Some(BuildsCmd::Estimate)),
        KeptCmd::Languages { cmd, .. } => matches!(cmd, Some(LanguagesCmd::Remove { .. })),
    }
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: KeptCmd) -> Result<i32> {
    need(c, build::caps::BUILDS_V1)?;
    let cmd = match cmd {
        KeptCmd::Builds { cmd } => cmd,
        KeptCmd::Languages { caches, cmd } => return languages(ctx, c, caches, cmd).await,
    };
    let before = ask(c, BuildsRequest::Status).await?;
    let mut code = 0;
    let st = match cmd {
        None => before,
        Some(BuildsCmd::Estimate) => {
            let st = ask(c, BuildsRequest::Estimate).await?;
            if ctx.json {
                out_json(&st.estimate);
            } else {
                out(&estimate_text(&st));
            }
            return Ok(0);
        }
        Some(BuildsCmd::Set(mut a)) => {
            let project = match &a.project {
                Some(p) => Some(resolve_category(c, p).await?.id),
                None => None,
            };
            // By any of its names; a rule can also be there for one that nobody knows any more.
            if let Some(l) = a.language.as_mut().filter(|l| !before.languages.contains(l)) {
                let known = tell(c, LanguagesRequest::Show { name: l.clone() }).await?;
                *l = known.languages.first().map(|p| p.name.clone()).ok_or_else(|| anyhow!("nothing is known about `{l}`"))?;
            }
            for (key, value) in writes(&before.settings, &a, project)? {
                c.call_ok(Request::SetSetting { key: key.into(), value }).await?;
            }
            ask(c, BuildsRequest::Status).await?
        }
        Some(BuildsCmd::Compress { agent }) => {
            let agent = match agent {
                Some(a) => Some(resolve_agent(c, &a).await?.id),
                None => None,
            };
            ask(c, BuildsRequest::Compress { agent }).await?
        }
        Some(BuildsCmd::Restore { what }) => {
            let (agent, folder) = match what {
                Some(w) => match folder_in(&w)? {
                    Some(f) => (None, Some(f)),
                    None => (Some(resolve_agent(c, &w).await?.id), None),
                },
                None => (None, None),
            };
            let st = ask(c, BuildsRequest::Restore { agent, folder }).await?;
            // Whoever wants everything back must not take a rest for all.
            code = i32::from(!st.kept.is_empty());
            st
        }
        Some(BuildsCmd::Delete { agents, yes }) => {
            let mut ids = Vec::new();
            for a in &agents {
                ids.push(resolve_agent(c, a).await?.id);
            }
            let theirs = BuildsStatus { builds: before.builds.iter().filter(|b| ids.contains(&b.agent)).cloned().collect(), ..before.clone() };
            if theirs.builds.is_empty() {
                out("They have no builds.\n");
                return Ok(0);
            }
            eprint!("{}", rows(&theirs, now_ms()));
            if !confirm(ctx, "delete these builds (finished results stay; the agents build again when they need to)", yes).await? {
                eprintln!("nothing was deleted");
                return Ok(1);
            }
            ask(c, BuildsRequest::Delete { agents: ids }).await?
        }
    };
    if ctx.json {
        out_json(&st);
    } else {
        let names = c.call(Request::ListCategories).await?;
        let Response::Categories(projects) = names else { return Err(unexpected(&names)) };
        out(&text(&st, &projects, now_ms()));
    }
    Ok(code)
}

/// `what` as a folder, when it is written like a path; else it is the name of an agent.
fn folder_in(what: &str) -> Result<Option<std::path::PathBuf>> {
    let path = what.contains('/') || matches!(what, "." | "..");
    path.then(|| std::path::absolute(what).with_context(|| what.to_string())).transpose()
}

async fn ask(c: &Client, what: BuildsRequest) -> Result<BuildsStatus> {
    match c.call(Request::Builds(what)).await? {
        Response::Builds(s) => Ok(s),
        other => Err(unexpected(&other)),
    }
}

// ───────────────────────────── languages ─────────────────────────────

async fn languages(ctx: &Ctx, c: &Client, caches: bool, cmd: Option<LanguagesCmd>) -> Result<i32> {
    // An agent says who it is: what it may put into a preset is less than what the owner may.
    let agent = std::env::var("MLC_AGENT_ID").ok().filter(|a| !a.is_empty()).map(|a| a.parse()).transpose().map_err(|_| anyhow!("MLC_AGENT_ID is no agent"))?;
    let (all, said) = match cmd {
        None | Some(LanguagesCmd::List) => {
            let l = tell(c, LanguagesRequest::List { measure: caches }).await?;
            let said = if caches { caches_text(&l) } else { languages_text(&l) };
            (l, said)
        }
        Some(LanguagesCmd::Show { name }) => {
            let l = tell(c, LanguagesRequest::Show { name }).await?;
            let said = l.text.clone().unwrap_or_default();
            (l, said)
        }
        Some(LanguagesCmd::Check { file, folder }) => {
            let folder = folder.map(|f| f.canonicalize().with_context(|| f.display().to_string())).transpose()?;
            let tried = folder.is_some();
            let l = tell(c, LanguagesRequest::Check { text: read(&file)?, folder, agent }).await?;
            let said = check_text(&l, tried);
            (l, said)
        }
        Some(LanguagesCmd::Add { file }) => {
            let l = tell(c, LanguagesRequest::Add { text: read(&file)?, agent }).await?;
            let name = l.languages.first().map(|p| p.name.clone()).unwrap_or_default();
            let said = format!("{} is used from now on ({}).\n", bold(&name), l.folder.join(format!("{name}.toml")).display());
            (l, said)
        }
        Some(LanguagesCmd::Remove { name }) => (tell(c, LanguagesRequest::Remove { name }).await?, "Removed.\n".to_string()),
    };
    if ctx.json {
        out_json(&all);
    } else {
        out(&said);
        for p in &all.problems {
            eprintln!("{} {p}", yellow("note:"));
        }
    }
    Ok(0)
}

async fn tell(c: &Client, what: LanguagesRequest) -> Result<Languages> {
    match c.call(Request::Languages(what)).await? {
        Response::Languages(l) => Ok(l),
        other => Err(unexpected(&other)),
    }
}

fn read(file: &str) -> Result<String> {
    if file == "-" {
        return std::io::read_to_string(std::io::stdin()).context("reading standard input");
    }
    std::fs::read_to_string(file).with_context(|| format!("cannot read {file}"))
}

fn languages_text(l: &Languages) -> String {
    let rows: Vec<Vec<String>> = l
        .languages
        .iter()
        .map(|p| {
            let mut folders: Vec<&str> = p.folders.iter().filter(|f| f.is != "result").map(|f| f.path.as_str()).collect();
            folders.dedup();
            let more = folders.len().saturating_sub(4);
            folders.truncate(4);
            let mut folders = folders.join(", ");
            if more > 0 {
                folders += &format!(" and {more} more");
            }
            let from = match p.origin {
                PresetOrigin::Shipped => String::new(),
                PresetOrigin::Own => green("yours"),
                PresetOrigin::Learned => green("learned"),
            };
            vec![p.name.clone(), p.title.clone(), folders, dim(&p.checked), from]
        })
        .collect();
    format!("{}\n{}\n", table(&["name", "language", "builds", "checked", ""], &rows), dim(&format!("Yours go into {}. `mlc storage languages show <name>` prints one.", l.folder.display())))
}

fn caches_text(l: &Languages) -> String {
    let mut rows: Vec<(u64, Vec<String>)> = Vec::new();
    for (p, c) in l.languages.iter().flat_map(|p| p.caches.iter().map(move |c| (p, c))) {
        let (yours, agents) = (c.bytes.unwrap_or(0), c.agents_bytes.unwrap_or(0));
        // Something without a size has only a command: it is not in a folder.
        if yours + agents == 0 && !(c.places.is_empty() && c.clean.is_some() && p.name == "docker") {
            continue;
        }
        let size = |b: u64| if b == 0 { String::new() } else { disk_size(b) };
        let at = c.places.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        rows.push((yours, vec![p.title.clone(), c.name.clone(), size(yours), size(agents), c.clean.clone().unwrap_or_default(), dim(&at)]));
    }
    if rows.is_empty() {
        return "None of the caches is here.\n".into();
    }
    rows.sort_by_key(|(b, _)| std::cmp::Reverse(*b));
    let rows: Vec<Vec<String>> = rows.into_iter().map(|(_, r)| r).collect();
    format!("{}\n{}\n", table(&["language", "cache", "yours", "agents'", "to clear it", ""], &rows), dim("They belong to your Mac and other programs use them too: Malachite only shows them."))
}

fn check_text(l: &Languages, tried: bool) -> String {
    let folder = |f: &LanguageFolder| {
        let then = match (&f.again, f.is.as_str()) {
            (Some(a), _) => format!("may be deleted: {a}"),
            (None, "result") => "left alone".into(),
            (None, _) => "compressed, never deleted".into(),
        };
        vec![format!("  {}", f.path), f.is.clone(), dim(&then)]
    };
    let Some(p) = l.languages.first() else { return String::new() };
    let mut s = format!("{} is right. Its folders:\n{}", bold(&p.title), table(&["", "", ""], &p.folders.iter().map(folder).collect::<Vec<_>>()).trim_start_matches('\n'));
    if tried && l.found.is_empty() {
        s += "\nIt finds nothing in this project.\n";
    } else if tried {
        s += &format!("\nIn this project it finds:\n{}", table(&["", "", ""], &l.found.iter().map(folder).collect::<Vec<_>>()).trim_start_matches('\n'));
    }
    s
}

/// The settings to write for `a`: (key, value).
fn writes(now: &BuildStoreSettings, a: &SetArgs, project: Option<CategoryId>) -> Result<Vec<(&'static str, Value)>> {
    let nothing = a.level.is_none() && a.limit.is_none() && a.compress_after.is_none() && a.delete_after.is_none() && a.compression.is_none();
    if nothing && !a.clear {
        bail!("say a level (fastest, balanced, small, smallest) or a detail (mlc storage builds set --help)");
    }
    let scope = match (&a.language, project) {
        (Some(l), _) => BuildScope::Language(l.clone()),
        (None, Some(p)) => BuildScope::Project(p),
        (None, None) => BuildScope::All,
    };
    let mut rule = if a.clear { BuildRule::default() } else { now.rule(&scope) };
    if a.level.is_some() {
        rule.choose(a.level);
    }
    if let Some(c) = a.compress_after {
        rule.compress_after_min = c.0;
    }
    if let Some(c) = a.delete_after {
        rule.delete_after_days = c.0;
    }
    if let Some(c) = a.compression {
        let small = |n| u8::try_from(n).map_err(|_| anyhow!("the compression is a number from {} to {}", COMPRESSION.0, COMPRESSION.1));
        rule.compression = c.0.map(small).transpose()?;
    }
    let mut out = now.change(&scope, rule);
    let limit = if a.clear && scope == BuildScope::All { Some(Choice(None)) } else { a.limit };
    out.extend(limit.filter(|l| l.0 != now.limit_gb).map(|l| (LIMIT_SETTING, json!(l.0))));
    Ok(out)
}

// ───────────────────────────── text ─────────────────────────────

fn rule_text(r: &BuildRule) -> String {
    let mut out = Vec::new();
    out.extend(r.level.map(|l| l.to_string()));
    out.extend(r.compress_after_min.map(|m| format!("compressed after {m} minutes")));
    out.extend(r.delete_after_days.map(|d| format!("deleted after {d} days")));
    out.extend(r.compression.map(|c| format!("compression {c}")));
    out.join(", ")
}

fn rows(st: &BuildsStatus, now: Millis) -> String {
    let rows: Vec<Vec<String>> = st
        .builds
        .iter()
        .map(|b| {
            let state = match b.state {
                BuildState::Compressed => green("compressed"),
                BuildState::Plain => String::new(),
            };
            vec![b.agent_name.clone(), b.language.clone(), disk_size(b.bytes), state, dim(&format!("used {}", ago(b.last_used_ms, now)))]
        })
        .collect();
    table(&["agent", "build", "size", "", ""], &rows)
}

fn text(st: &BuildsStatus, projects: &[Category], now: Millis) -> String {
    let level = st.settings.level();
    let mut s = format!("{}  {}\n", bold(level.label()), level.blurb());
    let details = rule_text(&BuildRule { level: None, ..st.settings.all.clone() });
    if !details.is_empty() {
        s += &format!("  {details}\n");
    }
    if let Some(l) = st.settings.limit_gb {
        s += &format!("  at most {l} GB for all builds; the ones unused the longest are deleted first\n");
    }
    for (l, r) in &st.settings.languages {
        s += &format!("  {l}: {}\n", rule_text(r));
    }
    for (p, r) in &st.settings.projects {
        let name = projects.iter().find(|c| c.id == *p).map_or_else(|| "a deleted project".to_string(), |c| c.name.clone());
        s += &format!("  {name}: {}\n", rule_text(r));
    }
    s.push('\n');
    if st.builds.is_empty() {
        s += "No agent has a build of 1 MB or more.\n";
    } else {
        s += &rows(st, now);
        s += &format!("\nAll builds take {} now.", bold(&disk_size(st.bytes())));
        if st.compressed_from > 0 {
            s += &format!(" Compressed: {} instead of {}, so {} saved.", disk_size(st.compressed_to), disk_size(st.compressed_from), green(&disk_size(st.saved())));
        }
        s.push('\n');
    }
    for k in &st.kept {
        s += &format!("{} {k}\n", yellow("note:"));
    }
    if let Some(d) = &st.doing {
        s += &format!("{}\n", dim(&format!("mlcd {d} now")));
    }
    s
}

fn estimate_text(st: &BuildsStatus) -> String {
    let Some(e) = &st.estimate else { return "There is nothing to estimate from.\n".into() };
    if e.bytes[0] == 0 {
        return "No agent has a build of 1 MB or more, so there is nothing to estimate from.\n".into();
    }
    let rows: Vec<Vec<String>> = BuildLevel::ALL
        .iter()
        .zip(e.bytes)
        .map(|(l, b)| vec![l.to_string(), disk_size(b), if *l == st.settings.level() { green("chosen") } else { String::new() }])
        .collect();
    format!(
        "{}\n{}\n",
        table(&["level", "all builds would take", ""], &rows),
        dim(&format!("{}, with every agent at rest. What an agent uses is always there in full.", if e.sampled == 0 { "An estimate: everything is compressed now".into() } else { format!("An estimate from {} of the real files", disk_size(e.sampled)) }))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> KeptCmd {
        match <crate::Cli as clap::Parser>::try_parse_from(s.split(' ')).unwrap_or_else(|e| panic!("{e}")).cmd {
            crate::cli::Cmd::Storage(crate::storage::StorageArgs { cmd: Some(crate::storage::StorageCmd::Kept(cmd)), .. }) => cmd,
            other => panic!("{other:?}"),
        }
    }

    fn set(s: &str) -> SetArgs {
        match parse(&format!("mlc storage builds set {s}")) {
            KeptCmd::Builds { cmd: Some(BuildsCmd::Set(a)) } => a,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn what_changes_something_is_the_owners() {
        for (line, owner) in [("mlc storage builds", false), ("mlc storage builds estimate", false), ("mlc storage builds set small", true), ("mlc storage builds compress", true), ("mlc storage builds restore @a", true), ("mlc storage builds restore", true), ("mlc storage builds delete @a @b", true), ("mlc storage languages", false), ("mlc storage languages --caches", false), ("mlc storage languages add kc.toml", false), ("mlc storage languages remove kc", true)] {
            assert_eq!(owners(&parse(line)), owner, "{line}");
        }
    }

    #[test]
    fn a_folder_to_restore_is_written_like_a_path() {
        for (what, folder) in [("ada", false), ("@ada", false), ("node_modules", false), ("./node_modules", true), ("/w/a/node_modules", true), (".", true)] {
            assert_eq!(folder_in(what).unwrap().is_some_and(|f| f.is_absolute()), folder, "{what}");
        }
    }

    #[test]
    fn choices_are_written_where_they_belong() {
        let mut now = BuildStoreSettings::default();
        assert_eq!(writes(&now, &set("small --limit 20"), None).unwrap(), [(LEVEL_SETTING, json!("small")), (LIMIT_SETTING, json!(20))]);
        now.limit_gb = Some(20);
        now.all.compress_after_min = Some(5);
        assert_eq!(writes(&now, &set("--limit none --compress-after level"), None).unwrap(), [(COMPRESS_AFTER_SETTING, Value::Null), (LIMIT_SETTING, Value::Null)]);
        assert_eq!(writes(&now, &set("--clear"), None).unwrap(), [(COMPRESS_AFTER_SETTING, Value::Null), (LIMIT_SETTING, Value::Null)]);
        now.languages.insert("rust".into(), BuildRule { compression: Some(6), ..Default::default() });
        // What was chosen before stays, and other languages too; a level starts its details afresh.
        assert_eq!(writes(&now, &set("--language rust --delete-after 9"), None).unwrap(), [(LANGUAGES_SETTING, json!({"rust": {"delete_after_days": 9, "compression": 6}}))]);
        assert_eq!(writes(&now, &set("fastest --language rust"), None).unwrap(), [(LANGUAGES_SETTING, json!({"rust": {"level": "fastest"}}))]);
        assert_eq!(writes(&now, &set("--language rust --clear"), None).unwrap(), [(LANGUAGES_SETTING, json!({}))]);
        let p = CategoryId::new();
        assert_eq!(writes(&now, &set("--project Demo --delete-after 14"), Some(p)).unwrap(), [(PROJECTS_SETTING, json!({p.to_string(): {"delete_after_days": 14}}))]);
        assert!(writes(&now, &set("--language rust"), None).is_err());
        for (k, v) in writes(&now, &set("small --limit 20 --compress-after 5 --delete-after 3 --compression 19"), None).unwrap() {
            assert_eq!(check_setting(k, &v), Ok(()));
        }
    }

    #[test]
    fn the_status_says_what_was_saved_and_what_is_chosen() {
        let project = CategoryId::new();
        let build = |name: &str, state, bytes| AgentBuild {
            agent: AgentId::new(),
            agent_name: name.into(),
            project,
            language: "rust".into(),
            path: "/x".into(),
            state,
            bytes,
            last_used_ms: 0,
        };
        let mut st = BuildsStatus {
            settings: BuildStoreSettings { limit_gb: Some(20), ..Default::default() },
            builds: vec![build("ada", BuildState::Compressed, 5_000_000_000), build("bob", BuildState::Plain, 2_000_000_000)],
            compressed_from: 5_000_000_000,
            compressed_to: 900_000_000,
            estimate: Some(BuildEstimate { at_ms: 0, bytes: [7_000_000_000, 1_300_000_000, 1_000_000_000, 100_000_000], sampled: 128_000_000 }),
            doing: None,
            kept: vec!["bob is at work: its builds are compressed when it rests.".into()],
            languages: vec!["rust".into()],
        };
        st.settings.projects.insert(project, BuildRule { level: Some(BuildLevel::Small), ..Default::default() });
        let s = text(&st, &[], 3_600_000);
        assert!(s.contains("All builds take 2.90 GB now. Compressed: 900 MB instead of 5.00 GB, so 4.10 GB saved."), "{s}");
        assert!(s.contains("note: bob is at work"), "{s}");
        assert!(s.contains("at most 20 GB") && s.contains("a deleted project: small") && s.contains("Balanced"), "{s}");
        let e = estimate_text(&st);
        assert!(e.contains("estimate from 128 MB") && e.contains("smallest") && e.contains("1.30 GB"), "{e}");
        st.estimate.as_mut().unwrap().sampled = 0;
        let e = estimate_text(&st);
        assert!(e.contains("everything is compressed now") && !e.contains("0 bytes"), "{e}");
        // Smaller ones are not listed: "no build" alone would be untrue.
        (st.builds, st.estimate.as_mut().unwrap().bytes) = (vec![], [0; 4]);
        assert!(text(&st, &[], 0).contains("No agent has a build of 1 MB or more.") && estimate_text(&st).contains("of 1 MB or more"));
    }

    #[test]
    fn languages_say_what_they_know_and_where_yours_go() {
        let folder = |path: &str, is: &str, again: Option<&str>| LanguageFolder { path: path.into(), is: is.into(), again: again.map(Into::into) };
        let cache = |name: &str, bytes, agents_bytes| LanguageCache { name: name.into(), places: vec!["/Users/me/.cache/x".into()], bytes, agents_bytes, clean: Some("kc clean --all".into()) };
        let l = Languages {
            languages: vec![LanguagePreset {
                name: "kc".into(),
                title: "Klingon".into(),
                covers: vec![],
                origin: PresetOrigin::Learned,
                checked: "learned from commands".into(),
                note: None,
                folders: vec![folder("out", "build", Some("kc build makes it again")), folder("obj", "build", None), folder("dist", "result", None)],
                caches: vec![cache("modules", Some(1_900_000_000), Some(5_000_000)), cache("empty", Some(0), None)],
            }],
            folder: "/data/languages".into(),
            found: vec![folder("web/out", "build", Some("kc build makes it again"))],
            ..Default::default()
        };
        let s = languages_text(&l);
        assert!(s.contains("out, obj ") && !s.contains("dist") && s.contains("learned") && s.contains("/data/languages"), "{s}");
        let s = caches_text(&l);
        assert!(s.contains("1.90 GB") && s.contains("5 MB") && s.contains("kc clean --all") && !s.contains("empty"), "{s}");
        let s = check_text(&l, true);
        assert!(s.contains("may be deleted: kc build makes it again") && s.contains("compressed, never deleted") && s.contains("left alone") && s.contains("web/out"), "{s}");
        assert!(check_text(&Languages { found: vec![], ..l }, true).contains("finds nothing in this project"));
    }
}
