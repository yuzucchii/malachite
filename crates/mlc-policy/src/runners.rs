//! Package runners: programs that fetch a package and start it (`npx ngrok`, `uvx --from sqlmap python`), or start a command
//! among the packages of a project (`uv run`, `bundle exec`). They are tools of every day and are judged as such; the package
//! and what it starts are only held against the blocked commands ([`crate::parse::Parsed::fetched`]).

use crate::parse::Word;
use crate::starts::with_text;

/// What a package runner starts.
#[derive(Default)]
pub(crate) struct Fetched {
    /// The command, and each package as a command of its own.
    pub commands: Vec<Vec<Word>>,
    /// Texts that a shell runs.
    pub scripts: Vec<Word>,
}

/// Any word, as part of a subcommand.
const ANY: &str = "*";

struct Runner {
    names: &'static [&'static str],
    /// The words between the program and its package, if there are any.
    subcommand: &'static [&'static str],
    /// Options with a package …
    packages: &'static [&'static str],
    /// … a text for a shell …
    scripts: &'static [&'static str],
    /// … or another value.
    values: &'static [&'static str],
    /// Only a word with one of these in it is a package; else it is a file.
    marks: &'static [&'static str],
}

const NPM: Runner = Runner {
    names: &["npm"],
    subcommand: &["exec"],
    packages: &["-p", "--package"],
    scripts: &["-c", "--call"],
    values: &[
        "-w", "--workspace", "-C", "--prefix", "--registry", "--cache", "--userconfig", "--loglevel", "--shell", "--script-shell", "--node-options",
        "--tag",
    ],
    marks: &[],
};

const PNPM: Runner = Runner {
    names: &["pnpm"],
    subcommand: &["dlx"],
    packages: &["--package"],
    scripts: &[],
    values: &[
        "-C", "--dir", "-F", "--filter", "--registry", "--reporter", "--loglevel", "--allow-build", "--resume-from", "--workspace-concurrency",
    ],
    marks: &[],
};

const YARN: Runner =
    Runner { names: &["yarn"], subcommand: &["dlx"], packages: &["-p", "--package"], scripts: &[], values: &["--cwd"], marks: &[] };

const BUN: Runner = Runner { names: &["bun"], subcommand: &["x"], ..YARN };

const UV: Runner = Runner {
    names: &["uv"],
    subcommand: &["run"],
    packages: &["--from", "-w", "--with", "--with-editable"],
    scripts: &[],
    values: &[
        "-p", "--python", "--python-platform", "--directory", "--project", "--package", "--extra", "--no-extra", "--group", "--no-group", "--only-group",
        "--env-file", "--with-requirements", "-c", "--constraints", "-b", "--build-constraints", "--overrides", "-i", "--index", "--default-index",
        "--index-url", "--extra-index-url", "-f", "--find-links", "--index-strategy", "--keyring-provider", "--allow-insecure-host", "--resolution",
        "--prerelease", "--fork-strategy", "--exclude-newer", "--link-mode", "-C", "--config-setting", "--config-file", "--cache-dir", "--color", "-P",
        "--upgrade-package", "--reinstall-package", "--refresh-package", "--no-build-package", "--no-binary-package", "--torch-backend",
    ],
    marks: &[],
};

const DENO: Runner = Runner {
    names: &["deno"],
    subcommand: &["run"],
    packages: &[],
    scripts: &[],
    values: &["-c", "--config", "--import-map", "--cert", "--location", "--seed", "--ext", "-L", "--log-level", "--preload"],
    marks: &["npm:", "jsr:"],
};

