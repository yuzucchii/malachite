//! The maintainer's release tool (docs/specs/updates.md §13; the procedure is docs/RELEASING.md).
//!
//! ```text
//! mlc-release keygen      make a signing key (secret file 0600, never printed) and list its public half
//! mlc-release manifest    build release.json from the built binaries (+ assets)
//! mlc-release sign        sign a release.json
//! mlc-release verify      run the updater's verification over a release directory
//! mlc-release rotate      sign a new key set (keys.json) with the old key(s)
//! mlc-release fingerprint show key ids and fingerprints
//! ```
//!
//! Exit codes: 0 success, 1 the operation failed (a signature that does not verify, a refused file, ...),
//! 2 wrong usage. The secret key is only ever read from a file named with `--key` / `--old-key` and is never
//! written to stdout or stderr. Nothing here uploads or publishes anything.
//!
//! The arguments are parsed by hand ([`args`]): Cargo manifests are frozen for this work, and the grammar is
//! small. The parser is strict (unknown flags, repeated single flags and missing values are usage errors).

use mlc_release::keys::{KeyStatement, SignatureFile, TrustedKey, TrustedKeys, key_id};
use mlc_release::manifest::{MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES, Manifest, current_platform};
use mlc_release::sign::{
    ManifestParams, append_trusted, build_manifest, fingerprint, fingerprint_spaced, generate_keypair, key_statement, manifest_bytes, public_of_secret,
    read_bounded, read_secret_file, read_trusted_file, sign_with, statement_bytes, trusted_entry, write_atomic, write_secret_file,
};
use mlc_release::verify::{VerifyContext, verify_artifact_file, verify_key_statement, verify_manifest, verify_signature};
use serde_json::json;
use std::path::{Path, PathBuf};

const MS_PER_DAY: u64 = 86_400_000;
/// Default lifetime of a manifest (docs/RELEASING.md: re-issue every 2-3 weeks).
const DEFAULT_EXPIRES_DAYS: u64 = 45;
/// A typo guard: nobody means a manifest valid for more than this.
const MAX_EXPIRES_DAYS: u64 = 400;

mod args {
    //! A small strict argument parser: `--flag value`, `--flag=value`, boolean flags, positionals, `--`.

    use std::collections::{BTreeMap, BTreeSet};

