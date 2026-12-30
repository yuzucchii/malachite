//! Programs that start another one (`flock x.lock cmd`, `strace cmd`). They are asked about like every unknown program; what
//! they start is judged besides, so that a blocked command is not hidden behind them. (The wrappers of every day, `nice`,
//! `env` or `xargs`, are peeled off in `parse.rs`.)

use crate::parse::{Word, skip_opts};

/// What `name` starts.
#[derive(Default)]
pub(crate) struct Started {
    /// A command, word for word.
    pub words: Vec<Word>,
    /// Texts that a shell runs.
    pub scripts: Vec<Word>,
}

struct Starter {
    names: &'static [&'static str],
    /// Options with a value.
    short: &'static [&'static str],
    long: &'static [&'static str],
    /// Words between the options and the command.
    before: usize,
}

const fn starter(names: &'static [&'static str], short: &'static [&'static str], long: &'static [&'static str], before: usize) -> Starter {
    Starter { names, short, long, before }
}

const STARTERS: &[Starter] = &[
    starter(&["linux32", "linux64", "i386", "x86_64", "catchsegv", "coproc", "prlimit", "entr"], &[], &[], 0),
    starter(&["ionice"], &["-c", "-n"], &["--class", "--classdata"], 0),
    starter(&["taskset"], &[], &[], 1),
    starter(&["chrt"], &["-T", "-P", "-D"], &["--sched-runtime", "--sched-period", "--sched-deadline"], 1),
    starter(&["repeat"], &[], &[], 1),
    starter(&["flock"], &["-w", "-E"], &["--timeout", "--wait", "--conflict-exit-code"], 1),
    starter(
        &["xvfb-run"],
        &["-n", "-s", "-f", "-e", "-p", "-w"],
        &["--server-num", "--server-args", "--auth-file", "--error-file", "--xauth-protocol", "--wait"],
        0,
    ),
    starter(
        &["numactl"],
        &["-i", "-w", "-N", "-m", "-C", "-p", "-P", "-L", "-S", "-f", "-M", "-I"],
        &["--interleave", "--weighted-interleave", "--cpunodebind", "--membind", "--physcpubind", "--preferred", "--length", "--shm", "--file"],
        0,
    ),
    starter(
        &["strace"],
        &["-e", "-o", "-s", "-p", "-P", "-u", "-E", "-a", "-b", "-I", "-O", "-S", "-U", "-X"],
        &["--trace", "--output", "--attach", "--env", "--user", "--trace-path", "--string-limit"],
        0,
    ),
    starter(
        &["ltrace"],
        &["-e", "-o", "-s", "-p", "-u", "-a", "-A", "-D", "-F", "-l", "-n", "-w", "-x"],
        &["--output", "--config", "--library", "--indent", "--where", "--align"],
        0,
    ),
];

