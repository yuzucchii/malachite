//! Per-command classification tables: hard locks, read-only tools, dev tools,
//! destructive subcommands and write targets.

use crate::parse::SimpleCommand;
use crate::rules::RuleSet;
use crate::signature::subcommand_index;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Never modifies anything: allowed in every mode.
    ReadOnly,
    /// Common dev tool / writes inside the workspace: allowed unless read-only mode.
    Dev,
    /// Needs a human (FullAuto auto-allows).
    Ask(String),
    /// Needs a human in every mode (cannot be analyzed statically).
    Strict(String),
    /// Denied; a `[[rule]]` with `unlock = true` may relax it.
    Deny(String),
    /// Denied, and no rule relaxes it: a critical default, or one of the owner's own `[[block]]`s.
    Locked(String),
}

/// Commands blocked by default (`mlc_protocol::locks::DEFAULT_LOCKS`, before the owner's `policy.toml`): denied
/// outright, never approvable from chat. The effective set is [`RuleSet::blocked`] / `Policy::is_blocked`.
pub fn is_hard_locked(name: &str) -> bool {
    mlc_protocol::locks::is_default_locked(name)
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "mksh", "fish", "csh", "tcsh", "ash"];

fn is_shell(name: &str) -> bool {
    SHELLS.contains(&name)
}

pub(crate) fn is_code_interpreter(name: &str) -> bool {
    matches!(name, "node" | "nodejs" | "ruby" | "perl" | "php" | "lua" | "luajit" | "deno" | "bun")
        || is_python(name)
}

fn is_python(name: &str) -> bool {
    name == "python"
        || name == "pypy"
        || name == "pypy3"
        || (name.starts_with("python") && name[6..].chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        ":" | "true" | "false" | "echo" | "printf" | "pwd" | "cd" | "pushd" | "popd" | "dirs" | "ls" | "cat"
            | "head" | "tail" | "less" | "more" | "wc" | "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" | "fd"
            | "fdfind" | "tree" | "exa" | "eza" | "bat" | "batcat" | "find" | "file" | "stat" | "du" | "df"
            | "diff" | "cmp" | "sdiff" | "comm" | "sort" | "uniq" | "cut" | "tr" | "nl" | "column" | "paste"
            | "join" | "fold" | "fmt" | "rev" | "tac" | "expand" | "unexpand" | "od" | "hexdump" | "strings"
            | "md5" | "md5sum" | "shasum" | "sha1sum" | "sha224sum" | "sha256sum" | "sha384sum" | "sha512sum"
            | "b2sum" | "b3sum" | "cksum" | "sum" | "basename" | "dirname" | "realpath" | "readlink" | "date"
            | "cal" | "env" | "printenv" | "whoami" | "id" | "groups" | "uname" | "hostname" | "sw_vers"
            | "uptime" | "ps" | "pgrep" | "lsof" | "which" | "whereis" | "type" | "command" | "hash"
            | "jq" | "yq" | "sed" | "gsed" | "awk" | "gawk" | "mawk" | "nawk" | "test" | "[" | "[[" | "expr"
            | "seq" | "sleep" | "yes" | "base64" | "xxd" | "zcat" | "gzcat" | "bzcat" | "xzcat" | "zstdcat"
            | "locale" | "getconf" | "nproc" | "sysctl" | "vm_stat" | "top" | "w" | "who" | "last"
            | "mdfind" | "mdls" | "otool" | "nm" | "objdump" | "lipo" | "size" | "dwarfdump"
            | "man" | "help" | "history" | "set" | "shopt" | "export" | "unset" | "local" | "declare"
            | "typeset" | "readonly" | "read" | "wait" | "exit" | "return" | "shift" | "break" | "continue"
            | "jobs" | "umask" | "ulimit" | "getopts" | "let" | "alias" | "unalias" | "trap" | "exec"
            | "times" | "tput" | "tty" | "stty" | "clear" | "bc" | "shellcheck" | "tokei" | "cloc"
            | "scc" | "fzf" | "delta" | "difft" | "colordiff" | "iconv" | "arch"
            | "xargs" | "time" | "nice" | "nohup" | "timeout" | "gtimeout" | "watch" | "lsblk"
            | "system_profiler" | "ioreg" | "netstat" | "ifconfig"
            | "dig" | "nslookup" | "host" | "ping" | "traceroute" | "whois" | "tldr" | "info" | "apropos"
            | "compgen" | "complete" | "caller" | "builtin" | "enable" | "disown" | "fg" | "bg"
            | "pbpaste" | "csvlook" | "xmllint" | "uuidgen"
            | "mktemp" | "logname" | "users" | "finger" | "lsappinfo" | "xcode-select"
    )
}

fn is_dev_tool(name: &str) -> bool {
    matches!(
        name,
        "cargo" | "rustc" | "rustup" | "rustfmt" | "rustdoc" | "clippy-driver" | "rust-analyzer" | "cargo-nextest"
            | "npm" | "npx" | "pnpm" | "pnpx" | "yarn" | "bun" | "bunx" | "deno" | "node" | "nodejs" | "tsc"
            | "tsx" | "ts-node" | "eslint" | "prettier" | "biome" | "vite" | "vitest" | "jest" | "mocha"
            | "webpack" | "esbuild" | "rollup" | "turbo" | "nx" | "lerna" | "next" | "astro" | "svelte-kit"
            | "pip" | "pip3" | "uv" | "uvx" | "poetry" | "pdm" | "hatch" | "pytest" | "ruff" | "mypy"
            | "pyright" | "black" | "isort" | "flake8" | "pylint" | "tox" | "nox" | "ipython" | "maturin"
            | "go" | "gofmt" | "goimports" | "golangci-lint" | "gopls" | "make" | "gmake" | "cmake" | "ninja"
            | "meson" | "bazel" | "bazelisk" | "just" | "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++"
            | "clang-format" | "clang-tidy" | "ld" | "ar" | "ranlib" | "strip" | "swift" | "swiftc"
            | "swift-format" | "xcodebuild" | "xcrun" | "java" | "javac" | "mvn" | "gradle" | "gradlew"
            | "kotlin" | "kotlinc" | "scala" | "sbt" | "ruby" | "bundle" | "bundler" | "rake" | "rspec"
            | "rubocop" | "php" | "composer" | "phpunit" | "dotnet" | "zig" | "nim" | "elixir" | "mix"
            | "erl" | "rebar3" | "ghc" | "cabal" | "stack" | "lua" | "luajit" | "protoc" | "buf" | "sqlite3"
            | "perl" | "tar" | "zip" | "unzip" | "gzip" | "gunzip" | "bzip2" | "bunzip2" | "xz" | "unxz"
            | "zstd" | "unzstd" | "cp" | "mv" | "mkdir" | "touch" | "tee" | "ln" | "install" | "chmod"
            | "truncate" | "patch" | "mkfifo" | "pbcopy" | "wasm-pack" | "wasm-bindgen" | "trunk" | "cross"
            | "sccache" | "pre-commit" | "ctags" | "dot" | "pandoc" | "plutil"
            | "ditto" | "split" | "csplit" | "sponge" | "dos2unix" | "unix2dos" | "git" | "jj" | "hg"
            | "tsc-watch" | "nodemon" | "concurrently" | "flutter" | "dart" | "typst" | "latexmk" | "hugo" | "shfmt" | "stylua" | "taplo" | "dprint" | "markdownlint" | "cargo-insta"
            | "wasmtime" | "wasmer" | "emcc" | "llvm-objdump" | "llvm-ar"
            // The sandbox's headless Chromium (`browsers.rs`): no more than `node` running Playwright.
            | "chrome-headless-shell"
    )
}

/// Does the policy judge the program `name` by its name? (`cd` and its family are the shell's own: a program `CD` moves
/// nobody.)
pub(crate) fn is_known(name: &str) -> bool {
    is_hard_locked(name) || is_shell(name) || is_code_interpreter(name) || is_dev_tool(name) || is_network_tool(name)
        || is_read_only_tool(name) && !matches!(name, "cd" | "pushd" | "popd")
        || crate::media::is_converter(name)
        || matches!(
            name,
            "setsid" | "stdbuf" | "caffeinate" | "busybox" | "toybox" | "chronic" | "unbuffer" | "rlwrap"
                | "open" | "automator" | "shortcuts" | "lsregister" | "qlmanage" | "say" | "mlc" | "gem" | "twine"
                | "gln" | "gcp" | "ginstall" | "bsdtar" | "gtar" | "gsplit" | "chgrp" | "genv" | "gxargs" | "gfind" | "gnice"
                | "gnohup" | "gtime" | "gstdbuf"
        )
}

/// Network clients: ask (FullAuto allows; the sandbox decides about network).
fn is_network_tool(name: &str) -> bool {
    matches!(
        name,
        "curl" | "wget" | "http" | "https" | "xh" | "ssh" | "scp" | "sftp" | "rsync" | "nc" | "ncat" | "netcat"
            | "telnet" | "ftp" | "socat" | "aria2c" | "gh" | "glab" | "delegate"
    )
}

/// Is there an option that begins with `p`? GNU tools take a long one shortened, too: `--compress-prog`.
fn has_option(args: &[String], p: &str) -> bool {
    let shortened = |a: &str| {
        let k = a.split_once('=').map_or(a, |(k, _)| k);
        k.len() > 2 && k.starts_with("--") && p.starts_with(k)
    };
    args.iter().any(|a| a.starts_with(p) || shortened(a))
}

