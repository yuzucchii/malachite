//! `mlc merge`: what could be merged, merging it, and settling what two sides changed (docs/VCS_FINGERPRINT_PLAN.md
//! §6.1).
//!
//! The daemon finds the conflicts, puts the file together from the choices, and lands the merge; this is the tool a
//! person holds. [`session`] knows what a key does, [`view`] draws, [`markers`] is the file with git's conflict markers
//! for an editor, [`tty`] is the terminal. Every choice is saved in the daemon when it is made, so leaving at any point
//! loses nothing.
//!
//! Without a terminal the same is done with `--current`, `--incoming`, `--both`, `--resolve-with`, `--continue`,
//! `--abort` and `--agent`. Exit codes: 0 done, 2 when files wait for a decision.

pub mod markers;
pub mod session;
pub mod tty;
pub mod view;

use crate::commands::{Ctx, vcs};
use crate::format::*;
use crate::lifetime::{self, Follow, Kind};
use crate::room::{Directory, find_category, unexpected};
use crate::style::*;
use crate::{merges, out, out_json, outln};
use anyhow::{Context, Result, anyhow, bail};
use mlc_client::{Client, ClientError};
use mlc_protocol::*;
use serde_json::json;
use session::{Act, File, Session, Side, Whole, plural};
use std::path::{Path, PathBuf};
use tty::{Input, Keys, Raw};

/// `mlc merge`: work that is not on main, and merges waiting for a decision. `mlc merge <branch>`: merge it.
///
/// With conflicts it asks what to do: resolve them here, one after the other, with both sides on the screen; let an
/// agent settle them; or leave them for later. Your choices are kept when you quit: the same command goes on.
/// Nothing in your project folder changes.
#[derive(clap::Args, Debug, Clone, Default)]
#[command(after_help = "Without a terminal, or in a script:\n  \
    mlc merge agent/ann --current src/a.rs --incoming logo.png --both notes.md --continue\n  \
    mlc merge agent/ann --resolve-with fixed.rs src/a.rs --continue\n  \
    mlc merge agent/ann --agent        an agent settles it and puts the result on the branch\n  \
    mlc merge agent/ann --abort        give the waiting merge up\n\
    Exit code 2: files wait for a decision. --json gives the same as data.")]
pub struct MergeArgs {
    /// A branch, an @agent (its branch), or the id of a waiting merge.
    pub what: Option<String>,
    /// The branch to merge into.
    #[arg(long, value_name = "BRANCH")]
    pub into: Option<String>,
    /// The project (default: the one you are in, or the one that has the branch).
    #[arg(short, long)]
    pub project: Option<String>,
    /// Take this file as it is on the branch you merge into. Repeat it for more files.
    #[arg(long, value_name = "PATH")]
    pub current: Vec<String>,
    /// Take this file as it is on the branch you bring in.
    #[arg(long, value_name = "PATH")]
    pub incoming: Vec<String>,
    /// In every conflict of this file: the current lines, then the incoming ones.
    #[arg(long, value_name = "PATH")]
    pub both: Vec<String>,
    /// Take the contents of a file of yours for PATH.
    #[arg(long, num_args = 2, value_names = ["FILE", "PATH"])]
    pub resolve_with: Vec<String>,
    /// Finish the merge: every file has a decision.
    #[arg(long = "continue")]
    pub go_on: bool,
    /// Give the waiting merge up. The branch stays as it is.
    #[arg(long, conflicts_with_all = ["go_on", "agent", "current", "incoming", "both", "resolve_with"])]
    pub abort: bool,
    /// Leave what is open to an agent: the one on either branch, or the one named (--agent=ann).
    #[arg(long, value_name = "NAME", num_args = 0..=1, require_equals = true, default_missing_value = "", conflicts_with = "go_on")]
    pub agent: Option<String>,
}

impl MergeArgs {
    fn picks(&self) -> bool { !(self.current.is_empty() && self.incoming.is_empty() && self.both.is_empty() && self.resolve_with.is_empty()) }

    /// A person is asked, with keys: a branch is named, nothing else is said, and there is a terminal.
    fn asks(&self, json: bool) -> bool { !json && self.what.is_some() && !self.picks() && !self.go_on && !self.abort && self.agent.is_none() && tty::is_interactive() }
}

/// How long the command may take: somebody at a terminal is waited for.
pub fn kind(a: &MergeArgs, json: bool) -> Kind { if a.asks(json) { Kind::Follow } else { Kind::OneShot(lifetime::one_shot_deadline()) } }

const MAIN: &str = "main";

/// The command runs in this project, with these agents.
struct Place<'a> {
    ctx: &'a Ctx,
    c: &'a Client,
    cat: Category,
    agents: Vec<AgentInfo>,
    names: Names,
    /// `--project` was needed, so the commands shown need it too.
    by_name: bool,
}

