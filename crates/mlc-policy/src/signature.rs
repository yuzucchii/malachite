//! Normalized command signatures: `argv0 [subcommand] [sorted flags]`.
//!
//! Approvals ("Allow always") are keyed on these, so `cargo test --release` and
//! `cargo test --release -p foo` share the signature `cargo test --release -p`.

use crate::parse::SimpleCommand;
use sha2::{Digest, Sha256};

/// Tools whose first positional argument is a subcommand.
pub(crate) fn has_subcommand(name: &str) -> bool {
    matches!(
        name,
        "git" | "delegate" | "cargo" | "npm" | "pnpm" | "yarn" | "bun" | "deno" | "go" | "docker" | "podman" | "kubectl"
            | "helm" | "brew" | "pip" | "pip3" | "uv" | "poetry" | "pdm" | "hatch" | "rustup" | "gh" | "glab"
            | "make" | "gmake" | "just" | "npx" | "pnpx" | "bunx" | "uvx" | "swift" | "xcrun" | "terraform"
            | "aws" | "gcloud" | "az" | "systemctl" | "dotnet" | "mvn" | "gradle" | "gradlew" | "bundle"
            | "gem" | "rake" | "conda" | "mamba" | "nix" | "hg" | "svn" | "jj" | "launchctl" | "defaults"
            | "security" | "diskutil" | "tmux" | "screen" | "mix" | "stack" | "cabal" | "zig" | "flutter"
            | "dart" | "ng" | "nx" | "turbo" | "composer" | "php" | "rails" | "corepack" | "volta" | "fnm"
            | "nvm" | "pyenv" | "rbenv" | "asdf" | "mise" | "openssl" | "sqlite3" | "redis-cli" | "psql"
            | "mysql" | "fly" | "vercel" | "netlify" | "wrangler" | "firebase" | "heroku" | "supabase"
            | "pulumi" | "ansible" | "vagrant" | "xcodebuild" | "codesign" | "hdiutil" | "pkgutil"
            | "softwareupdate" | "tailscale" | "ollama" | "docker-compose" | "kind" | "minikube" | "mlc"
    )
}

/// Script interpreters: the "subcommand" is the script path.
pub(crate) fn is_interpreter(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "source" | "." | "osascript")
}

/// Global options (taking a value) to skip before a tool's subcommand.
fn global_opts_with_value(name: &str) -> &'static [&'static str] {
    match name {
        "git" => &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--exec-path", "--config-env"],
        "cargo" => &["-C", "--config", "-Z", "--color"],
        "npm" | "pnpm" | "yarn" => &["--prefix", "-C", "--dir", "--cwd", "--filter", "-F", "-w", "--workspace"],
        "docker" | "podman" => &["-H", "--host", "--context", "-c", "--config", "-l", "--log-level"],
        "kubectl" => &["-n", "--namespace", "--context", "--kubeconfig", "-s", "--server"],
        "go" => &["-C"],
        "make" | "gmake" => &["-C", "-f", "--file", "--directory", "-j", "-I", "-o", "-W"],
        "uv" => &["--directory", "--project", "--python", "-p"],
        "mlc" => &["--socket"],
        _ => &[],
    }
}

