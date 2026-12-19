//! Capabilities per model (docs/specs/capabilities.md §2, §4, §7): a fixture table for `resolve`, the prompt line,
//! and the wire (round trips, older JSON, newer peers).

use mlc_protocol::capability::{self, fixes, model_facts, resolve, BROWSER_VIA, FILE_TEXT_VIA, PROMPT_LINE_MAX};
use mlc_protocol::reasoning::ReasoningCaps;
use mlc_protocol::*;
use serde_json::json;

fn strings(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

fn helper(label: &str) -> HelperModel { HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label(label) }

/// Everything Malachite can provide.
fn all_services() -> HarnessServices {
    HarnessServices {
        web_search: Some("Brave Search".into()),
        web_fetch: true,
        vision_helper: Some(helper("Gemini 3.5 Flash")),
        audio_helper: Some(helper("Gemini 3.5 Flash")),
        file_text: true,
        image_maker: Some(HelperModel::new(ProviderId::OpenRouter, "google/gemini-2.5-flash-image").with_label("Nano Banana")),
        browser: true,
        spawn: true,
    }
}

/// What the claude CLI reports (docs/specs/capabilities.md §3, Backend).
fn claude_code_caps() -> ModelCaps {
    let mut native = NativeFacts::new();
    native.set(Capability::ImageIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
    native.set(Capability::FileIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
    native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
    native.set(Capability::WebFetch, NativeFact::yes(FactSource::Backend).with_via("WebFetch"));
    ModelCaps {
        tools: Some(true),
        vision: true,
        reasoning: ReasoningCaps { supported: true, ..Default::default() },
        input_modalities: strings(&["text", "image", "file"]),
        native,
        ..Default::default()
    }
}

fn openrouter_vision_caps() -> ModelCaps {
    ModelCaps { tools: Some(true), vision: true, input_modalities: strings(&["text", "image"]), output_modalities: strings(&["text"]), ..Default::default() }
}

fn text_only_caps() -> ModelCaps {
    ModelCaps { tools: Some(true), input_modalities: strings(&["text"]), output_modalities: strings(&["text"]), ..Default::default() }
}

fn image_model_caps() -> ModelCaps {
    ModelCaps {
        tools: Some(false),
        vision: true,
        input_modalities: strings(&["text", "image"]),
        output_modalities: strings(&["image", "text"]),
        ..Default::default()
    }
}

fn res(r: &ResolvedCapabilities, c: Capability) -> &Resolution { &r.get(c).unwrap_or_else(|| panic!("{c:?} missing")).resolution }

fn native(via: Option<&str>) -> Resolution { Resolution::Native { via: via.map(str::to_string) } }
fn malachite(tool: &str, via: Option<&str>) -> Resolution { Resolution::Malachite { tool: tool.into(), via: via.map(str::to_string) } }
fn unavailable(fix: Option<&str>) -> Resolution { Resolution::Unavailable { fix: fix.map(str::to_string) } }

#[test]
fn every_resolution_has_one_item_per_capability_in_display_order() {
    for (p, caps) in [
        (ProviderId::ClaudeCode, claude_code_caps()),
        (ProviderId::OpenRouter, text_only_caps()),
        (ProviderId::Custom("mock".into()), ModelCaps::default()),
    ] {
        for services in [HarnessServices::default(), all_services()] {
            let r = resolve(&p, &caps, &services);
            assert_eq!(r.items.iter().map(|i| i.cap).collect::<Vec<_>>(), Capability::ALL);
        }
    }
}

#[test]
fn claude_code_reads_and_searches_natively_and_malachite_does_not_offer_its_web_tools() {
    let r = resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &all_services());
    assert_eq!(res(&r, Capability::ImageIn), &native(Some("Read")));
    assert_eq!(res(&r, Capability::FileIn), &native(Some("Read")));
    assert_eq!(res(&r, Capability::WebSearch), &native(Some("WebSearch")));
    assert_eq!(res(&r, Capability::WebFetch), &native(Some("WebFetch")));
    assert_eq!(r.get(Capability::ImageIn).unwrap().source, Some(FactSource::Backend));
    assert_eq!(r.suppressed_tools(), ["web_fetch", "web_search"]);
    assert_eq!(res(&r, Capability::Tools), &native(None));
    assert!(!r.get(Capability::Tools).unwrap().assumed);
    assert_eq!(res(&r, Capability::Reasoning), &native(None));
    // The CLI's route carries no audio: the helper hears it.
    assert_eq!(res(&r, Capability::AudioIn), &malachite("read_file", Some("Gemini 3.5 Flash (audio helper)")));
    assert_eq!(res(&r, Capability::ImageOut), &malachite("spawn_agent", Some("Nano Banana")));
    assert_eq!(res(&r, Capability::Browser), &malachite("run_command", Some(BROWSER_VIA)));

    let line = r.prompt_line(true);
    assert!(line.starts_with("- Can: see images, read PDFs (Read); "), "{line}");
    assert!(line.contains("search the web (WebSearch); read pages (WebFetch)"), "{line}");
    assert!(line.contains("make images (mcp__malachite__spawn_agent)") && line.contains("use a browser (Bash)"), "{line}");
    assert!(!line.contains("Cannot") && !line.contains("Never describe"), "{line}");
    assert!(line.chars().count() <= PROMPT_LINE_MAX, "{} chars: {line}", line.chars().count());
}

#[test]
fn a_vision_model_on_openrouter_sees_images_natively_through_the_route() {
    let r = resolve(&ProviderId::OpenRouter, &openrouter_vision_caps(), &all_services());
    assert_eq!(res(&r, Capability::ImageIn), &native(None));
    assert_eq!(r.get(Capability::ImageIn).unwrap().source, Some(FactSource::Catalog));
    // The catalog says it reads no files: Malachite extracts the text.
    assert_eq!(res(&r, Capability::FileIn), &malachite("read_file", Some(FILE_TEXT_VIA)));
    assert_eq!(r.get(Capability::FileIn).unwrap().source, Some(FactSource::Catalog), "the fact that said no");
    assert_eq!(res(&r, Capability::ImageOut), &malachite("spawn_agent", Some("Nano Banana")));
    assert!(r.suppressed_tools().is_empty());
}

#[test]
fn a_text_only_model_sees_through_the_vision_helper_or_not_at_all() {
    let with = resolve(&ProviderId::OpenRouter, &text_only_caps(), &all_services());
    assert_eq!(res(&with, Capability::ImageIn), &malachite("read_file", Some("Gemini 3.5 Flash (vision helper)")));
    let line = with.prompt_line(false);
    assert!(line.starts_with("- Can: see images, read PDFs, hear audio (read_file); make images (spawn_agent); "), "{line}");
    assert!(line.contains("search the web (web_search, Brave Search); read pages (web_fetch); use a browser (run_command)."), "{line}");
    assert!(!line.contains("Never describe"), "{line}");

    let without = HarnessServices { vision_helper: None, ..all_services() };
    let r = resolve(&ProviderId::OpenRouter, &text_only_caps(), &without);
    assert_eq!(res(&r, Capability::ImageIn), &unavailable(Some(fixes::VISION_HELPER)));
    let line = r.prompt_line(false);
    assert!(line.contains("Cannot: see images.") && line.ends_with("Never describe an image nobody looked at."), "{line}");
    // A helper without a label is named by its model id.
    let bare = HarnessServices { vision_helper: Some(HelperModel::new(ProviderId::OpenRouter, "google/gemini-3.5-flash")), ..all_services() };
    let r = resolve(&ProviderId::OpenRouter, &text_only_caps(), &bare);
    assert_eq!(res(&r, Capability::ImageIn), &malachite("read_file", Some("google/gemini-3.5-flash (vision helper)")));
}

#[test]
fn a_model_without_tools_gets_no_malachite_rows_and_says_so() {
    let r = resolve(&ProviderId::OpenRouter, &image_model_caps(), &all_services());
    assert_eq!(res(&r, Capability::Tools), &unavailable(None));
    assert_eq!(res(&r, Capability::ImageOut), &native(None));
    assert_eq!(res(&r, Capability::ImageIn), &native(None), "native input needs no tool");
    assert!(r.items.iter().all(|i| !i.resolution.is_malachite()), "{:#?}", r.items);
    assert_eq!(res(&r, Capability::WebSearch), &unavailable(Some(fixes::NO_TOOLS)));
    assert_eq!(res(&r, Capability::FileIn), &unavailable(Some(fixes::NO_TOOLS)));
    assert!(r.no_tools());
    assert_eq!(r.prompt_line(false), "- You have no tools: answer with text or the file you make.");
    // Blind and without tools: both said.
    let blind = ModelCaps { input_modalities: strings(&["text"]), vision: false, ..image_model_caps() };
    let line = resolve(&ProviderId::OpenRouter, &blind, &all_services()).prompt_line(false);
    assert_eq!(line, "- You have no tools: answer with text or the file you make. Never describe an image nobody looked at.");
}

#[test]
fn the_mock_with_default_caps_is_assumed_to_call_tools() {
    let r = resolve(&ProviderId::Custom("mock".into()), &ModelCaps::default(), &HarnessServices::default());
    let tools = r.get(Capability::Tools).unwrap();
    assert_eq!(tools.resolution, native(None));
    assert!(tools.assumed);
    assert_eq!(tools.source, None, "no fact existed");
    assert!(r.items.iter().filter(|i| i.cap != Capability::Tools).all(|i| !i.assumed), "only Tools is ever assumed");
    // Nothing known, nothing provided.
    assert_eq!(res(&r, Capability::ImageIn), &unavailable(Some(fixes::VISION_HELPER)));
    assert_eq!(res(&r, Capability::FileIn), &unavailable(Some(fixes::FILE_TEXT)));
    assert_eq!(res(&r, Capability::AudioIn), &unavailable(Some(fixes::AUDIO_HELPER)));
    assert_eq!(res(&r, Capability::ImageOut), &unavailable(Some(fixes::IMAGE_MODEL_KEY)));
    assert_eq!(res(&r, Capability::AudioOut), &unavailable(None));
    assert_eq!(res(&r, Capability::Reasoning), &unavailable(None));
    assert_eq!(res(&r, Capability::StructuredOutput), &unavailable(None));
    assert_eq!(res(&r, Capability::WebFetch), &unavailable(None));
    assert_eq!(res(&r, Capability::Browser), &unavailable(None));
    assert_eq!(
        r.prompt_line(false),
        "- Cannot: see images, read PDFs, hear audio, make images, search the web, read pages, use a browser. Never describe an image nobody looked at."
    );
}

#[test]
fn sonar_searches_on_its_own_and_the_line_names_no_tool_for_it() {
    let mut caps = text_only_caps();
    caps.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Override).with_via("always on"));
    let r = resolve(&ProviderId::OpenRouter, &caps, &all_services());
    assert_eq!(res(&r, Capability::WebSearch), &native(Some("always on")));
    assert_eq!(r.get(Capability::WebSearch).unwrap().source, Some(FactSource::Override));
    assert_eq!(r.suppressed_tools(), ["web_search"]);
    let line = r.prompt_line(false);
    assert!(line.contains("; search the web; read pages (web_fetch)"), "{line}");
    assert!(!line.contains("always on"), "{line}");
}

