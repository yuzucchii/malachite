//! Build identity, capabilities and compatibility (docs/specs/updates.md §3).
//!
//! Every Malachite binary knows what it is ([`BuildInfo`]), says so in the handshake, and can be read
//! *without being run* ([`read_embedded`]). Two builds fit together or not by [`compat`].
//!
//! * [`API_LEVEL`] is the compatibility epoch. Bump it only for a breaking change (a removed or renamed op,
//!   field or meaning). Additive changes add a capability string to [`caps`] instead.
//! * [`MIN_PEER_API`] is the oldest peer epoch this build still works with.
//! * The git commit comes only from the `MLC_GIT_COMMIT` environment variable at build time (set by
//!   `script/release.sh`); builds without it say `dev`. There is deliberately no build script: embedding the
//!   commit from `git` would rebuild the whole workspace after every commit.

use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Product name in every manifest and blob.
pub const PRODUCT: &str = "malachite";
/// Compatibility epoch of the wire contract and behaviour. See the module docs.
pub const API_LEVEL: u32 = 1;
/// [`API_LEVEL`] as text (for the const-built embedded blob; a test keeps them equal).
pub const API_LEVEL_STR: &str = "1";
/// Oldest peer `api` this build works with.
pub const MIN_PEER_API: u32 = 1;
/// [`MIN_PEER_API`] as text.
pub const MIN_PEER_API_STR: &str = "1";
/// Git commit of this build (`MLC_GIT_COMMIT` at build time) or `dev`.
pub const COMMIT: &str = match option_env!("MLC_GIT_COMMIT") {
    Some(c) => c,
    None => "dev",
};
/// Release channel of this build (`MLC_CHANNEL` at build time) or `dev`.
pub const CHANNEL: &str = match option_env!("MLC_CHANNEL") {
    Some(c) => c,
    None => "dev",
};

/// Capability strings (docs/specs/updates.md §3.2). One per additive feature a client may want to use.
pub mod caps {
    /// `Hello` carries a [`super::BuildInfo`].
    pub const BUILD_INFO: &str = "build-info";
    /// The ten GUI-port requests: RenameThread, DeleteThread, DeleteMessage, ClearRoom, UpdateAgent,
    /// RemoveAgent, ForkRoom, ListFiles, ReadFile, Outline.
    pub const MANAGE_V1: &str = "manage.v1";
    /// `Request::SetChannelIcon` (DECISIONS 182).
    pub const CHANNEL_ICONS: &str = "channel-icons";
    /// The update requests and `Event::UpdateChanged` (docs/specs/updates.md §8).
    pub const UPDATES_V1: &str = "updates.v1";
    /// `Request::Quiesce` / `Request::Resume`.
    pub const QUIESCE: &str = "quiesce";

    /// The provider, key, sign-in and catalog requests (docs/specs/providers.md).
    pub const PROVIDERS_V1: &str = "providers.v1";
    /// Per-agent tuning (effort, context, guardrails), firing and summaries.
    pub const AGENTS_TUNING_V1: &str = "agents.tuning.v1";
    /// An editable soul for every agent.
    pub const SOULS_V1: &str = "souls.v1";
    /// Humans commit to the version control themselves (`mlc vcs commit -m`).
    pub const VCS_HUMAN_V1: &str = "vcs.human.v1";

    /// `Request::SyncGit`: `main` and a branch of the project's git repository are kept the same (docs/specs/git-sync.md).
    pub const GIT_SYNC_V1: &str = "git.sync.v1";
    /// Projects on a hub (docs/specs/remotes.md): `HubLogin`, `CloneCategory`, `Remote`, `Push`, `Pull`.
    pub const HUB_V1: &str = "hub.v1";