pub async fn run(ctx: &Ctx, c: &Client, a: MergeArgs) -> Result<i32> {
    crate::watch::need(c, build::caps::MERGE_SETTLE_V1)?;
    let cat = project(c, &a).await?;
    let agents = c.agents(Some(cat.id)).await?;
    let names = Names::new(&agents);
    let p = Place { ctx, c, cat, agents, names, by_name: a.project.is_some() };
    let asks = a.asks(ctx.json);
    if a.what.is_none() && !a.picks() && !a.go_on && !a.abort && a.agent.is_none() {
        return p.overview(a.into.as_deref()).await;
    }
    if a.abort {
        let m = p.waiting(&a).await?;
        c.call_ok(Request::AbortMerge { category: p.cat.id, merge: m.id.clone() }).await?;
        if ctx.json {
            out_json(&json!({ "abandoned": m.id, "into": m.into, "from": m.from }));
        } else {
            outln(&format!("Gave up merging {} into {}. {} is as it was.", bold(&p.incoming(&m)), bold(&m.into), bold(&m.into)));
        }
        return Ok(0);
    }
    // The merge to work on: the waiting one named, or a branch, which is merged now.
    let (from, into) = match p.waiting(&a).await {
        Ok(m) if a.go_on || a.picks() || a.agent.is_some() || m.from.is_none() => (Err(m), String::new()),
        // Merged again: the branch may have more by now. Decisions on files that did not change stay.
        Ok(m) => (Ok(m.from.unwrap_or_default()), m.into),
        Err(e) if a.go_on || a.what.is_none() => return Err(e),
        Err(_) => {
            let (from, into) = p.named(&a).await?;
            (Ok(from), into)
        }
    };
    let (m, preview) = match from {
        Err(m) => (m, None),
        Ok(from) => match p.start(from, into, a.picks()).await? {
            Started::Waits(waiting) => *waiting,
            Started::Done(code) => return Ok(code),
        },
    };
    let m = p.apply(m, &a).await?;
    if let Some(name) = &a.agent {
        return p.hand_over(&m, name).await;
    }
    if a.go_on {
        return p.finish(m).await;
    }
    if asks {
        return p.ask(m, preview).await;
    }
    p.say_waiting(&m)
}

enum Started {
    Waits(Box<(PendingMerge, Option<MergeableBranch>)>),
    Done(i32),
}

// ───────────────────────────── which project, branch and merge ─────────────────────────────

/// The project named; else the one the current directory belongs to; else the only one; else the one with the branch.
async fn project(c: &Client, a: &MergeArgs) -> Result<Category> {
    let cats = c.categories().await?;
    if let Some(p) = &a.project {
        return Ok(find_category(&cats, p)?.clone());
    }
    if let Some(here) = std::env::current_dir().ok().and_then(|d| vcs::project_of(&cats, &d)) {
        return Ok(here);
    }
    if let [one] = cats.as_slice() {
        return Ok(one.clone());
    }
    let mut hits = Vec::new();
    if let Some(what) = &a.what {
        for k in &cats {
            let agents = c.agents(Some(k.id)).await?;
            if find_branch(&branches(c, k.id).await?, &agents, what).is_ok() {
                hits.push(k);
            }
        }
    }
    let list = |v: &[&Category]| v.iter().map(|k| vcs::word(&k.name)).collect::<Vec<_>>().join(", ");
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("which project? This directory belongs to none. Name one with --project: {}", list(&cats.iter().collect::<Vec<_>>())),
        many => bail!("several projects have `{}`. Name one with --project: {}", a.what.as_deref().unwrap_or(""), list(many)),
    }
}

async fn branches(c: &Client, category: CategoryId) -> Result<Vec<String>> {
    match c.call(Request::Branches { category }).await? {
        Response::Branches(b) => Ok(b.into_iter().map(|b| b.name).collect()),
        other => Err(unexpected(&other)),
    }
}

/// The branch a person means: its name, or the agent on it.
fn find_branch(branches: &[String], agents: &[AgentInfo], what: &str) -> Result<String> {
    if branches.iter().any(|b| b == what) {
        return Ok(what.to_string());
    }
    let hits: Vec<&str> = agents.iter().filter(|a| mention::matches(&a.spec.name, what.trim_start_matches('@'))).map(|a| a.branch.as_str()).collect();
    match hits.as_slice() {
        [one] => Ok((*one).to_string()),
        [] => bail!("no branch or agent `{what}` in this project. `mlc merge` lists what can be merged"),
        many => bail!("several agents are called `{what}`. Name the branch: {}", many.join(", ")),
    }
}

