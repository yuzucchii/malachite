//! A project on a hub: `mlc login <address>`, `mlc cat clone`, `mlc vcs remote|push|pull` (docs/specs/remotes.md).
//!
//! The daemon talks to the hub. Signing is done here, by the person's own `ssh-keygen` or `gpg`: those know their keys,
//! and may ask for a passphrase on the terminal.

use crate::commands::{Ctx, branches, read_stdin, vcs};
use crate::format::tilde;
use crate::merge::session::Key;
use crate::merge::tty::{Input, Keys, Raw};
use crate::merge::{self, MergeArgs};
use crate::room::{Directory, find_category, resolve_category, unexpected};
use crate::style::*;
use crate::watch::need;
use crate::{out_json, outln};
use anyhow::{Context, Result, anyhow, bail, ensure};
use build::caps::HUB_V1;
use mlc_client::{Client, ClientError};
use mlc_protocol::subzero::{LifetimeKind, ProcOwner, tag_env_here};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Setting with the key that signs what is pushed: the file of an SSH key, or the id of a gpg key.
pub const SIGNING_KEY: &str = "vcs.signing_key";

/// Is this the address of a hub, not the name of a provider?
pub fn is_address(s: &str) -> bool { s.contains("://") }

/// Keep an access token for the hub at `url`: `None` asks for it, an empty one is forgotten.
pub async fn login(ctx: &Ctx, c: &Client, url: &str, token: Option<String>) -> Result<i32> {
    need(c, HUB_V1)?;
    let token = match token {
        Some(t) if t == "-" => read_stdin(ctx).await?,
        Some(t) => t,
        None => ask_token(ctx, url).await?,
    };
    let signed_in = !token.trim().is_empty();
    c.call_ok(Request::HubLogin { url: url.into(), token }).await?;
    if ctx.json {
        out_json(&json!({ "hub": url, "signed_in": signed_in }));
    } else if signed_in {
        outln(&format!("the access token for {url} is stored (the first push or pull shows whether it is valid)"));
    } else {
        outln(&format!("signed out of {url}"));
    }
    Ok(0)
}

/// What a person types or pastes is not shown. Without a terminal it is all of stdin.
async fn ask_token(ctx: &Ctx, url: &str) -> Result<String> {
    let token = if std::io::stdin().is_terminal() {
        let _waiting = ctx.clock.pause();
        let typed = tokio::time::timeout(ctx.clock.idle(), hidden_line(&format!("Access token for {url}: "))).await;
        eprintln!();
        typed.unwrap_or(Ok(String::new()))?
    } else {
        read_stdin(ctx).await?
    };
    ensure!(!token.trim().is_empty(), "no access token given");
    Ok(token)
}

/// Empty if the person gave up. It asks once nothing is shown any more: a pasted token may come at once.
async fn hidden_line(ask: &str) -> Result<String> {
    let (_raw, mut keys, mut line) = (Raw::enter(false)?, Keys::new()?, String::new());
    eprint!("{ask}");
    loop {
        match keys.next().await {
            Input::Key(Key::Char(c)) => line.push(c),
            Input::Key(Key::Backspace) => drop(line.pop()),
            Input::Key(Key::Enter) => return Ok(line),
            Input::Key(Key::Quit) | Input::End => return Ok(String::new()),
            _ => {}
        }
    }
}

pub async fn clone(ctx: &Ctx, c: &Client, url: &str, directory: Option<PathBuf>) -> Result<i32> {
    need(c, HUB_V1)?;
    let root = std::path::absolute(directory.unwrap_or_else(|| project_name(url).into()))?;
    eprintln!("{}", dim(&format!("cloning into {}…", tilde(&root))));
    let r = c.call(Request::CloneCategory { url: url.into(), root }).await?;
    let Response::Category(cat) = r else { return Err(unexpected(&r)) };
    if ctx.json {
        out_json(&cat);
        return Ok(0);
    }
    outln(&format!("cloned project {} ({}) into {}", bold(&cat.name), dim(&format!("cat_{}", cat.id)), tilde(&cat.root)));
    if branches(c, cat.id).await.is_ok_and(|all| all.iter().all(|b| b.head == ChangesetId::NULL)) {
        outln("It is empty: nobody has pushed anything yet.");
    }
    outln(&dim(&format!("The directory is a git repository. What you commit there goes to main by itself, and to the hub with: mlc vcs push {}", vcs::word(&cat.name))));
    Ok(0)
}

/// What the project at `url` is called, also if that is the address of a page in it.
fn project_name(url: &str) -> &str {
    let address = url.split(['?', '#']).next().unwrap_or_default();
    address.split('/').filter(|part| !part.is_empty()).take(4).last().unwrap_or(".")
}

