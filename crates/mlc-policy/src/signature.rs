//! Normalized command signatures: `argv0 [subcommand] [sorted flags]`.
//!
//! Approvals ("Allow always") are keyed on these, so `cargo test --release` and
//! `cargo test --release -p foo` share the signature `cargo test --release -p`.

use crate::parse::SimpleCommand;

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
            | "softwareupdate" | "tailscale" | "ollama" | "docker-compose" | "kind" | "minikube"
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
                Some((k, _)) if a.starts_with("--") => k,
                _ => a.as_str(),
            };
            out.push(f.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Signature of a single command. Opaque commands use their (trimmed) source.
pub fn signature(cmd: &SimpleCommand) -> String {
    if cmd.opaque.is_some() {
        let s: String = cmd.source.chars().take(200).collect();
        return s;
    }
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
            );
            if second_level
                && let Some(next) = cmd.argv.get(i + 1).filter(|a| !a.starts_with('-'))
                    && !cmd.arg_is_dynamic(i + 1) && !(name == "cargo" || name == "go") {
                        sig.push(' ');
                        sig.push_str(next);
                    }
        }
    } else if is_interpreter(name)
        && let Some((i, script)) = cmd.argv.iter().enumerate().skip(1).find(|(_, a)| !a.starts_with('-'))
            && !cmd.arg_is_dynamic(i) {
                sig.push(' ');
                sig.push_str(script);
            }
    for f in flags(cmd) {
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
        assert_eq!(sig("curl -sS -L https://example.com"), "curl -L -sS");
        assert_eq!(sig("bash ./build.sh --fast"), "bash ./build.sh --fast");
        assert_eq!(sig("/usr/local/bin/terraform apply -auto-approve"), "terraform apply -auto-approve");
        assert_eq!(sig("head -n 5 x"), "head -n");
        assert_eq!(sig("tail -20 x"), "tail");
    }
}