#[test]
fn explicit_facts_beat_derived_ones_by_source() {
    // The catalog says text only; the provider's API says it reads images and PDFs.
    let mut caps = text_only_caps();
    caps.native.set(Capability::ImageIn, NativeFact::yes(FactSource::ProviderApi));
    caps.native.set(Capability::FileIn, NativeFact::yes(FactSource::ProviderApi));
    // A guess loses to the catalog.
    caps.native.set(Capability::AudioIn, NativeFact::yes(FactSource::Heuristic));
    // An override of the same field as the catalog says structured output.
    caps.native.set(Capability::StructuredOutput, NativeFact::yes(FactSource::Override));
    let facts = model_facts(&ProviderId::Hosted("anthropic".into()), &caps);
    assert_eq!(facts.get(Capability::ImageIn), Some(&NativeFact::yes(FactSource::ProviderApi)));
    assert_eq!(facts.get(Capability::AudioIn), Some(&NativeFact::no(FactSource::Catalog)));
    assert_eq!(facts.has(Capability::Reasoning), None, "absent = unknown");
    let r = resolve(&ProviderId::Hosted("anthropic".into()), &caps, &HarnessServices::default());
    assert_eq!(res(&r, Capability::ImageIn), &native(None));
    assert_eq!(r.get(Capability::ImageIn).unwrap().source, Some(FactSource::ProviderApi));
    assert_eq!(res(&r, Capability::FileIn), &native(None));
    assert_eq!(res(&r, Capability::StructuredOutput), &native(None));
    assert_eq!(res(&r, Capability::AudioIn), &unavailable(Some(fixes::AUDIO_HELPER)));
    // Even a model that hears: the Messages API route carries no audio.
    caps.native.set(Capability::AudioIn, NativeFact::yes(FactSource::ProviderApi));
    let r = resolve(&ProviderId::Hosted("anthropic".into()), &caps, &all_services());
    assert_eq!(res(&r, Capability::AudioIn), &malachite("read_file", Some("Gemini 3.5 Flash (audio helper)")));
    let r = resolve(&ProviderId::Hosted("google-vertex".into()), &caps, &all_services());
    assert_eq!(res(&r, Capability::AudioIn), &native(None), "the Gemini route carries audio");
}

