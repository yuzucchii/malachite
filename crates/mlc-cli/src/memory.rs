//! `mlc memory …`: search, read, write and review project memory
//! (docs/specs/memory-retrieval.md). Memory is per project plus a global tier;
//! a search covers one project and the global tier.

use crate::commands::{Ctx, read_stdin};
use crate::format::{Names, ago, readable, truncate};
use crate::room::{Directory, resolve_category, unexpected};
use crate::style::*;
use crate::{out, out_json};
use anyhow::{Result, anyhow};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::*;

/// Every command takes the project first: a project name or id, or `global`
/// for the global tier alone (when no project has that name).
#[derive(Subcommand, Debug)]
pub enum MemoryCmd {
    /// Search a project's memory plus the global tier (at most 10 hits per query).
    Search {
        /// Project name or id, or `global` for the global tier only.
        project: String,
        /// One or more queries; each gets its own result list.
        #[arg(required = true)]
        queries: Vec<String>,
        /// Hits per query (1-10).
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: u32,
        /// Rank records linked to this one higher.
        #[arg(long)]
        near: Option<String>,
    },
    /// Show one record in full.
    #[command(alias = "show")]
    Get {
        /// Project name or id (or `global`) the record belongs to.
        project: String,
        id: String,
    },
    /// Write a record (as you: no review needed).
    Add {
        /// Project name or id, or `global` for the global tier.
        project: String,
        /// One line.
        #[arg(long)]
        title: String,
        /// decision, constraint, session or other.
        #[arg(long, default_value = "other")]
        kind: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Project file the record is about; its current version on main is kept
        /// so the record shows as stale once the file changes (repeatable).
        #[arg(long = "about")]
        paths: Vec<String>,
        /// Record this one refines or replaces (repeatable).
        #[arg(long = "derived-from")]
        derived_from: Vec<String>,
        /// Record this one relies on (repeatable).
        #[arg(long = "depends-on")]
        depends_on: Vec<String>,
        /// A room message (msg_…) the record points at (repeatable).
        #[arg(long = "message")]
        messages: Vec<String>,
        /// Keep it out of search (reachable only by id): a pointer to the
        /// `--message`s that hold the text.
        #[arg(long)]
        unindexed: bool,
        /// Body text (at most 2000 characters), or `-` to read it from stdin.
        body: Option<String>,
    },
    /// List records agents wrote that are waiting for you, and accept or reject them.
    Review {
        /// Project name or id, or `global` for the global tier only.
        project: String,
        /// Accept a record: it stays searchable, no longer shown as unreviewed (repeatable).
        #[arg(long)]
        accept: Vec<String>,
        /// Reject a record: it is removed (repeatable).
        #[arg(long)]
        reject: Vec<String>,
    },
    /// Propose abbreviations for memory/aliases.toml from the project's decision
    /// log and change messages (`global`: every project's). Writes
    /// memory/aliases.proposed.toml next to it; never edits aliases.toml.
    SeedAliases {
        /// Project name or id, or `global` for every project.
        project: String,
    },
}

/// The project word that means "the global tier".
pub const GLOBAL: &str = "global";

fn id(s: &str) -> Result<MemoryId> { s.trim().parse().map_err(|_| anyhow!("`{s}` is not a memory record id (mem_…)")) }

fn ids(v: &[String]) -> Result<Vec<MemoryId>> { v.iter().map(|s| id(s)).collect() }

fn message_ids(v: &[String]) -> Result<Vec<MessageId>> {
    v.iter().map(|s| s.trim().parse().map_err(|_| anyhow!("`{s}` is not a message id (msg_…)"))).collect()
}