const RUNNERS: &[Runner] = &[
    Runner { names: &["npx"], subcommand: &[], ..NPM },
    NPM,
    Runner { subcommand: &["x"], ..NPM },
    Runner { names: &["pnpx"], subcommand: &[], packages: &["-p", "--package"], ..PNPM },
    PNPM,
    Runner { subcommand: &["exec"], ..PNPM },
    YARN,
    Runner { subcommand: &["exec"], ..YARN },
    Runner { names: &["bunx"], subcommand: &[], ..YARN },
    BUN,
    Runner { names: &["uvx"], subcommand: &[], ..UV },
    Runner { subcommand: &["tool", "run"], ..UV },
    UV,
    Runner {
        names: &["pipx"],
        subcommand: &["run"],
        packages: &["--spec", "--with"],
        values: &["--python", "--pip-args", "-i", "--index-url"],
        ..YARN
    },
    Runner { names: &["poetry"], subcommand: &["run"], packages: &[], values: &["-C", "--directory", "-P", "--project"], ..YARN },
    Runner { names: &["bundle", "bundler"], subcommand: &["exec"], packages: &[], values: &["--gemfile"], ..YARN },
    Runner { names: &["rustup"], subcommand: &["run", ANY], packages: &[], values: &[], ..YARN },
    Runner { names: &["gem"], subcommand: &["exec"], packages: &["-g", "--gem"], values: &["-v", "--version"], ..YARN },
    DENO,
    Runner { subcommand: &[], ..DENO },
    Runner { subcommand: &["x"], marks: &[], ..DENO },
    Runner {
        names: &["go"],
        subcommand: &["run"],
        packages: &[],
        values: &[
            "-C", "-p", "-o", "-exec", "-tags", "-ldflags", "-gcflags", "-asmflags", "-mod", "-modfile", "-overlay", "-pkgdir", "-toolexec", "-covermode",
            "-coverpkg",
        ],
        marks: &["@"],
        ..YARN
    },
];

pub(crate) fn fetched(name: &str, rest: &[Word]) -> Fetched {
    let mut out = Fetched::default();
    for f in RUNNERS.iter().filter(|r| r.names.contains(&name)).filter_map(|r| r.read(rest)) {
        out.commands.extend(f.commands);
        out.scripts.extend(f.scripts);
    }
    out
}

impl Runner {
    /// `None` if the words are not for this runner.
    fn read(&self, rest: &[Word]) -> Option<Fetched> {
        let mut out = Fetched::default();
        let mut subcommand = self.subcommand.iter();
        let mut i = 0;
        while let Some(w) = rest.get(i) {
            let t = w.text.as_str();
            i += 1;
            if t.starts_with('-') && t != "--" {
                if let Some((v, next)) = value(self.packages, w, rest.get(i)) {
                    out.commands.extend(v.text.split(',').filter_map(package).map(|p| vec![p]));
                    i += usize::from(next);
                } else if let Some((v, next)) = value(self.scripts, w, rest.get(i)) {
                    out.scripts.push(v);
                    i += usize::from(next);
                } else if self.values.contains(&t) {
                    i += 1;
                }
                continue;
            }
            if let Some(s) = subcommand.next() {
                if *s != t && *s != ANY {
                    return None;
                }
                continue;
            }
            let cmd = &rest[if t == "--" { i } else { i - 1 }..];
            if let Some(first) = cmd.first().filter(|f| self.marks.is_empty() || self.marks.iter().any(|m| f.text.contains(m))) {
                if first.text.contains(char::is_whitespace) {
                    out.scripts.push(first.clone()); // `pnpm dlx -c 'a | b'`
                }
                out.commands.extend(package(&first.text).map(|p| [&[p], &cmd[1..]].concat()));
            }
            break;
        }
        subcommand.next().is_none().then_some(out)
    }
}

/// The value of `w`, if it is one of these options, and whether that is the next word.
fn value(options: &[&str], w: &Word, next: Option<&Word>) -> Option<(Word, bool)> {
    let t = w.text.as_str();
    if options.contains(&t) {
        return Some((next?.clone(), true));
    }
    options.iter().find_map(|o| {
        let v = t.strip_prefix(o)?;
        let v = if o.starts_with("--") { v.strip_prefix('=')? } else { v.strip_prefix('=').unwrap_or(v) };
        Some((with_text(w, v), false))
    })
}

/// The program that a package is called after: `ngrok` for `ngrok@5`, `@scope/ngrok`, `npm:ngrok@5/bin`, `ngrok==1.0`,
/// `ngrok[x]`, `git+https://host/a/ngrok.git` and `host/a/ngrok/v3@latest`.
fn package(spec: &str) -> Option<Word> {
    let (scheme, path) = spec.rsplit_once(':').unwrap_or(("", spec));
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let part = if path.starts_with('@') {
        parts.nth(1)
    } else if scheme.ends_with("npm") || scheme.ends_with("jsr") {
        parts.next()
    } else {
        let major = |p: &&str| p.strip_prefix('v').is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()) && path.contains('@'));
        parts.rfind(|p| !major(p))
    }?;
    let name = part.split(|c: char| c.is_whitespace() || "@=<>!~[#;?".contains(c)).next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let plain = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "._+-".contains(c));
    plain.then(|| Word::literal(name))
}