    /// What one subcommand accepts.
    pub struct Spec {
        /// Flags that take a value (canonical names, `--x`). May be given more than once.
        pub values: &'static [&'static str],
        /// Flags without a value.
        pub switches: &'static [&'static str],
        /// `(alias, canonical)`, e.g. `("-o", "--out")`.
        pub aliases: &'static [(&'static str, &'static str)],
        /// How many positional arguments (min, max).
        pub positionals: (usize, usize),
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Parsed {
        pub values: BTreeMap<String, Vec<String>>,
        pub switches: BTreeSet<String>,
        pub positionals: Vec<String>,
        pub help: bool,
    }

    impl Parsed {
        pub fn switch(&self, name: &str) -> bool {
            self.switches.contains(name)
        }

        /// The value of a flag given at most once.
        pub fn one(&self, name: &str) -> Result<Option<&str>, String> {
            match self.values.get(name).map(Vec::as_slice) {
                None | Some([]) => Ok(None),
                Some([v]) => Ok(Some(v.as_str())),
                Some(_) => Err(format!("{name} was given more than once")),
            }
        }

        pub fn required(&self, name: &str) -> Result<&str, String> {
            self.one(name)?.ok_or_else(|| format!("{name} is required"))
        }

        pub fn many(&self, name: &str) -> &[String] {
            self.values.get(name).map(Vec::as_slice).unwrap_or(&[])
        }

        pub fn number(&self, name: &str) -> Result<Option<u64>, String> {
            match self.one(name)? {
                None => Ok(None),
                Some(v) => v.parse::<u64>().map(Some).map_err(|_| format!("{name} needs a whole number, not {v:?}")),
            }
        }
    }

    pub fn parse(argv: &[String], spec: &Spec) -> Result<Parsed, String> {
        let mut out = Parsed::default();
        let mut i = 0;
        let mut only_positionals = false;
        while let Some(arg) = argv.get(i) {
            i += 1;
            if only_positionals || !arg.starts_with('-') || arg == "-" {
                out.positionals.push(arg.clone());
                continue;
            }
            if arg == "--" {
                only_positionals = true;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                out.help = true;
                continue;
            }
            let (raw_name, inline) = match arg.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_owned())),
                _ => (arg.as_str(), None),
            };
            let name = spec.aliases.iter().find(|(a, _)| *a == raw_name).map(|(_, c)| *c).unwrap_or(raw_name);
            if spec.switches.contains(&name) {
                if inline.is_some() {
                    return Err(format!("{name} does not take a value"));
                }
                out.switches.insert(name.to_owned());
            } else if spec.values.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        let v = argv.get(i).ok_or_else(|| format!("{name} needs a value"))?;
                        i += 1;
                        v.clone()
                    }
                };
                out.values.entry(name.to_owned()).or_default().push(value);
            } else {
                return Err(format!("unknown option {raw_name}"));
            }
        }
        let (min, max) = spec.positionals;
        let n = out.positionals.len();
        if !out.help && (n < min || n > max) {
            return Err(if min == max {
                format!("expected {min} argument(s), got {n}")
            } else {
                format!("expected {min} to {max} argument(s), got {n}")
            });
        }
        Ok(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const SPEC: Spec = Spec {
            values: &["--out", "--key"],
            switches: &["--json"],
            aliases: &[("-o", "--out")],
            positionals: (1, 1),
        };

        fn p(args: &[&str]) -> Result<Parsed, String> {
            parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &SPEC)
        }

        #[test]
        fn parses_values_switches_positionals() {
            let a = p(&["--out", "x", "--json", "file", "--key=k1", "--key", "k2"]).unwrap();
            assert_eq!(a.one("--out").unwrap(), Some("x"));
            assert!(a.switch("--json"));
            assert_eq!(a.many("--key"), ["k1", "k2"]);
            assert_eq!(a.positionals, ["file"]);
        }

        #[test]
        fn alias_and_equals_form() {
            assert_eq!(p(&["-o", "d", "f"]).unwrap().one("--out").unwrap(), Some("d"));
            assert_eq!(p(&["-o=d", "f"]).unwrap_err(), "unknown option -o=d");
            assert_eq!(p(&["--out=a=b", "f"]).unwrap().one("--out").unwrap(), Some("a=b"));
        }

        #[test]
        fn rejects_bad_input() {
            assert!(p(&["--nope", "f"]).unwrap_err().contains("unknown option --nope"));
            assert!(p(&["f", "--out"]).unwrap_err().contains("needs a value"));
            assert!(p(&["--json=1", "f"]).unwrap_err().contains("does not take a value"));
            assert!(p(&[]).unwrap_err().contains("expected 1"));
            assert!(p(&["a", "b"]).unwrap_err().contains("expected 1"));
            let twice = p(&["--out", "a", "--out", "b", "f"]).unwrap();
            assert!(twice.one("--out").unwrap_err().contains("more than once"));
            assert!(twice.required("--key").unwrap_err().contains("required"));
        }

        #[test]
        fn double_dash_and_help_and_numbers() {
            assert_eq!(p(&["--", "--weird"]).unwrap().positionals, ["--weird"]);
            assert!(p(&["--help"]).unwrap().help);
            // A value may look like a flag when it is given explicitly.
            assert_eq!(p(&["--out", "-x", "f"]).unwrap().one("--out").unwrap(), Some("-x"));
            let a = p(&["--out", "12", "f"]).unwrap();
            assert_eq!(a.number("--out").unwrap(), Some(12));
            assert!(p(&["--out", "-1", "f"]).unwrap().number("--out").is_err());
            assert!(p(&["--out", "1.5", "f"]).unwrap().number("--out").is_err());
            assert_eq!(a.number("--key").unwrap(), None);
        }
    }
}

use args::{Parsed, Spec};

/// How a command ends other than by success.
enum CliError {
    /// Wrong usage: print the command's help, exit 2.
    Usage(String),
    /// The operation failed: exit 1.
    Failed(String),
}

impl<E: std::fmt::Display> From<E> for CliError {
    fn from(e: E) -> Self {
        CliError::Failed(e.to_string())
    }
}

/// Usage errors from the parser.
fn usage<T>(r: Result<T, String>) -> Result<T, CliError> {
    r.map_err(CliError::Usage)
}

fn failed<T>(msg: impl Into<String>) -> Result<T, CliError> {
    Err(CliError::Failed(msg.into()))
}

const TOP_HELP: &str = "mlc-release: the maintainer's tool for signed Malachite releases (docs/RELEASING.md)

USAGE
    mlc-release <command> [options]

COMMANDS
    keygen        make a signing key; the secret goes to a 0600 file and is never printed
    manifest      build release.json from the built binaries (and assets)
    sign          sign a release.json (writes release.json.sig)
    verify        verify a release directory exactly as the updater would
    rotate        sign a new key set with the old key(s) (writes keys.json and keys.json.sig)
    fingerprint   show key ids and fingerprints of a key set or a secret key

Run `mlc-release <command> --help` for the options of a command.
Exit codes: 0 success, 1 the operation failed, 2 wrong usage.
Nothing here uploads or publishes anything.";

const KEYGEN_HELP: &str = "mlc-release keygen --out <secret-file> [--comment <text>] [--append-trusted <trusted-keys.json>] [--json]

Generates an Ed25519 signing key. The secret key is written to <secret-file> (mode 0600, created exclusively:
an existing file is never overwritten) and is NEVER printed. Prints the key id, the public key and the
fingerprint (SHA-256 of the public key; compare it out of band).

    --out FILE              where the secret goes (required; keep it OUT of the repository)
    --comment TEXT          free text stored with the public key
    --append-trusted FILE   add the public key to this key set (release/trusted-keys.json) and bump its serial
                            by one, atomically. Commit that file to ship the key in the next build.
    --json                  machine-readable output (still without the secret)";

