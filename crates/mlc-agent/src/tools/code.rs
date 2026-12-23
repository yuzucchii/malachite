//! `run_code`: a short program in Python, Node or another language, kept in the agent's scratchpad and run like a
//! `bash` command (same policy, same sandbox).
//!
//! Agents that pasted programs into `bash` (`python -c`, here-docs, `eval`) stopped at an approval nearly every
//! time, because the policy cannot read such a command. Here the program is a file and the command that runs it is
//! written out, which the policy can judge. Nothing is allowed that `write_file` and `bash` would not allow.
//!
//! The scratchpad is `.scratch/code/` in the agent's working copy. It ignores itself (its own `.gitignore`), so no
//! commit records it, and the daemon empties it when the task ends.

use super::*;

pub(crate) const RUN_CODE: &str = "run_code";
/// The scratchpad, relative to the workspace.
pub const SCRATCH_DIR: &str = ".scratch";
pub const SCRATCH_CODE_DIR: &str = ".scratch/code";
const MAX_CODE_BYTES: usize = 400 * 1024;
const IGNORE_ALL: &str = "# Malachite's scratchpad: never committed\n*\n";

struct Lang {
    name: &'static str,
    ext: &'static str,
    /// Program and fixed arguments before the script.
    run: &'static [&'static str],
    /// How the file name of another interpreter for this language may start.
    interpreters: &'static [&'static str],
}

const LANGS: &[Lang] = &[
    Lang { name: "python", ext: "py", run: &["python3"], interpreters: &["python", "pypy"] },
    Lang { name: "node", ext: "mjs", run: &["node"], interpreters: &["node"] },
    Lang { name: "ruby", ext: "rb", run: &["ruby"], interpreters: &["ruby"] },
    Lang { name: "perl", ext: "pl", run: &["perl"], interpreters: &["perl"] },
    Lang { name: "php", ext: "php", run: &["php"], interpreters: &["php"] },
    Lang { name: "lua", ext: "lua", run: &["lua"], interpreters: &["lua"] },
    Lang { name: "swift", ext: "swift", run: &["swift"], interpreters: &["swift"] },
    Lang { name: "go", ext: "go", run: &["go", "run"], interpreters: &["go"] },
];

fn lang(name: &str) -> Result<&'static Lang, String> {
    let n = name.trim().to_ascii_lowercase();
    let n = match n.as_str() {
        "py" | "python3" => "python",
        "js" | "javascript" | "nodejs" | "mjs" => "node",
        other => other,
    };
    LANGS.iter().find(|l| l.name == n).ok_or_else(|| {
        let known: Vec<&str> = LANGS.iter().map(|l| l.name).collect();
        format!("`{name}` is not a language of run_code ({}). For shell commands use your shell tool.", known.join(", "))
    })
}

pub(super) fn def_run_code() -> ToolDef {
    let langs: Vec<&str> = LANGS.iter().map(|l| l.name).collect();
    def(RUN_CODE,
        "Run a program in Python, Node or another language: give the code, it is saved in your scratchpad and run in your workspace, sandboxed. Use this for every script instead of `python -c`, here-docs or script files run through the shell: those wait for the user's approval. The result names the saved file; pass it as `file` to run it again with other `args`. Python uses the workspace's `.venv` when there is one. Write pictures and other temporary results to `.scratch/`.",
        obj(json!({
            "title": {"type": "string", "description": "What it does, in a few words. Shown to the user."},
            "language": {"type": "string", "enum": langs},
            "code": {"type": "string", "description": "The complete program."},
            "file": {"type": "string", "description": "Instead of `code`: a script that exists already."},
            "args": {"type": "array", "items": {"type": "string"}, "description": "Arguments for the program."},
            "interpreter": {"type": "string", "description": "Another interpreter of this language, for example the full path of a venv's bin/python."},
            "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_S, "description": "Timeout in seconds. Default 120."}
        }), &["title", "language"]))
}

