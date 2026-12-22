//! `mlc storage builds`: how much disk the builds of agents take, and how much the owner lets them (docs/specs/build-store.md).

use crate::commands::{Ctx, confirm};
use crate::format::{ago, table};
use crate::lifetime::{Kind, one_shot_deadline};
use crate::room::{resolve_agent, resolve_category, unexpected};
use crate::style::*;
use crate::watch::need;
use crate::{out, out_json};
use anyhow::{Result, anyhow, bail};
use clap::{Args, Subcommand};
use mlc_client::Client;
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::time::Duration;

/// Compressing every build of a large project takes minutes.
const LONG: Duration = Duration::from_secs(60 * 60);

#[derive(Subcommand, Debug)]
pub enum StorageCmd {
    /// Builds of agents: what they take, what compressing saved, and how much space they may take.
    ///
    /// A build nobody uses is compressed, and what several builds have in common is kept once. It is restored before the
    /// next command of its agent that needs it. Only a deleted build takes no space at all.
    Builds {
        #[command(subcommand)]
        cmd: Option<BuildsCmd>,
    },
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
    /// Restore the builds of an agent before it needs them.
    Restore { agent: String },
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
    /// Only builds of this language (`mlc storage builds` names them).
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

pub fn kind(cmd: &StorageCmd) -> Kind {
    let StorageCmd::Builds { cmd } = cmd;
    match cmd {
        None | Some(BuildsCmd::Set(_)) => Kind::OneShot(one_shot_deadline()),
        _ => Kind::OneShot(LONG),
    }
}

/// Commands that change something are the owner's.
pub fn owners(cmd: &StorageCmd) -> bool {
    let StorageCmd::Builds { cmd } = cmd;
    !matches!(cmd, None | Some(BuildsCmd::Estimate))
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: StorageCmd) -> Result<i32> {
    let StorageCmd::Builds { cmd } = cmd;
    need(c, build::caps::BUILDS_V1)?;
    let before = ask(c, BuildsRequest::Status).await?;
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
        Some(BuildsCmd::Set(a)) => {
            let project = match &a.project {
                Some(p) => Some(resolve_category(c, p).await?.id),
                None => None,
            };
            if let Some(l) = &a.language
                && !before.languages.contains(l)
            {
                bail!("no builds of `{l}` are known here; say one of {}", before.languages.join(", "));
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
        Some(BuildsCmd::Restore { agent }) => ask(c, BuildsRequest::Restore { agent: resolve_agent(c, &agent).await?.id }).await?,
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
    Ok(0)
}

async fn ask(c: &Client, what: BuildsRequest) -> Result<BuildsStatus> {
    match c.call(Request::Builds(what)).await? {
        Response::Builds(s) => Ok(s),
        other => Err(unexpected(&other)),
    }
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
        s += "No agent has a build.\n";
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
        return "No agent has a build, so there is nothing to estimate from.\n".into();
    }
    let rows: Vec<Vec<String>> = BuildLevel::ALL
        .iter()
        .zip(e.bytes)
        .map(|(l, b)| vec![l.to_string(), disk_size(b), if *l == st.settings.level() { green("chosen") } else { String::new() }])
        .collect();
    format!(
        "{}\n{}\n",
        table(&["level", "all builds would take", ""], &rows),
        dim(&format!("An estimate from {} of the real files, with every agent at rest. What an agent uses is always there in full.", disk_size(e.sampled)))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> StorageCmd {
        match <crate::Cli as clap::Parser>::try_parse_from(s.split(' ')).unwrap_or_else(|e| panic!("{e}")).cmd {
            crate::cli::Cmd::Storage { cmd } => cmd,
            other => panic!("{other:?}"),
        }
    }

    fn set(s: &str) -> SetArgs {
        match parse(&format!("mlc storage builds set {s}")) {
            StorageCmd::Builds { cmd: Some(BuildsCmd::Set(a)) } => a,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn what_changes_something_is_the_owners() {
        for (line, owner) in [("mlc storage builds", false), ("mlc storage builds estimate", false), ("mlc storage builds set small", true), ("mlc storage builds compress", true), ("mlc storage builds restore @a", true), ("mlc storage builds delete @a @b", true)] {
            assert_eq!(owners(&parse(line)), owner, "{line}");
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
    }
}
