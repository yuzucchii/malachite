//! Users touch only porcelain (docs/VCS_GC_PLAN.md §0). This test renders the
//! whole `mlc` help tree and lists every protocol request (its serialized
//! name and its fields), and fails if any of them names a storage internal or
//! looks like a storage-upkeep command.
//!
//! Matching is per word, case-insensitive. Words split at anything that is not
//! a letter or digit and at camelCase humps (so `vcs_gc`, `VcsGc` and
//! `--gc-now` all contain the word `gc`, but `worktree` and `package` do not);
//! plurals and `-ed`/`-ing` forms count.

use clap::CommandFactory;
use mlc_cli::Cli;

/// Plumbing words (constraint 3).
const BANNED: &[&str] = &[
    "epoch",
    "segment",
    "pack",
    "repack",
    "cruft",
    "unreachable",
    "mark",
    "sweep",
    "ref",
    "refs",
    "gc",
    "garbage",
    "object",
    "blob",
    "tree",
];

/// Command (and request) names shaped like storage upkeep.
const GC_SHAPED: &[&str] = &[
    "gc", "fsck", "prune", "repack", "compact", "vacuum", "collect",
];

/// `(text, reason)` pairs that may contain a banned word because they are not
/// about storage and cannot be reworded. Keep empty unless really necessary.
const ALLOW: &[(&str, &str)] = &[];

fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in text.chars() {
        if !c.is_alphanumeric() {
            out.push(std::mem::take(&mut cur));
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            out.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    out.push(cur);
    out.retain(|w| !w.is_empty());
    out
}

fn is_form_of(word: &str, term: &str) -> bool {
    word == term
        || word
            .strip_prefix(term)
            .is_some_and(|rest| matches!(rest, "s" | "es" | "ed" | "ing"))
}

/// Banned words found in `text` (after removing allowlisted snippets).
fn banned_in(text: &str) -> Vec<String> {
    let mut text = text.to_string();
    for (allowed, _) in ALLOW {
        text = text.replace(allowed, " ");
    }
    words(&text)
        .into_iter()
        .filter(|w| BANNED.iter().any(|t| is_form_of(w, t)))
        .collect()
}

/// Every command path of the CLI (`["vcs", "log"]`, …), root first.
fn command_paths(cmd: &clap::Command, prefix: &[String], out: &mut Vec<Vec<String>>) {
    out.push(prefix.to_vec());
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let mut p = prefix.to_vec();
        p.push(sub.get_name().to_string());
        command_paths(sub, &p, out);
    }
}

/// `mlc <path…> --help`, exactly as a person would see it.
fn render_help(path: &[String]) -> String {
    let mut argv = vec!["mlc".to_string()];
    argv.extend(path.iter().cloned());
    argv.push("--help".into());
    match Cli::command().try_get_matches_from(&argv) {
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => e.render().to_string(),
        Err(e) => panic!("`{}` did not print help: {e}", argv.join(" ")),
        Ok(_) => panic!("`{}` did not print help", argv.join(" ")),
    }
}

#[test]
fn word_matching() {
    assert_eq!(banned_in("Run gc now"), ["gc"]);
    assert_eq!(banned_in("vcs_gc VcsGc --gc-now"), ["gc", "gc", "gc"]);
    assert_eq!(
        banned_in("Objects and refs/heads, a TREE"),
        ["objects", "refs", "tree"]
    );
    assert_eq!(
        banned_in("repacked segments marked"),
        ["repacked", "segments", "marked"]
    );
    assert!(
        banned_in("worktree subtrees package marker gcc remark objective references").is_empty()
    );
}