    /// Per-agent skill shelves: the `Skill*` requests, `Event::SkillsChanged`, the skill tools and the permission hold.
    pub const SKILLS_V1: &str = "skills.v1";
    /// Plans and forms: `submit_plan` / `ask_user`, `Part::Decision`, the decision requests and `Event::DecisionChanged`.
    pub const PLAN_V1: &str = "plan.v1";
    /// Media out: `send_media`, `convert_media`, `Request::MediaTools`, provider image and audio output as attachments.
    pub const MEDIA_V1: &str = "media.v1";
    /// Capabilities per model (docs/specs/capabilities.md): `Request::HarnessServices`, `Request::ResolveCapabilities`,
    /// `ModelCaps::native` and `EffectiveTuning::capabilities`.
    pub const CAPABILITIES_V1: &str = "capabilities.v1";
    /// Usage (docs/specs/usage.md): the usage requests (`UsageStatus`, `RefreshUsage`, `ResumeHold`, `CancelHold`,
    /// `SetSpendCap`, `SetPauseOnWarning`), `AgentMeta::hold` / `spend`, and `Event::UsageChanged`, which is sent
    /// only to clients whose `Hello` lists this capability.
    pub const USAGE_V1: &str = "usage.v1";
    /// Requests to a live child with files (`ask_child`; `spawn_agent` files, save_as, variants, wait), one report each.
    pub const CHILDREN_ASK_V1: &str = "children.ask.v1";
    /// `remove_background`: cutouts with Apple Vision, run by mlcd.
    pub const MEDIA_CUTOUT: &str = "media.cutout";

    /// Watches, goals and nudges (docs/specs/autonomy.md §2.2): the `Watch*`, `Goal*` and `Nudge*` requests, and
    /// `Event::WatchChanged` / `WatchRemoved` / `WatchFired`, which are sent only to clients whose `Hello` lists it.
    pub const WATCH_V1: &str = "watch.v1";
    /// Blocked commands and pre-approvals (autonomy.md §4.4): `GetPolicy`, `SetBlocks`, `ListApprovals`,
    /// `AddApproval`, `RevokeApproval`.
    pub const POLICY_EDIT_V1: &str = "policy.edit.v1";
    /// Approval timeouts (autonomy.md §5): `deadline_ms` / `recommended` / `decided_by_timeout` on prompts,
    /// `Request::WaitForMe`, the `approvals.*` settings.
    pub const APPROVALS_TIMEOUT_V1: &str = "approvals.timeout.v1";
    /// Sub-zero runs one-time schedules (`NewSchedule::once_at_ms`) once and removes them (autonomy.md §1.6).
    pub const SCHEDULE_ONCE_V1: &str = "schedule.once.v1";

    /// The Google sign-in provider (docs/specs/gemini.md Part 1): the `hosted:google-cloud` row
    /// (`ProviderEntry::credentials`), its `providers.google-cloud.*` settings and the "test sign-in" answer.
    pub const GOOGLE_SIGNIN_V1: &str = "google-signin.v1";
    /// ADK agents (gemini.md Part 2): the `hosted:google-adk` row (`ProviderEntry::agent_backend`) and `mlc adk` status.
    pub const ADK_AGENTS_V1: &str = "adk-agents.v1";
    /// "Turn on the Vertex AI API for me" (`Request::EnableProviderApi`, `Response::ApiEnabled`): the owner's one-step
    /// fix of the API-disabled 403 with their own Google sign-in.
    pub const GOOGLE_ENABLE_API_V1: &str = "google-enable-api.v1";
    /// `Request::ImportT3`: T3 Code history into forums (`crate::history`).
    pub const IMPORT_T3: &str = "import.t3";
    /// MCP servers of the owner (`crate::mcp`): `Request::McpServers` and its kind.
    pub const MCP_V1: &str = "mcp.v1";

    /// Pragma and the workflow engine (docs/specs/pragma.md): `reasoning_effort = "pragma"` is stored and works,
    /// `StartWorkflow` / `ListWorkflows` / `CancelWorkflow` answer, `WorkflowStatus::waiting`. A UI without it in the
    /// daemon hides the Pragma stop; `Event::WorkflowChanged` is sent only to clients whose `Hello` lists it.
    pub const PRAGMA_V1: &str = "pragma.v1";
    /// Running turns stay the newest entry of their room (docs/specs/live-turn.md): `Message::place`,
    /// `Request::RoomPage`, and `Event::MessageCut`, which is sent only to clients whose `Hello` lists this capability.
    pub const LIVE_TURN_V1: &str = "live-turn.v1";
    /// The build store (docs/specs/build-store.md): `Request::Builds`, `Request::Languages` and the `storage.builds.*`
    /// settings.
    pub const BUILDS_V1: &str = "builds.v1";