/// Classify one command (ignoring write targets, which are checked separately).
pub(crate) fn classify(cmd: &SimpleCommand, functions: &[String], rules: &RuleSet) -> Class {
    if let Some(reason) = &cmd.opaque {
        return Class::Strict(format!("cannot analyze `{}`: {reason}", cmd.source));
    }
    let name = cmd.name();
    if name.is_empty() {
        return Class::Strict("empty command".into());
    }
    if let Some(b) = rules.blocked(name) {
        return if b.hard() { Class::Locked(b.deny_line()) } else { Class::Deny(b.deny_line()) };
    }
    if functions.iter().any(|f| f == name) {
        return Class::ReadOnly; // body already analyzed
    }
    let args = cmd.args();
    let has = |f: &str| args.iter().any(|a| a == f);
    let has_prefix = |p: &str| has_option(args, p);
    let has_short = |c: char| {
        args.iter()
            .take_while(|a| *a != "--")
            .any(|a| a.starts_with('-') && !a.starts_with("--") && a.len() > 1 && a[1..].contains(c))
    };

    // ── shells & scripts ────────────────────────────────────────────────
    if is_shell(name) || name == "source" || name == "." {
        return classify_shell(cmd);
    }
    if is_code_interpreter(name)
        && let Some(c) = classify_interpreter(cmd) {
            return c;
        }

    match name {
        "find" | "gfind" => {
            if has("-delete") {
                return Class::Locked(mlc_protocol::locks::deny_line("find -delete", &rules.find_delete_instead()));
            }
            if args.iter().any(|a| matches!(a.as_str(), "-fprint" | "-fprint0" | "-fprintf" | "-fls")) {
                return Class::Dev;
            }
            return Class::ReadOnly;
        }
        "sed" | "gsed" => {
            if has_short('f') || has_prefix("--file") {
                return Class::Ask("sed script read from a file cannot be inspected".into());
            }
            let mut writes = false;
            for (_, script) in sed_scripts(cmd) {
                let scan = scan_sed(&script);
                if scan.exec {
                    return Class::Ask("sed script runs shell commands (`e`)".into());
                }
                writes |= !scan.writes.is_empty();
            }
            return if writes || has_short('i') || has_prefix("--in-place") {
                Class::Dev
            } else {
                Class::ReadOnly
            };
        }
        "awk" | "gawk" | "mawk" | "nawk" => {
            if has("-f") || has_prefix("--file") || has_prefix("-f") || has("-E") || has_prefix("--exec") {
                return Class::Ask("awk program read from a file cannot be inspected".into());
            }
            if has_prefix("-W") {
                return Class::Ask("awk option `-W` may run a program that cannot be inspected".into());
            }
            if has_prefix("-l") || has_prefix("--load") || has("-i") && !awk_inplace(cmd) || has_prefix("--include") && !awk_inplace(cmd) {
                return Class::Ask("awk loads an extension or include file".into());
            }
            let programs = awk_programs(cmd);
            let scan = programs.iter().map(|(_, p)| scan_awk(p)).fold(AwkScan::default(), |mut all, s| {
                all.runs_commands |= s.runs_commands;
                all.dynamic_write |= s.dynamic_write;
                all.writes.extend(s.writes);
                all
            });
            if scan.runs_commands {
                return Class::Ask("awk program runs shell commands".into());
            }
            if scan.dynamic_write {
                return Class::Ask("awk program writes to a computed file name".into());
            }
            if !scan.writes.is_empty() || awk_inplace(cmd) {
                return Class::Dev;
            }
            return Class::ReadOnly;
        }
        "tar" | "bsdtar" | "gtar" => {
            let first = args.first().map(String::as_str).unwrap_or("");
            let cluster_has = |c: char| (!first.starts_with("--") && first.contains(c)) || has_short(c);
            if ["--use-compress-program", "--to-command", "--checkpoint-action", "--info-script", "--new-volume-script", "--rsh-command", "--rmt-command"]
                .iter()
                .any(|o| has_prefix(o))
                || has("-I") || has("-F") || !grouped(cmd, 'I', TAR_VALUES).is_empty()
            {
                return Class::Ask("tar option runs an external program".into());
            }
            if cluster_has('P') || has("--absolute-names") {
                return Class::Ask("tar with absolute member names can write anywhere".into());
            }
        }
        "zip" if has("-TT") || has_prefix("--unzip-command") || has_prefix("-TT=") => {
            return Class::Ask("zip runs a custom test command".into());
        }
        "fd" | "fdfind" if has_prefix("--exec") || ['x', 'X'].iter().any(|&x| !grouped(cmd, x, "dteESocjC").is_empty()) => {
            return Class::Ask(format!("`{name} --exec` runs a command for each match"));
        }
        "rg" if has_prefix("--hostname-bin") => return Class::Ask("`rg --hostname-bin` runs a program".into()),
        // `-C` runs its command, and the words of `-W` are expanded like any other text of the shell.
        "compgen"
            if !grouped(cmd, 'C', "oAGWFXPS").is_empty()
                || grouped(cmd, 'W', "oAGCFXPS").iter().any(|w| w.dynamic || w.path.contains(['$', '`'])) =>
        {
            return Class::Ask("`compgen` runs a command".into());
        }
        "rg" if has_prefix("--pre") => return Class::Ask("`rg --pre` runs a preprocessor command".into()),
        "less" | "more" if args.iter().any(|a| a.starts_with('+') && (a.contains('!') || a.contains('|'))) => {
            return Class::Ask(format!("`{name}` initial command runs a shell command"));
        }
        "less" | "more" if has("-o") || has("-O") || has_prefix("--log-file") || has_prefix("--LOG-FILE") || has_prefix("-o") || has_prefix("-O") => {
            return Class::Dev;
        }
        "man" if has("-P") || has_prefix("--pager") || has("-H") || has_prefix("--html") || has("-B") || has_prefix("--browser") || has_prefix("-P") => {
            return Class::Ask("`man` with a custom pager or browser runs a command".into());
        }
        "sort" if has_prefix("--compress-program") => return Class::Ask("`sort --compress-program` runs a program".into()),
        "split" | "gsplit" if has_prefix("--filter") => return Class::Ask("`split --filter` runs a command".into()),
        "fzf" if args.iter().any(|a| ["--preview", "--bind", "--listen", "--with-shell"].iter().any(|o| a.starts_with(o))) => {
            return Class::Ask("`fzf` preview/bind runs commands".into());
        }
        "bat" | "batcat" | "delta" | "ag" | "ack" if has_prefix("--pager") => return Class::Ask(format!("`{name} --pager` runs a command")),
        "sqlite3" if args.iter().any(|a| {
            let t = a.trim_start();
            [".shell", ".system", ".output", ".once", ".save", ".backup", ".load", ".excel", ".import", ".clone"].iter().any(|d| t.contains(d))
        }) || has("-cmd") || has("-init") =>
        {
            return Class::Ask("sqlite3 dot-command can run programs or write files".into());
        }
        "history" if has_prefix("-w") || has_prefix("-a") || has("-c") => return Class::Ask("`history` writes a history file".into()),
        "sdiff" | "iconv" | "tree" | "xmllint" | "scc" if has_prefix("--output") || !grouped(cmd, 'o', SHORT_VALUES).is_empty() => return Class::Dev,
        "cloc" if has_prefix("--out") || has_prefix("--report-file") => return Class::Dev,
        "xxd" if positionals(cmd, &["-c", "-g", "-l", "-o", "-s", "-n", "-C", "-cols", "-len", "-seek", "-name"]).len() >= 2 => {
            return Class::Dev;
        }
        "yq" if yq_in_place(cmd) => return Class::Dev,
        "sort" | "base64" | "uniq" | "xxd"
            if has_prefix("-o") || has_prefix("--output") || (has("-r") && name == "xxd") || name != "xxd" && !grouped(cmd, 'o', SHORT_VALUES).is_empty() =>
        {
            return Class::Dev;
        }
        "uniq" if positionals(cmd, &["-f", "-s"]).len() >= 2 => return Class::Dev,
        "xargs" | "env" | "time" | "nice" | "nohup" | "timeout" | "gtimeout" | "command" | "exec" | "builtin" => {
            return Class::ReadOnly; // bare wrapper (the wrapped command is analyzed separately)
        }
        "sysctl" if has("-w") || args.iter().any(|a| a.contains('=')) => return Class::Ask("changes kernel state".into()),
        "ifconfig" if args.len() > 1 => return Class::Ask("changes network configuration".into()),
        "git" => return classify_git(cmd),
        "mlc" => {
            if let Some(c) = classify_mlc(cmd) {
                return c;
            }
        }
        "rsync" => {
            if has("-e") || has_prefix("--rsh") || has_prefix("--rsync-path") || args.iter().any(|a| a.starts_with("-e") && !a.starts_with("--")) {
                return Class::Ask("`rsync -e/--rsync-path` runs a command".into());
            }
            if has_prefix("--delete") || has_prefix("--remove-source-files") {
                return Class::Ask("rsync deletes files".into());
            }
            if args.iter().any(|a| is_remote_spec(a)) {
                return Class::Ask("network access (rsync to a remote host)".into());
            }
            return Class::Dev;
        }
        "chmod" if has_short('R') && args.iter().any(|a| a == "/" || a == "~") => {
            return Class::Ask("recursive chmod on a root directory".into());
        }
        "xcrun" | "xcode-select" => {
            return if has("-f") || has("--find") || has_prefix("--show-") || has("-p") || has("--print-path") || has("-v") {
                Class::ReadOnly
            } else if name == "xcrun" {
                Class::Dev
            } else {
                Class::Ask("changes the active developer directory".into())
            };
        }
        "tee" if args.iter().all(|a| a.starts_with('-')) => return Class::ReadOnly,
        // Hand work to other (unsandboxed) processes: apps, launchd jobs, Shortcuts.
        "open" | "lsappinfo" | "automator" | "shortcuts" | "launchctl" | "lsregister" | "qlmanage" | "say" => {
            return Class::Strict(format!("`{name}` runs programs outside the sandbox"));
        }
        _ => {}
    }

    for (i, a) in copied(cmd) {
        let blocked = match cmd.arg_is_dynamic(i) {
            false => copies_locked_binary(a, rules),
            true => cmd.file_name(i).and_then(|n| rules.blocked(n)), // `"$DIR/rm"`
        };
        if let Some(b) = blocked {
            let why = renames_blocked(cmd, a, &b);
            return if b.hard() { Class::Locked(why) } else { Class::Deny(why) };
        }
    }

    if let Some(c) = classify_package_manager(cmd) {
        return c;
    }
    if let Some(c) = crate::media::classify_media_command(cmd) {
        return c;
    }
    if is_read_only_tool(name) {
        return Class::ReadOnly;
    }
    if is_dev_tool(name) || is_python(name) {
        return Class::Dev;
    }
    // The owner gave agents a Docker of their own; the sandbox shows them no other.
    #[cfg(target_os = "linux")]
    if matches!(name, "docker" | "docker-compose") && mlc_jail::agent_docker().is_some() {
        return Class::Dev;
    }
    if is_network_tool(name) {
        return Class::Ask(format!("network access (`{name}`)"));
    }
    if cmd.program.contains('/') {
        return Class::Ask(format!("runs a local program `{}`", cmd.program));
    }
    Class::Ask(format!("unknown command `{name}`"))
}