#[test]
fn help_never_names_storage_internals() {
    let mut paths = Vec::new();
    command_paths(&Cli::command(), &[], &mut paths);
    assert!(
        paths.len() > 30,
        "the walk found only {} commands",
        paths.len()
    );
    assert!(paths.iter().any(|p| p == &["vcs", "undo"]), "{paths:?}");

    let mut failures = Vec::new();
    for path in &paths {
        let help = render_help(path);
        let hits = banned_in(&help);
        if !hits.is_empty() {
            failures.push(format!(
                "`mlc {} --help` says {hits:?}:\n{help}",
                path.join(" ")
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "plumbing words in help:\n\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn no_command_looks_like_storage_upkeep() {
    fn walk(cmd: &clap::Command, path: &str, bad: &mut Vec<String>) {
        for sub in cmd.get_subcommands() {
            let here = format!("{path} {}", sub.get_name());
            let names = std::iter::once(sub.get_name()).chain(sub.get_all_aliases());
            for name in names {
                for w in words(name) {
                    if GC_SHAPED.iter().chain(BANNED).any(|t| is_form_of(&w, t)) {
                        bad.push(format!("{here} (name `{name}`)"));
                    }
                }
            }
            for arg in sub.get_arguments() {
                let longs = arg.get_long_and_visible_aliases().unwrap_or_default();
                for name in longs
                    .into_iter()
                    .chain(std::iter::once(arg.get_id().as_str()))
                {
                    for w in words(name) {
                        if GC_SHAPED.iter().chain(BANNED).any(|t| is_form_of(&w, t)) {
                            bad.push(format!("{here} --{name}"));
                        }
                    }
                }
            }
            walk(sub, &here, bad);
        }
    }
    let mut bad = Vec::new();
    walk(&Cli::command(), "mlc", &mut bad);
    assert!(
        bad.is_empty(),
        "storage-upkeep-shaped commands or flags: {bad:?}"
    );
}

/// Serialized names of every `Request` variant, from serde itself: an unknown
/// `op` is rejected with the list of every valid one.
fn request_ops() -> Vec<String> {
    let err = serde_json::from_str::<mlc_protocol::Request>(r#"{"op":"__no_such_request__"}"#)
        .unwrap_err()
        .to_string();
    let list = err
        .split("expected one of")
        .nth(1)
        .unwrap_or_else(|| panic!("unexpected serde error: {err}"));
    list.split(',')
        .map(|s| {
            s.trim()
                .trim_matches(|c: char| c == '`' || c.is_whitespace())
                .split('`')
                .next()
                .unwrap()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Field names of every `Request` variant, from the protocol source.
fn request_fields() -> Vec<String> {
    let src = include_str!("../../mlc-protocol/src/rpc.rs");
    let start = src
        .find("pub enum Request {")
        .expect("Request enum in rpc.rs");
    let body = &src[start + "pub enum Request {".len()..];
    let body = &body[..body.find("\n}").expect("end of the Request enum")];
    let code: String = body
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.starts_with("//") && !l.starts_with("#["))
        .collect::<Vec<_>>()
        .join("\n");
    // `ident:` (not `ident::`) inside a variant's braces.
    let mut fields = Vec::new();
    let mut depth = 0i32;
    let chars: Vec<char> = code.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            c if depth == 1
                && (c.is_alphabetic() || c == '_')
                && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_')) =>
            {
                let s = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let ident: String = chars[s..i].iter().collect();
                let mut j = i;
                while j < chars.len() && chars[j] == ' ' {
                    j += 1;
                }
                if chars.get(j) == Some(&':') && chars.get(j + 1) != Some(&':') {
                    fields.push(ident);
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    fields
}

#[test]
fn no_request_addresses_storage_internals() {
    let ops = request_ops();
    assert!(ops.len() > 40, "only {} requests found: {ops:?}", ops.len());
    for expected in [
        "hello",
        "vcs_undo",
        "deleted_branches",
        "recover_branch",
        "export_git",
    ] {
        assert!(
            ops.iter().any(|o| o == expected),
            "`{expected}` missing from {ops:?}"
        );
    }
    let fields = request_fields();
    for expected in ["protocol_version", "category", "branch", "name"] {
        assert!(
            fields.iter().any(|f| f == expected),
            "field `{expected}` missing from {fields:?}"
        );
    }

    let mut bad = Vec::new();
    for op in &ops {
        for w in words(op) {
            if GC_SHAPED.iter().chain(BANNED).any(|t| is_form_of(&w, t)) {
                bad.push(format!("request `{op}`"));
            }
        }
    }
    for f in &fields {
        if !banned_in(f).is_empty() {
            bad.push(format!("field `{f}`"));
        }
    }
    assert!(bad.is_empty(), "plumbing in the protocol: {bad:?}");
}
