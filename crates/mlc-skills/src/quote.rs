//! Building the one command line `skill_run` hands to the sandbox (docs/specs/skills.md section 9.3).
//!
//! The model and the owner type arguments as text. They are split with shell-style quotes only
//! (`mlc_protocol::skills::split_args`, nothing is expanded) and every element, the script path included, is
//! wrapped in single quotes by one function, so no element can be read as anything but a literal word.

use mlc_protocol::skills::split_args;

/// Single-quote `s` for a POSIX shell: `'` becomes `'\''`. Rejects NUL (a shell word cannot hold one).
pub fn shell_quote(s: &str) -> Result<String, String> {
    if s.contains('\0') {
        return Err("a NUL character cannot be passed as an argument".into());
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Interpreters a skill script may run under. Anything else is refused.
pub const INTERPRETERS: &[&str] = &["/bin/bash", "/bin/sh", "/bin/zsh", "python3", "node", "ruby", "perl"];

/// The interpreter for a script, by extension (`.sh .bash` -> `/bin/bash`, `.zsh` -> `/bin/zsh`, `.py` -> `python3`,
/// `.js .mjs` -> `node`, `.rb` -> `ruby`, `.pl` -> `perl`) or by an allowed shebang (`bash sh zsh python python3 node
/// ruby perl`, directly or through `/usr/bin/env`). `first_line` is the file's first line when it has one.
pub fn interpreter_for(path: &str, first_line: Option<&str>) -> Result<&'static str, String> {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let by_ext = match ext.as_str() {
        "sh" | "bash" => Some("/bin/bash"),
        "zsh" => Some("/bin/zsh"),
        "py" => Some("python3"),
        "js" | "mjs" => Some("node"),
        "rb" => Some("ruby"),
        "pl" => Some("perl"),
        _ => None,
    };
    if let Some(i) = by_ext {
        return Ok(i);
    }
    let line = first_line.unwrap_or("").trim_end();
    let Some(sb) = line.strip_prefix("#!") else {
        return Err(format!("`{path}` has no known extension and no shebang; supported: .sh .bash .zsh .py .js .mjs .rb .pl"));
    };
    let mut words = sb.split_whitespace();
    let prog = words.next().unwrap_or("");
    let base = prog.rsplit('/').next().unwrap_or("");
    let name = if base == "env" {
        let mut w = words;
        // `env -S` and options are refused: only `env <interpreter>`
        match w.next() {
            Some(n) if !n.starts_with('-') && !n.contains('=') => n.to_string(),
            _ => return Err("this shebang uses `env` with options; only `#!/usr/bin/env <interpreter>` is accepted".into()),
        }
    } else {
        base.to_string()
    };
    let name = name.rsplit('/').next().unwrap_or("").to_string();
    Ok(match name.as_str() {
        "bash" => "/bin/bash",
        "sh" => "/bin/sh",
        "zsh" => "/bin/zsh",
        "python" | "python3" => "python3",
        "node" => "node",
        "ruby" => "ruby",
        "perl" => "perl",
        other => return Err(format!("the shebang interpreter `{}` is not allowed (bash, sh, zsh, python3, node, ruby, perl)", crate::text::clean_line(other, 30))),
    })
}

/// `<interpreter> '<script>' 'arg1' …` from an interpreter of [`INTERPRETERS`], the absolute script path and the
/// already split arguments.
pub fn script_command_line(interpreter: &str, script_abs: &str, args: &[String]) -> Result<String, String> {
    if !INTERPRETERS.contains(&interpreter) {
        return Err(format!("`{interpreter}` is not an allowed interpreter"));
    }
    if !script_abs.starts_with('/') {
        return Err("the script path must be absolute".into());
    }
    let mut line = format!("{interpreter} {}", shell_quote(script_abs)?);
    for a in args {
        line.push(' ');
        line.push_str(&shell_quote(a)?);
    }
    Ok(line)
}