pub async fn remote(ctx: &Ctx, c: &Client, project: &str, url: Option<String>) -> Result<i32> {
    need(c, HUB_V1)?;
    let cat = resolve_category(c, project).await?;
    match c.call(Request::Remote { category: cat.id, url }).await? {
        Response::Remote(url) if ctx.json => out_json(&url),
        Response::Remote(Some(url)) => outln(&url),
        Response::Remote(None) => outln(&dim(&format!("{} is not on a hub", cat.name))),
        other => return Err(unexpected(&other)),
    }
    Ok(0)
}

/// The project named; else the one the current directory belongs to.
async fn project_or_here(c: &Client, named: Option<&str>) -> Result<Category> {
    let cats = c.categories().await?;
    if let Some(name) = named {
        return Ok(find_category(&cats, name)?.clone());
    }
    let here = std::env::current_dir().ok().and_then(|dir| vcs::project_of(&cats, &dir));
    here.ok_or_else(|| anyhow!("this directory is not inside a project; name one (see `mlc ls`)"))
}

pub async fn push(ctx: &Ctx, c: &Client, project: Option<String>, branch: String, force: bool) -> Result<i32> {
    need(c, HUB_V1)?;
    let cat = project_or_here(c, project.as_deref()).await?;
    // What was committed with git a moment ago comes along.
    if branch == "main"
        && let Ok(Response::GitSynced(GitSync { waits: Some(why), .. })) = c.call(Request::SyncGit { category: cat.id, follow: None }).await
    {
        eprintln!("{}", yellow(&why));
    }
    let found = branches(c, cat.id).await?.into_iter().find(|b| b.name == branch);
    let changeset = found.ok_or_else(|| anyhow!("{} has no branch `{branch}`", cat.name))?.head;
    ensure!(changeset != ChangesetId::NULL, "`{branch}` is empty: there is nothing to push");
    let key = match c.call(Request::GetSetting { key: SIGNING_KEY.into() }).await? {
        Response::Setting(key) => signing_key(key)?,
        other => return Err(unexpected(&other)),
    };
    let signature = match key.clone() {
        Some(key) => Some(ctx.clock.prompt(move || sign(&key, &changeset)).await??), // it may ask for a passphrase
        None => None,
    };
    let r = c.call(Request::Push { category: cat.id, branch: branch.clone(), changeset, force, signature }).await;
    let r = r.map_err(|e| with_ways_out(e, &cat.name, &branch))?;
    let Response::Pushed { old, new, changes, dropped, unverified } = r else { return Err(unexpected(&r)) };
    if ctx.json {
        out_json(&r);
        return Ok(i32::from(unverified));
    }
    outln(&pushed(&branch, old, new, changes, dropped, key.is_some() && !unverified));
    if let Some(key) = key.filter(|_| unverified) {
        outln(&yellow(&format!("The hub did not accept the signature. Add the public key of {key} to your account there and push again.")));
    }
    Ok(i32::from(unverified))
}

fn pushed(branch: &str, old: ChangesetId, new: ChangesetId, changes: u32, dropped: bool, is_signed: bool) -> String {
    let (branch, id) = (bold(branch), yellow(&new.short()));
    if old == new {
        return if is_signed { format!("signed {branch} → {id}") } else { format!("nothing to push: the hub has all of {branch}") };
    }
    let signed = if is_signed { "signed, " } else { "" };
    let sent = if changes > 0 { plural(changes as usize, "change") } else { "the hub had the changes already".into() };
    let dropped = if dropped { ", dropped what only the hub had" } else { "" };
    format!("pushed {branch} → {id} ({signed}{sent}){dropped}")
}

pub async fn pull(ctx: &Ctx, c: &Client, project: Option<String>, branch: String, force: bool) -> Result<i32> {
    need(c, HUB_V1)?;
    let cat = project_or_here(c, project.as_deref()).await?;
    let r = c.call(Request::Pull { category: cat.id, branch: branch.clone(), force }).await;
    let r = r.map_err(|e| with_ways_out(e, &cat.name, &branch))?;
    if ctx.json {
        out_json(&r);
    }
    let Response::Pulled { old, new, changes, dropped, merge, .. } = r else { return Err(unexpected(&r)) };
    if ctx.json {
        return Ok(if merge.is_some() { 2 } else { 0 });
    }
    if merge.is_some() {
        // Both changed the same files. That is a merge like any other, and is settled like one.
        return merge::run(ctx, c, MergeArgs { what: merge, project, ..Default::default() }).await;
    }
    outln(&pulled(&branch, old, new, changes, dropped));
    if branch == "main"
        && old != new
        && let Some(line) = vcs::in_git(c, &cat).await
    {
        outln(&line);
    }
    Ok(0)
}