    /// Merges settled by agents and by hunks: `Request::SettleMerge`, `Request::ConflictParts` with
    /// `ConflictChoice::Parts`, `Request::UndoChange`; and what `mlc merge` needs: `Request::MergeableBranches`,
    /// `MergeResult`, `VersionText`, `ConflictChoice::Draft` / `ToAgent` / `File`.
    pub const MERGE_SETTLE_V1: &str = "merge.settle.v1";
    /// `send_files`: agents send each other files; `Part::FilesSent` (docs/specs/agentic-ui.md).
    pub const FILES_SEND_V1: &str = "files.send.v1";
    /// Disk space (`crate::storage`): `Storage`, `StorageDetail`, `PlanCleaning`, `CleanStorage`, and
    /// `Event::StorageChanged`, which is sent only to clients whose `Hello` lists this capability.
    pub const STORAGE_V1: &str = "storage.v1";
    /// `Event::SettingChanged`, which is sent only to clients whose `Hello` lists this capability.
    pub const SETTING_CHANGED_V1: &str = "setting-changed.v1";

    /// Everything mlcd provides.
    pub const DAEMON: &[&str] = &[
        BUILD_INFO, MANAGE_V1, CHANNEL_ICONS, UPDATES_V1, QUIESCE, PROVIDERS_V1, AGENTS_TUNING_V1, SOULS_V1, VCS_HUMAN_V1, SKILLS_V1, PLAN_V1, MEDIA_V1,
        CAPABILITIES_V1, USAGE_V1, CHILDREN_ASK_V1, MEDIA_CUTOUT, WATCH_V1, POLICY_EDIT_V1, APPROVALS_TIMEOUT_V1, GOOGLE_SIGNIN_V1,
        ADK_AGENTS_V1, GOOGLE_ENABLE_API_V1, PRAGMA_V1, LIVE_TURN_V1, MERGE_SETTLE_V1, FILES_SEND_V1, STORAGE_V1, BUILDS_V1,
        SETTING_CHANGED_V1, IMPORT_T3, GIT_SYNC_V1, HUB_V1, MCP_V1,
    ];
    /// Everything sub-zero provides (in its `Hello`).
    pub const SUBZERO: &[&str] = &[SCHEDULE_ONCE_V1];
    /// What the GUI uses (it hides a feature when the daemon lacks the capability).
    pub const UI_WANTS: &[&str] = &[
        MANAGE_V1, CHANNEL_ICONS, UPDATES_V1, PROVIDERS_V1, AGENTS_TUNING_V1, SOULS_V1, CAPABILITIES_V1, USAGE_V1, WATCH_V1, POLICY_EDIT_V1, APPROVALS_TIMEOUT_V1,
        PRAGMA_V1, LIVE_TURN_V1, STORAGE_V1, BUILDS_V1, SETTING_CHANGED_V1,
    ];
    /// What the CLI uses.
    pub const CLI_WANTS: &[&str] = &[MANAGE_V1, CHANNEL_ICONS, PROVIDERS_V1, AGENTS_TUNING_V1, SOULS_V1, VCS_HUMAN_V1, CAPABILITIES_V1, USAGE_V1, PRAGMA_V1, MERGE_SETTLE_V1, BUILDS_V1, GIT_SYNC_V1, HUB_V1, MCP_V1];

    /// What a capability is, in words for a person (`None`: not one this build knows). The id stays in the
    /// message beside it: it is what a bug report and a search need.
    pub fn describe(cap: &str) -> Option<&'static str> {
        Some(match cap {
            BUILD_INFO => "version reporting",
            MANAGE_V1 => "renaming, deleting, forking and browsing files",
            CHANNEL_ICONS => "channel icons",
            UPDATES_V1 => "updates",
            QUIESCE => "pausing agents for an update",
            PROVIDERS_V1 => "providers, sign-in and API keys",
            AGENTS_TUNING_V1 => "agent tuning, firing and summaries",
            SOULS_V1 => "agent souls",
            VCS_HUMAN_V1 => "committing by hand",
            GIT_SYNC_V1 => "keeping a project's git branch and main the same",
            HUB_V1 => "projects on a hub",
            MCP_V1 => "MCP servers",
            SKILLS_V1 => "agent skills",
            PLAN_V1 => "plans and questions from agents",
            MEDIA_V1 => "images, audio and video from agents",
            CAPABILITIES_V1 => "model capabilities and helpers",
            USAGE_V1 => "usage limits, spend and caps",
            CHILDREN_ASK_V1 => "asking helper agents again, with files",
            MEDIA_CUTOUT => "background removal",
            WATCH_V1 => "goals, nudges and watches",
            POLICY_EDIT_V1 => "editing blocked commands and pre-approvals",
            APPROVALS_TIMEOUT_V1 => "approval timeouts",
            SCHEDULE_ONCE_V1 => "one-time schedules",
            GOOGLE_SIGNIN_V1 => "Google sign-in for Gemini",
            ADK_AGENTS_V1 => "agents run by Google's ADK",
            GOOGLE_ENABLE_API_V1 => "turning the Vertex AI API on",
            PRAGMA_V1 => "Pragma and swarms in phases",
            LIVE_TURN_V1 => "running turns below newer messages",
            MERGE_SETTLE_V1 => "settling merges conflict by conflict, or by an agent",
            FILES_SEND_V1 => "files from one agent to another",
            STORAGE_V1 => "disk space and cleaning",
            BUILDS_V1 => "compressing builds nobody uses",
            SETTING_CHANGED_V1 => "seeing a setting change that was made elsewhere",
            IMPORT_T3 => "importing conversations from T3 Code",
            _ => return None,
        })
    }
}

