//! `mlc memory …`: search, read, write and review project memory
//! (docs/specs/memory-retrieval.md). Memory is per project plus a global tier;
//! a search covers one project and the global tier.

use crate::commands::{Ctx, read_stdin};
use crate::format::{Names, ago, truncate};
use crate::room::{Directory, resolve_category, unexpected};
use crate::style::*;
use crate::{out, out_json};
use anyhow::{Result, anyhow};
use clap::Subcommand;
use mlc_client::Client;
use mlc_protocol::*;

#[derive(Subcommand, Debug)]
pub enum MemoryCmd {
    /// Search a project's memory and the global tier (at most 10 hits per query).
    Search {
        /// Project to search (default: the global tier only).
        #[arg(short, long)]
        project: Option<String>,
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
    Show { id: String },
    /// Write a record (as you: no review needed).
    Add {
        /// Project the record belongs to (default: the global tier).
        #[arg(short, long)]
        project: Option<String>,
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
        /// Keep it out of search (reachable only by id); allows long text.
        #[arg(long)]
        unindexed: bool,
        /// Body text, or `-` to read it from stdin.
        body: Option<String>,
    },
    /// Accept a record an agent wrote (clears its "unreviewed" flag).
    Review { id: String },
    /// Propose abbreviations for memory/aliases.toml from the decision log and
    /// change messages. Writes memory/aliases.proposed.toml; never edits aliases.toml.
    SeedAliases {
        /// Use this project's sources (default: every project).
        #[arg(short, long)]
        project: Option<String>,
    },
}

fn id(s: &str) -> Result<MemoryId> { s.trim().parse().map_err(|_| anyhow!("`{s}` is not a memory record id (mem_…)")) }

fn ids(v: &[String]) -> Result<Vec<MemoryId>> { v.iter().map(|s| id(s)).collect() }

async fn project(c: &Client, p: &Option<String>) -> Result<Option<Category>> {
    Ok(match p {
        Some(p) => Some(resolve_category(c, p).await?),
        None => None,
    })
}

async fn names(c: &Client, cat: Option<CategoryId>) -> Names { Names::new(&c.agents(cat).await.unwrap_or_default()) }

pub async fn run(ctx: &Ctx, c: &Client, cmd: MemoryCmd) -> Result<i32> {
    match cmd {
        MemoryCmd::Search { project: p, queries, limit, near } => {
            let cat = project(c, &p).await?;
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
        MemoryCmd::Show { id: i } => {
            let r = match c.call(Request::MemoryGet { id: id(&i)? }).await? {
                Response::MemoryRecord(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&r);
                return Ok(0);
            }
            out(&render_record(&r, &names(c, r.category).await, now_ms()));
        }
        MemoryCmd::Add { project: p, title, kind, tags, paths, derived_from, depends_on, unindexed, body } => {
            let cat = project(c, &p).await?;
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
        MemoryCmd::Review { id: i } => {
            let r = match c.call(Request::MemoryReview { id: id(&i)? }).await? {
                Response::MemoryRecord(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&r);
                return Ok(0);
            }
            out(&format!("{} {:?} {}\n", green("reviewed"), r.id, r.title));
        }
        MemoryCmd::SeedAliases { project: p } => {
            let cat = project(c, &p).await?;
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
                s.push_str(&format!("    {}\n", truncate(&h.snippet, 200)));
            }
            s.push_str(&format!(
                "    {}\n",
                dim(&format!("{} · {}", names.author_plain(&h.provenance.author), ago(h.provenance.created_ms, now)))
            ));
        }
        if let Some(h) = &g.hint {
            s.push_str(&dim(&format!("{h}\n")));
        }
        if !g.suggestions.is_empty() {
            s.push_str(&dim(&format!("try: {}\n", g.suggestions.join(", "))));
        }
        if g.hits.is_empty() && g.hint.is_none() {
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