/// `mlc` commands that are the owner's alone (docs/specs/gemini.md G16, `mlc providers enable-api`): installing the
/// ADK runtime, turning a Google Cloud API on, cleaning the disk, how much space builds may take and what is no longer
/// known about a language. The CLI refuses them inside an agent too; this says what to do instead before they run. Other
/// `mlc` commands fall through to the usual rules.
fn classify_mlc(cmd: &SimpleCommand) -> Option<Class> {
    let words: Vec<&str> = cmd.args().iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
    // A global option's value (`--socket <path>`) may sit before the subcommand: look for the pair anywhere.
    let has = |a: &str, b: &str| words.windows(2).any(|w| w == [a, b]);
    if has("adk", "install") {
        return Some(Class::Deny(
            "`mlc adk install` is the owner's command. Instead: tell the owner it is needed (ask_user); they run it in a terminal.".into(),
        ));
    }
    // `--dry-run` only shows the list; without a state `auto` only shows the setting.
    let changes_auto = words.windows(3).any(|w| w[0] == "storage" && w[1] == "auto");
    if (has("storage", "clean") && !cmd.args().iter().any(|a| a == "--dry-run")) || changes_auto {
        return Some(Class::Deny(
            "`mlc storage clean` and `mlc storage auto` are the owner's commands. Instead: tell the owner what `mlc storage` shows; they decide what goes.".into(),
        ));
    }
    if words.windows(3).any(|w| w[0] == "storage" && w[1] == "builds" && w[2] != "estimate") {
        return Some(Class::Deny(
            "how much space builds may take is the owner's choice. Instead: tell the owner what `mlc storage builds` shows; they change it in a terminal or in Settings.".into(),
        ));
    }
    if words.windows(3).any(|w| w[0] == "storage" && w[1] == "languages" && w[2] == "remove") {
        return Some(Class::Deny("what is known about a language is removed by the owner. Instead: tell the owner which preset is wrong and why.".into()));
    }
    if has("providers", "enable-api") {
        return Some(Class::Deny(
            "`mlc providers enable-api` is the owner's command. Instead: tell the owner the Vertex AI API is off; they turn it on from the provider page or a terminal.".into(),
        ));
    }
    None
}

pub(crate) fn is_remote_spec(a: &str) -> bool {
    // host:path or user@host:path (but not C:\ or ./a:b)
    match a.find(':') {
        Some(i) => {
            let host = &a[..i];
            !host.is_empty() && !host.contains('/') && !a.starts_with('-')
        }
        None => false,
    }
}

fn first_positional(cmd: &SimpleCommand, with_value: &[&str]) -> Option<(usize, String)> {
    let mut i = 1;
    while i < cmd.argv.len() {
        let a = cmd.argv[i].as_str();
        if a == "--" {
            return cmd.argv.get(i + 1).map(|s| (i + 1, s.clone()));
        }
        if a.starts_with('-') && a.len() > 1 {
            i += if with_value.contains(&a) { 2 } else { 1 };
            continue;
        }
        return Some((i, a.to_string()));
    }
    None
}

/// The script file of a shell command; without one the shell reads its script from stdin.
fn script_file(cmd: &SimpleCommand) -> Option<(usize, String)> {
    let reads_stdin_flag = cmd
        .args()
        .iter()
        .take_while(|a| a.starts_with('-') && *a != "--")
        .any(|a| !a.starts_with("--") && a[1..].contains('s'));
    // With `-s` the script is stdin and every positional is an argument.
    if reads_stdin_flag { None } else { first_positional(cmd, &["-o", "+o", "-O", "+O", "--rcfile", "--init-file"]) }
}

pub(crate) fn reads_script_from_stdin(cmd: &SimpleCommand) -> bool {
    cmd.opaque.is_none() && is_shell(cmd.name()) && script_file(cmd).is_none()
}

/// Is this file the standard input of whoever opens it?
fn is_stdin_file(path: &str) -> bool {
    let path = crate::pathutil::lexical(std::path::Path::new(path)).to_string_lossy().to_ascii_lowercase();
    path == "/dev/stdin" || path.strip_prefix("/dev/fd/").is_some_and(|n| n.parse() == Ok(0))
}

/// Could it be, as far as its name tells (`"$D/stdin"`, `"$D/fd/0"`; `stdin` after a `cd`)?
fn may_be_stdin_file(cmd: &SimpleCommand, i: usize) -> bool {
    (cmd.arg_is_dynamic(i) || !cmd.argv[i].starts_with('/'))
        && cmd.file_name(i).is_some_and(|n| n.eq_ignore_ascii_case("stdin") || n.bytes().all(|b| b.is_ascii_digit()))
}

fn classify_shell(cmd: &SimpleCommand) -> Class {
    let name = cmd.name();
    let stdin_from_pipe = cmd.stdin_piped;
    match script_file(cmd) {
        Some((i, s)) => {
            let procsub = cmd.arg_is_dynamic(i) && s.starts_with("<(");
            if procsub || is_stdin_file(&s) || (s == "-" && stdin_from_pipe) {
                return Class::Deny(format!("`{name}` would run code from a pipe or process substitution (e.g. `curl … | sh`).{PIPE_INSTEAD}"));
            }
            if (name == "source" || name == ".") && stdin_from_pipe && s.starts_with("/dev/") {
                return Class::Deny(format!("sourcing code from a pipe is blocked here.{PIPE_INSTEAD}"));
            }
            if cmd.file_name(i).is_none() || may_be_stdin_file(cmd, i) {
                return Class::Strict(format!("`{name}` runs a script whose path cannot be resolved"));
            }
            Class::Ask(format!("`{name}` runs the script `{s}`, which the policy cannot inspect"))
        }
        None => {
            // `bash < <(…)` is a pipe in another form.
            if stdin_from_pipe || cmd.redirects.iter().any(|r| r.is_stdin() && r.dynamic && r.target.starts_with("<(")) {
                Class::Deny(format!("piping into a shell interpreter (`… | {name}`) is blocked here.{PIPE_INSTEAD}"))
            } else if name == "source" || name == "." {
                Class::Strict("`source` without a file".into())
            } else {
                Class::Ask(format!("`{name}` reads a script from stdin or starts an interactive shell"))
            }
        }
    }
}

/// What an agent is told instead of running code from a pipe.
const PIPE_INSTEAD: &str = " Instead: save the script to a file in your workspace, read it, then run that file.";

/// What an interpreter is started with, as far as its options tell.
#[derive(Default)]
pub(crate) struct Inline {
    /// The code in its arguments (`-c CODE`, `-pe CODE`, `--eval=CODE`), and whether that is certain.
    pub code: Vec<(String, bool)>,
    /// The place of its script, or of `-`.
    script: Option<usize>,
    module: bool,
}