/// What a binary is. See docs/specs/updates.md §3.1.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// Always [`PRODUCT`].
    pub product: String,
    /// `mlcd`, `mlc`, `malachite`, `malachite-ui` or `subzero`.
    pub component: String,
    /// Semver (`CARGO_PKG_VERSION`).
    pub version: String,
    /// Git commit (12 hex) or `dev`.
    pub commit: String,
    /// `dev`, `beta` or `stable`.
    pub channel: String,
    pub api: u32,
    pub min_peer_api: u32,
    /// mlcd only: its `mlc-store` schema version; 0 elsewhere.
    #[serde(default)]
    pub store_schema: u32,
    /// Capabilities this component provides.
    #[serde(default)]
    pub caps: Vec<String>,
    /// Capabilities this component would like its peer to provide.
    #[serde(default)]
    pub wants: Vec<String>,
}

impl BuildInfo {
    /// `0.3.0+a1b2c3d4e5f6`: the release id this build belongs to (dev builds say `+dev`).
    pub fn release_id(&self) -> String {
        format!("{}+{}", self.version, self.commit)
    }

    /// Does the peer provide `cap`?
    pub fn provides(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c == cap)
    }
}

/// The identity of the running binary of `component`. `caps` is filled for `mlcd` ([`caps::DAEMON`]) and `wants`
/// for the GUI and the CLI; `store_schema` is left 0 for the daemon to set.
pub fn current(component: &str) -> BuildInfo {
    let (caps, wants): (&[&str], &[&str]) = match component {
        "mlcd" => (caps::DAEMON, &[]),
        "malachite-ui" | "malachite" => (&[], caps::UI_WANTS),
        "mlc" => (&[], caps::CLI_WANTS),
        "subzero" => (caps::SUBZERO, &[]),
        _ => (&[], &[]),
    };
    BuildInfo {
        product: PRODUCT.into(),
        component: component.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        commit: COMMIT.into(),
        channel: CHANNEL.into(),
        api: API_LEVEL,
        min_peer_api: MIN_PEER_API,
        store_schema: 0,
        caps: caps.iter().map(|c| c.to_string()).collect(),
        wants: wants.iter().map(|c| c.to_string()).collect(),
    }
}

/// How two builds fit (docs/specs/updates.md §3.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Compat {
    /// They fit and the peer provides everything this side wants.
    Ok,
    /// They work together, but the peer lacks capabilities this side would use.
    Degraded { missing: Vec<String> },
    /// The peer is too old for this build (`peer.api < me.min_peer_api`): update or restart the peer.
    PeerTooOld { need: u32, have: u32 },
    /// This build is too old for the peer (`me.api < peer.min_peer_api`): update this side.
    SelfTooOld { need: u32, have: u32 },
    /// The peer sent no `BuildInfo`: it predates the handshake.
    PeerUnknown,
}

impl Compat {
    pub fn is_ok(&self) -> bool {
        matches!(self, Compat::Ok)
    }