#[test]
fn derived_facts_follow_the_table() {
    let p = ProviderId::OpenRouter;
    let f = model_facts(&p, &ModelCaps::default());
    assert!(f.is_empty(), "nothing known: no facts, {f:?}");
    let f = model_facts(&p, &ModelCaps { vision: true, ..Default::default() });
    assert_eq!(f.has(Capability::ImageIn), Some(true), "vision alone says images");
    assert_eq!(f.has(Capability::FileIn), None, "an empty list is unknown");
    let caps = ModelCaps {
        tools: Some(false),
        reasoning: ReasoningCaps { supported: true, ..Default::default() },
        input_modalities: strings(&["text", "file", "Audio"]),
        output_modalities: strings(&["text", "audio"]),
        ..Default::default()
    };
    let f = model_facts(&p, &caps);
    assert_eq!(f.has(Capability::ImageIn), Some(false));
    assert_eq!(f.has(Capability::FileIn), Some(true));
    assert_eq!(f.has(Capability::AudioIn), Some(true), "modalities match regardless of case");
    assert_eq!(f.has(Capability::ImageOut), Some(false));
    assert_eq!(f.has(Capability::AudioOut), Some(true));
    assert_eq!(f.has(Capability::Tools), Some(false));
    assert_eq!(f.has(Capability::Reasoning), Some(true));
    for c in [Capability::StructuredOutput, Capability::WebSearch, Capability::WebFetch, Capability::Browser] {
        assert_eq!(f.has(c), None, "{c:?} comes only from explicit facts");
    }
    assert!(f.iter().all(|(_, fact)| fact.source == FactSource::Catalog));
}