/// `project` as a scope: a project, or `None` for the global tier. A project
/// that happens to be called `global` wins over the keyword.
async fn scope(c: &Client, project: &str) -> Result<Option<Category>> {
    match resolve_category(c, project).await {
        Ok(cat) => Ok(Some(cat)),
        Err(_) if project.trim().eq_ignore_ascii_case(GLOBAL) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn names(c: &Client, cat: Option<CategoryId>) -> Names { Names::new(&c.agents(cat).await.unwrap_or_default()) }

pub async fn run(ctx: &Ctx, c: &Client, cmd: MemoryCmd) -> Result<i32> {
    match cmd {
        MemoryCmd::Search { project: p, queries, limit, near } => {
            let cat = scope(c, &p).await?;
            let current = near.as_deref().map(id).transpose()?;
            let req = Request::MemorySearch { category: cat.as_ref().map(|c| c.id), queries, limit: limit.clamp(1, 10), current };
            let r = match c.call(req).await? {
                Response::MemoryResults(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&r);
                return Ok(0);
            }
            out(&render_results(&r, &names(c, cat.map(|c| c.id)).await, now_ms()));
        }
        MemoryCmd::Get { project: p, id: i } => {
            let cat = scope(c, &p).await?;
            let i = id(&i)?;
            let r = match c.call(Request::MemoryGet { id: i }).await? {
                Response::MemoryRecord(r) => r,
                other => return Err(unexpected(&other)),
            };
            if r.category.is_some() && r.category != cat.as_ref().map(|c| c.id) {
                return Err(match &cat {
                    Some(cat) => anyhow!("{i:?} belongs to another project, not {}", cat.name),
                    None => anyhow!("{i:?} belongs to a project, not the global tier"),
                });
            }
            if ctx.json {
                out_json(&r);
                return Ok(0);
            }
            out(&render_record(&r, &names(c, r.category).await, now_ms()));
        }
        MemoryCmd::Add { project: p, title, kind, tags, paths, derived_from, depends_on, messages, unindexed, body } => {
            let cat = scope(c, &p).await?;
            let kind: MemoryKind = kind.parse().map_err(|e: String| anyhow!(e))?;
            let body = match body.as_deref() {
                Some("-") => read_stdin(ctx).await?,
                Some(b) => b.to_string(),
                None => String::new(),
            };
            let record = NewMemory {
                category: cat.map(|c| c.id),
                tier: if unindexed { MemoryTier::Unindexed } else { MemoryTier::Searchable },
                kind,
                title,
                body,
                tags,
                paths,
                derived_from: ids(&derived_from)?,
                depends_on: ids(&depends_on)?,
                messages: message_ids(&messages)?,
            };
            let r = match c.call(Request::MemoryWrite { record }).await? {
                Response::MemoryRecord(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&r);
                return Ok(0);
            }
            out(&format!("{} {}\n", green("saved"), bold(&format!("{:?}", r.id))));
        }
        MemoryCmd::Review { project: p, accept, reject } => {
            let cat = scope(c, &p).await?;
            let (accept, reject) = (ids(&accept)?, ids(&reject)?);
            let (n_acc, n_rej) = (accept.len(), reject.len());
            let req = Request::MemoryReview { category: cat.as_ref().map(|c| c.id), accept, reject };
            let waiting = match c.call(req).await? {
                Response::MemoryRecords(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&waiting);
                return Ok(0);
            }
            let mut s = String::new();
            if n_acc > 0 {
                s.push_str(&format!("{} {n_acc}\n", green("accepted")));
            }
            if n_rej > 0 {
                s.push_str(&format!("{} {n_rej}\n", red("rejected")));
            }
            s.push_str(&render_review(&waiting, &names(c, cat.map(|c| c.id)).await, now_ms()));
            out(&s);
        }
        MemoryCmd::SeedAliases { project: p } => {
            let cat = scope(c, &p).await?;
            let (path, entries) = match c.call(Request::MemorySeedAliases { category: cat.map(|c| c.id) }).await? {
                Response::MemoryAliasProposal { path, entries } => (path, entries),
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&serde_json::json!({ "path": path, "entries": entries }));
                return Ok(0);
            }
            if entries == 0 {
                out(&format!("no abbreviations found; the sources are listed in {}\n", path.display()));
            } else {
                out(&format!(
                    "{entries} proposed {} in {}\nNothing is used until you copy entries into aliases.toml next to it.\n",
                    if entries == 1 { "alias" } else { "aliases" },
                    path.display()
                ));
            }
        }
    }
    Ok(0)
}

/// Human rendering of the review queue: one line per record, then its body.
pub fn render_review(v: &[MemoryRecord], names: &Names, now: Millis) -> String {
    if v.is_empty() {
        return dim("nothing waiting for review\n");
    }
    let mut s = format!("{} waiting for review\n", v.len());
    for r in v {
        let scope = if r.category.is_none() { dim(" global") } else { String::new() };
        s.push_str(&format!(
            "{}  {}{scope}  {}\n",
            yellow(&format!("{:?}", r.id)),
            dim(r.kind.as_str()),
            bold(&r.title)
        ));
        let mut meta = vec![names.author_plain(&r.author), ago(r.created_ms, now)];
        if !r.pins.is_empty() {
            meta.push(format!("about {}", r.pins.iter().map(|p| p.path.as_str()).collect::<Vec<_>>().join(", ")));
        }
        s.push_str(&format!("    {}\n", dim(&meta.join(" · "))));
        if !r.body.is_empty() {
            s.push_str(&format!("    {}\n", truncate(&r.body.replace('\n', " "), 200)));
        }
    }
    s.push_str(&dim("accept or reject with --accept <id> / --reject <id>\n"));
    s
}

/// Human rendering of a search: one block per query.
pub fn render_results(r: &MemorySearchResult, names: &Names, now: Millis) -> String {
    let mut s = String::new();
    for w in &r.warnings {
        s.push_str(&format!("{} {w}\n", yellow("warning:")));
    }
    if let Some(h) = &r.hint {
        s.push_str(&dim(&format!("{h}\n")));
    }
    let many = r.groups.len() > 1;
    for g in &r.groups {
        if many || !g.expanded.is_empty() {
            let also = if g.expanded.is_empty() { String::new() } else { dim(&format!(" (also: {})", g.expanded.join("; "))) };
            s.push_str(&format!("{}{also}\n", bold(&g.query)));
        }
        for h in &g.hits {
            let mut flags = Vec::new();
            if h.stale {
                flags.push(red(&format!("stale: {} changed", h.stale_paths.join(", "))));
            }
            if h.needs_review {
                flags.push(yellow("unreviewed"));
            }
            if h.low_confidence {
                flags.push(dim("weak match"));
            }
            let scope = if h.category.is_none() { dim(" global") } else { String::new() };
            s.push_str(&format!(
                "{}  {}{scope}  {}{}\n",
                yellow(&format!("{:?}", h.id)),
                dim(h.kind.as_str()),
                bold(&h.title),
                if flags.is_empty() { String::new() } else { format!("  {}", flags.join(" ")) }
            ));
            if !h.snippet.is_empty() {
                s.push_str(&format!("    {}\n", truncate(&readable(&h.snippet), 200)));
            }
            s.push_str(&format!(
                "    {}\n",
                dim(&format!("{} · {}", names.author_plain(&h.provenance.author), ago(h.provenance.created_ms, now)))
            ));
        }
        if !g.already_seen.is_empty() {
            let ids: Vec<String> = g.already_seen.iter().map(|i| format!("{i:?}")).collect();
            let more = if g.already_seen_omitted > 0 { format!(" and {} more", g.already_seen_omitted) } else { String::new() };
            s.push_str(&dim(&format!("also matches (listed above): {}{more}\n", ids.join(", "))));
        }
        if let Some(h) = &g.hint {
            s.push_str(&dim(&format!("{h}\n")));
        }
        if !g.suggestions.is_empty() {
            s.push_str(&dim(&format!("try: {}\n", g.suggestions.join(", "))));
        }
        if g.hits.is_empty() && g.already_seen.is_empty() && g.hint.is_none() {
            s.push_str(&dim("no matches\n"));
        }
    }
    s
}

/// Human rendering of one record.
pub fn render_record(r: &MemoryRecord, names: &Names, now: Millis) -> String {
    let mut s = format!("{}  {}  {}\n", yellow(&format!("{:?}", r.id)), dim(r.kind.as_str()), bold(&r.title));
    let mut meta = vec![
        if r.category.is_some() { "project".to_string() } else { "global".to_string() },
        names.author_plain(&r.author),
        ago(r.created_ms, now),
    ];
    if let Some(cs) = r.changeset {
        meta.push(format!("change {}", cs.short()));
    }
    if r.tier == MemoryTier::Unindexed {
        meta.push("not searchable".into());
    }
    s.push_str(&dim(&meta.join(" · ")));
    if r.needs_review {
        s.push_str(&format!("  {}", yellow("unreviewed")));
    }
    s.push('\n');
    if !r.tags.is_empty() {
        s.push_str(&format!("tags: {}\n", r.tags.join(", ")));
    }
    for p in &r.pins {
        s.push_str(&format!("about: {} {}\n", p.path, dim(&format!("(version {})", &p.version[..p.version.len().min(12)]))));
    }
    let list = |v: &[MemoryId]| v.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>().join(", ");
    if !r.messages.is_empty() {
        let m: Vec<String> = r.messages.iter().map(|i| format!("{i:?}")).collect();
        s.push_str(&format!("messages: {}
", m.join(", ")));
    }
    if !r.derived_from.is_empty() {
        s.push_str(&format!("derived from: {}\n", list(&r.derived_from)));
    }
    if !r.depends_on.is_empty() {
        s.push_str(&format!("depends on: {}\n", list(&r.depends_on)));
    }
    if !r.body.is_empty() {
        s.push('\n');
        s.push_str(&r.body);
        if !r.body.ends_with('\n') {
            s.push('\n');
        }
    }
    s
}