const MANIFEST_HELP: &str = "mlc-release manifest --bin-dir <dir> --channel <stable|beta> (--store-schema <n> | --reuse <release.json>) --out <dir> [options]

Builds <out>/release.json from the five binaries in <bin-dir> (mlcd, mlc, malachite, malachite-ui, subzero):
sizes, SHA-256, modes (0755 binaries, 0644 assets). api and min_peer_api come from the build identity embedded
in the binaries; the binaries must all agree (version, commit, channel, api, min_peer_api) or nothing is built.
An existing release.json.sig in <out> is removed (it would no longer match).

    --bin-dir DIR           directory with the five binaries (required)
    --assets-dir DIR        files to ship as assets (their path relative to DIR is the artifact name)
    --channel NAME          stable | beta (required; must equal the channel the binaries were built for)
    --store-schema N        the database schema of this release's mlcd (required unless --reuse gives it)
    --reuse FILE            an earlier release.json of the same release (a re-issue with fresh dates): takes its
                            store schema, notes and min_updater unless the matching option is given. Its
                            signature is NOT checked: only those three values are used, and the new manifest is
                            built from the files, never from the old one.
    -o, --out DIR           output directory (required)
    --version V             default: the binaries' version (a mismatch is refused)
    --commit HASH           default: the binaries' commit (a mismatch is refused)
    --platform P            default: this machine (macos-aarch64 | macos-x86_64 | linux-x86_64 | linux-aarch64)
    --expires-days N        how long the manifest stays valid (default 45)
    --published-ms N        publication time, ms since the epoch (default: now)
    --notes TEXT | --notes-file FILE   changelog (markdown)
    --min-updater V         oldest updater that may install this release
    --json                  machine-readable output";

const SIGN_HELP: &str = "mlc-release sign --key <secret-file> [--key <secret-file>...] <release.json> [--json]

Signs the exact bytes of release.json and writes <release.json>.sig next to it (atomically). Refuses a file
that is not a valid manifest, or that has already expired. The signature is verified before it is written.
Give --key once per key when the key set needs a threshold above 1.";

const VERIFY_HELP: &str = "mlc-release verify <release-dir> [options]

Does what the updater does: verifies release.json.sig against the trusted keys, validates the manifest,
checks freshness, then checks every artifact file (size, SHA-256, embedded identity) under
<release-dir>/files/<version>/ if that exists, else under <release-dir> itself (an installed release).

    --trusted FILE          key set to trust (default: the one compiled into this tool, release/trusted-keys.json)
    --files DIR             where the artifact files are
    --channel NAME          require this channel (default: the manifest's own)
    --platform NAME         require this platform (default: the manifest's own)
    --now-ms N              pretend it is this time (ms since the epoch)
    --updater-version V     the updater version for the min_updater check (default: this tool's)
    --json                  machine-readable output
Exit 0 only if everything verifies.";

const ROTATE_HELP: &str = "mlc-release rotate --old-key <secret-file> [--old-key ...] --keys-file <json> --out <dir> [options]

Signs a new, complete key set (<json>, same shape as trusted-keys.json, with a higher serial) with the key(s)
of the CURRENT set, writing <out>/keys.json and <out>/keys.json.sig (docs/specs/updates.md §5.5). The
statement is checked with the verifier clients use before it is written.

    --old-key FILE          secret key(s) of the current set (as many as its threshold needs)
    --keys-file FILE        the new complete key set
    -o, --out DIR           output directory
    --current FILE          the key set clients trust now: requires serial > its serial, and verifies against it
    --issued-ms N           issue time (default: now)
    --json                  machine-readable output";

const FINGERPRINT_HELP: &str = "mlc-release fingerprint [--trusted <file>] [--key <secret-file>] [--json]

Shows, for each key: key id, fingerprint (SHA-256 of the raw public key, in groups of 8), public key,
validity window and comment. Without options: the key set compiled into this tool. Compare the fingerprint
with the one published out of band, and with `mlc update keys`.

    --trusted FILE          a key set file
    --key FILE              a secret key: shows its public half (the secret is not shown)
    --json                  machine-readable output";

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0)
}

fn print_json(v: &serde_json::Value) -> Result<(), CliError> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn warn_loose(path: &Path) {
    eprintln!("warning: {} is readable by other users; run: chmod 600 {}", path.display(), path.display());
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&argv));
}