impl Place<'_> {
    /// A command to go on with.
    fn command(&self, rest: &str) -> String {
        let project = if self.by_name { format!(" --project {}", vcs::word(&self.cat.name)) } else { String::new() };
        format!("mlc merge {rest}{project}")
    }

    /// How a person names this merge.
    fn handle(&self, m: &PendingMerge) -> String {
        let into = if m.into == MAIN { String::new() } else { format!(" --into {}", vcs::word(&m.into)) };
        m.from.as_ref().map_or_else(|| m.id.clone(), |f| format!("{}{into}", vcs::word(f)))
    }

    fn incoming(&self, m: &PendingMerge) -> String { m.from.clone().unwrap_or_else(|| format!("a change of {}", self.names.author_plain(&m.author))) }

    async fn pending(&self) -> Result<Vec<PendingMerge>> { merges::pending(self.c, self.cat.id).await }

    async fn preview(&self, into: &str, branch: Option<&str>) -> Result<Vec<MergeableBranch>> {
        match self.c.call(Request::MergeableBranches { category: self.cat.id, into: Some(into.into()), branch: branch.map(str::to_string) }).await? {
            Response::MergeableBranches(v) => Ok(v),
            other => Err(unexpected(&other)),
        }
    }

    /// The waiting merge the arguments mean.
    async fn waiting(&self, a: &MergeArgs) -> Result<PendingMerge> {
        let list: Vec<PendingMerge> = self.pending().await?.into_iter().filter(|m| a.into.as_ref().is_none_or(|i| *i == m.into)).collect();
        let tell = |v: &[&PendingMerge]| v.iter().map(|m| format!("{} into {} ({})", self.incoming(m), m.into, m.id)).collect::<Vec<_>>().join("; ");
        let hits: Vec<&PendingMerge> = match &a.what {
            Some(what) => {
                let id = what.to_ascii_lowercase();
                let by_id: Vec<_> = list.iter().filter(|m| id.len() >= 4 && m.id.starts_with(&id)).collect();
                if by_id.is_empty() {
                    let branch = find_branch(&branches(self.c, self.cat.id).await?, &self.agents, what)?;
                    list.iter().filter(|m| m.from.as_ref() == Some(&branch) && (a.into.is_some() || m.into == MAIN)).collect()
                } else {
                    by_id
                }
            }
            None => list.iter().collect(),
        };
        match (hits.as_slice(), &a.what) {
            ([one], _) => Ok((*one).clone()),
            ([], Some(w)) => bail!("no merge of `{w}` is waiting for a decision"),
            ([], None) => bail!("no merge is waiting for a decision"),
            (many, _) => bail!("several merges are waiting. Name one: {}", tell(many)),
        }
    }

    // ───────────────────────────── the list ─────────────────────────────

    async fn overview(&self, into: Option<&str>) -> Result<i32> {
        let into = into.unwrap_or(MAIN);
        let waiting: Vec<PendingMerge> = self.pending().await?;
        let mut found = self.preview(into, None).await?;
        found.retain(|b| !waiting.iter().any(|m| m.into == into && m.from.as_ref() == Some(&b.branch)));
        if self.ctx.json {
            out_json(&json!({ "project": self.cat.name, "into": into, "branches": found, "waiting": waiting }));
            return Ok(0);
        }
        if found.is_empty() && waiting.is_empty() {
            outln(&format!("Nothing to merge: {} has everything.", bold(into)));
            return Ok(0);
        }
        let (now, width) = (now_ms(), tty::size().map(|(w, _)| w));
        if !found.is_empty() {
            outln(&format!("Work that is not on {} ({})", bold(into), self.cat.name));
            let rows: Vec<Vec<String>> = found
                .iter()
                .map(|b| {
                    let state = if b.conflicts.is_empty() { green("clean") } else { yellow(&plural(b.conflicts.len(), "conflict")) };
                    let who = b.agent.map_or_else(|| self.names.author(&b.last.author), |a| name_color(&self.names.agent(a)));
                    vec![bold(&b.branch), who, dim(&ago(b.last.created_ms, now)), plural(b.files.len(), "file"), state, b.last.message.lines().next().unwrap_or("").to_string()]
                })
                .collect();
            out(&columns(rows, width));
        }
        if !waiting.is_empty() {
            outln(&format!("{}Waiting for a decision", if found.is_empty() { "" } else { "\n" }));
            let rows = waiting
                .iter()
                .map(|m| {
                    let decided = m.files.len() - m.undecided().count();
                    vec![bold(&self.incoming(m)), format!("into {}", m.into), dim(&ago(m.created_ms, now)), yellow(&format!("{decided} of {} decided", plural(m.files.len(), "file")))]
                })
                .collect();
            out(&columns(rows, width));
        }
        let next = waiting.first().map(|m| self.handle(m)).or_else(|| found.first().map(|b| vcs::word(&b.branch) + &if into == MAIN { String::new() } else { format!(" --into {}", vcs::word(into)) }));
        if let Some(next) = next {
            outln(&dim(&format!("\n{}: {}", if waiting.is_empty() { "Merge one" } else { "Go on with one" }, self.command(&next))));
        }
        Ok(0)
    }

    // ───────────────────────────── merging ─────────────────────────────

    /// The two branches the arguments name.
    async fn named(&self, a: &MergeArgs) -> Result<(String, String)> {
        let what = a.what.as_deref().unwrap_or_default();
        let list = branches(self.c, self.cat.id).await?;
        let from = find_branch(&list, &self.agents, what)?;
        let into = match &a.into {
            Some(i) => find_branch(&list, &self.agents, i)?,
            None => MAIN.to_string(),
        };
        if from == into {
            bail!("`{from}` cannot be merged into itself");
        }
        Ok((from, into))
    }

    /// `picks`: the person named files to decide.
    async fn start(&self, from: String, into: String, picks: bool) -> Result<Started> {
        let preview = self.preview(&into, Some(&from)).await?.pop();
        let r = self.c.call(Request::Merge { category: self.cat.id, branch: from.clone(), into: Some(into.clone()) }).await?;
        let Response::Merged { head, merge, .. } = r else { return Err(unexpected(&r)) };
        if let Some(id) = merge {
            return Ok(Started::Waits(Box::new((self.merge(&id).await?, preview))));
        }
        // Said, not passed over: the person named files to decide, and none needed it.
        if picks && !self.ctx.json {
            outln("Nothing was in conflict, so there was nothing to choose.");
        }
        if preview.is_none() {
            if self.ctx.json {
                out_json(&json!({ "merged": false, "up_to_date": true, "from": from, "into": into, "head": head }));
            } else {
                outln(&format!("{} already has everything from {}.", bold(&into), bold(&from)));
            }
            return Ok(Started::Done(0));
        }
        self.say_landed(&from, &into, head, preview.as_ref(), None);
        Ok(Started::Done(0))
    }

    async fn merge(&self, id: &str) -> Result<PendingMerge> {
        match self.c.call(Request::Conflicts { category: self.cat.id, merge: id.into() }).await? {
            Response::PendingMerge(m) => Ok(m),
            other => Err(unexpected(&other)),
        }
    }

    /// `settled`: the files that needed a decision.
    fn say_landed(&self, from: &str, into: &str, head: ChangesetId, preview: Option<&MergeableBranch>, settled: Option<usize>) {
        let undo = format!("mlc vcs undo {}{} --change {}", vcs::word(&self.cat.name), if into == MAIN { String::new() } else { format!(" {}", vcs::word(into)) }, head.short());
        if self.ctx.json {
            out_json(&json!({ "merged": true, "from": from, "into": into, "head": head, "files": preview.map(|p| &p.files), "note": preview.and_then(|p| p.note.as_ref()), "undo": undo }));
            return;
        }
        let files = preview.map(|p| p.files.as_slice()).unwrap_or_default();
        let count = if files.is_empty() { String::new() } else { format!(": {} changed", plural(files.len(), "file")) };
        let settled = settled.map_or_else(String::new, |n| format!("{}{} settled", if count.is_empty() { ": " } else { ", " }, plural(n, "conflicting file")));
        outln(&format!("{} {} into {}{count}{settled}.", green("Merged"), bold(from), bold(into)));
        for f in files.iter().take(SHOWN) {
            outln(&format!("  {f}"));
        }
        if files.len() > SHOWN {
            outln(&dim(&format!("  and {} more: mlc vcs diff {} {}", files.len() - SHOWN, vcs::word(&self.cat.name), head.short())));
        }
        if let Some(note) = preview.and_then(|p| p.note.as_ref()) {
            outln(&yellow(note));
        }
        outln(&dim(&format!("Undo: {undo}")));
        if into == MAIN {
            outln(&dim(&format!("Your project folder is as it was. To get {MAIN} into its git repository: mlc vcs export {}", vcs::word(&self.cat.name))));
        }
    }

    /// The files that wait, and how to go on. Exit code 2.
    fn say_waiting(&self, m: &PendingMerge) -> Result<i32> {
        if self.ctx.json {
            out_json(&json!({ "merged": false, "from": m.from, "into": m.into, "waiting": m }));
            return Ok(2);
        }
        let open: Vec<&ConflictFile> = m.undecided().collect();
        let handle = self.handle(m);
        if open.is_empty() {
            outln(&format!("Every file is decided. Finish it: {}", self.command(&format!("{handle} --continue"))));
            return Ok(2);
        }
        outln(&format!("{} in merging {} into {}. {} has not changed.", yellow(&conflicting(open.len())), bold(&self.incoming(m)), bold(&m.into), bold(&m.into)));
        for f in &open {
            outln(&format!("  {}{}", f.path, dim(&format!("  {}", two_sides(f, &m.into, &self.incoming(m))))));
        }
        outln(&dim(&format!(
            "Resolve on a terminal:  {}\nOr choose a file each:  {}\nOr leave it to an agent: {}\nOr give it up:          {}",
            self.command(&handle),
            self.command(&format!("{handle} --current|--incoming|--both <path> … --continue")),
            self.command(&format!("{handle} --agent")),
            self.command(&format!("{handle} --abort")),
        )));
        Ok(2)
    }

    // ───────────────────────────── without a terminal ─────────────────────────────

    /// Take the decisions given as arguments.
    async fn apply(&self, mut m: PendingMerge, a: &MergeArgs) -> Result<PendingMerge> {
        let mut picks: Vec<(String, ConflictChoice)> = Vec::new();
        let side = |side| move |p: &String| (p.clone(), ConflictChoice::Side { side });
        picks.extend(a.current.iter().map(side(CandidateSide::Ours)));
        picks.extend(a.incoming.iter().map(side(CandidateSide::Theirs)));
        for path in &a.both {
            let f = self.parts(&m, path).await?;
            picks.push((path.clone(), ConflictChoice::Parts { picks: vec![PartPick::Both; f.conflicts()] }));
        }
        for pair in a.resolve_with.chunks(2) {
            let [from, path] = pair else { continue };
            picks.push((path.clone(), contents_of(Path::new(from))?));
        }
        let mut seen = std::collections::HashSet::new();
        // Every path is checked before the first decision is taken.
        for (path, _) in &picks {
            if m.file(path).is_none() {
                let list: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
                bail!("{path} is not in conflict in this merge. In conflict: {}", list.join(", "));
            }
            if !seen.insert(path) {
                bail!("{path} is named twice: give one decision for a file");
            }
        }
        for (path, pick) in picks {
            m = merges::decide(self.c, self.cat.id, &m.id, &path, pick, String::new()).await?;
        }
        Ok(m)
    }

    async fn parts(&self, m: &PendingMerge, path: &str) -> Result<ConflictParts> {
        if m.file(path).is_none() {
            // Said by `apply`, with the files there are.
            return Ok(ConflictParts { path: path.into(), parts: vec![], whole: None, picks: vec![], to_agent: false });
        }
        match self.c.call(Request::ConflictParts { category: self.cat.id, merge: m.id.clone(), path: path.into() }).await? {
            Response::ConflictParts(p) => Ok(p),
            other => Err(unexpected(&other)),
        }
    }

    async fn finish(&self, m: PendingMerge) -> Result<i32> {
        if !m.is_ready() {
            return self.say_waiting(&m);
        }
        let from = self.incoming(&m);
        let preview = self.preview_of(&m).await?;
        match self.land(&m).await? {
            Ok(head) => {
                self.say_landed(&from, &m.into, head, preview.as_ref(), Some(m.files.len()));
                Ok(0)
            }
            Err(next) => {
                if !self.ctx.json {
                    outln(&yellow(&format!("{} changed meanwhile, so the merge was made again. Your decisions on files that did not change are kept.", m.into)));
                }
                self.say_waiting(&next)
            }
        }
    }

    async fn preview_of(&self, m: &PendingMerge) -> Result<Option<MergeableBranch>> {
        match &m.from {
            Some(f) => Ok(self.preview(&m.into, Some(f)).await?.pop()),
            None => Ok(None),
        }
    }

    /// Land it: the new head, or the merge that waits in its place because the target moved.
    async fn land(&self, m: &PendingMerge) -> Result<Result<ChangesetId, PendingMerge>> {
        let r = self.c.call(Request::FinishMerge { category: self.cat.id, merge: m.id.clone() }).await?;
        let Response::Merged { head, merge, .. } = r else { return Err(unexpected(&r)) };
        Ok(match merge {
            None => Ok(head),
            Some(id) => Err(self.merge(&id).await?),
        })
    }

    /// The agent a merge can be left to: on the branch it goes into, else on the one it brings in.
    fn agent_for(&self, m: &PendingMerge) -> Option<&AgentInfo> {
        [Some(&m.into), m.from.as_ref()].into_iter().flatten().find_map(|b| self.agents.iter().find(|a| a.branch == *b))
    }

    /// `name`: empty for the agent on one of the branches.
    async fn hand_over(&self, m: &PendingMerge, name: &str) -> Result<i32> {
        let agent = match name.trim().trim_start_matches('@') {
            "" => None,
            name => {
                let a = self.agents.iter().find(|a| mention::matches(&a.spec.name, name) && m.involves(&a.branch));
                let a = a.ok_or_else(|| anyhow!("no agent `{name}` works on {} or {}", self.incoming(m), m.into))?;
                Some(AgentRef::Id { id: a.id })
            }
        };
        let preview = self.preview_of(m).await?;
        let r = self.c.call(Request::SettleMerge { category: self.cat.id, merge: m.id.clone(), agent }).await?;
        let Response::MergeSettling(s) = r else { return Err(unexpected(&r)) };
        if let Some(l) = &s.landed {
            self.say_landed(&self.incoming(m), &s.into, l.id, preview.as_ref(), Some(m.files.len()));
        } else if self.ctx.json {
            out_json(&s);
        } else {
            let kept = m.files.len() - m.undecided().count();
            let kept = if kept == 0 { String::new() } else { format!(" Your decisions on {} stay.", plural(kept, "file")) };
            outln(&format!("{} has the merge now: it decides {} and then puts the result on {}.{kept}", bold(&s.name), plural(m.undecided().count(), "file"), bold(&s.into)));
            outln(&dim(&format!("Watch it: mlc tail {} -f", vcs::word(&format!("@{}", mention::handle(&s.name))))));
        }
        Ok(0)
    }

    // ───────────────────────────── on a terminal ─────────────────────────────

    /// "N files conflict": resolve here, leave it to the agent, or leave it for later.
    async fn ask(&self, m: PendingMerge, preview: Option<MergeableBranch>) -> Result<i32> {
        let from = self.incoming(&m);
        let agent = self.agent_for(&m).map(|a| a.spec.name.clone());
        let others = preview.as_ref().map_or(0, |p| p.files.iter().filter(|f| m.file(f).is_none() && !m.combined.contains(f)).count());
        let open = m.undecided().count();
        if open > 0 {
            outln(&format!("{} in merging {} into {}:", yellow(&conflicting(open)), bold(&from), bold(&m.into)));
            for f in m.files.iter().take(SHOWN) {
                let state = if f.is_decided() { green("decided") } else { dim(&two_sides(f, &m.into, &from)) };
                outln(&format!("  {}  {state}", f.path));
            }
            if m.files.len() > SHOWN {
                outln(&dim(&format!("  and {} more", m.files.len() - SHOWN)));
            }
            if let Some(note) = preview.as_ref().and_then(|p| p.note.as_ref()) {
                outln(&yellow(note));
            }
            outln("");
            outln(&format!("  {}  resolve here", bold("r")));
            if let Some(a) = &agent {
                outln(&format!("  {}  let {a} settle it: {a} decides the files and puts the result on {}", bold("a"), m.into));
            }
            outln(&format!("  {}  leave it for now", bold("l")));
        }
        let mut keys = Keys::new()?;
        let mut follow = self.ctx.clock.enter_follow();
        if open > 0 {
            match self.menu(&mut keys, &mut follow, agent.is_some()).await? {
                'a' => return self.hand_over(&m, "").await,
                'l' => return self.say_left(&m, "It waits."),
                _ => {}
            }
        }
        let end = {
            let screen = Raw::enter(true)?;
            self.resolve(&screen, m, agent, others, &mut keys, &mut follow).await?
        };
        match end {
            End::Landed { m, head } => {
                self.say_landed(&from, &m.into, head, preview.as_ref(), Some(m.files.len()));
                Ok(0)
            }
            End::HandOver(m) => self.hand_over(&m, "").await,
            End::Left { m, why } => self.say_left(&m, &why),
            End::Gone => bail!("this merge is over: somebody finished it or gave it up meanwhile"),
        }
    }

    async fn menu(&self, keys: &mut Keys, follow: &mut Follow, agent: bool) -> Result<char> {
        let _raw = Raw::enter(false)?;
        loop {
            let input = tokio::select! {
                i = keys.next() => i,
                _ = follow.expired() => return Ok('l'),
            };
            follow.touch();
            match input {
                Input::Key(session::Key::Enter | session::Key::Char('r')) => return Ok('r'),
                Input::Key(session::Key::Char('a')) if agent => return Ok('a'),
                Input::Key(session::Key::Char('l' | 'q') | session::Key::Esc | session::Key::Quit) | Input::End => return Ok('l'),
                _ => {}
            }
        }
    }

    fn say_left(&self, m: &PendingMerge, why: &str) -> Result<i32> {
        let decided = m.files.len() - m.undecided().count();
        let handle = self.handle(m);
        outln(&format!("{why} {decided} of {} decided, and {} has not changed.", plural(m.files.len(), "file"), bold(&m.into)));
        outln(&dim(&format!("Go on: {}\nGive it up: {}", self.command(&handle), self.command(&format!("{handle} --abort")))));
        Ok(2)
    }

    /// The files as the merge screen shows them.
    async fn files(&self, m: &PendingMerge) -> Result<Vec<File>> {
        let (from, now) = (self.incoming(m), now_ms());
        let mut out = Vec::new();
        for f in &m.files {
            let parts = self.parts(m, &f.path).await?;
            let side = |which: CandidateSide, branch: &str| {
                let c = f.candidate(which);
                let change = c.and_then(|c| c.change.as_ref()).map_or_else(String::new, |cs| {
                    format!("{}, {}: {}", self.names.author_plain(&cs.author), ago(cs.created_ms, now), cs.message.lines().next().unwrap_or("").trim())
                });
                Side { branch: branch.to_string(), change, kind: c.map_or(CandidateKind::Missing, |c| c.kind), size: 0, text: None, cut: false }
            };
            let mut file = File { current: side(CandidateSide::Ours, &m.into), incoming: side(CandidateSide::Theirs, &from), parts, whole: None };
            if !file.by_lines() {
                for (which, s) in [(CandidateSide::Ours, &mut file.current), (CandidateSide::Theirs, &mut file.incoming)] {
                    if s.kind == CandidateKind::File {
                        let v = merges::version_from(self.c, self.cat.id, &m.id, &f.path, CandidateRef::Side { side: which }, 0).await?;
                        (s.size, s.text, s.cut) = (v.size, v.text, v.truncated);
                    }
                }
            }
            if let Some(d) = &f.decision
                && !file.parts.picks.iter().any(Option::is_some)
            {
                file.whole = Some(match d.pick {
                    ConflictPick::Side { side } if side != CandidateSide::Ancestor => Whole::Side(side),
                    _ => Whole::Earlier,
                });
            }
            out.push(file);
        }
        Ok(out)
    }

    /// The merge screen, until the person is through or leaves.
    async fn resolve(&self, screen: &Raw, mut m: PendingMerge, agent: Option<String>, others: usize, keys: &mut Keys, follow: &mut Follow) -> Result<End> {
        let mut s = Session::new(m.into.clone(), self.incoming(&m), self.files(&m).await?, agent, others);
        // Decided earlier, all of it: only the question is left.
        let mut act = if s.open() == 0 { Act::Result } else { Act::Nothing };
        loop {
            // What the last key asks for, one step after the other.
            loop {
                act = match std::mem::replace(&mut act, Act::Nothing) {
                    Act::Nothing => break,
                    Act::Leave => return Ok(End::Left { m, why: "Your choices are saved.".into() }),
                    Act::Save(i) => {
                        let undone = s.is_open(s.at);
                        match merges::decide(self.c, self.cat.id, &m.id, s.files[i].path(), s.files[i].choice(), String::new()).await {
                            Ok(now) => {
                                m = now;
                                if undone { Act::Nothing } else { s.go_on() }
                            }
                            Err(e) if is_gone(&e) => return Ok(End::Gone),
                            Err(e) => return Err(e.context("the last choice could not be saved")),
                        }
                    }
                    Act::Edit { text, line } => {
                        // The editor has the terminal to itself.
                        let edited = in_editor(screen, s.file().path(), &text, line);
                        follow.touch();
                        match edited {
                            Ok(Some(now)) => s.edited(&text, now),
                            Ok(None) => {
                                s.note = Some("The editor ended with an error, so nothing was taken over.".into());
                                Act::Nothing
                            }
                            Err(e) => {
                                s.note = Some(format!("{e:#}."));
                                Act::Nothing
                            }
                        }
                    }
                    Act::Result => match self.c.call(Request::MergeResult { category: self.cat.id, merge: m.id.clone() }).await {
                        Ok(Response::Diff(changes)) => {
                            s.show_result(changes);
                            Act::Nothing
                        }
                        Ok(other) => return Err(unexpected(&other)),
                        Err(e) => {
                            let e = anyhow!(e);
                            return if is_gone(&e) { Ok(End::Gone) } else { Err(e.context("the result cannot be shown")) };
                        }
                    },
                    Act::Finish if s.to_agent().next().is_some() => return Ok(End::HandOver(m)),
                    Act::Finish => match self.land(&m).await {
                        Ok(Ok(head)) => return Ok(End::Landed { m, head }),
                        Ok(Err(next)) => {
                            m = next;
                            let note = format!("{} changed meanwhile. {} to decide again; your other choices are kept.", m.into, plural(m.undecided().count(), "file"));
                            s.renew(self.files(&m).await?, note);
                            Act::Nothing
                        }
                        Err(e) if is_gone(&e) => return Ok(End::Gone),
                        Err(e) => return Err(e),
                    },
                };
            }
            let (w, h) = tty::size().unwrap_or((80, 24));
            tty::show(&view::draw(&mut s, w, h, color_enabled()));
            let input = tokio::select! {
                i = keys.next() => i,
                _ = follow.expired() => return Ok(End::Left { m, why: format!("Your choices are saved; left after {}.", follow.reason()) }),
                _ = self.c.closed() => bail!("the connection to mlcd was lost; the choices made so far are saved"),
            };
            follow.touch();
            match input {
                Input::Key(k) => act = s.key(k),
                Input::Resized => {}
                Input::End => act = Act::Leave,
            }
        }
    }
}