    /// One sentence for a banner or a CLI warning; `None` when everything fits. `peer` names the other side
    /// ("mlcd", "the app").
    pub fn summary(&self, peer: &str) -> Option<String> {
        Some(match self {
            Compat::Ok => return None,
            Compat::Degraded { missing } => {
                let named: Vec<String> = missing
                    .iter()
                    .map(|c| match caps::describe(c) {
                        Some(words) => format!("{words} [{c}]"),
                        None => c.clone(),
                    })
                    .collect();
                format!("{peer} lacks features this build uses ({}): update or restart it.", named.join(", "))
            }
            Compat::PeerTooOld { need, have } => {
                format!("{peer} is too old for this build (needs api {need}, has {have}): update or restart it.")
            }
            Compat::SelfTooOld { need, have } => {
                format!("This build is too old for {peer} (it needs api {need}, this is {have}): update it.")
            }
            Compat::PeerUnknown => format!("{peer} predates version reporting: restart it so it runs the current build."),
        })
    }
}

/// `compat(me, peer)` per docs/specs/updates.md §3.3.
pub fn compat(me: &BuildInfo, peer: &BuildInfo) -> Compat {
    if peer.api < me.min_peer_api {
        return Compat::PeerTooOld { need: me.min_peer_api, have: peer.api };
    }
    if me.api < peer.min_peer_api {
        return Compat::SelfTooOld { need: peer.min_peer_api, have: me.api };
    }
    let missing: Vec<String> = me.wants.iter().filter(|w| !peer.provides(w)).cloned().collect();
    if missing.is_empty() { Compat::Ok } else { Compat::Degraded { missing } }
}

/// [`compat`] for a peer that may not have reported a build.
pub fn compat_with(me: &BuildInfo, peer: Option<&BuildInfo>) -> Compat {
    peer.map_or(Compat::PeerUnknown, |p| compat(me, p))
}

// ───────────────────────── identity embedded in the binary ─────────────────────────

/// Start of the blob [`embed_build_info!`] writes.
pub const BLOB_START: &str = "MLC-BUILDINFO-V1\n";
/// End of the blob.
pub const BLOB_END: &str = "\nMLC-BUILDINFO-END";

/// Total length of `parts` (const, for [`embed_build_info!`]).
pub const fn blob_len(parts: &[&str]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < parts.len() {
        n += parts[i].len();
        i += 1;
    }
    n
}

/// Concatenation of `parts` as bytes (const, for [`embed_build_info!`]). `N` must be `blob_len(parts)`.
pub const fn blob_join<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut at = 0;
    let mut p = 0;
    while p < parts.len() {
        let bytes = parts[p].as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            out[at] = bytes[i];
            at += 1;
            i += 1;
        }
        p += 1;
    }
    out
}

/// Embed this binary's identity so tools can read it from the file without running it
/// (`read_embedded`). Call once at the top level of each binary: `mlc_protocol::embed_build_info!("mlcd");`.
#[macro_export]
macro_rules! embed_build_info {
    ($component:literal) => {
        const _: () = {
            const PARTS: &[&str] = &[
                "MLC-BUILDINFO-V1\n{\"product\":\"malachite\",\"component\":\"",
                $component,
                "\",\"version\":\"",
                env!("CARGO_PKG_VERSION"),
                "\",\"commit\":\"",
                $crate::build::COMMIT,
                "\",\"channel\":\"",
                $crate::build::CHANNEL,
                "\",\"api\":",
                $crate::build::API_LEVEL_STR,
                ",\"min_peer_api\":",
                $crate::build::MIN_PEER_API_STR,
                "}\nMLC-BUILDINFO-END",
            ];
            const N: usize = $crate::build::blob_len(PARTS);
            // Its own section, marked no-dead-strip on Mach-O, so the linker keeps it in release builds.
            #[used]
            #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__mlc_build,regular,no_dead_strip"))]
            #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".mlc_build"))]
            static BLOB: [u8; N] = $crate::build::blob_join::<N>(PARTS);
        };
    };
}

/// The marker as bytes, assembled at run time from two halves so that this code does not itself contain the
/// marker as one literal (a reader that did would find itself first). The scanners below also try every
/// occurrence, so a stray copy (a test fixture, a doc string) can never hide the real blob.
fn marker() -> Vec<u8> {
    let mut m = Vec::with_capacity(BLOB_START.len());
    m.extend_from_slice(b"MLC-BUILD");
    m.extend_from_slice(b"INFO-V1\n");
    m
}

fn end_marker() -> Vec<u8> {
    let mut m = Vec::with_capacity(BLOB_END.len());
    m.extend_from_slice(b"\nMLC-BUILD");
    m.extend_from_slice(b"INFO-END");
    m
}

