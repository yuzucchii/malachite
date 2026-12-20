//! The agent follows what its model can do (docs/specs/capabilities.md §4, §8): the tools the chat loop offers and the
//! one line of the prompt, in the chat loop and for Claude Code. The capabilities come from `AgentEnv::effective`, as
//! the daemon resolves them, through the real resolver.

use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, ChatEvent, ChatRequest, Content, LlmResult, StopReason};
use mlc_protocol::capability;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// An env that offers the web tools, counts their calls and answers `effective()` with `caps` (which a test may
/// change between turns), and Claude Code's saved session with `resume`.
struct CapsEnv {
    caps: Mutex<Option<ResolvedCapabilities>>,
    resume: Mutex<Option<String>>,
    events: mpsc::UnboundedSender<Event>,
    web_calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AgentEnv for CapsEnv {
    fn emit(&self, event: Event) { let _ = self.events.send(event); }
    async fn history(&self, _: &AgentCtx, _: Room, _: u32) -> anyhow::Result<Vec<Message>> { Ok(vec![]) }
    async fn check_command(&self, _: &AgentCtx, _: &str) -> PolicyDecision { PolicyDecision::Allow }
    async fn request_permission(&self, _: PermissionRequest) -> PermissionResolution { PermissionResolution::Denied { reason: None } }
    async fn exec(&self, _: &AgentCtx, req: ExecRequest) -> anyhow::Result<ExecOutput> { Ok(ExecOutput { stdout: format!("ran: {}", req.command), ..Default::default() }) }
    async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<GrepHit>> { Ok(vec![]) }
    async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> anyhow::Result<(String, u32)> { Ok((String::new(), 0)) }
    async fn outline(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn list_channels(&self, _: &AgentCtx) -> anyhow::Result<Vec<ChannelListing>> { Ok(vec![]) }
    async fn post_message(&self, _: &AgentCtx, _: Room, _: &str) -> anyhow::Result<Message> { anyhow::bail!("no rooms here") }
    async fn vcs_status(&self, _: &AgentCtx) -> anyhow::Result<Vec<FileChange>> { Ok(vec![]) }
    async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> anyhow::Result<Vec<FileChange>> { Ok(vec![]) }
    async fn commit(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Option<ChangesetInfo>> { Ok(None) }
    async fn delete_file(&self, _: &AgentCtx, _: &str) -> anyhow::Result<()> { Ok(()) }

    async fn effective(&self, _: &AgentCtx) -> EffectiveTuning { EffectiveTuning { capabilities: self.caps.lock().clone(), ..Default::default() } }
    async fn load_backend_session(&self, _: &AgentCtx) -> anyhow::Result<Option<String>> { Ok(self.resume.lock().clone()) }
    fn web_tools(&self) -> WebAvail { WebAvail { search: true, fetch: true } }
    async fn web_search(&self, _: &AgentCtx, q: SearchQuery) -> anyhow::Result<SearchResults> {
        self.web_calls.lock().push(format!("search:{}", q.query));
        anyhow::bail!("not in this test")
    }
    async fn web_fetch(&self, _: &AgentCtx, r: FetchRequest) -> anyhow::Result<FetchedPage> {
        self.web_calls.lock().push(format!("fetch:{}", r.url));
        anyhow::bail!("not in this test")
    }
}

fn env(caps: Option<ResolvedCapabilities>) -> (Arc<CapsEnv>, mpsc::UnboundedReceiver<Event>) {
    let (events, rx) = mpsc::unbounded_channel();
    (Arc::new(CapsEnv { caps: Mutex::new(caps), resume: Mutex::new(None), events, web_calls: Mutex::new(vec![]) }), rx)
}

fn info(provider: ProviderId, model: &str) -> AgentInfo {
    let category = CategoryId::new();
    AgentInfo {
        id: AgentId::new(),
        category,
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "builder".into(),
            provider,
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/builder-abcd".into(),
        workdir: PathBuf::from("/fake/work/builder"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 0,
        meta: Default::default(),
    }
}

async fn finished(rx: &mut mpsc::UnboundedReceiver<Event>) -> MessageStatus {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::MessageFinished { status, .. } = rx.recv().await.expect("events") {
                return status;
            }
        }
    })
    .await
    .expect("the turn finished")
}

fn strings(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

fn helper(label: &str) -> HelperModel { HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label(label) }

/// What a chat-loop agent gets from Malachite here: Brave Search, page reading, PDF text, the sandbox browser.
fn services() -> HarnessServices {
    HarnessServices { web_search: Some("Brave Search".into()), web_fetch: true, file_text: true, browser: true, spawn: true, ..Default::default() }
}

fn text_only() -> ModelCaps { ModelCaps { tools: Some(true), input_modalities: strings(&["text"]), output_modalities: strings(&["text"]), ..Default::default() } }

fn names(tools: &[ToolDef]) -> Vec<&str> { tools.iter().map(|t| t.name.as_str()).collect() }

/// The capability lines of a prompt.
fn lines(system: &str) -> Vec<&str> {
    system.lines().filter(|l| l.starts_with("- Can: ") || l.starts_with("- Cannot: ") || l.starts_with("- You have no tools")).collect()
}

fn call(id: &str, name: &str, args: serde_json::Value) -> ChatEvent { ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() } }
fn say(t: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: t.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

/// One chat-loop turn; the requests the model was sent.
async fn chat_turn(caps: Option<ResolvedCapabilities>, script: Vec<Vec<ChatEvent>>) -> (Vec<ChatRequest>, Arc<CapsEnv>) {
    let (env, mut rx) = env(caps);
    let chat = Arc::new(ScriptedChat::new(script));
    let agent = spawn_agent(info(ProviderId::Custom("mock".into()), "mock"), Backend::Chat(chat.clone()), env.clone());
    assert!(agent.user_message("look it up"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    agent.stop().await;
    let reqs = chat.requests.lock().unwrap().clone();
    (reqs, env)
}

#[tokio::test]
async fn a_model_that_searches_by_itself_is_not_offered_malachites_web_tools() {
    // Perplexity-style: it searches and reads pages on its own.
    let mut caps = text_only();
    caps.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Override).with_via("always on"));
    caps.native.set(Capability::WebFetch, NativeFact::yes(FactSource::Override).with_via("always on"));
    let resolved = capability::resolve(&ProviderId::Custom("mock".into()), &caps, &services());
    assert_eq!(resolved.suppressed_tools(), ["web_fetch", "web_search"]);

    let script = vec![vec![call("c1", "web_search", json!({"query": "rust 2027 edition"})), ChatEvent::Done { stop: StopReason::ToolUse }], say("Done.")];
    let (reqs, env) = chat_turn(Some(resolved), script.clone()).await;
    let offered = names(&reqs[0].tools);
    assert!(!offered.contains(&"web_search") && !offered.contains(&"web_fetch"), "{offered:?}");
    assert!(offered.contains(&"read_file") && offered.contains(&"bash"), "only the web tools go: {offered:?}");
    // The model calls it anyway: nothing runs, and it is told to use its own search.
    assert!(env.web_calls.lock().is_empty());
    let answer = reqs[1].turns.iter().flat_map(|t| &t.content).find_map(|c| match c {
        Content::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)),
        _ => None,
    });
    let (output, is_error) = answer.expect("the call was answered");
    assert!(is_error && output.starts_with("Not run") && output.contains("web_search"), "{output}");
    assert_eq!(lines(&reqs[0].system), ["- Can: read PDFs (read_file); search the web, read pages. Cannot: see images, hear audio, make images. Never describe an image nobody looked at."]);