#[test]
fn web_search_needs_a_key_and_image_making_needs_spawning() {
    let caps = text_only_caps();
    let with = resolve(&ProviderId::OpenRouter, &caps, &HarnessServices { web_search: Some("Firecrawl".into()), ..Default::default() });
    assert_eq!(res(&with, Capability::WebSearch), &malachite("web_search", Some("Firecrawl")));
    let without = resolve(&ProviderId::OpenRouter, &caps, &HarnessServices::default());
    assert_eq!(res(&without, Capability::WebSearch), &unavailable(Some(fixes::SEARCH_KEY)));
    let no_spawn = HarnessServices { spawn: false, ..all_services() };
    let r = resolve(&ProviderId::OpenRouter, &caps, &no_spawn);
    assert_eq!(res(&r, Capability::ImageOut), &unavailable(Some(fixes::ALLOW_SPAWNING)));
    let no_maker = HarnessServices { image_maker: None, ..all_services() };
    let r = resolve(&ProviderId::OpenRouter, &caps, &no_maker);
    assert_eq!(res(&r, Capability::ImageOut), &unavailable(Some(fixes::IMAGE_MODEL_KEY)));
    let no_pdf = HarnessServices { file_text: false, ..all_services() };
    let r = resolve(&ProviderId::OpenRouter, &caps, &no_pdf);
    assert_eq!(res(&r, Capability::FileIn), &unavailable(Some(fixes::FILE_TEXT)));
}