pub(crate) fn inline_code(cmd: &SimpleCommand) -> Inline {
    let name = cmd.name();
    // Short options with code, those with a value that may stand in the next word, and those that only take the rest of theirs.
    let (code, next, rest) = match name {
        _ if is_python(name) => ("c", "WXm", ""),
        "node" | "nodejs" | "bun" => ("ep", "rC", ""),
        "perl" => ("eE", "I", "iMmxFDCV"),
        "ruby" => ("eE", "IrC", "ixFKWT"),
        "php" => ("rBRE", "dcFfSt", ""),
        "lua" | "luajit" => ("e", "l", ""),
        _ => ("", "", ""),
    };
    let long_next = ["--require", "--import", "--loader", "--experimental-loader", "--conditions", "--env-file", "--preload", "--cwd", "--config"];
    let mut out = Inline::default();
    let mut i = 1;
    while i < cmd.argv.len() {
        let a = cmd.argv[i].as_str();
        let certain = |i: usize| !cmd.arg_is_dynamic(i);
        if let Some(long) = a.strip_prefix("--").filter(|l| !l.is_empty()) {
            let (k, v) = long.split_once('=').map_or((long, None), |(k, v)| (k, Some(v)));
            let evaluates = match name {
                "node" | "nodejs" | "bun" => matches!(k, "eval" | "print"),
                "php" => matches!(k, "run" | "process-begin" | "process-code" | "process-end"),
                _ => false,
            };
            if evaluates {
                out.code.push(match v {
                    Some(v) => (v.to_string(), certain(i)),
                    None => (cmd.argv.get(i + 1).cloned().unwrap_or_default(), certain(i + 1)),
                });
            }
            if k == "module" && is_python(name) {
                out.module = true;
                return out;
            }
            i += if v.is_none() && (evaluates || long_next.contains(&a)) { 2 } else { 1 };
            continue;
        }
        if a == "--" {
            out.script = (i + 1 < cmd.argv.len()).then_some(i + 1);
            return out;
        }
        let Some(flags) = a.strip_prefix('-').filter(|f| !f.is_empty()) else {
            if name == "deno" && a == "eval" {
                let code = (i + 1..cmd.argv.len()).find(|&j| !cmd.argv[j].starts_with('-'));
                out.code.extend(code.map(|j| (cmd.argv[j].clone(), certain(j))));
            }
            out.script = Some(i);
            return out;
        };
        i += 1;
        for (at, c) in flags.char_indices() {
            let value = &flags[at + c.len_utf8()..];
            if code.contains(c) {
                // Behind `-p` of node more flags may stand: `-pe CODE`.
                if value.is_empty() || matches!(name, "node" | "nodejs" | "bun") && value.chars().all(|c| code.contains(c)) {
                    out.code.push((cmd.argv.get(i).cloned().unwrap_or_default(), certain(i)));
                    i += 1;
                } else {
                    out.code.push((value.to_string(), certain(i - 1)));
                }
                break;
            }
            if c == 'm' && is_python(name) {
                out.module = true;
                break;
            }
            if next.contains(c) {
                i += value.is_empty() as usize;
                break;
            }
            if rest.contains(c) {
                break;
            }
        }
        if is_python(name) && (out.module || !out.code.is_empty()) {
            return out; // the rest are its arguments
        }
    }
    out
}

/// Inline code (`python -c`, `node -e`) gets a quick scan; code read from a pipe is denied.
fn classify_interpreter(cmd: &SimpleCommand) -> Option<Class> {
    let name = cmd.name();
    let inline = inline_code(cmd);
    if !inline.code.is_empty() {
        if inline.code.iter().any(|(_, certain)| !certain) {
            return Some(Class::Strict(format!("`{name}` runs inline code that cannot be resolved statically")));
        }
        return inline.code.iter().find_map(|(c, _)| dangerous_api(c)).map(|api| Class::Ask(format!("inline `{name}` code uses `{api}`")));
    }
    if inline.module {
        return None;
    }
    if let Some(i) = inline.script {
        let a = cmd.argv[i].as_str();
        if cmd.arg_is_dynamic(i) && a.starts_with("<(") {
            return Some(Class::Deny(format!("`{name}` would run code from a process substitution")));
        }
        if a != "-" && !is_stdin_file(a) {
            return None;
        }
    }
    // Code fed through a here-doc / here-string (`python3 - <<EOF`).
    let mut texts = cmd.redirects.iter().filter(|r| r.is_stdin_text()).peekable();
    if texts.peek().is_some() {
        return texts.find_map(|r| dangerous_api(&r.target)).map(|api| Class::Ask(format!("`{name}` here-doc code uses `{api}`")));
    }
    if cmd.stdin_piped && !cmd.redirects.iter().any(|r| r.is_stdin()) {
        if matches!(name, "deno" | "bun") {
            return None; // `bun`/`deno` without a script just prints help
        }
        return Some(Class::Deny(format!("piping code into `{name}` is blocked here (like `curl … | sh`).{PIPE_INSTEAD}")));
    }
    None
}

fn dangerous_api(code: &str) -> Option<&'static str> {
    const APIS: &[&str] = &[
        "rmtree", "os.remove", "os.unlink", "os.rmdir", "os.removedirs", "os.system", "subprocess", "Popen",
        "os.kill", "unlinkSync", "rmSync", "rmdirSync", "fs.rm", "fs.unlink", "child_process", "execSync",
        "spawnSync", "process.kill", "FileUtils.rm", "File.delete", "system(", "exec(", "`", "unlink(",
        "Deno.remove", "Bun.spawn", "shell_exec", "passthru", "unlink", "rmdir", "rm_rf", "rm_r", "os.popen",
        "shutil.move", "Path.unlink", "kill", "Process.kill", "IO.popen", "spawn", "fork", "popen", "proc_open",
        "pcntl_exec", "os.exec", "pty.", "ctypes", "Deno.run", "Deno.Command", "Bun.$", "posix_spawn", "System.cmd",
        "open3", "Open3", "%x", "qx", "|-", "-|", "syscall",
    ];
    APIS.iter().find(|a| code.contains(*a)).copied()
}