fn run(argv: &[String]) -> i32 {
    let Some((cmd, rest)) = argv.split_first() else {
        eprintln!("{TOP_HELP}");
        return 2;
    };
    let (help, result) = match cmd.as_str() {
        "-h" | "--help" | "help" => {
            match rest.first().map(String::as_str) {
                Some("keygen") => println!("{KEYGEN_HELP}"),
                Some("manifest") => println!("{MANIFEST_HELP}"),
                Some("sign") => println!("{SIGN_HELP}"),
                Some("verify") => println!("{VERIFY_HELP}"),
                Some("rotate") => println!("{ROTATE_HELP}"),
                Some("fingerprint") => println!("{FINGERPRINT_HELP}"),
                _ => println!("{TOP_HELP}"),
            }
            return 0;
        }
        "keygen" => (KEYGEN_HELP, cmd_keygen(rest)),
        "manifest" => (MANIFEST_HELP, cmd_manifest(rest)),
        "sign" => (SIGN_HELP, cmd_sign(rest)),
        "verify" => (VERIFY_HELP, cmd_verify(rest)),
        "rotate" => (ROTATE_HELP, cmd_rotate(rest)),
        "fingerprint" => (FINGERPRINT_HELP, cmd_fingerprint(rest)),
        other => {
            eprintln!("mlc-release: unknown command {other:?}\n\n{TOP_HELP}");
            return 2;
        }
    };
    match result {
        Ok(Done::Ok) => 0,
        Ok(Done::Help) => {
            println!("{help}");
            0
        }
        Ok(Done::Refused) => 1,
        Err(CliError::Usage(msg)) => {
            eprintln!("mlc-release {cmd}: {msg}\n\n{help}");
            2
        }
        Err(CliError::Failed(msg)) => {
            eprintln!("mlc-release {cmd}: {msg}");
            1
        }
    }
}

/// How a command that did not error ended.
enum Done {
    Ok,
    /// `--help` was asked for.
    Help,
    /// The command ran and reported (itself) that the thing it checked is not good.
    Refused,
}

fn parse(argv: &[String], spec: &Spec) -> Result<Parsed, CliError> {
    usage(args::parse(argv, spec))
}

// ───────────────────────────────────────── keygen ─────────────────────────────────────────

fn cmd_keygen(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(
        argv,
        &Spec { values: &["--out", "--comment", "--append-trusted"], switches: &["--json"], aliases: &[("-o", "--out")], positionals: (0, 0) },
    )?;
    if a.help {
        return Ok(Done::Help);
    }
    let out = PathBuf::from(usage(a.required("--out"))?);
    let comment = usage(a.one("--comment"))?.unwrap_or("").to_owned();
    let append = usage(a.one("--append-trusted"))?.map(PathBuf::from);
    // Everything that can be checked is checked before a key exists: a bad key-set path must not leave an
    // orphaned secret behind.
    if let Some(path) = &append {
        read_trusted_file(path)?;
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return failed(format!("{} is a symbolic link: pass the real path", path.display()));
        }
    }
    let pair = generate_keypair()?;
    write_secret_file(&out, &pair)?;
    let entry = trusted_entry(&pair.public, &comment, 0, None);
    let appended = match &append {
        Some(path) => match append_trusted(path, entry.clone()) {
            Ok(set) => Some(set.serial),
            Err(e) => {
                // The secret exists and is the only copy of the private half: keep it, say how to finish.
                return failed(format!(
                    "the key {} was created in {}, but adding it to {} failed: {e}. Add this entry to the key set by hand and raise its serial:\n{}",
                    entry.keyid,
                    out.display(),
                    path.display(),
                    serde_json::to_string_pretty(&entry)?
                ));
            }
        },
        None => None,
    };
    if a.switch("--json") {
        print_json(&json!({
            "keyid": entry.keyid,
            "public": entry.public,
            "fingerprint": fingerprint(&pair.public),
            "secret_file": out.display().to_string(),
            "trusted_entry": entry,
            "appended_to": append.as_ref().map(|p| p.display().to_string()),
            "serial": appended,
        }))?;
    } else {
        println!("keyid:       {}", entry.keyid);
        println!("public:      {}", entry.public);
        println!("fingerprint: {}", fingerprint_spaced(&pair.public));
        println!("secret file: {} (mode 0600; back it up offline, never commit it)", out.display());
        match (&append, appended) {
            (Some(p), Some(serial)) => println!("added to {} (serial is now {serial}): commit that file to ship the key", p.display()),
            _ => println!("not added to any key set: use --append-trusted release/trusted-keys.json, or add the entry by hand"),
        }
    }
    Ok(Done::Ok)
}

// ───────────────────────────────────────── manifest ─────────────────────────────────────────

