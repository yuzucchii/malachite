//! Capabilities per model in [`super::MockSource`] (docs/specs/capabilities.md §2.2, §6, §7), so the chips, the
//! agent's Capabilities panel and Settings → Models work in `malachite --mock`.
//!
//! * `HarnessServices` from the mock's keys and settings: web search by the `search.provider` preference among the
//!   search providers holding a key (Brave Search first, like the daemon's auto), `web_fetch` unless `search.fetch`
//!   is off, the vision and audio helpers from their settings (Auto picks the seed's Gemini Flash), PDF text unless
//!   `capabilities.file_text` is "off", the seed's Flash Image model as the image maker, the sandbox browser, and
//!   spawning unless `agents.spawn.enabled` is false.
//! * `ResolveCapabilities` through the protocol's resolver with those services, on the route mlcd would use
//!   (`crate::capabilities::resolve_route`): Claude Code has its own Read, WebSearch and WebFetch and no sandbox
//!   browser; with an agent, the agent must exist, the coordinator's session lacks those tools (a "no", except images
//!   that arrive in the message) and spawning follows the agent's switch and depth.
//! * `SetSetting` of the three helper keys refuses what the daemon would: a value of the wrong shape, or a helper
//!   model that cannot do the job itself.

use super::{Db, MockInner, MockSeed, not_found, providers, rpc_err, seed};
use crate::capabilities::{CapRoute, resolve_route};
use mlc_protocol::capability::{self, file_text_from_setting};
use mlc_protocol::tuning::settings::{AUDIO_HELPER, FILE_TEXT, SEARCH_PROVIDER, SPAWN_ENABLED, SPAWN_MAX_DEPTH, VISION_HELPER};
use mlc_protocol::*;
use serde_json::Value;

/// `search.fetch`: `false` (or "off") turns `web_fetch` off.
const FETCH_SETTING: &str = "search.fetch";

/// The seed's Gemini Flash as a helper (what Auto picks for images and audio).
pub(super) fn gemini_flash() -> HelperModel { HelperModel::new(seed::vertex(), seed::GEMINI_FLASH).with_label("Gemini 3.5 Flash (Google Vertex)") }

/// The seed's image model (reached by spawning an agent on it).
fn image_maker() -> HelperModel { HelperModel::new(seed::vertex(), seed::FLASH_IMAGE).with_label("Gemini 3.1 Flash Image (Google Vertex)") }

/// "on" unless the value says no.
fn switched_on(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "off" | "no" | "0"),
        _ => true,
    }
}

impl MockInner {
    pub(super) fn handle_capabilities(&self, db: &mut Db, request: Request) -> Result<Response, String> {
        Ok(match request {
            Request::HarnessServices => Response::HarnessServices(self.harness_services(db)),
            Request::ResolveCapabilities { provider, model, agent } => {
                let caps = self.model_info(&provider, &model).map(|m| m.caps).unwrap_or_default();
                // The agent's route the way mlcd adjusts it: the coordinator lacks Claude Code's own tools and the
                // shell, Claude Code has no sandbox browser, spawning follows the agent's switch and depth.
                let route = match agent {
                    Some(id) => {
                        let a = db.agents.iter().find(|a| a.id == id).ok_or_else(|| not_found(format!("agent {id}")))?;
                        CapRoute { coordinator: CapRoute::of_agent(a).coordinator, may_spawn: Some(self.may_spawn(db, a)) }
                    }
                    None => CapRoute::default(),
                };
                Response::Capabilities(resolve_route(&provider, &caps, &self.harness_services(db), route))
            }
            other => return Err(rpc_err(ErrorCode::Internal, format!("not a capabilities request: {other:?}"))),
        })
    }

