//! Command permission engine: tree-sitter-bash parsing, hard locks, cached
//! approvals, and a Seatbelt sandbox.
//!
//! * [`parse`] extracts the simple commands a shell line would run.
//! * [`Policy`] decides `Allow` / `Ask` / `Deny` for a command or a file write
//!   given a [`CommandCtx`] (agent, category, workdir, mode), with scoped
//!   approvals, TOML rule overrides ([`RuleSet`]) and a decision cache.
//! * [`sandbox::exec`] runs a command under `sandbox-exec` with a generated
//!   profile, a timeout that kills the whole process group, and tail-truncated
//!   output. [`browsers`] gives those commands a headless Chromium that starts
//!   inside the profile, and a private Playwright registry.
//!
//! Skills and media (docs/specs/skills.md): [`skill_scan::scan_shell`] (static analysis of skill shell text),
//! [`git_clone`] (the daemon's hardened clone plan and the check of an agent's own `git clone`),
//! [`skill_run`] (check and sandbox request for a skill script, shelf read-only) and [`media`] (the
//! `convert_media` planner for ImageMagick, sips and ffmpeg, tool detection, argv audit).
//!
//! Mode semantics: `ReadOnly` allows only read-only commands; `WorkspaceWrite`
//! allows read-only tools, common dev tools and writes inside the workdir (temp
//! dirs included); `FullAuto` turns every non-strict `Ask` into `Allow`. `Deny`
//! (hard locks, credential paths) always stays `Deny`. *Strict* asks — commands
//! that cannot be analyzed statically (`$X`, `$(…)` as a command name, dynamic
//! `sh -c`, syntax errors), writes to protected system/dotfile locations, and
//! explicit `ask` rules — are asked even in `FullAuto`. An uncertain *place* is
//! no question while the sandbox encloses the commands ([`Policy::set_enclosed`]).

pub mod browsers;
mod classify;
#[cfg(target_os = "linux")]
pub mod enclosed;
mod heredoc;
pub mod parse;
mod pathutil;
mod policy;
pub mod rules;
mod runners;
pub mod sandbox;
mod shquote;
mod signature;
mod starts;
mod vars;
pub mod skill_scan;
pub mod git_clone;
pub mod skill_run;
pub mod media;

pub use classify::is_hard_locked;
pub use mlc_protocol::{AgentId, CategoryId, PermissionMode, PermissionScope, PolicyDecision};
pub use parse::{parse, parse_full, Parsed, Redirect, RedirectKind, SimpleCommand};
pub use pathutil::{is_never_read, is_secret_path, never_read, normalize as normalize_path, secret_dirs, HOME_SECRETS, OPEN_TO_CLAUDE};
pub use policy::{Analysis, Approval, CommandCtx, Need, Policy, SIGNATURE_SEPARATOR};
pub use rules::{Blocked, DefaultsTable, Rule, RuleDecision, RuleSet, RulesError};
pub use sandbox::{exec, exec_guarded, ExecError, ExecOutput, ExecRequest};
pub use shquote::{sh_join, sh_quote};
pub use signature::signature;
pub use skill_scan::scan_shell;