#[test]
fn the_prompt_line_is_short_stable_and_names_the_tools_in_every_combination() {
    let models = [claude_code_caps(), openrouter_vision_caps(), text_only_caps(), image_model_caps(), ModelCaps::default()];
    let providers = [ProviderId::ClaudeCode, ProviderId::OpenRouter, ProviderId::Hosted("anthropic".into()), ProviderId::OpenAi];
    let mut seen = 0;
    for bits in 0u32..256 {
        let on = |i: u32| bits & (1 << i) != 0;
        let long_helper = helper("Gemini 3.5 Flash Image Preview (Google Vertex AI, Express mode)");
        let services = HarnessServices {
            web_search: on(0).then(|| "Brave Search (self-hosted Firecrawl fallback)".to_string()),
            web_fetch: on(1),
            vision_helper: on(2).then(|| long_helper.clone()),
            audio_helper: on(3).then(|| long_helper.clone()),
            file_text: on(4),
            image_maker: on(5).then(|| long_helper.clone()),
            browser: on(6),
            spawn: on(7),
        };
        for caps in &models {
            for p in &providers {
                let r = resolve(p, caps, &services);
                for external in [false, true] {
                    let line = r.prompt_line(external);
                    seen += 1;
                    assert!(line.chars().count() <= PROMPT_LINE_MAX, "{} chars: {line}", line.chars().count());
                    assert_eq!(line, resolve(p, caps, &services).prompt_line(external), "deterministic");
                    assert!(line.starts_with("- "), "{line}");
                    if r.get(Capability::ImageIn).unwrap().resolution.is_unavailable() {
                        assert!(line.ends_with("Never describe an image nobody looked at."), "{line}");
                    }
                }
            }
        }
    }
    assert!(seen > 10_000);
    // With real names the line always names the tools whose name does not say what they do.
    for bits in 0u32..256 {
        let on = |i: u32| bits & (1 << i) != 0;
        let base = all_services();
        let services = HarnessServices {
            web_search: base.web_search.filter(|_| on(0)),
            web_fetch: on(1),
            vision_helper: base.vision_helper.filter(|_| on(2)),
            audio_helper: base.audio_helper.filter(|_| on(3)),
            file_text: on(4),
            image_maker: base.image_maker.filter(|_| on(5)),
            browser: on(6),
            spawn: on(7),
        };
        for caps in &models {
            for p in &providers {
                let r = resolve(p, caps, &services);
                for external in [false, true] {
                    let line = r.prompt_line(external);
                    let tool = |t: &str| if external { format!("mcp__malachite__{t}") } else { t.to_string() };
                    if [Capability::ImageIn, Capability::FileIn, Capability::AudioIn].iter().any(|c| r.get(*c).unwrap().resolution.tool() == Some("read_file")) {
                        assert!(line.contains(&format!("({})", tool("read_file"))), "{line}");
                    }
                    if r.get(Capability::Browser).unwrap().resolution.is_malachite() {
                        assert!(line.contains(if external { "(Bash)" } else { "(run_command)" }), "{line}");
                    }
                    if r.is_native(Capability::WebSearch) && p == &ProviderId::ClaudeCode {
                        assert!(line.contains("search the web (WebSearch)"), "{line}");
                    }
                    if !external && line.chars().count() <= 150 && r.get(Capability::WebSearch).unwrap().resolution.is_malachite() {
                        assert!(line.contains(&tool("web_search")), "a short line names every tool: {line}");
                    }
                }
            }
        }
    }
    // About 30 tokens for the common case (≈ 4 characters a token).
    let typical = resolve(&ProviderId::OpenRouter, &text_only_caps(), &HarnessServices { audio_helper: None, image_maker: None, ..all_services() });
    let line = typical.prompt_line(false);
    assert!(line.len() / 4 <= 45, "{line}");
}

#[test]
fn resolutions_and_services_round_trip() {
    let r = resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &all_services());
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["items"][0], json!({"cap": "image_in", "resolution": {"kind": "native", "via": "Read"}, "source": "backend", "assumed": false}));
    assert_eq!(serde_json::from_value::<ResolvedCapabilities>(v).unwrap(), r);
    for res in [native(None), malachite("web_search", Some("Brave Search")), unavailable(Some(fixes::SEARCH_KEY)), unavailable(None)] {
        let v = serde_json::to_value(&res).unwrap();
        assert_eq!(serde_json::from_value::<Resolution>(v).unwrap(), res);
    }
    assert_eq!(serde_json::to_value(unavailable(None)).unwrap(), json!({"kind": "unavailable"}));
    let s = all_services();
    assert_eq!(serde_json::from_value::<HarnessServices>(serde_json::to_value(&s).unwrap()).unwrap(), s);
    let caps = claude_code_caps();
    let v = serde_json::to_value(&caps).unwrap();
    assert_eq!(v["native"]["web_fetch"], json!({"has": true, "source": "backend", "via": "WebFetch"}));
    assert_eq!(serde_json::from_value::<ModelCaps>(v).unwrap(), caps);
    let eff = EffectiveTuning { capabilities: Some(r.clone()), ..Default::default() };
    assert_eq!(serde_json::from_value::<EffectiveTuning>(serde_json::to_value(&eff).unwrap()).unwrap(), eff);
}