enum End {
    Landed { m: PendingMerge, head: ChangesetId },
    HandOver(PendingMerge),
    Left { m: PendingMerge, why: String },
    Gone,
}

/// Most files listed under a merge.
const SHOWN: usize = 12;

fn conflicting(n: usize) -> String { if n == 1 { "1 file conflicts".into() } else { format!("{n} files conflict") } }

/// What the two sides did to a file, in a few words.
fn two_sides(f: &ConflictFile, into: &str, from: &str) -> String {
    let kind = |s| f.candidate(s).map_or(CandidateKind::Missing, |c| c.kind);
    match (kind(CandidateSide::Ours), kind(CandidateSide::Theirs)) {
        (CandidateKind::Missing, _) => format!("deleted or moved on {into}, changed on {from}"),
        (_, CandidateKind::Missing) => format!("changed on {into}, deleted or moved on {from}"),
        (CandidateKind::File, CandidateKind::File) => "both changed it".into(),
        _ => "a file on one side, a folder on the other".into(),
    }
}

/// Rows in columns, cut to the terminal's width at the end only.
fn columns(rows: Vec<Vec<String>>, width: Option<usize>) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..cols).map(|i| rows.iter().filter_map(|r| r.get(i)).map(|c| visible_width(c)).max().unwrap_or(0)).collect();
    let mut out = String::new();
    for r in rows {
        let (mut line, mut used) = (String::from("  "), 2);
        for (i, cell) in r.iter().enumerate() {
            if i + 1 < r.len() {
                line.push_str(cell);
                line.push_str(&" ".repeat(widths[i] - visible_width(cell) + 2));
                used += widths[i] + 2;
            } else if i > 0 && visible_width(cell) > 0 && let Some(w) = width && used + visible_width(cell) > w && !cell.contains('\x1b') {
                // The last column is words: the beginning is enough.
                if w > used + 8 {
                    line.push_str(&truncate(cell, w - used));
                }
            } else {
                line.push_str(cell);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The contents of a person's file as a decision.
fn contents_of(path: &Path) -> Result<ConflictChoice> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(match String::from_utf8(bytes) {
        Ok(text) if text.len() <= MAX_VERSION_PIECE => ConflictChoice::Combined { text },
        // No text, or a lot of it: mlcd reads it itself.
        _ => ConflictChoice::File { path: std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path)) },
    })
}