fn cmd_manifest(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(
        argv,
        &Spec {
            values: &[
                "--bin-dir",
                "--assets-dir",
                "--channel",
                "--store-schema",
                "--out",
                "--version",
                "--commit",
                "--platform",
                "--expires-days",
                "--published-ms",
                "--notes",
                "--notes-file",
                "--min-updater",
                "--reuse",
            ],
            switches: &["--json"],
            aliases: &[("-o", "--out")],
            positionals: (0, 0),
        },
    )?;
    if a.help {
        return Ok(Done::Help);
    }
    let bin_dir = PathBuf::from(usage(a.required("--bin-dir"))?);
    let assets_dir = usage(a.one("--assets-dir"))?.map(PathBuf::from);
    let channel = usage(a.required("--channel"))?.to_owned();
    let reused: Option<Manifest> = match usage(a.one("--reuse"))? {
        Some(f) => {
            let bytes = read_bounded(Path::new(f), u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX))?;
            Some(Manifest::parse(&bytes).map_err(|e| CliError::Failed(format!("--reuse {f}: {e}")))?)
        }
        None => None,
    };
    let store_schema = match (usage(a.number("--store-schema"))?, &reused) {
        (Some(n), _) => u32::try_from(n).map_err(|_| CliError::Usage("--store-schema is too large".into()))?,
        (None, Some(old)) => old.store_schema,
        (None, None) => return Err(CliError::Usage("--store-schema is required (or --reuse an earlier release.json)".into())),
    };
    let out = PathBuf::from(usage(a.required("--out"))?);
    if !matches!(channel.as_str(), "stable" | "beta") {
        return Err(CliError::Usage(format!("--channel must be stable or beta, not {channel:?} (dev builds have no feed)")));
    }
    let platform = usage(a.one("--platform"))?.map(str::to_owned).unwrap_or_else(current_platform);
    if platform.starts_with("unsupported-") {
        return failed(format!("this machine is {platform}: pass --platform (macos-aarch64, macos-x86_64, linux-x86_64 or linux-aarch64)"));
    }
    let days = usage(a.number("--expires-days"))?.unwrap_or(DEFAULT_EXPIRES_DAYS);
    if days == 0 || days > MAX_EXPIRES_DAYS {
        return Err(CliError::Usage(format!("--expires-days must be 1 to {MAX_EXPIRES_DAYS}")));
    }
    let published_ms = usage(a.number("--published-ms"))?.unwrap_or_else(now_ms);
    let expires_ms = days
        .checked_mul(MS_PER_DAY)
        .and_then(|d| published_ms.checked_add(d))
        .ok_or_else(|| CliError::Usage("the expiry does not fit in a timestamp".into()))?;
    let notes = match (usage(a.one("--notes"))?, usage(a.one("--notes-file"))?) {
        (Some(_), Some(_)) => return Err(CliError::Usage("--notes and --notes-file exclude each other".into())),
        (Some(n), None) => n.to_owned(),
        (None, Some(f)) => {
            let bytes = read_bounded(Path::new(f), 256 << 10)?;
            String::from_utf8(bytes).map_err(|_| CliError::Failed(format!("{f} is not UTF-8 text")))?
        }
        (None, None) => reused.as_ref().map(|old| old.notes.clone()).unwrap_or_default(),
    };
    // Version and commit default to what the binaries say; build_manifest then insists that all five agree
    // with them (and with the declared channel).
    let reference = mlc_protocol::build::read_embedded(&bin_dir.join("mlcd"))
        .ok_or_else(|| CliError::Failed(format!("{} has no embedded build identity: build it from this tree (script/release.sh)", bin_dir.join("mlcd").display())))?;
    let version = usage(a.one("--version"))?.map(str::to_owned).unwrap_or(reference.version);
    let commit = usage(a.one("--commit"))?.map(str::to_owned).unwrap_or(reference.commit);
    let params = ManifestParams { channel, platform, version, commit, notes, published_ms, expires_ms, store_schema };
    let mut manifest = build_manifest(&bin_dir, assets_dir.as_deref(), &params)?;
    if let Some(old) = &reused {
        // A re-issue changes only the dates: it must not sign files that differ from what the previous manifest
        // vouched for (a feed tree altered after publication would otherwise be signed afresh).
        refuse_changed_files(old, &manifest)?;
    }
    let min_updater = usage(a.one("--min-updater"))?.map(str::to_owned).or_else(|| reused.as_ref().and_then(|old| old.min_updater.clone()));
    if let Some(min) = min_updater {
        semver::Version::parse(&min).map_err(|e| CliError::Usage(format!("min updater {min:?}: {e}")))?;
        manifest.min_updater = Some(min);
    }
    // Read it back through the parser clients use, from the exact bytes that will be signed.
    let bytes = manifest_bytes(&manifest)?;
    Manifest::parse(&bytes)?;
    std::fs::create_dir_all(&out).map_err(|e| CliError::Failed(format!("cannot create {}: {e}", out.display())))?;
    let target = out.join("release.json");
    write_atomic(&target, &bytes, 0o644)?;
    let stale = out.join("release.json.sig");
    let removed_sig = match std::fs::remove_file(&stale) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return failed(format!("cannot remove the stale {}: {e}", stale.display())),
    };
    let total = manifest.total_size();
    if a.switch("--json") {
        print_json(&json!({
            "manifest": target.display().to_string(),
            "version": manifest.version,
            "commit": manifest.commit,
            "channel": manifest.channel,
            "platform": manifest.platform,
            "api": manifest.api,
            "min_peer_api": manifest.min_peer_api,
            "store_schema": manifest.store_schema,
            "published_ms": manifest.published_ms,
            "expires_ms": manifest.expires_ms,
            "artifacts": manifest.artifacts.len(),
            "bytes": total,
            "removed_stale_signature": removed_sig,
        }))?;
    } else {
        println!("wrote {}", target.display());
        println!(
            "release {}+{} ({} / {}), api {}, min_peer_api {}, store schema {}",
            manifest.version, manifest.commit, manifest.channel, manifest.platform, manifest.api, manifest.min_peer_api, manifest.store_schema
        );
        println!("{} artifacts, {total} bytes, valid for {days} days", manifest.artifacts.len());
        if removed_sig {
            println!("removed the old release.json.sig: sign the new manifest with `mlc-release sign`");
        }
    }
    Ok(Done::Ok)
}