    // Nothing resolved (an older daemon): the env's web tools are offered as before.
    let (reqs, _) = chat_turn(None, vec![say("Done.")]).await;
    let offered = names(&reqs[0].tools);
    assert!(offered.contains(&"web_search") && offered.contains(&"web_fetch"), "{offered:?}");
    assert!(lines(&reqs[0].system).is_empty(), "nothing known, nothing said");
}

#[tokio::test]
async fn a_model_that_cannot_call_tools_is_sent_none() {
    let painter = ModelCaps {
        tools: Some(false),
        vision: true,
        input_modalities: strings(&["text", "image"]),
        output_modalities: strings(&["image", "text"]),
        ..Default::default()
    };
    let resolved = capability::resolve(&ProviderId::Custom("mock".into()), &painter, &services());
    assert!(resolved.no_tools());
    let (reqs, _) = chat_turn(Some(resolved), vec![say("Here is the picture.")]).await;
    assert!(reqs[0].tools.is_empty(), "{:?}", names(&reqs[0].tools));
    assert_eq!(lines(&reqs[0].system), ["- You have no tools: answer with text or the file you make."]);
    assert!(!reqs[0].system.contains("\n## Tools\n"), "no list of tools it does not have");
}

#[tokio::test]
async fn the_line_is_said_once_with_the_workspace_facts_and_the_prompt_is_byte_stable() {
    let services = HarnessServices { vision_helper: Some(helper("Gemini 3.5 Flash")), ..services() };
    let resolved = capability::resolve(&ProviderId::Custom("mock".into()), &text_only(), &services);
    let script = vec![say("One."), say("Two.")];
    let (env1, mut rx) = env(Some(resolved.clone()));
    let chat = Arc::new(ScriptedChat::new(script.clone()));
    let me = info(ProviderId::Custom("mock".into()), "mock");
    let agent = spawn_agent(me.clone(), Backend::Chat(chat.clone()), env1);
    for text in ["first", "second"] {
        assert!(agent.user_message(text));
        assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    }
    agent.stop().await;
    let reqs = chat.requests.lock().unwrap().clone();
    let system = &reqs[0].system;
    assert_eq!(
        lines(system),
        ["- Can: see images, read PDFs (read_file); search the web (web_search, Brave Search); read pages (web_fetch). Cannot: hear audio, make images."],
        "{system}"
    );
    assert_eq!(system.matches("- Can: ").count(), 1);
    let (facts, line, browser, spawning) =
        (system.find("## The harness").unwrap(), system.find("- Can: ").unwrap(), system.find("- Browser: ").unwrap(), system.find("## Spawning agents").unwrap());
    assert!(facts < line && line < browser && browser < spawning, "with the workspace facts, the Browser line after it");
    assert!(!system.contains("use a browser"), "the Browser line says it, once");
    // The same bytes on the next turn and from a fresh agent with the same inputs: the provider's prefix cache hits.
    assert_eq!(reqs[1].system, *system);
    let (env2, mut rx) = env(Some(resolved));
    let chat2 = Arc::new(ScriptedChat::new(script));
    let again = spawn_agent(me, Backend::Chat(chat2.clone()), env2);
    assert!(again.user_message("first"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    again.stop().await;
    assert_eq!(chat2.requests.lock().unwrap()[0].system, *system);
}

// ───────────────────────────── Claude Code ─────────────────────────────

struct Session {
    sent: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl AgentSession for Session {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.sent.lock().push(text);
        let evs = vec![AgentEvent::TextDelta { text: "ok".into() }, AgentEvent::TurnDone { error: None }];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[derive(Default)]
struct Claude {
    cfgs: Mutex<Vec<AgentSessionConfig>>,
    /// The messages every session was sent, in order.
    sent: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl AgentBackend for Claude {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.cfgs.lock().push(cfg);
        Ok(Box::new(Session { sent: self.sent.clone() }))
    }
}

/// What the claude CLI does itself (§3, Backend facts).
fn claude_code_caps() -> ModelCaps {
    let mut native = NativeFacts::new();
    native.set(Capability::ImageIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
    native.set(Capability::FileIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
    native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
    native.set(Capability::WebFetch, NativeFact::yes(FactSource::Backend).with_via("WebFetch"));
    ModelCaps { tools: Some(true), vision: true, input_modalities: strings(&["text", "image", "file"]), native, ..Default::default() }
}

#[tokio::test]
async fn claude_code_is_told_about_its_own_read_websearch_and_webfetch() {
    // As the daemon resolves it: no sandbox browser for Claude Code's Bash; an audio helper behind `read_file`, which
    // Claude Code reaches over MCP.
    let services = HarnessServices {
        audio_helper: Some(helper("Gemini 3.5 Flash")),
        image_maker: Some(helper("Nano Banana")),
        browser: false,
        ..services()
    };
    let resolved = capability::resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &services);
    let (env, mut rx) = env(Some(resolved.clone()));
    let backend = Arc::new(Claude::default());
    let agent = spawn_agent(info(ProviderId::ClaudeCode, "opus"), Backend::Agent(backend.clone()), env);
    assert!(agent.user_message("what is on this page?"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    agent.stop().await;

    let cfg = backend.cfgs.lock()[0].clone();
    let append = &cfg.system_prompt_append;
    assert_eq!(
        lines(append),
        ["- Can: see images, read PDFs (Read); hear audio (mcp__malachite__read_file); make images (mcp__malachite__spawn_agent); search the web (WebSearch); read pages (WebFetch). Cannot: use a browser."],
        "{append}"
    );
    assert!(!append.contains("(read_file)") && !append.contains("`read_file`"), "Malachite's tools under their MCP names");
    assert!(!append.contains("- Browser: "), "Claude Code's Bash runs elsewhere");
    assert_eq!(cfg.tuning.capabilities.as_ref(), Some(&resolved), "the session gets the same capabilities");
    // The same inputs give the same appended prompt (it is fixed for the session).
    assert_eq!(*append, mlc_agent::preset::external_prompt(GuardrailPreset::Basic, &ctx_of(&info(ProviderId::ClaudeCode, "opus")), &prompt_opts(Some(resolved.clone()))));
}

#[tokio::test]
async fn claude_code_starts_again_when_what_it_can_do_changes() {
    // No audio helper yet: Claude Code cannot hear audio.
    let deaf = capability::resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &HarnessServices { browser: false, ..services() });
    let (env, mut rx) = env(Some(deaf.clone()));
    let backend = Arc::new(Claude::default());
    let agent = spawn_agent(info(ProviderId::ClaudeCode, "opus"), Backend::Agent(backend.clone()), env.clone());
    assert!(agent.user_message("first"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    assert_eq!(backend.cfgs.lock().len(), 1);
    assert!(lines(&backend.cfgs.lock()[0].system_prompt_append)[0].contains("Cannot: hear audio,"));

    // The same capabilities: the session goes on.
    assert!(agent.user_message("second"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    assert_eq!(backend.cfgs.lock().len(), 1, "nothing changed, nothing restarted");

    // The owner sets up an audio helper: the next turn starts the session again (resumed) with the new line, and the
    // first message says what changed.
    let hears = capability::resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &HarnessServices { audio_helper: Some(helper("Gemini 3.5 Flash")), browser: false, ..services() });
    *env.caps.lock() = Some(hears.clone());
    *env.resume.lock() = Some("sess-1".into());
    assert!(agent.user_message("third"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    let cfgs = backend.cfgs.lock().clone();
    assert_eq!(cfgs.len(), 2, "the prompt is fixed at start, so the session starts again");
    assert_eq!(cfgs[1].resume_session.as_deref(), Some("sess-1"));
    let line = lines(&cfgs[1].system_prompt_append)[0].to_string();
    assert!(line.contains("hear audio (mcp__malachite__read_file)"), "{line}");
    assert_eq!(cfgs[1].tuning.capabilities.as_ref(), Some(&hears));
    let sent = backend.sent.lock().clone();
    assert_eq!(sent.len(), 3);
    assert!(sent[2].starts_with(&format!("<malachite-context>\nWhat you can do changed:\n{line}\n</malachite-context>")), "{}", sent[2]);
    assert!(sent[2].contains("third") && !sent[1].contains("What you can do"));

    // The daemon resolves none any more: the line goes, and the session starts again without it.
    *env.caps.lock() = None;
    assert!(agent.user_message("fourth"));
    assert_eq!(finished(&mut rx).await, MessageStatus::Complete);
    assert_eq!(backend.cfgs.lock().len(), 3);
    assert!(lines(&backend.cfgs.lock()[2].system_prompt_append).is_empty());
    assert!(!backend.sent.lock()[3].contains("What you can do"), "nothing to say about an empty line");
    agent.stop().await;
}

fn ctx_of(info: &AgentInfo) -> AgentCtx {
    AgentCtx {
        agent: info.id,
        name: info.spec.name.clone(),
        category: info.category,
        room: info.room,
        branch: info.branch.clone(),
        workdir: info.workdir.clone(),
        mode: info.spec.permission_mode,
    }
}

fn prompt_opts(capabilities: Option<ResolvedCapabilities>) -> prompt::PromptOptions { prompt::PromptOptions { capabilities, ..Default::default() } }

#[test]
fn the_external_prompt_is_byte_stable_and_names_no_chat_loop_tools() {
    let resolved = capability::resolve(&ProviderId::ClaudeCode, &claude_code_caps(), &HarnessServices { browser: false, ..services() });
    let c = ctx_of(&info(ProviderId::ClaudeCode, "opus"));
    for preset in [GuardrailPreset::Basic, GuardrailPreset::Moderate, GuardrailPreset::High] {
        let a = mlc_agent::preset::external_prompt(preset, &c, &prompt_opts(Some(resolved.clone())));
        assert_eq!(a, mlc_agent::preset::external_prompt(preset, &c, &prompt_opts(Some(resolved.clone()))), "{preset:?}");
        assert_eq!(lines(&a), ["- Can: see images, read PDFs (Read); search the web (WebSearch); read pages (WebFetch). Cannot: hear audio, make images, use a browser."], "{preset:?}");
        assert!(!a.contains("`read_file`") && !a.contains("(read_file)") && !a.contains("(bash)"), "{preset:?}");
    }
    // A chat-loop agent on a model that sees images, with the sandbox browser: the line and the Browser line agree.
    let vision = ModelCaps { tools: Some(true), vision: true, input_modalities: strings(&["text", "image", "file"]), ..Default::default() };
    let resolved = capability::resolve(&ProviderId::OpenRouter, &vision, &services());
    let p = mlc_agent::preset::system_prompt(GuardrailPreset::Moderate, &c, &prompt_opts(Some(resolved)));
    assert_eq!(lines(&p), ["- Can: see images, read PDFs; search the web (web_search, Brave Search); read pages (web_fetch). Cannot: hear audio, make images."]);
    assert!(p.contains("- Browser: `chrome-headless-shell`"));
}