pub(crate) fn started(name: &str, rest: &[Word]) -> Started {
    let words = |w: &[Word]| Started { words: w.to_vec(), ..Default::default() };
    let behind = |rest: &[Word], short: &[&str], long: &[&str], before: usize| match skip_opts(rest, short, long) {
        Some(i) => rest.get(i + before..).unwrap_or_default().to_vec(),
        None => Vec::new(),
    };
    let of_pid = || matches!(name, "ionice" | "taskset" | "chrt" | "prlimit") && rest.iter().any(|w| matches!(w.text.as_str(), "-p" | "--pid"));
    if let Some(s) = STARTERS.iter().find(|s| s.names.contains(&name)).filter(|_| !of_pid()) {
        let cmd = behind(rest, s.short, s.long, s.before);
        if name == "flock" && cmd.first().is_some_and(|w| matches!(w.text.as_str(), "-c" | "--command")) {
            return Started { scripts: cmd.into_iter().skip(1).take(1).collect(), ..Default::default() };
        }
        return Started { words: cmd, ..Default::default() };
    }
    match name {
        // `setarch [arch] [options] cmd`
        "setarch" => {
            let cmd = behind(rest, &[], &[], 0);
            let arch = cmd.first().is_some_and(|w| ["86", "linux", "arm", "aarch", "ppc", "s390", "uname"].iter().any(|a| w.text.contains(a)));
            words(&if arch { behind(&cmd[1..], &[], &[], 0) } else { cmd })
        }
        "script" => match option_word(rest, 'c', "--command", "EmBIOT") {
            Some(s) => Started { scripts: vec![s], ..Default::default() },
            None => words(&behind(rest, &["-t"], &[], 1)), // that of a Mac: `script file cmd`
        },
        "parallel" => {
            let short = ["-j", "-P", "-S", "-I", "-a", "-n", "-N", "-L", "-s", "-d", "-C", "-E"];
            let long = [
                "--jobs", "--sshlogin", "--joblog", "--results", "--tmpdir", "--arg-file", "--delay", "--timeout", "--retries", "--colsep",
                "--max-args", "--max-procs", "--workdir", "--wd", "--halt", "--load", "--tagstring",
            ];
            let cmd = behind(rest, &short, &long, 0);
            let text: Vec<&str> = cmd.iter().map(|w| w.text.as_str()).take_while(|w| !w.starts_with(":::")).collect();
            Started { scripts: (!text.is_empty()).then(|| Word::literal(&text.join(" "))).into_iter().collect(), ..Default::default() }
        }
        "hyperfine" => Started { scripts: hyperfine(rest), ..Default::default() },
        "fd" | "fdfind" => {
            let runs = |t: &str| {
                matches!(t, "--exec" | "--exec-batch")
                    || t.strip_prefix('-').is_some_and(|f| f.ends_with(['x', 'X']) && f.chars().all(|c| c.is_ascii_alphabetic()))
            };
            let at = rest.iter().position(|w| runs(&w.text)).map_or(rest.len(), |i| i + 1);
            Started { words: rest[at..].iter().take_while(|w| w.text != ";").cloned().collect(), ..Default::default() }
        }
        "coreutils" => {
            let prog = |w: &Word| Some(w.text.strip_prefix("--coreutils-prog")?.trim_start_matches("-shebang").trim_start_matches('=').to_string());
            match rest.iter().enumerate().find_map(|(i, w)| Some((i, prog(w)?))) {
                Some((i, p)) => words(&[&[Word::literal(&p)], &rest[i + 1..]].concat()),
                None => Started::default(),
            }
        }
        // The program that loads the others: `/lib64/ld-linux-x86-64.so.2 /bin/rm x`.
        _ if ["ld-linux", "ld-musl", "ld.so", "ld64.so"].iter().any(|l| name.starts_with(l)) => {
            let long = ["--library-path", "--preload", "--audit", "--argv0", "--inhibit-rpath", "--glibc-hwcaps-prepend", "--glibc-hwcaps-mask"];
            words(&behind(rest, &[], &long, 0))
        }
        _ => Started::default(),
    }
}

/// Every word of `hyperfine` that is no option, and what it runs before and after.
fn hyperfine(rest: &[Word]) -> Vec<Word> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let t = rest[i].text.as_str();
        i += match t {
            "-P" | "--parameter-scan" => 4,
            "-L" | "--parameter-list" => 3,
            "-w" | "-m" | "-M" | "-r" | "-S" | "-n" | "-D" | "-u" | "--warmup" | "--min-runs" | "--max-runs" | "--runs" | "--shell"
            | "--command-name" | "--style" | "--time-unit" | "--output" | "--input" | "--sort" | "--parameter-step-size" => 2,
            _ if t.starts_with("--export-") => 2,
            _ => {
                let before = t.split_once('=').filter(|(k, _)| matches!(*k, "--setup" | "--prepare" | "--conclude" | "--cleanup"));
                match before {
                    Some((_, v)) => out.push(with_text(&rest[i], v)),
                    None if !t.starts_with('-') => out.push(rest[i].clone()),
                    None => {}
                }
                1
            }
        };
    }
    out
}

pub(crate) fn with_text(w: &Word, text: &str) -> Word {
    let mut w = w.clone();
    w.text = text.to_string();
    w
}

/// The value of an option: `-o V`, `-oV`, in a group (`-ao V`), `--output V` or `--output=V`, which may be shortened.
/// `takes_value`: the other short options that take one.
pub(crate) fn option_word(words: &[Word], short: char, long: &str, takes_value: &str) -> Option<Word> {
    for (i, w) in words.iter().enumerate() {
        let next = || words.get(i + 1).cloned();
        if let Some(flag) = w.text.strip_prefix("--") {
            let (k, v) = flag.split_once('=').map_or((flag, None), |(k, v)| (k, Some(v)));
            if !k.is_empty() && long[2..].starts_with(k) {
                return v.map(|v| with_text(w, v)).or_else(next);
            }
        } else if let Some(flags) = w.text.strip_prefix('-') {
            for (at, c) in flags.char_indices() {
                if c == short {
                    return Some(&flags[at + 1..]).filter(|v| !v.is_empty()).map(|v| with_text(w, v)).or_else(next);
                }
                if takes_value.contains(c) {
                    break;
                }
            }
        }
    }
    None
}