fn pulled(branch: &str, old: ChangesetId, new: ChangesetId, changes: u32, dropped: u32) -> String {
    let branch = bold(branch);
    if old == new {
        return format!("nothing to pull: {branch} has all of the hub's changes");
    }
    let got = if changes > 0 { format!(" ({})", plural(changes as usize, "change")) } else { String::new() };
    let lost = if dropped > 0 { format!(", dropped {} that only yours had", plural(dropped as usize, "change")) } else { String::new() };
    format!("pulled {branch} → {}{got}{lost}", yellow(&new.short()))
}

/// `e`, and what to do if the hub has dropped history that ours still has. Whole commands: without the branch they would
/// drop something of `main`.
fn with_ways_out(e: ClientError, project: &str, branch: &str) -> anyhow::Error {
    let ClientError::Rpc(RpcError { code: ErrorCode::Dropped, message }) = &e else { return e.into() };
    let way = |op: &str| format!("mlc vcs {op} {} --branch {} --force", vcs::word(project), vcs::word(branch));
    anyhow!("{message}.\nTake the hub's version and drop what only yours has: {}\nPut yours there and drop what only the hub has:      {}", way("pull"), way("push"))
}

fn signing_key(setting: Option<Value>) -> Result<Option<String>> {
    match setting {
        None => Ok(None),
        Some(Value::String(key)) => Ok(Some(key).filter(|key| !key.is_empty())),
        Some(_) => bail!("the setting {SIGNING_KEY} has to be the file of an SSH key or the id of a gpg key"),
    }
}

fn sign(key: &str, changeset: &ChangesetId) -> Result<Signature> {
    let (format, program, hint) = if key.contains('/') {
        (SignatureFormat::Ssh, "ssh-keygen", "")
    } else {
        (SignatureFormat::Openpgp, "gpg", " (an SSH key needs its path, e.g. ~/.ssh/id_ed25519)")
    };
    let mut cmd = Command::new(program);
    match format {
        SignatureFormat::Ssh => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let file = key.strip_prefix("~/").zip(home).map_or_else(|| key.into(), |(rest, home)| home.join(rest));
            cmd.args(["-q", "-Y", "sign", "-n", "malachite", "-f"]).arg(file);
        }
        SignatureFormat::Openpgp => drop(cmd.args(["--detach-sign", "--armor", "--local-user", key])),
    }
    cmd.envs(tag_env_here(&ProcOwner::Cli, LifetimeKind::Unbounded, None, Some("mlc vcs push: sign")));
    let start = || format!("cannot start {program} to sign with {key}{hint}, so nothing was pushed");
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().with_context(start)?;
    // If it gave up early its exit status says so.
    let _ = child.stdin.take().map(|mut stdin| stdin.write_all(format!("malachite-changeset {changeset}\n").as_bytes()));
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "{program} could not sign with {key}{hint}, so nothing was pushed (see `mlc setting {SIGNING_KEY}`)");
    Ok(Signature { format, signature: String::from_utf8(output.stdout)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_is_named_after_its_project() {
        for url in ["https://h/ann/app", "https://h/ann/app/", "https://h/ann/app?x/y#z/w", "https://h/ann/app/pulls/3", "https://h//ann/app/tree/main/src"] {
            assert_eq!(project_name(url), "app", "{url}");
        }
        assert_eq!(["https://h", ""].map(project_name), ["h", "."]);
    }

    #[test]
    fn an_ssh_key_signs_what_the_hub_verifies() {
        let t = tempfile::tempdir().unwrap();
        let file = |name: &str| t.path().join(name).to_str().unwrap().to_string();
        let run = |args: &[&str], stdin: &str| {
            let mut c = Command::new("ssh-keygen").args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
            c.wait().unwrap().success()
        };
        assert!(run(&["-q", "-t", "ed25519", "-N", "", "-f", &file("key")], ""));
        let id = ChangesetId([7; 32]);
        let s = sign(&file("key"), &id).unwrap();
        assert_eq!(serde_json::to_value(s.format).unwrap(), "ssh");
        std::fs::write(file("sig"), s.signature).unwrap();
        std::fs::write(file("allowed"), format!("me {}", std::fs::read_to_string(file("key.pub")).unwrap())).unwrap();
        let verify = |text: &str| run(&["-Y", "verify", "-f", &file("allowed"), "-I", "me", "-n", "malachite", "-s", &file("sig")], text);
        assert!(verify(&format!("malachite-changeset {}\n", "07".repeat(32))));
        assert!(!verify(&format!("malachite-changeset {}\n", "08".repeat(32))));
        assert!(sign(&file("no-key"), &id).unwrap_err().to_string().contains("nothing was pushed"));
    }
}