/// Parse the blob that starts exactly at the beginning of `at_marker` (marker, JSON, end marker).
fn parse_at(at_marker: &[u8], marker_len: usize) -> Option<BuildInfo> {
    let rest = at_marker.get(marker_len..)?;
    let end = find(rest, &end_marker())?;
    let info: BuildInfo = serde_json::from_slice(rest.get(..end)?).ok()?;
    (info.product == PRODUCT).then_some(info)
}

/// Parse a blob (from [`BLOB_START`] to [`BLOB_END`]) found in `bytes`, or `None`. Every occurrence of the
/// marker is tried; the first that parses wins.
pub fn parse_embedded(bytes: &[u8]) -> Option<BuildInfo> {
    let marker = marker();
    let mut from = 0;
    while let Some(rel) = find(bytes.get(from..)?, &marker) {
        let at = from + rel;
        if let Some(info) = parse_at(bytes.get(at..)?, marker.len()) {
            return Some(info);
        }
        from = at + 1;
    }
    None
}

/// The identity embedded in the binary at `path`, read from the file; the binary is **not executed**.
/// `None` when the file has no blob (an older build, a foreign binary) or cannot be read. Reads in chunks, so it
/// is cheap for a 35 MB binary.
pub fn read_embedded(path: &Path) -> Option<BuildInfo> {
    const CHUNK: usize = 1 << 20;
    const WINDOW: usize = 4096;
    let marker = marker();
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; CHUNK + marker.len()];
    let (mut offset, mut carry) = (0u64, 0usize);
    loop {
        let n = file.read(&mut buf[carry..]).ok()?;
        if n == 0 {
            return None;
        }
        let filled = carry + n;
        let mut from = 0;
        while let Some(rel) = find(&buf[from..filled], &marker) {
            let at = from + rel;
            // A window is read with a seek and the read position is put back afterwards.
            let resume = file.stream_position().ok()?;
            file.seek(SeekFrom::Start(offset + at as u64)).ok()?;
            let mut window = vec![0u8; WINDOW];
            let got = read_up_to(&mut file, &mut window).ok()?;
            file.seek(SeekFrom::Start(resume)).ok()?;
            if let Some(info) = parse_at(&window[..got], marker.len()) {
                return Some(info);
            }
            from = at + 1;
        }
        // Keep the tail so a marker split across two reads is still found.
        let keep = marker.len() - 1;
        if filled > keep {
            buf.copy_within(filled - keep..filled, 0);
            offset += (filled - keep) as u64;
            carry = keep;
        } else {
            carry = filled;
        }
    }
}