/// Split the typed argument string (`split_args`: quotes only, nothing expanded) and build the command line.
pub fn command_line_from_text(interpreter: &str, script_abs: &str, args_text: &str) -> Result<String, String> {
    let args = split_args(args_text)?;
    script_command_line(interpreter, script_abs, &args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `sh` would make of the line: run it through the real shell and print the argv, one element per line.
    fn argv_via_sh(line: &str) -> Vec<String> {
        // replace the interpreter with printf so nothing of the skill runs
        let rest = line.split_once(' ').unwrap().1;
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(format!("printf '%s\\0' {rest}")).output().unwrap();
        assert!(out.status.success(), "{line}");
        let mut v: Vec<String> = String::from_utf8(out.stdout).unwrap().split('\0').map(str::to_string).collect();
        v.pop();
        v
    }

    #[test]
    fn quoting_survives_a_real_shell() {
        let nasty = ["plain", "it's", "a b", "$(id)", "`id`", "x;y", "a\nb", "-rf", "$HOME", "*", "\"q\"", "back\\slash", "end'", "'start", "''"];
        let args: Vec<String> = nasty.iter().map(|s| s.to_string()).collect();
        let line = script_command_line("/bin/bash", "/data/skills/a/x y/it's.sh", &args).unwrap();
        let got = argv_via_sh(&line);
        let mut want = vec!["/data/skills/a/x y/it's.sh".to_string()];
        want.extend(args);
        assert_eq!(got, want);
    }

    #[test]
    fn nul_and_bad_interpreter_and_relative_path_are_refused() {
        assert!(shell_quote("a\0b").is_err());
        assert!(script_command_line("/bin/bash", "/x", &["a\0".into()]).is_err());
        assert!(script_command_line("/usr/bin/curl", "/x", &[]).is_err());
        assert!(script_command_line("bash", "rel.sh", &[]).is_err());
        assert!(script_command_line("/bin/bash; id", "/x", &[]).is_err());
    }

    #[test]
    fn typed_text_is_split_without_expansion() {
        let l = command_line_from_text("python3", "/s/a.py", r#"report.pdf "two words" $(id) ;rm"#).unwrap();
        assert_eq!(l, r#"python3 '/s/a.py' 'report.pdf' 'two words' '$(id)' ';rm'"#);
        assert!(command_line_from_text("python3", "/s/a.py", "\"open").is_err());
        assert_eq!(command_line_from_text("python3", "/s/a.py", "").unwrap(), "python3 '/s/a.py'");
    }

    #[test]
    fn interpreters() {
        assert_eq!(interpreter_for("scripts/a.sh", None).unwrap(), "/bin/bash");
        assert_eq!(interpreter_for("a.BASH", None).unwrap(), "/bin/bash");
        assert_eq!(interpreter_for("a.zsh", None).unwrap(), "/bin/zsh");
        assert_eq!(interpreter_for("a.py", None).unwrap(), "python3");
        assert_eq!(interpreter_for("a.mjs", None).unwrap(), "node");
        assert_eq!(interpreter_for("a.rb", None).unwrap(), "ruby");
        assert_eq!(interpreter_for("a.pl", None).unwrap(), "perl");
        assert_eq!(interpreter_for("tool", Some("#!/usr/bin/env python3")).unwrap(), "python3");
        assert_eq!(interpreter_for("tool", Some("#!/bin/sh")).unwrap(), "/bin/sh");
        assert_eq!(interpreter_for("tool", Some("#!/usr/bin/python")).unwrap(), "python3");
        assert!(interpreter_for("tool", Some("#!/usr/bin/env -S python3 -u")).is_err());
        assert!(interpreter_for("tool", Some("#!/usr/bin/env FOO=1 python3")).is_err());
        assert!(interpreter_for("tool", Some("#!/usr/bin/php")).is_err());
        assert!(interpreter_for("tool", Some("#!/bin/sudo")).is_err());
        assert!(interpreter_for("tool", None).is_err());
        assert!(interpreter_for("a.exe", None).is_err());
    }
}