/// `--reuse` is a re-issue of the same release: every artifact of the new manifest must equal the previous one's
/// (same names, paths, sizes, digests and modes), and none may be added or dropped.
fn refuse_changed_files(old: &Manifest, new: &Manifest) -> Result<(), CliError> {
    let mut problems = Vec::new();
    for art in &new.artifacts {
        match old.artifacts.iter().find(|o| o.name == art.name) {
            None => problems.push(format!("{} is not in the previous manifest", art.name)),
            Some(o) if (o.path.as_str(), o.size, o.sha256.as_str(), o.mode) != (art.path.as_str(), art.size, art.sha256.as_str(), art.mode) => {
                problems.push(format!("{} differs from the previous manifest (digest {} instead of {})", art.name, art.sha256, o.sha256));
            }
            Some(_) => {}
        }
    }
    for o in &old.artifacts {
        if !new.artifacts.iter().any(|art| art.name == o.name) {
            problems.push(format!("{} is in the previous manifest but not in --bin-dir/--assets-dir", o.name));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    failed(format!(
        "--reuse is a re-issue and may change only the dates, but the files differ from the previous manifest, so nothing was written: {}",
        problems.join("; ")
    ))
}

// ───────────────────────────────────────── sign ─────────────────────────────────────────

fn cmd_sign(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(argv, &Spec { values: &["--key"], switches: &["--json"], aliases: &[], positionals: (1, 1) })?;
    if a.help {
        return Ok(Done::Help);
    }
    let keys = a.many("--key");
    if keys.is_empty() {
        return Err(CliError::Usage("--key is required".into()));
    }
    let file = PathBuf::from(a.positionals.first().map(String::as_str).unwrap_or_default());
    let bytes = read_bounded(&file, u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX))?;
    let manifest = Manifest::parse(&bytes).map_err(|e| CliError::Failed(format!("{} is not a valid manifest, nothing was signed: {e}", file.display())))?;
    if manifest.expires_ms <= now_ms() {
        return failed(format!("{} has already expired: build a fresh one with `mlc-release manifest`", file.display()));
    }
    let mut secrets = Vec::new();
    for k in keys {
        let path = Path::new(k);
        let secret = read_secret_file(path)?;
        if secret.loose_permissions {
            warn_loose(path);
        }
        secrets.push(secret.secret_pkcs8_b64);
    }
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let sig = sign_with(&refs, &bytes)?;
    let target = PathBuf::from(format!("{}.sig", file.display()));
    write_atomic(&target, &sig, 0o644)?;
    let mut ids = Vec::new();
    for s in &secrets {
        ids.push(key_id(&public_of_secret(s)?));
    }
    if a.switch("--json") {
        print_json(&json!({ "signature": target.display().to_string(), "keyids": ids, "version": manifest.version }))?;
    } else {
        println!("wrote {} (signed by {})", target.display(), ids.join(", "));
    }
    Ok(Done::Ok)
}

// ───────────────────────────────────────── verify ─────────────────────────────────────────

/// `channel` and `platform` of a manifest that has not been verified yet: only used to choose what the
/// verifier is told to expect, and checked by it afterwards against the signed document.
fn claimed_target(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let v: serde_json::Value = serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null);
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    (get("channel"), get("platform"))
}