#[test]
fn older_json_without_the_new_fields_still_decodes() {
    // A ModelCaps from before `native`: no facts; an empty `native` is not sent at all.
    let caps: ModelCaps = serde_json::from_value(json!({"tools": true, "vision": true, "input_modalities": ["text", "image"]})).unwrap();
    assert!(caps.native.is_empty());
    assert!(serde_json::to_value(&caps).unwrap().get("native").is_none(), "serializes as before");
    let caps: ModelCaps = serde_json::from_value(json!({"tools": true, "native": null})).unwrap();
    assert!(caps.native.is_empty(), "null is no facts");
    // An EffectiveTuning from before `capabilities`.
    let mut v = serde_json::to_value(EffectiveTuning::default()).unwrap();
    v.as_object_mut().unwrap().remove("capabilities");
    assert_eq!(serde_json::from_value::<EffectiveTuning>(v).unwrap().capabilities, None);
    // Services and items with fields left out.
    assert_eq!(serde_json::from_value::<HarnessServices>(json!({})).unwrap(), HarnessServices::default());
    let item: ResolvedCap = serde_json::from_value(json!({"cap": "tools", "resolution": {"kind": "native"}})).unwrap();
    assert_eq!(item, ResolvedCap { cap: Capability::Tools, resolution: native(None), source: None, assumed: false });
    assert_eq!(serde_json::from_value::<ResolvedCapabilities>(json!({})).unwrap(), ResolvedCapabilities::default());
    assert_eq!(ResolvedCapabilities::default().prompt_line(false), "", "nothing known: nothing said");
}

#[test]
fn a_newer_peers_capabilities_are_skipped() {
    let facts: NativeFacts = serde_json::from_value(json!({
        "image_in": {"has": true, "source": "catalog"},
        "teleport": {"has": true, "source": "backend"},
        "web_search": {"has": true, "source": "oracle"},
        "web_fetch": {"has": true, "source": "override", "via": "always on", "confidence": 0.9}
    }))
    .unwrap();
    assert_eq!(facts.iter().map(|(c, _)| c).collect::<Vec<_>>(), [Capability::ImageIn, Capability::WebFetch]);
    let r: ResolvedCapabilities = serde_json::from_value(json!({"items": [
        {"cap": "image_in", "resolution": {"kind": "native"}},
        {"cap": "teleport", "resolution": {"kind": "native"}},
        {"cap": "web_search", "resolution": {"kind": "borrowed"}},
        {"cap": "web_fetch", "resolution": {"kind": "malachite", "tool": "web_fetch"}, "source": null, "assumed": false}
    ]}))
    .unwrap();
    assert_eq!(r.items.iter().map(|i| i.cap).collect::<Vec<_>>(), [Capability::ImageIn, Capability::WebFetch]);
    assert!(r.is_native(Capability::ImageIn) && !r.is_native(Capability::WebSearch));
    assert!(r.suppressed_tools().is_empty());
}

#[test]
fn the_requests_are_additive_on_the_wire() {
    let agent = AgentId::new();
    for req in [
        Request::HarnessServices,
        Request::ResolveCapabilities { provider: ProviderId::OpenRouter, model: "z-ai/glm-5.2".into(), agent: Some(agent) },
        Request::ResolveCapabilities { provider: ProviderId::Custom("mock".into()), model: "mock".into(), agent: None },
    ] {
        let f = ClientFrame { id: 1, request: req };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ClientFrame>(&j).unwrap(), f);
    }
    assert_eq!(serde_json::to_value(Request::HarnessServices).unwrap(), json!({"op": "harness_services"}));
    // `agent` may be left out.
    let r: Request = serde_json::from_value(json!({"op": "resolve_capabilities", "provider": {"type": "open_router"}, "model": "m"})).unwrap();
    assert_eq!(r, Request::ResolveCapabilities { provider: ProviderId::OpenRouter, model: "m".into(), agent: None });
    let r = resolve(&ProviderId::OpenRouter, &text_only_caps(), &all_services());
    for resp in [Response::HarnessServices(all_services()), Response::Capabilities(r)] {
        let f = ServerFrame::Response { id: 2, result: Ok(resp) };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<ServerFrame>(&j).unwrap(), f);
    }
    assert!(build::caps::DAEMON.contains(&build::caps::CAPABILITIES_V1));
    assert!(build::caps::UI_WANTS.contains(&build::caps::CAPABILITIES_V1) && build::caps::CLI_WANTS.contains(&build::caps::CAPABILITIES_V1));
    assert!(build::caps::describe(build::caps::CAPABILITIES_V1).is_some());
    assert_eq!(tuning::settings::VISION_HELPER, "capabilities.vision_helper");
    assert_eq!(tuning::settings::AUDIO_HELPER, "capabilities.audio_helper");
    assert_eq!(tuning::settings::FILE_TEXT, "capabilities.file_text");
    assert!(capability::file_text_from_setting(None));
}