/// The merge ended while the screen was open.
fn is_gone(e: &anyhow::Error) -> bool { matches!(e.downcast_ref::<ClientError>(), Some(ClientError::Rpc(r)) if r.code == ErrorCode::NotFound) }

fn in_editor(screen: &Raw, name: &str, text: &str, line: usize) -> Result<Option<String>> {
    // Ctrl-C in the editor is the editor's: with a handler here it does not end mlc, as with git.
    let _ours = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    // Blocking is right here: until the editor ends there is nothing else to do.
    tokio::task::block_in_place(|| screen.outside(|| tty::edit(name, text, line)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Cmd};
    use clap::Parser;

    fn args(line: &str) -> MergeArgs {
        match Cli::parse_from(line.split(' ')).cmd {
            Cmd::Merge(a) => a,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_command_line_reads_as_documented() {
        assert!(args("mlc merge").what.is_none());
        let a = args("mlc merge @ann --into agent/bob");
        assert_eq!((a.what.as_deref(), a.into.as_deref()), (Some("@ann"), Some("agent/bob")));
        let a = args("mlc merge agent/ann --current a.rs --incoming b.png --current c.rs --both d.md --resolve-with fixed.rs e.rs --continue");
        assert_eq!((a.current, a.incoming, a.both, a.resolve_with, a.go_on), (vec!["a.rs".to_string(), "c.rs".into()], vec!["b.png".to_string()], vec!["d.md".to_string()], vec!["fixed.rs".to_string(), "e.rs".into()], true));
        // `--agent` never takes the branch for a name.
        let a = args("mlc merge --agent agent/ann");
        assert_eq!((a.agent.as_deref(), a.what.as_deref()), (Some(""), Some("agent/ann")));
        assert_eq!(args("mlc merge agent/ann --agent=bob").agent.as_deref(), Some("bob"));
        for bad in ["mlc merge x --abort --continue", "mlc merge x --agent --continue", "mlc merge x --abort --current a", "mlc merge x --resolve-with a"] {
            assert!(Cli::try_parse_from(bad.split(' ')).is_err(), "{bad}");
        }
        // Without a terminal nobody is waited for.
        assert!(matches!(kind(&args("mlc merge x"), true), Kind::OneShot(_)));
    }

    #[test]
    fn a_long_message_is_cut_and_a_branch_never_is() {
        let rows = vec![vec!["agent/with-a-long-name".to_string(), "3 files".into(), "a message that goes on and on".into()], vec!["b".into(), "1 file".into(), "short".into()]];
        assert_eq!(columns(rows.clone(), Some(50)), "  agent/with-a-long-name  3 files  a message that…\n  b                       1 file   short\n");
        assert_eq!(columns(rows.clone(), Some(20)), "  agent/with-a-long-name  3 files\n  b                       1 file\n");
        assert!(columns(rows, None).contains("goes on and on\n"));
    }
}