fn classify_git(cmd: &SimpleCommand) -> Class {
    let args = cmd.args();
    // Global options that can run arbitrary programs or escape the workspace.
    for (i, a) in args.iter().enumerate() {
        if Some(i + 1) == subcommand_index(cmd) {
            break;
        }
        if a == "-c" || a.starts_with("--config-env") || a.starts_with("--exec-path=") {
            return Class::Ask("`git -c` can override hooks, aliases and helpers".into());
        }
    }
    let Some(si) = subcommand_index(cmd) else {
        return Class::ReadOnly; // `git --version`, `git` (help)
    };
    let sub = cmd.argv[si].as_str();
    let rest = &cmd.argv[si + 1..];
    let has = |f: &str| rest.iter().any(|a| a == f);
    let has_prefix = |p: &str| has_option(rest, p);
    let has_short = |c: char| rest.iter().any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains(c));
    let positional: Vec<&String> = rest.iter().filter(|a| !a.starts_with('-')).collect();
    let destructive = |what: &str| Class::Ask(format!("destructive git operation: `git {what}`"));
    // Options that run arbitrary programs, whatever the subcommand.
    if has_prefix("--upload-pack") || has_prefix("--receive-pack") || has_prefix("--exec") || has_prefix("--extcmd")
        || has_prefix("--open-files-in-pager") || has_prefix("--ext-diff")
    {
        return Class::Ask(format!("`git {sub}` option runs an external program"));
    }
    match sub {
        "rebase" if has_short('x') || has_short('i') => return Class::Ask("`git rebase --exec/-i` runs commands".into()),
        "difftool" | "mergetool" if has_short('x') || has_prefix("--tool") || has_short('t') => {
            return Class::Ask(format!("`git {sub}` runs an external tool"));
        }
        "grep" if has("-O") || has_prefix("-O") => return Class::Ask("`git grep -O` runs a pager command".into()),
        "bisect" if positional.first().is_some_and(|s| s.as_str() == "run") => {
            return Class::Ask("`git bisect run` runs an arbitrary command".into());
        }
        "clone" if has("-u") => return Class::Ask("`git clone -u` runs an upload-pack program".into()),
        "archive" if has_prefix("--remote") => return Class::Ask("`git archive --remote` contacts a remote".into()),
        _ => {}
    }
    match sub {
        "status" | "log" | "diff" | "show" | "blame" | "annotate" | "grep" | "ls-files" | "ls-tree" | "ls-remote"
        | "rev-parse" | "rev-list" | "describe" | "shortlog" | "cat-file" | "show-ref" | "whatchanged" | "help"
        | "version" | "var" | "count-objects" | "merge-base" | "name-rev" | "check-ignore" | "check-attr"
        | "check-ref-format" | "for-each-ref" | "cherry" | "range-diff" | "show-branch" | "verify-commit"
        | "verify-tag" | "fsck" | "diff-tree" | "diff-files" | "diff-index" | "get-tar-commit-id" => Class::ReadOnly,
        "branch" => {
            if has_short('D') || has_short('d') || has("--delete") || has_short('f') || has("--force") || has_short('M') || has_short('C') {
                destructive("branch -D/-d/-f/-M")
            } else if positional.is_empty() || has("--list") || has("-l") || has("-a") || has("-r") || has("-v") || has("-vv") || has("--show-current") || has_prefix("--contains") || has_prefix("--merged") {
                Class::ReadOnly
            } else {
                Class::Dev
            }
        }
        "tag" => {
            if has_short('d') || has("--delete") || has_short('f') || has("--force") {
                destructive("tag -d/-f")
            } else if positional.is_empty() || has("-l") || has("--list") {
                Class::ReadOnly
            } else {
                Class::Dev
            }
        }
        "remote" => match positional.first().map(|s| s.as_str()) {
            None | Some("show") | Some("get-url") => Class::ReadOnly,
            Some("remove") | Some("rm") | Some("set-url") | Some("prune") => destructive("remote remove/set-url/prune"),
            _ => Class::Dev,
        },
        "stash" => match positional.first().map(|s| s.as_str()) {
            Some("list") | Some("show") => Class::ReadOnly,
            Some("drop") | Some("clear") => destructive("stash drop/clear"),
            _ => Class::Dev,
        },
        "reflog" => match positional.first().map(|s| s.as_str()) {
            Some("expire") | Some("delete") => destructive("reflog expire/delete"),
            _ => Class::ReadOnly,
        },
        "worktree" => match positional.first().map(|s| s.as_str()) {
            Some("list") => Class::ReadOnly,
            Some("remove") | Some("prune") => destructive("worktree remove/prune"),
            _ => Class::Dev,
        },
        "notes" => match positional.first().map(|s| s.as_str()) {
            None | Some("list") | Some("show") => Class::ReadOnly,
            Some("remove") | Some("prune") => destructive("notes remove"),
            _ => Class::Dev,
        },
        "submodule" => match positional.first().map(|s| s.as_str()) {
            None | Some("status") | Some("summary") => Class::ReadOnly,
            Some("deinit") => destructive("submodule deinit"),
            Some("foreach") => Class::Ask("`git submodule foreach` runs arbitrary commands".into()),
            _ => Class::Dev,
        },
        "config" => {
            let reading = has("--get") || has("--get-all") || has("--get-regexp") || has("--list") || has("-l")
                || has("--show-origin") || positional.len() <= 1 && !has("--unset") && !has("--unset-all")
                || positional.first().map(|s| s.as_str()) == Some("get") || positional.first().map(|s| s.as_str()) == Some("list");
            if reading {
                return Class::ReadOnly;
            }
            let key = positional.iter().find(|p| p.contains('.')).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            if key.starts_with("alias.") || key.starts_with("core.hookspath") || key.starts_with("core.sshcommand")
                || key.starts_with("core.editor") || key.starts_with("core.pager") || key.starts_with("core.fsmonitor")
                || key.starts_with("core.gitproxy") || key.starts_with("core.askpass") || key.starts_with("core.worktree")
                || key.starts_with("diff.external") || key.starts_with("sequence.editor") || key.starts_with("pager.")
                || key.starts_with("interactive.difffilter") || key.starts_with("uploadpack.") || key.starts_with("filter.")
                || key.ends_with(".program") || key.ends_with(".driver") || key.ends_with(".textconv") || key.ends_with(".cmd")
                || key.ends_with(".path") && key.starts_with("difftool") || key.ends_with(".path") && key.starts_with("mergetool")
                || key.contains("helper") || key.starts_with("credential") || key.ends_with(".command")
                || key.starts_with("include") || has("--global") || has("--system") || has_prefix("--file") || has("-f")
            {
                return Class::Ask("git config that can run programs or affects global config".into());
            }
            Class::Dev
        }
        "push" => {
            let force = has_short('f') || has_prefix("--force") || has("--mirror") || has("--delete") || has_short('d')
                || has("--prune") || positional.iter().skip(1).any(|r| r.starts_with('+') || r.starts_with(':'));
            if force { destructive("push --force/--delete/--mirror") } else { Class::Dev }
        }
        "reset" => {
            if has("--hard") || has("--merge") { destructive("reset --hard") } else { Class::Dev }
        }
        "clean" => {
            if has_short('n') || has("--dry-run") { Class::ReadOnly } else { destructive("clean") }
        }
        "checkout" => {
            if has_short('f') || has("--force") || has("--") || has(".") || has("--ours") || has("--theirs") || has("-p") {
                destructive("checkout -f / checkout -- <paths>")
            } else {
                Class::Dev
            }
        }
        "switch" => {
            if has_short('f') || has("--force") || has("--discard-changes") || has_short('C') { destructive("switch --discard-changes/-C") } else { Class::Dev }
        }
        "restore" => {
            if (has("--staged") || has_short('S')) && !has("--worktree") && !has_short('W') { Class::Dev } else { destructive("restore (discards working-tree changes)") }
        }
        "rm" => destructive("rm (use the VCS delete_file tool)"),
        "update-ref" => {
            if has_short('d') { destructive("update-ref -d") } else { Class::Ask("`git update-ref` rewrites refs".into()) }
        }
        "filter-branch" | "filter-repo" | "replace" | "prune" | "gc" | "repack" | "prune-packed" | "lfs" => {
            if sub == "gc" && !has("--prune=now") && !has("--aggressive") { Class::Dev } else { destructive(sub) }
        }
        "add" | "commit" | "merge" | "rebase" | "cherry-pick" | "revert" | "fetch" | "pull" | "init" | "clone"
        | "mv" | "apply" | "am" | "format-patch" | "bisect" | "mergetool" | "difftool" | "archive" | "bundle"
        | "sparse-checkout" | "maintenance" | "rerere" | "stage" | "citool" | "request-pull" => Class::Dev,
        _ => Class::Ask(format!("unknown git subcommand or alias `git {sub}`")),
    }
}

fn classify_package_manager(cmd: &SimpleCommand) -> Option<Class> {
    let name = cmd.name();
    let args = cmd.args();
    let has = |f: &str| args.iter().any(|a| a == f);
    let sub = || subcommand_index(cmd).map(|i| cmd.argv[i].as_str()).unwrap_or("");
    let global = has("-g") || has("--global") || args.iter().any(|a| a.starts_with("--location=global"));
    match name {
        "cargo" => match sub() {
            "publish" | "login" | "logout" | "owner" | "yank" | "install" | "uninstall" => {
                Some(Class::Ask(format!("`cargo {}` affects state outside the workspace", sub())))
            }
            _ => Some(Class::Dev),
        },
        "npm" | "pnpm" | "yarn" | "bun" => {
            let s = sub();
            if matches!(s, "publish" | "unpublish" | "login" | "logout" | "adduser" | "owner" | "access" | "token" | "deprecate" | "dist-tag" | "team" | "org" | "profile" | "link") {
                Some(Class::Ask(format!("`{name} {s}` affects state outside the workspace")))
            } else if global || (name == "yarn" && s == "global") {
                Some(Class::Ask(format!("global `{name}` install")))
            } else {
                Some(Class::Dev)
            }
        }
        "pip" | "pip3" => {
            if has("--user") || args.iter().any(|a| a.starts_with("--target") || a.starts_with("--prefix") || a == "--break-system-packages") {
                Some(Class::Ask("pip install outside a virtual environment".into()))
            } else {
                Some(Class::Dev)
            }
        }
        "uv" | "poetry" | "pdm" | "hatch" => {
            let s = sub();
            if matches!(s, "publish") || (name == "uv" && s == "tool" && args.iter().any(|a| a == "install")) {
                Some(Class::Ask(format!("`{name} {s}` affects state outside the workspace")))
            } else {
                Some(Class::Dev)
            }
        }
        "gem" => match sub() {
            "push" | "yank" | "owner" | "signin" | "signout" | "install" | "uninstall" | "update" => {
                Some(Class::Ask(format!("`gem {}` affects state outside the workspace", sub())))
            }
            _ => Some(Class::Dev),
        },
        "go" => match sub() {
            "install" => Some(Class::Ask("`go install` writes outside the workspace".into())),
            _ => Some(Class::Dev),
        },
        "swift" | "dotnet" | "mvn" | "gradle" | "gradlew" => {
            let s = sub();
            if matches!(s, "publish" | "deploy" | "nuget") {
                Some(Class::Ask(format!("`{name} {s}` publishes artifacts")))
            } else {
                Some(Class::Dev)
            }
        }
        "twine" => Some(Class::Ask("`twine` uploads packages".into())),
        _ => None,
    }
}

// ───────────────────────── sed / awk program scanning ─────────────────────────