fn cmd_verify(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(
        argv,
        &Spec {
            values: &["--trusted", "--files", "--channel", "--platform", "--now-ms", "--updater-version"],
            switches: &["--json"],
            aliases: &[],
            positionals: (1, 1),
        },
    )?;
    if a.help {
        return Ok(Done::Help);
    }
    let json_out = a.switch("--json");
    let dir = PathBuf::from(a.positionals.first().map(String::as_str).unwrap_or_default());
    let trusted = match usage(a.one("--trusted"))? {
        Some(p) => read_trusted_file(Path::new(p))?,
        None => TrustedKeys::embedded().clone(),
    };
    let updater_version = match usage(a.one("--updater-version"))? {
        Some(v) => semver::Version::parse(v).map_err(|e| CliError::Usage(format!("--updater-version {v:?}: {e}")))?,
        None => semver::Version::parse(env!("CARGO_PKG_VERSION"))?,
    };
    let now = usage(a.number("--now-ms"))?.unwrap_or_else(now_ms);
    let manifest_path = dir.join("release.json");
    let manifest_raw = read_bounded(&manifest_path, u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX))?;
    let sig_raw = read_bounded(&dir.join("release.json.sig"), u64::try_from(MAX_SIGNATURE_BYTES).unwrap_or(u64::MAX))
        .map_err(|e| CliError::Failed(format!("{e} (sign the manifest with `mlc-release sign`)")))?;
    let (claimed_channel, claimed_platform) = claimed_target(&manifest_raw);
    let channel = usage(a.one("--channel"))?.map(str::to_owned).or(claimed_channel).unwrap_or_default();
    let platform = usage(a.one("--platform"))?.map(str::to_owned).or(claimed_platform).unwrap_or_default();
    let ctx = VerifyContext::new(now, &platform, &channel, updater_version);

    let manifest = match verify_manifest(&trusted, &manifest_raw, &sig_raw, &ctx) {
        Ok(m) => m,
        Err(e) => {
            if json_out {
                print_json(&json!({ "ok": false, "stage": "manifest", "error": e.to_string() }))?;
                return Ok(Done::Refused);
            }
            return failed(format!("{}: {e}", manifest_path.display()));
        }
    };
    let signers = verify_signature(&trusted, &manifest_raw, &sig_raw, now).unwrap_or_default();

    // Where the artifact files are: an explicit directory, the feed layout, or an installed release.
    let root = match usage(a.one("--files"))? {
        Some(f) => PathBuf::from(f),
        None => {
            let feed_layout = dir.join("files").join(&manifest.version);
            if feed_layout.is_dir() { feed_layout } else { dir.clone() }
        }
    };
    let mut problems: Vec<String> = Vec::new();
    for art in &manifest.artifacts {
        // The manifest has been validated: every path is relative, normalised and free of `..`.
        if let Err(e) = verify_artifact_file(&root.join(&art.path), art, &manifest) {
            problems.push(e.to_string());
        }
    }
    let ok = problems.is_empty();
    if json_out {
        print_json(&json!({
            "ok": ok,
            "version": manifest.version,
            "commit": manifest.commit,
            "channel": manifest.channel,
            "platform": manifest.platform,
            "expires_ms": manifest.expires_ms,
            "signed_by": signers,
            "artifacts": manifest.artifacts.len(),
            "bytes": manifest.total_size(),
            "files_root": root.display().to_string(),
            "problems": problems,
        }))?;
    } else {
        println!("{}: release {}+{} ({} / {})", if ok { "OK" } else { "FAILED" }, manifest.version, manifest.commit, manifest.channel, manifest.platform);
        println!("signed by {}", if signers.is_empty() { "(unknown)".to_owned() } else { signers.join(", ") });
        println!("expires in {} days", manifest.expires_ms.saturating_sub(now) / MS_PER_DAY);
        println!("{} artifacts, {} bytes, under {}", manifest.artifacts.len(), manifest.total_size(), root.display());
        for p in &problems {
            println!("  problem: {p}");
        }
    }
    Ok(if ok { Done::Ok } else { Done::Refused })
}

// ───────────────────────────────────────── rotate ─────────────────────────────────────────