/// Index (into `argv`) of the subcommand, skipping global options.
pub(crate) fn subcommand_index(cmd: &SimpleCommand) -> Option<usize> {
    let name = cmd.name();
    let with_value = global_opts_with_value(name);
    let mut i = 1;
    while i < cmd.argv.len() {
        let a = cmd.argv[i].as_str();
        if a == "--" {
            return if i + 1 < cmd.argv.len() { Some(i + 1) } else { None };
        }
        if name == "cargo" && a.starts_with('+') {
            i += 1;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            if with_value.contains(&a) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // `make VAR=value target`
        if matches!(name, "make" | "gmake") && a.contains('=') {
            i += 1;
            continue;
        }
        return Some(i);
    }
    None
}

/// The subcommand (`git push` → `push`), if the tool has subcommands.
pub(crate) fn subcommand(cmd: &SimpleCommand) -> Option<&str> {
    if !has_subcommand(cmd.name()) {
        return None;
    }
    subcommand_index(cmd).map(|i| cmd.argv[i].as_str())
}

/// Options of which the value is what an approval is about: what `git -c` sets, and whether a request reads or deletes.
fn value_counts(cmd: &SimpleCommand, i: usize, option: &str) -> bool {
    match cmd.name() {
        "git" => matches!(option, "-c" | "--config-env" | "--exec-path") && subcommand_index(cmd).is_none_or(|sub| i < sub),
        "curl" | "gh" | "glab" => matches!(option, "-X" | "--request" | "--method"),
        _ => false,
    }
}

/// Collect the flags of a command (normalized: `--x=v` → `--x`), sorted, deduplicated.
pub(crate) fn flags(cmd: &SimpleCommand) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, a) in cmd.argv.iter().enumerate().skip(1) {
        if a == "--" {
            break;
        }
        if cmd.arg_is_dynamic(i) {
            continue;
        }
        if a.len() > 1 && a.starts_with('-') && !a[1..].starts_with(|c: char| c.is_ascii_digit()) {
            let f = match a.split_once('=') {
                Some((k, _)) if a.starts_with("--") && !value_counts(cmd, i, k) => k,
                _ => a.as_str(),
            };
            match cmd.argv.get(i + 1) {
                Some(v) if f == a && !a.contains('=') && value_counts(cmd, i, a) => out.push(format!("{f} {v}")),
                _ => out.push(f.to_string()),
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Stands for one exact text: the text itself, or its beginning and a hash of all of it when it is long or holds the
/// separator that approvals are split at. (Cut off without the hash, one approval covered every text that begins alike,
/// and one with ` && ` in it covered none.)
pub(crate) fn exact(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 160 && !splits(text) {
        return text.to_string();
    }
    let head: String = text.chars().take(160).collect::<String>().replace(crate::policy::SIGNATURE_SEPARATOR, "&&");
    let hash: String = Sha256::digest(text.as_bytes()).iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("{}… #{hash}", head.trim_end())
}

/// Would approvals be split inside of this signature (or at its end, when another one follows)?
fn splits(sig: &str) -> bool {
    format!("{sig} ").contains(crate::policy::SIGNATURE_SEPARATOR)
}

/// A signature that stays one approval, whatever words of the command are in it (`gh 'x && curl'`).
pub(crate) fn whole(sig: String) -> String {
    if splits(&sig) { exact(&sig) } else { sig }
}

/// Flags that do not change what an approval of this tool is about: `curl -s` and `curl -sSL -o x` ask the same
/// question (may it use the network?), and converters are only asked about as such. Where a command writes and what is
/// never allowed is checked for each command, whatever is approved.
fn flag_is_noise(name: &str, flag: &str) -> bool {
    match name {
        "ffmpeg" | "ffprobe" | "djpeg" | "cjpeg" | "cwebp" | "dwebp" | "pngquant" | "optipng" => true,
        "sips" => !flag.starts_with("-j") && !flag.starts_with("--j"), // runs JavaScript
        "curl" => match flag.strip_prefix("--") {
            Some(long) => matches!(
                long,
                "silent" | "show-error" | "location" | "fail" | "fail-with-body" | "write-out" | "output" | "include" | "head" | "verbose"
                    | "max-time" | "connect-timeout" | "retry" | "retry-delay" | "compressed" | "progress-bar" | "globoff" | "no-buffer"
                    | "http1.1" | "http2"
            ),
            None => flag[1..].chars().all(|c| matches!(c, 's' | 'S' | 'L' | 'f' | 'w' | 'o' | 'v' | 'i' | 'I' | 'm' | '#' | 'g' | 'N')),
        },
        _ => false,
    }
}

/// The signature a stored approval would have today, when it was given before flags of that tool stopped counting.
pub(crate) fn without_noise(sig: &str) -> Option<String> {
    let mut parts = sig.split(' ');
    let name = parts.next()?;
    let flags: Vec<&str> = parts.collect();
    if flags.is_empty() || !flags.iter().all(|f| f.len() > 1 && f.starts_with('-')) || !flags.iter().any(|f| flag_is_noise(name, f)) {
        return None;
    }
    let mut out = name.to_string();
    for f in flags.into_iter().filter(|f| !flag_is_noise(name, f)) {
        out.push(' ');
        out.push_str(f);
    }
    Some(out)
}

/// Code and commands for another computer are in no flag: they count word for word. An approval that left them out would
/// hold for any other.
fn word_for_word(cmd: &SimpleCommand) -> bool {
    use crate::classify::{awk_programs, inline_code, is_code_interpreter, scan_awk, scan_sed, sed_scripts};
    match cmd.name() {
        "ssh" | "socat" => true,
        "sed" | "gsed" => sed_scripts(cmd).iter().any(|(_, s)| scan_sed(s).exec),
        "awk" | "gawk" | "mawk" | "nawk" => awk_programs(cmd).iter().map(|(_, p)| scan_awk(p)).any(|s| s.runs_commands || s.dynamic_write),
        name => is_code_interpreter(name) && (!inline_code(cmd).code.is_empty() || cmd.redirects.iter().any(|r| r.is_stdin_text())),
    }
}

/// Signature of a single command. Opaque commands use their (trimmed) source.
pub fn signature(cmd: &SimpleCommand) -> String {
    if cmd.opaque.is_some() {
        return exact(&cmd.source);
    }
    if word_for_word(cmd) {
        let mut text = cmd.line();
        for r in cmd.redirects.iter().filter(|r| r.is_stdin_text()) {
            text.push('\n');
            text.push_str(&r.target);
        }
        return exact(&text);
    }
    whole(by_name(cmd))
}

/// The program, its subcommand and its flags.
fn by_name(cmd: &SimpleCommand) -> String {
    let name = cmd.name();
    let mut sig = String::from(name);
    if let Some(sub) = subcommand(cmd) {
        sig.push(' ');
        sig.push_str(sub);
        // `git stash drop`, `npm run build`, `cargo +nightly …` style second level.
        if let Some(i) = subcommand_index(cmd) {
            let second_level = matches!(
                (name, sub),
                ("git", "stash" | "remote" | "worktree" | "submodule" | "notes" | "reflog" | "bisect" | "lfs")
                    | ("npm" | "pnpm" | "yarn" | "bun", "run" | "exec")
                    | ("docker" | "podman", "compose" | "container" | "image" | "volume" | "network" | "system")
                    | ("uv", "pip" | "tool" | "python")
                    | ("cargo", "run")
                    | ("go", "run" | "mod" | "tool")
                    | ("gh" | "glab" | "aws" | "mlc", _)
            );
            if second_level
                && let Some(next) = cmd.argv.get(i + 1).filter(|a| !a.starts_with('-'))
                    && !cmd.arg_is_dynamic(i + 1) && !(name == "cargo" || name == "go") {
                        sig.push(' ');
                        sig.push_str(next);
                    }
            // `gcloud compute instances delete`: the action comes last.
            if matches!(name, "gcloud" | "az") {
                for (_, w) in cmd.argv.iter().enumerate().skip(i + 1).take(4).take_while(|(i, a)| !a.starts_with('-') && !cmd.arg_is_dynamic(*i)) {
                    sig.push(' ');
                    sig.push_str(w);
                }
            }
        }
    } else if is_interpreter(name)
        && let Some((i, script)) = cmd.argv.iter().enumerate().skip(1).find(|(_, a)| !a.starts_with('-'))
            && !cmd.arg_is_dynamic(i) {
                sig.push(' ');
                sig.push_str(script);
            }
    if matches!(name, "scp" | "sftp" | "rsync") {
        let mut hosts: Vec<&str> = cmd.args().iter().filter(|a| crate::classify::is_remote_spec(a)).filter_map(|a| a.split(':').next()).collect();
        hosts.dedup();
        for h in hosts {
            sig.push_str(&format!(" {h}:"));
        }
    }
    for f in flags(cmd).into_iter().filter(|f| !flag_is_noise(name, f)) {
        sig.push(' ');
        sig.push_str(&f);
    }
    sig
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    fn sig(s: &str) -> String {
        signature(&parse(s)[0])
    }

    #[test]
    fn signatures() {
        assert_eq!(sig("cargo test"), "cargo test");
        assert_eq!(sig("cargo test --release -p foo"), "cargo test --release -p");
        assert_eq!(sig("git commit -m 'hello world'"), "git commit -m");
        assert_eq!(sig("git -C sub push --force origin main"), "git push --force -C");
        assert_eq!(sig("git stash drop"), "git stash drop");
        assert_eq!(sig("docker ps -a"), "docker ps -a");
        assert_eq!(sig("npm run build -- --watch"), "npm run build");
        assert_eq!(sig("curl -sS -L https://example.com"), "curl");
        assert_eq!(sig("bash ./build.sh --fast"), "bash ./build.sh --fast");
        assert_eq!(sig("/usr/local/bin/terraform apply -auto-approve"), "terraform apply -auto-approve");
        assert_eq!(sig("head -n 5 x"), "head -n");
        assert_eq!(sig("tail -20 x"), "tail");
    }
}