    /// `SetSetting` of `capabilities.vision_helper`, `capabilities.audio_helper` or `capabilities.file_text`: stored
    /// when the daemon would take it.
    pub(super) fn set_capability_setting(&self, db: &mut Db, key: String, value: Value) -> Result<Response, String> {
        match key.as_str() {
            VISION_HELPER | AUDIO_HELPER => {
                let choice: HelperChoice = serde_json::from_value(value.clone())
                    .map_err(|_| rpc_err(ErrorCode::BadRequest, "a helper is \"auto\", \"off\" or a model ({\"provider\", \"model\"})"))?;
                if let Some(m) = choice.model() {
                    let (cap, can) = if key == VISION_HELPER { (Capability::ImageIn, "see images") } else { (Capability::AudioIn, "hear audio") };
                    if let Some(info) = self.model_info(&m.provider, &m.model) {
                        let alone = capability::resolve(&info.provider, &info.caps, &HarnessServices::default());
                        if !alone.is_native(cap) {
                            return Err(rpc_err(ErrorCode::BadRequest, format!("{} cannot {can} itself: choose a model that can", info.display_name)));
                        }
                    }
                }
            }
            FILE_TEXT => {
                let known = match &value {
                    Value::Bool(_) => true,
                    Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "extract" | "off"),
                    _ => false,
                };
                if !known {
                    return Err(rpc_err(ErrorCode::BadRequest, "PDF text is \"extract\" or \"off\""));
                }
            }
            _ => {}
        }
        db.settings.insert(key, value);
        Ok(Response::Ok)
    }

    /// `a` may spawn agents now: spawning is on, its own switch is not off and it is above the deepest level (mlcd's
    /// `may_spawn`).
    fn may_spawn(&self, db: &Db, a: &AgentInfo) -> bool {
        let max_depth = db.settings.get(SPAWN_MAX_DEPTH).and_then(Value::as_u64).map_or(SpawnLimits::default().max_depth, |d| u8::try_from(d).unwrap_or(u8::MAX));
        switched_on(db.settings.get(SPAWN_ENABLED)) && a.spec.tuning.spawn != Some(false) && a.meta.depth < max_depth
    }

    /// What the mock's Malachite provides now.
    fn harness_services(&self, db: &Db) -> HarnessServices {
        let get = |key: &str| db.settings.get(key);
        let (brave, firecrawl) = (self.keyed_provider(db, "brave-search"), self.keyed_provider(db, "firecrawl"));
        let prefers_firecrawl = get(SEARCH_PROVIDER).and_then(Value::as_str).is_some_and(|p| p.trim().eq_ignore_ascii_case("firecrawl"));
        let web_search = if prefers_firecrawl { firecrawl.or(brave) } else { brave.or(firecrawl) };
        let helper = |key: &str| match HelperChoice::from_setting(get(key)) {
            HelperChoice::Auto => Some(gemini_flash()),
            HelperChoice::Off => None,
            HelperChoice::Model(m) => Some(self.labelled(m)),
        };
        HarnessServices {
            web_search,
            web_fetch: switched_on(get(FETCH_SETTING)),
            vision_helper: helper(VISION_HELPER),
            audio_helper: helper(AUDIO_HELPER),
            file_text: file_text_from_setting(get(FILE_TEXT)),
            image_maker: Some(image_maker()),
            browser: true,
            spawn: switched_on(get(SPAWN_ENABLED)),
        }
    }

    /// A chosen helper with a name for people ("GPT-5 Codex (OpenAI (ChatGPT sign-in))" reads badly: a display name
    /// that already names its provider keeps it).
    fn labelled(&self, m: HelperModel) -> HelperModel {
        if !m.label.trim().is_empty() {
            return m;
        }
        let Some(info) = self.model_info(&m.provider, &m.model) else { return m };
        let label = if info.display_name.ends_with(')') { info.display_name } else { format!("{} ({})", info.display_name, m.provider.display_name()) };
        m.with_label(label)
    }

    /// A model the mock lists (the seed's, or a provider's own list).
    fn model_info(&self, provider: &ProviderId, id: &str) -> Option<ModelInfo> {
        seed::models(self.seed == MockSeed::Showcase).into_iter().chain(providers::models(Some(provider))).find(|m| &m.provider == provider && m.id == id)
    }
}