/// The sed scripts of a command: `-e X`, `--expression=X`, else the first positional.
pub(crate) fn sed_scripts(cmd: &SimpleCommand) -> Vec<(usize, String)> {
    // `-e X`, `-eX`, `-ne X`, `--expression=X`
    let mut out = option_places(cmd, 'e', "--expression", "fil");
    if out.is_empty()
        && let Some((i, p)) = positionals(cmd, &["-e", "-f", "--expression", "--file", "-l", "-i"]).into_iter().next()
    {
        // `sed -i '' 's/a/b/' f` (macOS): the empty suffix is not the script.
        let p = if p.is_empty() {
            positionals(cmd, &["-e", "-f", "--expression", "--file", "-l"]).into_iter().nth(1).map(|(_, s)| s).unwrap_or("")
        } else {
            p
        };
        out.push((i, p.to_string()));
    }
    out
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct SedScan {
    /// Runs shell commands (`e` command or `s///e` flag).
    pub exec: bool,
    /// Files written by `w`/`W` commands and `s///w` flags.
    pub writes: Vec<String>,
}

/// Find `w FILE`, `W FILE`, `s///w FILE`, `e` and `s///e` in a sed script.
pub(crate) fn scan_sed(script: &str) -> SedScan {
    let mut scan = SedScan::default();
    let b: Vec<char> = script.chars().collect();
    let n = b.len();
    let mut i = 0;
    let rest_of_line = |i: &mut usize| -> String {
        let start = *i;
        while *i < n && b[*i] != '\n' {
            *i += 1;
        }
        b[start..*i].iter().collect::<String>().trim().to_string()
    };
    // Skip a delimited section starting after the delimiter; returns index after the closing delimiter.
    let skip_delim = |mut i: usize, d: char| -> usize {
        while i < n {
            if b[i] == '\\' {
                i += 2;
                continue;
            }
            if b[i] == d {
                return i + 1;
            }
            i += 1;
        }
        n
    };
    while i < n {
        let c = b[i];
        if c.is_whitespace() || c == ';' || c == '{' || c == '}' || c == '!' {
            i += 1;
            continue;
        }
        // Addresses.
        if c.is_ascii_digit() || c == '$' || c == ',' || c == '~' || c == '+' {
            i += 1;
            continue;
        }
        if c == '/' {
            i = skip_delim(i + 1, '/');
            if i < n && (b[i] == 'I' || b[i] == 'M') {
                i += 1;
            }
            continue;
        }
        if c == '\\' && i + 1 < n {
            let d = b[i + 1];
            i = skip_delim(i + 2, d);
            continue;
        }
        i += 1;
        match c {
            's' | 'y' if i < n => {
                let d = b[i];
                let mid = skip_delim(i + 1, d);
                i = skip_delim(mid, d);
                if c == 'y' {
                    continue;
                }
                // Flags.
                while i < n && b[i] != ';' && b[i] != '\n' && b[i] != '}' {
                    match b[i] {
                        'w' | 'W' => {
                            i += 1;
                            scan.writes.push(rest_of_line(&mut i));
                            break;
                        }
                        'e' => {
                            scan.exec = true;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            'w' | 'W' => scan.writes.push(rest_of_line(&mut i)),
            'e' => {
                scan.exec = true;
                rest_of_line(&mut i);
            }
            'r' | 'R' | 'a' | 'i' | 'c' | ':' | 'b' | 't' | 'T' | 'v' => {
                // Text / file name / label up to the end of the line (`;` ends labels in GNU sed).
                if matches!(c, 'b' | 't' | 'T' | ':' | 'v') {
                    while i < n && b[i] != ';' && b[i] != '\n' && b[i] != '}' {
                        i += 1;
                    }
                } else {
                    rest_of_line(&mut i);
                }
            }
            _ => {}
        }
    }
    scan.writes.retain(|w| !w.is_empty());
    scan
}

/// gawk `-i inplace` / `--include=inplace`.
fn awk_inplace(cmd: &SimpleCommand) -> bool {
    let argv = &cmd.argv;
    argv.iter().enumerate().any(|(i, a)| {
        ((a == "-i" || a == "--include") && argv.get(i + 1).is_some_and(|v| v == "inplace"))
            || a == "-iinplace"
            || a == "--include=inplace"
    })
}

/// The value of every `-o V`, `-oV`, `-ao V`, `--long V` and `--long=V` (also shortened), with the place it stands at.
/// `takes_value`: the other short options that take one.
fn option_places(cmd: &SimpleCommand, short: char, long: &str, takes_value: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut i = 1;
    while i < cmd.argv.len() {
        let a = cmd.argv[i].as_str();
        if a == "--" {
            break;
        }
        let mut found = None;
        if a.starts_with("--") {
            let (k, v) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
            if k.len() > 2 && long.starts_with(k) {
                found = Some(v.unwrap_or(""));
            }
        } else if let Some(flags) = a.strip_prefix('-') {
            let stop = flags.char_indices().find(|(_, c)| *c == short || takes_value.contains(*c));
            found = stop.filter(|(_, c)| *c == short).map(|(at, c)| &flags[at + c.len_utf8()..]);
        }
        match found {
            Some("") => {
                i += 1;
                out.extend(cmd.argv.get(i).map(|v| (i, v.clone())));
            }
            Some(v) => out.push((i, v.to_string())),
            None => {}
        }
        i += 1;
    }
    out
}

/// The awk program texts: gawk's `-e X` and `--source=X`, or else the first operand.
pub(crate) fn awk_programs(cmd: &SimpleCommand) -> Vec<(usize, String)> {
    let given = option_places(cmd, 'e', "--source", "vFfilEW");
    if given.is_empty() { awk_program(cmd).into_iter().collect() } else { given }
}

/// The awk program text (first operand after options taking values).
fn awk_program(cmd: &SimpleCommand) -> Option<(usize, String)> {
    positionals(cmd, &["-v", "-F", "-f", "-i", "--include", "-l", "--load", "--assign", "--field-separator"])
        .into_iter()
        .next()
        .map(|(i, p)| (i, p.to_string()))
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct AwkScan {
    pub runs_commands: bool,
    /// String-literal redirection targets of `print`/`printf`.
    pub writes: Vec<String>,
    /// A `print > expr` whose target is not a string literal.
    pub dynamic_write: bool,
}

/// Scan an awk program for `system()`, pipes (`cmd | getline`, `print | cmd`,
/// `|&`) and output redirections (`print > "file"`), skipping strings and
/// regex literals.
pub(crate) fn scan_awk(prog: &str) -> AwkScan {
    let mut scan = AwkScan::default();
    let b: Vec<char> = prog.chars().collect();
    let n = b.len();
    let mut i = 0;
    let mut in_print = false;
    let mut depth = 0i32;
    let mut prev_sig: char = ';'; // last significant (non-space) char outside literals
    let mut word = String::new();
    let string_end = |mut i: usize| -> usize {
        while i < n {
            match b[i] {
                '\\' => i += 2,
                '"' => return i + 1,
                _ => i += 1,
            }
        }
        n
    };
    while i < n {
        let c = b[i];
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c);
            i += 1;
            continue;
        }
        if !word.is_empty() {
            match word.as_str() {
                "print" | "printf" => in_print = true,
                "system" => scan.runs_commands = true,
                _ => {}
            }
            word.clear();
            prev_sig = 'a';
        }
        match c {
            '"' => {
                i = string_end(i + 1);
                prev_sig = '"';
                continue;
            }
            '/' if matches!(prev_sig, ';' | '{' | '}' | '(' | ',' | '!' | '~' | '&' | '|' | '\n' | '?' | ':' | '=') => {
                // Regex literal.
                i += 1;
                while i < n && b[i] != '/' && b[i] != '\n' {
                    if b[i] == '\\' {
                        i += 1;
                    }
                    if b[i] == '[' {
                        while i < n && b[i] != ']' {
                            i += 1;
                        }
                    }
                    i += 1;
                }
                i += 1;
                prev_sig = '/';
                continue;
            }
            '#' => {
                while i < n && b[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '(' => depth += 1,
            ')' => depth -= 1,
            ';' | '{' | '}' | '\n' => {
                in_print = false;
                depth = 0;
            }
            '|' => {
                if i + 1 < n && b[i + 1] == '|' {
                    i += 2;
                    prev_sig = '|';
                    continue;
                }
                scan.runs_commands = true;
            }
            '>' if in_print && depth <= 0 => {
                i += 1;
                if i < n && b[i] == '>' {
                    i += 1;
                }
                while i < n && (b[i] == ' ' || b[i] == '\t') {
                    i += 1;
                }
                if i < n && b[i] == '"' {
                    let end = string_end(i + 1);
                    let lit: String = b[i + 1..end.saturating_sub(1).max(i + 1)].iter().collect();
                    let after = b[end..].iter().find(|c| !matches!(c, ' ' | '\t')).copied();
                    if matches!(after, None | Some(';') | Some('}') | Some('\n')) {
                        scan.writes.push(lit);
                    } else {
                        scan.dynamic_write = true; // "dir/" name
                    }
                    i = end;
                } else {
                    scan.dynamic_write = true;
                }
                prev_sig = '"';
                continue;
            }
            _ => {}
        }
        if !c.is_whitespace() {
            prev_sig = c;
        } else if c == '\n' {
            prev_sig = '\n';
        }
        i += 1;
    }
    if word == "system" {
        scan.runs_commands = true;
    }
    scan
}

/// The files that a command copies, links or moves (and where to), by their place in `argv`.
pub(crate) fn copied(cmd: &SimpleCommand) -> Vec<(usize, &str)> {
    match cmd.name() {
        "cp" | "gcp" | "ln" | "gln" | "install" | "ginstall" | "ditto" | "mv" | "rsync" => {
            positionals(cmd, &["-S", "--suffix", "-t", "--target-directory", "-m", "-o", "-g", "--mode", "--owner", "--group"])
        }
        _ => Vec::new(),
    }
}

pub(crate) fn renames_blocked(cmd: &SimpleCommand, file: &str, b: &crate::rules::Blocked) -> String {
    format!(
        "`{} {file}` copies or links a blocked program under another name, which would get around the block. {}",
        cmd.name(),
        b.deny_line()
    )
}

/// Does a `cp`/`ln` source name a blocked program (`/bin/rm`, a link to it)?
fn copies_locked_binary(src: &str, rules: &RuleSet) -> Option<crate::rules::Blocked> {
    let base = crate::parse::basename(src);
    if src.contains('/')
        && let Some(b) = rules.blocked(base)
    {
        return Some(b);
    }
    if src.starts_with('/') {
        let real = crate::pathutil::real_path(std::path::Path::new(src));
        if let Some(name) = real.file_name().and_then(|n| n.to_str()) {
            return rules.blocked(name);
        }
    }
    None
}

/// Positional (non-flag) arguments, skipping values of options in `with_value`.
pub(crate) fn positionals<'a>(cmd: &'a SimpleCommand, with_value: &[&str]) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    let mut i = 1;
    let mut after_dd = false;
    while i < cmd.argv.len() {
        let a = cmd.argv[i].as_str();
        if !after_dd && a == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && a.starts_with('-') && a.len() > 1 {
            i += if with_value.contains(&a) { 2 } else { 1 };
            continue;
        }
        out.push((i, a));
        i += 1;
    }
    out
}

/// A path a command will write to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub path: String,
    pub dynamic: bool,
}

/// Value of `-o FILE`, `-oFILE`, `--output FILE` or `--output=FILE`.
fn option_values(cmd: &SimpleCommand, short: &[&str], long: &[&str]) -> Vec<Target> {
    let mut out = Vec::new();
    let argv = &cmd.argv;
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        if a == "--" {
            break;
        }
        if short.contains(&a) || long.contains(&a) {
            if let Some(v) = argv.get(i + 1) {
                out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(i + 1) });
            }
            i += 2;
            continue;
        }
        // GNU tools take a long option shortened, too: `--outp=x`.
        let (k, v) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
        if k.len() > 2 && k.starts_with("--") && long.iter().any(|l| l.starts_with(k)) {
            match (v, cmd.argv.get(i + 1)) {
                (Some(v), _) => out.push(Target { path: v.to_string(), dynamic: cmd.arg_is_dynamic(i) }),
                (None, Some(v)) => out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(i + 1) }),
                _ => {}
            }
        }
        for s in short {
            if a.len() > s.len() && a.starts_with(s) && !a.starts_with("--") && s.len() == 2 {
                out.push(Target { path: a[s.len()..].to_string(), dynamic: cmd.arg_is_dynamic(i) });
            }
        }
        i += 1;
    }
    out
}

