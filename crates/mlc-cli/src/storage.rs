//! `mlc storage`: what Malachite uses on this disk, who holds it, and cleaning (`mlc_protocol::storage`). Sizes are in
//! GB as the Finder counts them.

use crate::commands::{Ctx, confirm};
use crate::format::{ago, table, tilde};
use crate::lifetime::{Kind, one_shot_deadline};
use crate::room::{resolve_category, unexpected};
use crate::style::*;
use crate::watch::need;
use crate::{out, out_json};
use anyhow::{Result, anyhow, bail};
use clap::{Args, Subcommand};
use mlc_client::Client;
use mlc_protocol::plural;
use mlc_protocol::buildstore::disk_size;
use mlc_protocol::storage::settings;
use mlc_protocol::*;
use std::io::IsTerminal;
use std::time::Duration;

/// Looking at a large folder for the first time, or removing one, takes minutes.
const LONG: Duration = Duration::from_secs(30 * 60);
/// Lines of a list before "and n more".
const LINES: usize = 20;

#[derive(Args, Debug)]
pub struct StorageArgs {
    #[command(subcommand)]
    pub cmd: Option<StorageCmd>,
    /// Look at what changed, also when the last look was a moment ago.
    #[arg(long)]
    pub refresh: bool,
}

#[derive(Subcommand, Debug)]
pub enum StorageCmd {
    /// Who holds how much, with the largest folders and files.
    Of {
        /// images, video, audio, documents, code, builds, history, chats, caches, other or all.
        #[arg(value_parser = parse_kind)]
        kind: KindArg,
        /// Only this project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Remove what can be made again or is in the version history: shows a list, then asks once.
    #[command(after_help = "\
Without a choice all of them are listed. What an agent is working on, and files that are saved nowhere else, always stay.")]
    Clean {
        /// Builds, packages and environments of agents that are not working.
        #[arg(long)]
        builds: bool,
        /// Caches of tools, and copies no agent uses.
        #[arg(long)]
        caches: bool,
        /// Old versions of Malachite.
        #[arg(long)]
        releases: bool,
        /// Files of stopped agents when every change is committed; they are laid out again when the agent comes back.
        #[arg(long)]
        working_copies: bool,
        /// Only what is this agent's (@name or id).
        #[arg(long)]
        agent: Option<String>,
        /// Only show the list.
        #[arg(long)]
        dry_run: bool,
        /// Do not ask.
        #[arg(short, long)]
        yes: bool,
    },
    /// Clean builds by itself when the disk is nearly full (off by default).
    Auto {
        /// on or off; without it, show the setting.
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
        /// Only builds of agents that have not worked for this many days.
        #[arg(long)]
        days: Option<u32>,
        /// Only when less than this many GB are free.
        #[arg(long)]
        below: Option<u32>,
    },
    #[command(flatten)]
    Kept(crate::storage_builds::KeptCmd),
}

/// A kind, or all of them together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KindArg(pub Option<StorageKind>);

fn parse_kind(s: &str) -> Result<KindArg, String> {
    if s == "all" {
        return Ok(KindArg(None));
    }
    serde_json::from_value(serde_json::Value::String(s.to_lowercase()))
        .map(|k| KindArg(Some(k)))
        .map_err(|_| "say images, video, audio, documents, code, builds, history, chats, caches, other or all".into())
}

pub fn kind(a: &StorageArgs) -> Kind {
    match &a.cmd {
        Some(StorageCmd::Auto { .. }) => Kind::OneShot(one_shot_deadline()),
        Some(StorageCmd::Kept(cmd)) => crate::storage_builds::kind(cmd),
        _ => Kind::OneShot(LONG),
    }
}

/// Commands that change something are the owner's.
pub fn owners(a: &StorageArgs) -> bool {
    match &a.cmd {
        Some(StorageCmd::Clean { dry_run, .. }) => !dry_run,
        Some(StorageCmd::Auto { state, days, below }) => state.is_some() || days.is_some() || below.is_some(),
        Some(StorageCmd::Kept(cmd)) => crate::storage_builds::owners(cmd),
        None | Some(StorageCmd::Of { .. }) => false,
    }
}

pub async fn run(ctx: &Ctx, c: &Client, args: StorageArgs) -> Result<i32> {
    // Builds and languages have a capability of their own.
    if !matches!(args.cmd, Some(StorageCmd::Kept(_))) {
        need(c, build::caps::STORAGE_V1)?;
    }
    match args.cmd {
        Some(StorageCmd::Kept(cmd)) => return crate::storage_builds::run(ctx, c, cmd).await,
        None => {
            let st = counted(ctx, c, args.refresh).await?;
            if ctx.json { out_json(&st) } else { out(&overview(&st, now_ms())) }
        }
        Some(StorageCmd::Of { kind, project }) => {
            counted(ctx, c, args.refresh).await?;
            let category = match project {
                Some(p) => Some(resolve_category(c, &p).await?.id),
                None => None,
            };
            let shares = match c.call(Request::StorageDetail { kind: kind.0, category }).await? {
                Response::StorageShares(s) => s,
                other => return Err(unexpected(&other)),
            };
            if ctx.json { out_json(&shares) } else { out(&holders(&shares)) }
        }
        Some(StorageCmd::Clean { builds, caches, releases, working_copies, agent, dry_run, yes }) => {
            let chosen: Vec<CleanWhat> =
                CleanWhat::ALL.into_iter().zip([builds, caches, releases, working_copies]).filter(|(_, on)| *on).map(|(w, _)| w).collect();
            let what = if chosen.is_empty() { CleanWhat::ALL.to_vec() } else { chosen };
            let agents = match agent {
                Some(a) => vec![crate::room::resolve_agent(c, &a).await?.id],
                None => Vec::new(),
            };
            let plan = match c.call(Request::PlanCleaning { what, agents }).await? {
                Response::CleanPlan(p) => p,
                other => return Err(unexpected(&other)),
            };
            if ctx.json && (dry_run || plan.items.is_empty()) {
                out_json(&plan);
                return Ok(0);
            }
            // With --json the list goes to the person, the result to the program.
            let list = plan_text(&plan, now_ms());
            if ctx.json { eprint!("{list}") } else { out(&list) }
            if dry_run || plan.items.is_empty() {
                return Ok(0);
            }
            if !confirm(ctx, &format!("remove these and free {}", disk_size(plan.bytes)), yes).await? {
                eprintln!("nothing was removed");
                return Ok(1);
            }
            let r = match c.call(Request::CleanStorage { plan: plan.id, items: Vec::new() }).await? {
                Response::Cleaned(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json { out_json(&r) } else { out(&report(&r)) }
        }
        Some(StorageCmd::Auto { state, days, below }) => {
            let mut set = Vec::new();
            set.extend(state.map(|s| (settings::AUTO, serde_json::json!(s == "on"))));
            set.extend(days.map(|d| (settings::AFTER_DAYS, serde_json::json!(d))));
            set.extend(below.map(|b| (settings::BELOW_GB, serde_json::json!(b))));
            for (key, value) in set {
                c.call_ok(Request::SetSetting { key: key.into(), value }).await?;
            }
            let st = ask(c, false).await?;
            if ctx.json {
                out_json(&st.auto);
            } else {
                out(&format!("{}: {}.\n", if st.auto.on { green("on") } else { dim("off") }, st.auto.sentence()));
            }
        }
    }
    Ok(0)
}

async fn ask(c: &Client, refresh: bool) -> Result<StorageStatus> {
    match c.call(Request::Storage { refresh }).await? {
        Response::Storage(s) => Ok(s),
        other => Err(unexpected(&other)),
    }
}

/// The numbers once the look that runs is over.
async fn counted(ctx: &Ctx, c: &Client, refresh: bool) -> Result<StorageStatus> {
    let mut events = c.events();
    c.call_ok(Request::Subscribe { category: None }).await?;
    let mut st = ask(c, refresh).await?;
    let show = !ctx.json && std::io::stderr().is_terminal();
    while let Some(now) = st.counting {
        if show {
            eprint!("\r{}", dim(&format!("Calculating… {}, {} so far", plural(now.files as usize, "file"), disk_size(st.bytes))));
        }
        st = loop {
            match events.recv().await {
                Ok(Event::StorageChanged(s)) => break s,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break ask(c, false).await?,
                Err(_) => bail!("mlcd went away"),
            }
        };
    }
    if show {
        eprint!("\r\x1b[K");
    }
    match (&st.counted_ms, &st.error) {
        (None, Some(e)) => Err(anyhow!("{e}")),
        (None, None) => bail!("nothing was counted"),
        _ => Ok(st),
    }
}

fn overview(st: &StorageStatus, now: Millis) -> String {
    let mut s = String::new();
    if let Some(d) = &st.disk {
        s += &format!("{}  {} of {} used, {} free\n", bold(&d.name), disk_size(d.used()), disk_size(d.total), disk_size(d.free));
    }
    s += &format!("{}  {} in {}\n\n", bold("Malachite"), disk_size(st.bytes), tilde(&st.data_dir));
    let rows: Vec<Vec<String>> = st.kinds.iter().map(|k| vec![k.kind.label().into(), disk_size(k.bytes), format!("{}", k.files)]).collect();
    s += &table(&["what", "size", "files"], &rows);
    if !st.projects.is_empty() {
        let rows: Vec<Vec<String>> = st
            .projects
            .iter()
            .map(|p| {
                let most: Vec<String> = p.kinds.iter().take(3).map(|k| format!("{} {}", k.kind.label(), disk_size(k.bytes))).collect();
                vec![p.name.clone(), disk_size(p.bytes), dim(&most.join(", "))]
            })
            .collect();
        s += &format!("\n{}", table(&["project", "size", "most of it"], &rows));
    }
    if !st.advice.is_empty() {
        s += &format!("\n{}\n", bold("Recommendations"));
        for a in &st.advice {
            let frees = if a.bytes > 0 { format!("  {}", green(&disk_size(a.bytes))) } else { String::new() };
            s += &format!("  {}{frees}\n    {}\n    {}\n", a.title, a.text, dim(&what_to_do(&a.action)));
        }
    }
    if st.shared_outside >= 1_000_000 {
        s += &format!("\n{}\n", dim(&format!("{} more are shared with files outside this folder: removing them here frees nothing.", disk_size(st.shared_outside))));
    }
    if let Some(one) = &st.unread_path {
        let more = if st.unread > 1 { format!(" and {} more", st.unread - 1) } else { String::new() };
        s += &format!("\n{} {}{more} could not be read, so the numbers are too small.\n", yellow("note:"), tilde(one));
    }
    if let Some(e) = &st.error {
        s += &format!("\n{} the last look failed: {e}\n", yellow("note:"));
    }
    if let Some(t) = st.counted_ms {
        s += &format!("\n{}\n", dim(&format!("counted {}", ago(t, now))));
    }
    s
}

fn what_to_do(a: &AdviceAction) -> String {
    match a {
        AdviceAction::Clean { what } => {
            let flag = match what {
                CleanWhat::Builds => "builds",
                CleanWhat::Caches => "caches",
                CleanWhat::Releases => "releases",
                CleanWhat::WorkingCopies => "working-copies",
            };
            format!("mlc storage clean --{flag}")
        }
        AdviceAction::CleanByItself => "mlc storage auto on".into(),
        AdviceAction::Look { path, .. } => format!("open \"{}\"", tilde(path)),
    }
}

fn holders(shares: &[StorageShare]) -> String {
    if shares.is_empty() {
        return "Nothing.\n".into();
    }
    let mut s = String::new();
    for h in shares.iter().take(LINES) {
        let of = if h.category.is_some() { format!(" {}", dim(&format!("in {}", h.project))) } else { String::new() };
        s += &format!("{}{of}  {}  {}\n", bold(&h.name), disk_size(h.bytes), if h.files == 0 { String::new() } else { dim(&plural(h.files as usize, "file")) });
        for i in h.items.iter().take(5) {
            s += &format!("  {:>9}  {}{}\n", disk_size(i.bytes), i.name, if i.folder { "/" } else { "" });
        }
    }
    s + &more(shares.len())
}

fn more(n: usize) -> String { if n > LINES { format!("{}\n", dim(&format!("and {} more", n - LINES))) } else { String::new() } }

fn plan_text(p: &CleanPlan, now: Millis) -> String {
    let mut s = String::new();
    if p.items.is_empty() {
        s += "Nothing to clean.\n";
    } else {
        let rows: Vec<Vec<String>> = p
            .items
            .iter()
            .take(LINES)
            .map(|i| {
                let last = i.last_active_ms.map(|t| format!(" Last worked {}.", ago(t, now))).unwrap_or_default();
                vec![disk_size(i.bytes), i.owner.clone(), i.name.clone(), dim(&format!("{}{last}", i.again))]
            })
            .collect();
        s += &format!("{}{}", table(&["size", "whose", "what", ""], &rows), more(p.items.len()));
    }
    s + &kept_text(&p.kept, "These stay")
}

fn kept_text(kept: &[KeptItem], title: &str) -> String {
    if kept.is_empty() {
        return String::new();
    }
    let rows: Vec<Vec<String>> = kept.iter().take(LINES).map(|k| vec![disk_size(k.bytes), k.owner.clone(), tilde(&k.path), dim(&k.reason)]).collect();
    format!("\n{}\n{}{}", bold(title), table(&["size", "whose", "where", "why"], &rows), more(kept.len()))
}

fn report(r: &CleanReport) -> String {
    let what = if r.removed == 1 { "1 thing".into() } else { format!("{} things", r.removed) };
    format!("{} {what} removed, {} freed\n{}", green("done:"), disk_size(r.bytes), kept_text(&r.kept, "These stayed after all"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overview_says_what_and_what_to_do() {
        let kinds = StorageKind::ALL.map(|kind| KindSize { kind, bytes: 1_500_000_000, files: 7, counting: false });
        let st = StorageStatus {
            disk: Some(DiskSpace { name: "Macintosh HD".into(), total: 494_000_000_000, free: 94_000_000_000 }),
            data_dir: "/data".into(),
            counted_ms: Some(1),
            bytes: 15_000_000_000,
            kinds: kinds.to_vec(),
            projects: vec![StorageProject { category: None, name: "Malachite".into(), bytes: 5, kinds: kinds[..1].to_vec() }],
            advice: vec![
                StorageAdvice { action: AdviceAction::Clean { what: CleanWhat::WorkingCopies }, title: "Put away".into(), text: "Text.".into(), bytes: 3_000_000_000 },
                StorageAdvice { action: AdviceAction::CleanByItself, title: "By itself".into(), text: "Text.".into(), bytes: 0 },
            ],
            unread: 3,
            unread_path: Some("/data/shut".into()),
            ..Default::default()
        };
        let s = overview(&st, 60_000);
        assert!(s.starts_with("Macintosh HD  400.00 GB of 494.00 GB used, 94.00 GB free\nMalachite  15.00 GB in /data\n"), "{s}");
        assert!(s.contains("Builds and dependencies  1.50 GB  7\n") && s.contains("mlc storage clean --working-copies") && s.contains("mlc storage auto on"), "{s}");
        assert!(s.contains("/data/shut and 2 more could not be read, so the numbers are too small."), "{s}");
        assert!(s.contains("  Put away  3.00 GB\n") && s.contains("  By itself\n"), "{s}");
    }

    #[test]
    fn a_list_names_what_goes_and_what_stays() {
        assert_eq!(plan_text(&CleanPlan { id: String::new(), made_ms: 0, bytes: 0, items: vec![], kept: vec![] }, 0), "Nothing to clean.\n");
        let item = CleanItem {
            id: 1,
            what: CleanWhat::Builds,
            category: None,
            agent: None,
            owner: "@a in Demo".into(),
            path: "/data/x".into(),
            name: "target".into(),
            bytes: 2_000_000_000,
            files: 3,
            again: "The next build makes it again.".into(),
            last_active_ms: Some(1),
        };
        let kept = KeptItem { owner: "@b in Demo".into(), agent: None, path: "/data/y".into(), bytes: 5_000_000, reason: "The agent is working.".into() };
        let s = plan_text(&CleanPlan { id: String::new(), made_ms: 0, bytes: 0, items: vec![item], kept: vec![kept.clone()] }, 86_400_000 * 4);
        assert!(s.contains("2.00 GB  @a in Demo  target  The next build makes it again. Last worked 3d ago."), "{s}");
        assert!(s.contains("These stay\n") && s.contains("5 MB  @b in Demo  /data/y  The agent is working."), "{s}");
        let r = report(&CleanReport { finished_ms: 0, bytes: 1_000_000, removed: 1, kept: vec![kept], by_itself: false });
        assert!(r.starts_with("done: 1 thing removed, 1 MB freed\n") && r.contains("These stayed after all"), "{r}");
    }

    #[test]
    fn what_changes_something_is_the_owners() {
        let parse = |s: &str| match <crate::Cli as clap::Parser>::try_parse_from(s.split(' ')).unwrap().cmd {
            crate::cli::Cmd::Storage(a) => a,
            other => panic!("{other:?}"),
        };
        for (line, owner) in [
            ("mlc storage", false),
            ("mlc storage of builds --project Demo", false),
            ("mlc storage clean --dry-run", false),
            ("mlc storage clean --builds --yes", true),
            ("mlc storage auto", false),
            ("mlc storage auto on --days 5", true),
        ] {
            assert_eq!(owners(&parse(line)), owner, "{line}");
        }
        assert!(matches!(parse("mlc storage of all").cmd, Some(StorageCmd::Of { kind: KindArg(None), .. })));
    }
}