fn cmd_rotate(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(
        argv,
        &Spec {
            values: &["--old-key", "--keys-file", "--out", "--current", "--issued-ms"],
            switches: &["--json"],
            aliases: &[("-o", "--out")],
            positionals: (0, 0),
        },
    )?;
    if a.help {
        return Ok(Done::Help);
    }
    let old_keys = a.many("--old-key");
    if old_keys.is_empty() {
        return Err(CliError::Usage("--old-key is required".into()));
    }
    let new_set = read_trusted_file(Path::new(usage(a.required("--keys-file"))?))?;
    let out = PathBuf::from(usage(a.required("--out"))?);
    let issued = usage(a.number("--issued-ms"))?.unwrap_or_else(now_ms);
    let current = match usage(a.one("--current"))? {
        Some(p) => Some(read_trusted_file(Path::new(p))?),
        None => None,
    };

    let statement: KeyStatement = key_statement(&new_set, issued);
    statement.check_shape()?;
    if statement.serial == 0 {
        return failed("the new key set has serial 0: raise its serial above the one clients have (an old or equal serial is never accepted)");
    }
    if let Some(cur) = &current
        && statement.serial <= cur.serial
    {
        return failed(format!("the new key set has serial {}, the current one {}: raise it (clients ignore a statement that is not newer)", statement.serial, cur.serial));
    }
    let mut secrets = Vec::new();
    let mut old_entries: Vec<TrustedKey> = Vec::new();
    for k in old_keys {
        let path = Path::new(k);
        let secret = read_secret_file(path)?;
        if secret.loose_permissions {
            warn_loose(path);
        }
        old_entries.push(trusted_entry(&public_of_secret(&secret.secret_pkcs8_b64)?, "", 0, None));
        secrets.push(secret.secret_pkcs8_b64);
    }
    let bytes = statement_bytes(&statement)?;
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let sig = sign_with(&refs, &bytes)?;
    // Check it the way a client will: against the set it trusts now, or (without --current) against the old
    // key(s) alone, all of which are required.
    let effective = match current {
        Some(c) => c,
        None => TrustedKeys { format: 1, serial: 0, threshold: u32::try_from(old_entries.len()).unwrap_or(u32::MAX), keys: old_entries },
    };
    verify_key_statement(&effective, &bytes, &sig, issued).map_err(|e| {
        CliError::Failed(format!("the statement would not be accepted by clients, nothing was written: {e} (is --old-key a key of the current set? is --current the set clients have?)"))
    })?;
    std::fs::create_dir_all(&out).map_err(|e| CliError::Failed(format!("cannot create {}: {e}", out.display())))?;
    let keys_path = out.join("keys.json");
    let sig_path = out.join("keys.json.sig");
    write_atomic(&keys_path, &bytes, 0o644)?;
    write_atomic(&sig_path, &sig, 0o644)?;
    let parsed: SignatureFile = serde_json::from_slice(&sig)?;
    let signed_by: Vec<&str> = parsed.signatures.iter().map(|s| s.keyid.as_str()).collect();
    if a.switch("--json") {
        print_json(&json!({
            "keys": keys_path.display().to_string(),
            "signature": sig_path.display().to_string(),
            "serial": statement.serial,
            "issued_ms": issued,
            "signed_by": signed_by,
            "new_keyids": statement.keys.iter().map(|k| k.keyid.as_str()).collect::<Vec<_>>(),
        }))?;
    } else {
        println!("wrote {} and {}", keys_path.display(), sig_path.display());
        println!("serial {}, {} key(s), signed by {}", statement.serial, statement.keys.len(), signed_by.join(", "));
        println!("publish both next to the feed (<base>/keys.json and <base>/keys.json.sig) and ship the same set in release/trusted-keys.json");
    }
    Ok(Done::Ok)
}

// ───────────────────────────────────────── fingerprint ─────────────────────────────────────────

fn window(k: &TrustedKey) -> String {
    match k.not_after_ms {
        Some(end) => format!("{}..{}", k.not_before_ms, end),
        None => format!("{}..", k.not_before_ms),
    }
}

fn cmd_fingerprint(argv: &[String]) -> Result<Done, CliError> {
    let a = parse(argv, &Spec { values: &["--trusted", "--key"], switches: &["--json"], aliases: &[], positionals: (0, 0) })?;
    if a.help {
        return Ok(Done::Help);
    }
    let secret = match usage(a.one("--key"))? {
        Some(p) => {
            let s = read_secret_file(Path::new(p))?;
            Some(public_of_secret(&s.secret_pkcs8_b64)?)
        }
        None => None,
    };
    let trusted_arg = usage(a.one("--trusted"))?;
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut serial = None;
    if let Some(public) = &secret {
        rows.push(json!({ "source": "secret key", "keyid": key_id(public), "fingerprint": fingerprint(public), "public": base64_of(public) }));
        lines.push(format!("secret key\n  keyid:       {}\n  fingerprint: {}\n  public:      {}", key_id(public), fingerprint_spaced(public), base64_of(public)));
    }
    if trusted_arg.is_some() || secret.is_none() {
        let set = match trusted_arg {
            Some(p) => read_trusted_file(Path::new(p))?,
            None => TrustedKeys::embedded().clone(),
        };
        serial = Some(set.serial);
        if set.keys.is_empty() {
            lines.push("the key set is empty: no release can be verified until `mlc-release keygen --append-trusted` adds a key".into());
        }
        for k in &set.keys {
            let public = k.public_bytes();
            rows.push(json!({
                "source": "key set",
                "keyid": k.keyid,
                "valid": public.is_some(),
                "fingerprint": public.as_ref().map(fingerprint),
                "public": k.public,
                "not_before_ms": k.not_before_ms,
                "not_after_ms": k.not_after_ms,
                "comment": k.comment,
            }));
            let fp = public.as_ref().map(fingerprint_spaced).unwrap_or_else(|| "MALFORMED (alg, public key and keyid disagree): this key is ignored by clients".into());
            lines.push(format!("{}\n  fingerprint: {fp}\n  public:      {}\n  valid:       {}\n  comment:     {}", k.keyid, k.public, window(k), k.comment));
        }
    }
    if a.switch("--json") {
        print_json(&json!({ "serial": serial, "keys": rows }))?;
    } else {
        if let Some(s) = serial {
            println!("key set serial {s}");
        }
        for l in lines {
            println!("{l}");
        }
    }
    Ok(Done::Ok)
}

fn base64_of(public: &[u8; 32]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(public)
}