/// Short options of `sort`, `base64`, `tree`, `iconv`, … that take a value (what follows one in its word is that value).
const SHORT_VALUES: &str = "ktSTLPIHfw";
/// The same for `tar`.
const TAR_VALUES: &str = "fbCTXFgHKLNV";

/// Values of the short option `opt` wherever it stands in a word of short flags: `sort -uo FILE`, `fd -Hx CMD`, `-oFILE`.
/// `takes_value`: the other options of the program that take one, so the rest of their word is not read as flags.
fn grouped(cmd: &SimpleCommand, opt: char, takes_value: &str) -> Vec<Target> {
    let mut out = Vec::new();
    for (i, a) in cmd.argv.iter().enumerate().skip(1) {
        if a == "--" {
            break;
        }
        let Some(flags) = a.strip_prefix('-').filter(|f| !f.starts_with('-')) else { continue };
        for (at, c) in flags.char_indices() {
            if c == opt {
                let rest = &flags[at + c.len_utf8()..];
                match (rest.is_empty(), cmd.argv.get(i + 1)) {
                    (false, _) => out.push(Target { path: rest.to_string(), dynamic: cmd.arg_is_dynamic(i) }),
                    (true, Some(v)) => out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(i + 1) }),
                    (true, None) => {}
                }
                break;
            }
            if takes_value.contains(c) {
                break;
            }
        }
    }
    out
}

fn yq_in_place(cmd: &SimpleCommand) -> bool {
    cmd.args().iter().any(|a| a.starts_with("--inplace")) || !grouped(cmd, 'i', "opI").is_empty()
}

fn sips_only_reads(args: &[String]) -> bool {
    args.iter().all(|a| !a.starts_with('-') || matches!(a.as_str(), "-g" | "--getProperty" | "-1" | "--oneLine" | "--help" | "-h" | "--version" | "-v"))
}

/// What may be a file a converter writes: its last word and every word that looks like a path (for ffmpeg also `file:x`),
/// but for the values of `inputs`. (Its options are too many to know which of them take a value; a number read as a name
/// is a file in the workspace.)
fn places(cmd: &SimpleCommand, inputs: &[&str]) -> Vec<Target> {
    let last = cmd.argv.len() - 1;
    (1..=last)
        .filter(|&i| {
            let a = cmd.argv[i].as_str();
            !a.starts_with('-') && !inputs.contains(&cmd.argv[i - 1].as_str()) && (i == last || a.starts_with(['/', '.', '~', '$']) || a.starts_with("file:"))
        })
        .map(|i| Target { path: cmd.argv[i].trim_start_matches("file:").to_string(), dynamic: cmd.arg_is_dynamic(i) })
        .collect()
}

