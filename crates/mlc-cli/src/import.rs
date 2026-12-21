//! `mlc import t3 <statev2.sqlite>`: T3 Code's history into Malachite (`Request::ImportT3`, `mlc_protocol::history`).
//!
//! The path is made absolute here and read by mlcd, so it must be one mlcd can open. `--map FROM=TO` rewrites T3's
//! project roots (T3 on Windows, mlcd on Linux); `--dry-run` shows the plan without writing anything. An mlcd without
//! `import.t3` is told it is too old before anything is sent.

use crate::cli::ImportCmd;
use crate::commands::Ctx;
use crate::room::unexpected;
use crate::style::{bold, dim, green, yellow};
use crate::{out_json, outln};
use anyhow::{Result, anyhow};
use mlc_client::Client;
use mlc_protocol::build::caps::IMPORT_T3;
use mlc_protocol::history::T3ImportReport;
use mlc_protocol::rpc::{Request, Response};

pub async fn run(ctx: &Ctx, c: &Client, cmd: ImportCmd) -> Result<i32> {
    match cmd {
        ImportCmd::T3 { db, map, create_projects, only, dry_run } => {
            if !c.daemon_build().is_some_and(|b| b.provides(IMPORT_T3)) {
                return Err(anyhow!(
                    "mlcd is too old to import from T3 (it lacks {IMPORT_T3}): update Malachite, or restart mlcd so it runs the current build (`mlc daemon --restart`)"
                ));
            }
            let source = std::path::absolute(&db)?;
            let r = match c.call(Request::ImportT3 { source, path_map: map, create_projects, only, dry_run }).await? {
                Response::T3Imported(r) => r,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&r);
            } else {
                render(&r);
            }
            Ok(0)
        }
    }
}

fn render(r: &T3ImportReport) {
    for p in &r.projects {
        let root = p.root.as_ref().map_or_else(|| p.source_root.clone(), |r| r.display().to_string());
        match &p.skipped {
            Some(why) => outln(&format!("{} {}  {}", yellow("–"), bold(&p.title), dim(&format!("{root}: {why}")))),
            None => {
                let mut line = format!("{} {}  {} threads · {} messages", green("✓"), bold(&p.title), p.threads, p.messages);
                if p.already > 0 {
                    line.push_str(&dim(&format!(" · {} already imported", p.already)));
                }
                if p.created {
                    line.push_str(&dim(" · new project"));
                }
                outln(&line);
            }
        }
    }
    let verb = if r.dry_run { "Would import" } else { "Imported" };
    outln(&format!("{verb} {} threads and {} messages into #t3 forums.", r.threads(), r.messages()));
    if r.dry_run {
        outln(&dim("Nothing was written (--dry-run)."));
    }
}