/// One shell word that means exactly `s`.
fn quote(s: &str) -> String {
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./=:,+@%".contains(c)) && !s.starts_with('=');
    if plain { s.to_string() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

/// A name that is the same for the same program, so running it twice leaves one file.
fn file_name(l: &Lang, code: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for b in code.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:010x}.{}", h & 0xff_ffff_ffff, l.ext)
}

/// The program that runs the script: the one asked for, the workspace's venv for Python, else the usual one.
async fn interpreter(env: &dyn AgentEnv, ctx: &AgentCtx, l: &Lang, asked: Option<&str>) -> Result<Vec<String>, String> {
    let mut run: Vec<String> = l.run.iter().map(|s| s.to_string()).collect();
    if let Some(p) = asked.map(str::trim).filter(|p| !p.is_empty()) {
        let base = p.rsplit('/').next().unwrap_or(p);
        if !l.interpreters.iter().any(|i| base.starts_with(i)) || p.contains(['\n', '\0', '$', '`']) {
            return Err(format!("`{p}` is not an interpreter for {}: give the path of the program itself, written out", l.name));
        }
        run[0] = p.to_string();
    } else if l.name == "python" && env.fs_size(ctx, &ctx.workdir.join(".venv/bin/python")).await.is_some() {
        run[0] = ".venv/bin/python".into();
    }
    Ok(run)
}

pub(super) async fn run_code(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, mut ui: Option<&mut dyn PermissionUi>) -> TResult {
    let l = lang(s_arg(input, "language")?)?;
    let code = opt_s(input, "code").filter(|c| !c.trim().is_empty());
    let file = opt_s(input, "file").map(str::trim).filter(|f| !f.is_empty());
    let script = match (code, file) {
        (Some(_), Some(_)) => return Err("give either `code` or `file`, not both".into()),
        (None, None) => return Err("give the program as `code`, or the `file` of a saved one".into()),
        (Some(c), None) if c.len() > MAX_CODE_BYTES => return Err(format!("the program is larger than {} KB: put its data into files", MAX_CODE_BYTES / 1024)),
        (Some(c), None) => format!("{SCRATCH_CODE_DIR}/{}", file_name(l, c)),
        (None, Some(f)) => {
            let r = resolve_path(&ctx.workdir, f)?;
            r.rel.ok_or_else(|| format!("`{f}` is outside your workspace"))?
        }
    };
    // A path that starts with `-` would be read as an option.
    let word = if script.starts_with('-') { format!("./{script}") } else { script.clone() };
    let mut words = interpreter(env, ctx, l, opt_s(input, "interpreter")).await?;
    words.push(word);
    match input.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) => words.extend(a.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))),
        Some(_) => return Err("`args` is a list of strings".into()),
    }
    let command = words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");

    // The policy judges the command as it would in `bash`; a question shows the program, not only its file name.
    let cwd = ctx.workdir.clone();
    let decision = env.check_command_in(ctx, &cwd, &command).await;
    authorize(env, ctx, decision, PermissionSubject::Tool { name: RUN_CODE.into(), input: input.clone() }, reborrow(&mut ui)).await?;
    if let Some(code) = code {
        save(env, ctx, &script, code, ui).await?;
    }
    // Else Python leaves a `__pycache__` in the project for every module it reads.
    let command = if l.name == "python" { format!("PYTHONDONTWRITEBYTECODE=1 {command}") } else { command };
    let mut run = execute(env, ctx, command, cwd, timeout_of(input)).await?;
    run.output.output.push_str(&format!("\n[script: {script}]"));
    Ok(run)
}

/// Write the program into the scratchpad, which ignores itself.
async fn save(env: &dyn AgentEnv, ctx: &AgentCtx, script: &str, code: &str, mut ui: Option<&mut dyn PermissionUi>) -> Result<(), String> {
    let new_pad = !tokio::fs::try_exists(ctx.workdir.join(SCRATCH_DIR)).await.unwrap_or(true);
    let mut files = vec![(format!("{SCRATCH_CODE_DIR}/.gitignore"), IGNORE_ALL)];
    if new_pad {
        files.push((format!("{SCRATCH_DIR}/.gitignore"), IGNORE_ALL));
    }
    files.push((script.to_string(), code));
    for (rel, text) in files {
        let abs = ctx.workdir.join(&rel);
        // Asks when the scratchpad is a link that leads out of the workspace.
        let decision = env.check_write(ctx, &abs).await;
        let path = crate::env::fs::real_path(&abs);
        authorize(env, ctx, decision, PermissionSubject::WriteOutside { path }, reborrow(&mut ui)).await?;
        env.fs_write(ctx, &abs, text.as_bytes()).await.map_err(|e| format!("{e:#}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_quoted_so_that_the_shell_changes_nothing() {
        assert_eq!(quote("a.py"), "a.py");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("/a b/bin/python"), "'/a b/bin/python'");
        assert_eq!(quote("$(ls) `x` it's"), "'$(ls) `x` it'\\''s'");
        for s in ["~/x", "a*b", "a;b", "#a", "{a,b}", "a\nb", "!x"] {
            assert!(quote(s).starts_with('\''), "{s}");
        }
    }

    #[test]
    fn one_program_has_one_file_and_languages_have_nicknames() {
        let py = lang("Python3").unwrap();
        assert_eq!(file_name(py, "print(1)"), file_name(py, "print(1)"));
        assert_ne!(file_name(py, "print(1)"), file_name(py, "print(2)"));
        assert!(file_name(py, "").ends_with(".py"));
        assert_eq!(lang("javascript").unwrap().name, "node");
        assert!(lang("bash").err().unwrap().contains("shell tool"));
    }
}