fn read_up_to(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read(&mut buf[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(api: u32, min: u32, caps: &[&str], wants: &[&str]) -> BuildInfo {
        BuildInfo {
            api,
            min_peer_api: min,
            caps: caps.iter().map(|c| c.to_string()).collect(),
            wants: wants.iter().map(|c| c.to_string()).collect(),
            ..current("mlcd")
        }
    }

    #[test]
    fn the_text_constants_match_the_numbers() {
        assert_eq!(API_LEVEL.to_string(), API_LEVEL_STR);
        assert_eq!(MIN_PEER_API.to_string(), MIN_PEER_API_STR);
        const { assert!(MIN_PEER_API <= API_LEVEL) };
    }

    #[test]
    fn current_identifies_each_component() {
        let d = current("mlcd");
        assert_eq!((d.product.as_str(), d.component.as_str()), ("malachite", "mlcd"));
        assert!(caps::DAEMON.iter().all(|c| d.provides(c)));
        assert!(d.wants.is_empty());
        let ui = current("malachite-ui");
        assert_eq!(ui.wants, caps::UI_WANTS);
        assert!(ui.caps.is_empty());
        assert_eq!(compat(&ui, &d), Compat::Ok, "this build's GUI fits this build's daemon");
        assert!(d.release_id().contains('+'));
    }

    /// A capability nobody announces switches its feature off everywhere, as if mlcd were too old.
    #[test]
    fn every_capability_is_announced_and_has_words() {
        let caps = include_str!("build.rs").split_once("pub mod caps {").unwrap().1.split_once("pub const DAEMON").unwrap().0;
        let ids: Vec<&str> = caps.lines().filter(|l| l.trim_start().starts_with("pub const ")).filter_map(|l| l.split('"').nth(1)).collect();
        assert!(ids.len() > 30, "{ids:?}");
        for id in ids {
            assert!(caps::DAEMON.contains(&id) || caps::SUBZERO.contains(&id), "nobody provides {id}");
            assert!(caps::describe(id).is_some(), "{id} has no words");
        }
    }

    #[test]
    fn compat_rules() {
        let ui = info(2, 2, &[], &["a", "b"]);
        // The peer is older than this build tolerates.
        assert_eq!(compat(&ui, &info(1, 1, &["a", "b"], &[])), Compat::PeerTooOld { need: 2, have: 1 });
        // This build is older than the peer tolerates.
        assert_eq!(compat(&ui, &info(3, 3, &["a", "b"], &[])), Compat::SelfTooOld { need: 3, have: 2 });
        // Inside both windows: only capabilities matter.
        assert_eq!(compat(&ui, &info(2, 1, &["a", "b", "c"], &[])), Compat::Ok);
        assert_eq!(compat(&ui, &info(2, 1, &["a"], &[])), Compat::Degraded { missing: vec!["b".into()] });
        assert_eq!(compat_with(&ui, None), Compat::PeerUnknown);
        assert!(Compat::Ok.summary("mlcd").is_none());
        for c in [
            Compat::Degraded { missing: vec!["b".into()] },
            Compat::PeerTooOld { need: 2, have: 1 },
            Compat::SelfTooOld { need: 3, have: 2 },
            Compat::PeerUnknown,
        ] {
            assert!(c.summary("mlcd").is_some_and(|s| s.contains("mlcd") || s.contains("This build")), "{c:?}");
        }
    }

    #[test]
    fn build_info_roundtrips_and_old_peers_parse() {
        let b = current("mlcd");
        let j = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<BuildInfo>(&j).unwrap(), b);
        // The embedded blob has no caps, wants or store_schema: those default.
        let blob = r#"{"product":"malachite","component":"mlcd","version":"0.1.0","commit":"dev","channel":"dev","api":1,"min_peer_api":1}"#;
        let p: BuildInfo = serde_json::from_str(blob).unwrap();
        assert!(p.caps.is_empty() && p.wants.is_empty() && p.store_schema == 0);
    }

    #[test]
    fn a_blob_is_parsed_out_of_surrounding_bytes_and_garbage_is_not() {
        let mut bytes = vec![0xde, 0xad, 0xbe, 0xef];
        bytes.extend_from_slice(b"MLC-BUILDINFO-V1\n{\"product\":\"malachite\",\"component\":\"mlc\",\"version\":\"1.2.3\",");
        bytes.extend_from_slice(b"\"commit\":\"abc\",\"channel\":\"stable\",\"api\":2,\"min_peer_api\":1}\nMLC-BUILDINFO-END");
        bytes.extend_from_slice(&[0u8; 64]);
        let b = parse_embedded(&bytes).expect("blob");
        assert_eq!((b.component.as_str(), b.version.as_str(), b.api), ("mlc", "1.2.3", 2));
        assert_eq!(parse_embedded(b"nothing to see"), None);
        assert_eq!(parse_embedded(b"MLC-BUILDINFO-V1\n{not json}\nMLC-BUILDINFO-END"), None);
        assert_eq!(parse_embedded(b"MLC-BUILDINFO-V1\n{\"product\":\"other\",\"component\":\"x\",\"version\":\"1\",\"commit\":\"c\",\"channel\":\"d\",\"api\":1,\"min_peer_api\":1}\nMLC-BUILDINFO-END"), None);
        assert_eq!(parse_embedded(b"MLC-BUILDINFO-V1\n{\"product\":\"malachite\""), None, "unterminated");
        // A decoy marker (no JSON, or not ours) before the real blob does not hide it.
        let mut decoy = b"MLC-BUILDINFO-V1\nnot json\nMLC-BUILDINFO-END MLC-BUILDINFO-V1\n".to_vec();
        decoy.extend_from_slice(b"{\"product\":\"malachite\",\"component\":\"mlcd\",\"version\":\"2.0.0\",\"commit\":\"c\",\"channel\":\"d\",\"api\":1,\"min_peer_api\":1}\nMLC-BUILDINFO-END");
        assert_eq!(parse_embedded(&decoy).map(|b| b.version), Some("2.0.0".into()));
    }
}