/// Paths a command writes, from its arguments and redirections.
pub(crate) fn write_targets(cmd: &SimpleCommand) -> Vec<Target> {
    let mut out: Vec<Target> = cmd
        .redirects
        .iter()
        .filter(|r| r.kind.writes())
        .map(|r| Target { path: r.target.clone(), dynamic: r.dynamic })
        .collect();
    if cmd.opaque.is_some() {
        return out;
    }
    let pos_targets = |with_value: &[&str], skip_first: bool| -> Vec<Target> {
        positionals(cmd, with_value)
            .into_iter()
            .skip(if skip_first { 1 } else { 0 })
            .map(|(i, p)| Target { path: p.to_string(), dynamic: cmd.arg_is_dynamic(i) })
            .collect()
    };
    let name = cmd.name();
    match name {
        "cp" | "ln" | "install" | "ditto" => {
            let mut t = option_values(cmd, &["-t"], &["--target-directory"]);
            if name != "ditto" {
                t.extend(grouped(cmd, 't', "Smog")); // `cp -rt DIR`
            }
            if !t.is_empty() {
                out.extend(t);
            } else {
                let p = pos_targets(&["-S", "-m", "-o", "-g", "--suffix", "--mode", "--owner", "--group"], false);
                match p.len() {
                    0 => {}
                    1 if name == "ln" => out.push(Target { path: ".".into(), dynamic: false }),
                    1 => {}
                    _ => out.push(p.last().unwrap().clone()),
                }
            }
        }
        "rsync" | "scp" => {
            let p = pos_targets(&["-e", "--rsh", "-f", "--filter", "--exclude", "--include", "-i", "-P", "-o", "-F"], false);
            if p.len() >= 2 {
                let last = p.last().unwrap().clone();
                if !is_remote_spec(&last.path) {
                    out.push(last);
                }
            }
        }
        "mv" => {
            let t = option_values(cmd, &["-t"], &["--target-directory"]);
            out.extend(t);
            out.extend(pos_targets(&["-S", "--suffix"], false));
        }
        "touch" => out.extend(pos_targets(&["-r", "-t", "-d", "-A"], false)),
        "mkdir" => out.extend(pos_targets(&["-m", "--mode"], false)),
        "tee" | "truncate" | "mkfifo" | "sponge" => out.extend(pos_targets(&["-s", "--size", "-r", "--reference", "-m"], false)),
        "chmod" | "chgrp" => out.extend(pos_targets(&["--reference"], true)),
        "awk" | "gawk" | "mawk" | "nawk" => {
            for (n, (i, program)) in awk_programs(cmd).into_iter().enumerate() {
                let dynamic = cmd.arg_is_dynamic(i);
                out.extend(scan_awk(&program).writes.into_iter().map(|w| Target { path: w, dynamic }));
                if n == 0 && awk_inplace(cmd) {
                    out.extend(positionals(cmd, &["-v", "-F", "-f", "-i", "--include", "-l", "--load"]).into_iter().skip(1)
                        .map(|(i, p)| Target { path: p.to_string(), dynamic: cmd.arg_is_dynamic(i) }));
                }
            }
        }
        "less" | "more" => out.extend(option_values(cmd, &["-o", "-O"], &["--log-file", "--LOG-FILE"])),
        "sdiff" | "iconv" | "tree" | "xmllint" | "scc" => {
            out.extend(option_values(cmd, &["-o"], &["--output"]));
            out.extend(grouped(cmd, 'o', SHORT_VALUES));
        }
        "cloc" => out.extend(option_values(cmd, &[], &["--out", "--report-file"])),
        "xxd" => {
            let p = positionals(cmd, &["-c", "-g", "-l", "-o", "-s", "-n", "-C", "-cols", "-len", "-seek", "-name"]);
            if let Some((i, a)) = p.get(1) {
                out.push(Target { path: a.to_string(), dynamic: cmd.arg_is_dynamic(*i) });
            }
        }
        "yq" if yq_in_place(cmd) => {
            out.extend(pos_targets(&["-o", "--output-format", "-p", "--input-format", "--from-file", "--indent", "-I"], true));
        }
        "sed" | "gsed" => {
            for (i, script) in sed_scripts(cmd) {
                let dynamic = cmd.arg_is_dynamic(i);
                out.extend(scan_sed(&script).writes.into_iter().map(|w| Target { path: w, dynamic }));
            }
            let in_place = cmd.args().iter().any(|a| a.starts_with("-i") || a.starts_with("--in-place") || (a.starts_with('-') && !a.starts_with("--") && a.contains('i')));
            if in_place {
                let given = option_places(cmd, 'e', "--expression", "fil");
                let explicit_script = !given.is_empty() || cmd.args().iter().any(|a| a == "-f") || has_option(cmd.args(), "--file");
                let mut p: Vec<(usize, &str)> = positionals(cmd, &["-e", "-f", "--expression", "--file", "-l"]);
                p.retain(|(i, _)| !given.iter().any(|(g, _)| g == i));
                // macOS `sed -i '' …`: the empty suffix is a separate word.
                if let Some(idx) = cmd.argv.iter().position(|a| a == "-i")
                    && let Some(next) = cmd.argv.get(idx + 1)
                        && (next.is_empty() || (next.starts_with('.') && !next.contains('/'))) {
                            p.retain(|(i, _)| *i != idx + 1);
                        }
                let skip = if explicit_script { 0 } else { 1 };
                out.extend(p.into_iter().skip(skip).map(|(i, s)| Target { path: s.to_string(), dynamic: cmd.arg_is_dynamic(i) }));
            }
        }
        "perl" => {
            if cmd.args().iter().any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('i')) {
                out.extend(pos_targets(&["-e", "-E", "-I", "-M", "-m"], false));
            }
        }
        "sort" | "base64" | "patch" | "rustc" | "swiftc" | "cc" | "gcc" | "g++" | "c++" | "clang" | "clang++" | "ld" | "go" | "curl" => {
            out.extend(option_values(cmd, &["-o"], &["--output", "--out-dir"]));
            // Compilers have long options with one dash (`-pthread -o x`): only the others group their flags.
            match name {
                "sort" | "base64" => out.extend(grouped(cmd, 'o', SHORT_VALUES)),
                "curl" => out.extend(grouped(cmd, 'o', "AbcCdDeEFhHKmPQrtTuUwxXyYz")),
                _ => {}
            }
        }
        "uniq" => {
            let p = pos_targets(&["-f", "-s"], false);
            if p.len() >= 2 {
                out.push(p[1].clone());
            }
        }
        "wget" => {
            out.extend(option_values(cmd, &["-O", "-P"], &["--output-document", "--directory-prefix"]));
            out.extend(grouped(cmd, 'O', "aeiotTwQPUlADIRXBn"));
        }
        "unzip" => out.extend(option_values(cmd, &["-d"], &[])),
        "cwebp" | "dwebp" | "ffprobe" => out.extend(option_values(cmd, &["-o"], &[])),
        "djpeg" | "cjpeg" | "jpegtran" => out.extend(option_values(cmd, &["-outfile"], &[])),
        "sips" if !sips_only_reads(cmd.args()) => {
            let to = option_values(cmd, &["-o"], &["--out"]);
            // Without `--out` the images themselves are changed.
            let from = if to.is_empty() { places(cmd, &[]) } else { vec![] };
            out.extend(to.into_iter().chain(from).chain(option_values(cmd, &["-x"], &["--extractProfile"])));
        }
        "ffmpeg" | "afconvert" => out.extend(places(cmd, &["-i"])),
        "tar" | "bsdtar" | "gtar" => {
            out.extend(option_values(cmd, &["-C"], &["--directory"]));
            out.extend(grouped(cmd, 'C', TAR_VALUES));
            // Creating an archive: `tar -czf out.tgz …` / `tar cf out.tar …`.
            let first = cmd.argv.get(1).map(String::as_str).unwrap_or("");
            let cluster = first.trim_start_matches('-');
            if (cluster.contains('c') || cluster.contains('r') || cluster.contains('u')) && cluster.ends_with('f') && !first.starts_with("--")
                && let Some(v) = cmd.argv.get(2) {
                    out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(2) });
                }
            // The same with the name apart: `tar -cz -f out.tgz …`, `tar -c --file=out.tar …`.
            let creates = cmd.args().iter().any(|a| matches!(a.as_str(), "--create" | "--append" | "--update"))
                || ['c', 'r', 'u'].iter().any(|&c| !grouped(cmd, c, TAR_VALUES).is_empty())
                || !first.starts_with('-') && cluster.contains(['c', 'r', 'u']);
            if creates {
                out.extend(option_values(cmd, &[], &["--file"]));
                out.extend(grouped(cmd, 'f', "bCTXFgHKLNV"));
            }
        }
        "zip" => {
            if let Some(t) = pos_targets(&["-x", "-i", "-b", "-n", "-t", "-tt"], false).into_iter().next() {
                out.push(t);
            }
        }
        "strace" | "ltrace" => out.extend(option_values(cmd, &["-o"], &["--output"])),
        "script" => out.extend(pos_targets(&["-c", "--command", "-E", "-m", "-B", "-I", "-O", "-T", "-t"], false).into_iter().take(1)),
        "find" | "gfind" => {
            out.extend(option_values(cmd, &["-fprint", "-fprint0", "-fls"], &[]));
            let argv = &cmd.argv;
            if let Some(i) = argv.iter().position(|a| a == "-fprintf")
                && let Some(v) = argv.get(i + 1) {
                    out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(i + 1) });
                }
        }
        "git" => {
            if let Some(si) = subcommand_index(cmd) {
                // `git log/diff/show --output=FILE`, `git format-patch -o DIR`.
                let argv = &cmd.argv;
                let mut j = si + 1;
                while j < argv.len() {
                    let a = argv[j].as_str();
                    if a == "--" {
                        break;
                    }
                    let (k, v) = a.split_once('=').map_or((a, None), |(k, v)| (k, Some(v)));
                    let output = k.len() > 3 && ("--output".starts_with(k) || "--output-directory".starts_with(k)); // may be shortened
                    if output && v.is_none() || (a == "-o" && argv[si] == "format-patch") {
                        if let Some(v) = argv.get(j + 1) {
                            out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(j + 1) });
                        }
                        j += 2;
                        continue;
                    }
                    if let Some(v) = v.filter(|_| output) {
                        out.push(Target { path: v.to_string(), dynamic: cmd.arg_is_dynamic(j) });
                    }
                    j += 1;
                }
                if cmd.argv[si] == "clone" {
                    let p: Vec<_> = cmd.argv[si + 1..].iter().enumerate().filter(|(_, a)| !a.starts_with('-')).collect();
                    if p.len() >= 2 {
                        let (j, a) = p[1];
                        out.push(Target { path: a.clone(), dynamic: cmd.arg_is_dynamic(si + 1 + j) });
                    }
                }
                // `git -C dir status` reads; only writing subcommands write there.
                let writes = !matches!(classify_git(cmd), Class::ReadOnly);
                for (i, a) in cmd.argv[..si].iter().enumerate().filter(|_| writes) {
                    if a == "-C" || a == "--work-tree" || a == "--git-dir" {
                        if let Some(v) = cmd.argv.get(i + 1) {
                            out.push(Target { path: v.clone(), dynamic: cmd.arg_is_dynamic(i + 1) });
                        }
                    } else if let Some(v) = a.strip_prefix("--work-tree=").or_else(|| a.strip_prefix("--git-dir=")) {
                        out.push(Target { path: v.to_string(), dynamic: cmd.arg_is_dynamic(i) });
                    }
                }
            }
        }
        _ => {}
    }
    // `-o x` is found as a word of its own and as a group of one.
    let mut once: Vec<Target> = Vec::with_capacity(out.len());
    for t in out {
        if !once.contains(&t) {
            once.push(t);
        }
    }
    once
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    fn targets(s: &str) -> Vec<String> {
        parse(s).iter().flat_map(write_targets).map(|t| t.path).collect()
    }

    #[test]
    fn write_target_extraction() {
        assert_eq!(targets("cp a b /tmp/dest"), ["/tmp/dest"]);
        assert_eq!(targets("cp -t /x a b"), ["/x"]);
        assert_eq!(targets("mv a ../b"), ["a", "../b"]);
        assert_eq!(targets("touch x y"), ["x", "y"]);
        assert_eq!(targets("mkdir -p -m 755 a/b"), ["a/b"]);
        assert_eq!(targets("echo hi > out 2>&1 >> log"), ["out", "log"]);
        assert_eq!(targets("sed -i '' 's/a/b/' f1 f2"), ["f1", "f2"]);
        assert_eq!(targets("sed -i 's/a/b/' f1"), ["f1"]);
        assert_eq!(targets("sed -e 's/a/b/' -i f1"), ["f1"]);
        assert_eq!(targets("sed 's/a/b/' f1"), Vec::<String>::new());
        assert_eq!(targets("tar -czf /tmp/x.tgz src"), ["/tmp/x.tgz"]);
        assert_eq!(targets("tar -xzf a.tgz -C /opt"), ["/opt"]);
        assert_eq!(targets("curl -o /etc/x https://a"), ["/etc/x"]);
        assert_eq!(targets("git clone https://x/y.git /tmp/y"), ["/tmp/y"]);
        assert_eq!(targets("sort -o out.txt in.txt"), ["out.txt"]);
        assert_eq!(targets("ln -s target"), ["."]);
        assert_eq!(targets("ffmpeg -y -i /in/a.mov -vf scale=100:-2 /x/a.mp4 -ss 3 .y/b.png c.gif"), ["/x/a.mp4", ".y/b.png", "c.gif"]);
        assert_eq!(targets("ffmpeg -i file:/in/a.mov file:/x/a.mp4 -ss 3 file:b.mp4"), ["/x/a.mp4", "b.mp4"]);
        assert_eq!(targets("sips -Z 100 /x/a.png b.png"), ["/x/a.png", "b.png"]);
        assert_eq!(targets("sips -s format jpeg /in/a.png --out /x/a.jpg"), ["/x/a.jpg"]);
        assert_eq!(targets("djpeg -outfile /x/a.ppm a.jpg"), ["/x/a.ppm"]);
        assert_eq!(targets("cwebp -q 80 a.png -o /x/a.webp"), ["/x/a.webp"]);
        assert_eq!(targets("chmod 755 a b"), ["a", "b"]);
    }

    #[test]
    fn hard_locks() {
        for n in ["rm", "kill", "sudo", "mkfs.ext4", "newfs_apfs", "chown", "osascript"] {
            assert!(is_hard_locked(n), "{n}");
        }
        assert!(!is_hard_locked("cargo"));
    }

    /// A blocked name is refused before the lists of tools are looked at: one that is in both would take a tool away.
    #[test]
    fn no_blocked_command_is_a_tool_agents_use() {
        for n in mlc_protocol::locks::DEFAULT_LOCKS.iter().flat_map(|l| l.names) {
            let n = n.trim_end_matches('*');
            assert!(!is_read_only_tool(n) && !is_dev_tool(n) && !is_network_tool(n) && !is_python(n), "{n}");
        }
    }
}
