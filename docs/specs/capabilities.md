# Capabilities per model (round 3, workstream C)

Status: being built (2026-12-19). This is the contract every package builds against. Section numbers are stable: code
and reports cite them (`capabilities.md §3`).

## 1. What the owner gets

* Every model has a list of capabilities: what it **reads** (images, PDFs/files, audio), what it **makes** (images,
  audio), and what it **does** (tools, reasoning, structured output, web search, reading web pages, a browser).
* For an agent, each capability resolves to exactly one of:
  * **Native**: the model or its backend does it itself, on the route Malachite actually uses.
  * **Provided by Malachite (tool X)**: Malachite fills the gap with a tool or a helper model.
  * **Unavailable**: nobody can do it, with the fix when there is one ("Add a Brave Search key in Settings → Keys").
* **Native wins.** A Claude Code agent searches the web with its own WebSearch, so Malachite does not also offer its
  `web_search`/`web_fetch` (fewer tools, less context, no double billing). A model without search gets Brave or
  Firecrawl through Malachite. Images for a text-only model go to the **vision helper**. PDFs for a model without
  file input are turned into text.
* The resolved set drives the agent's tool list and one short line in its prompt (about 30 tokens) saying what it can
  and cannot do.
* The UI shows chips in the model picker, a Capabilities block when creating or editing an agent, a Capabilities panel
  in the agent inspector, and a **Models** page in Settings (helpers, web search, every model's chips). `mlc models`
  shows them too.
* Text in and text out are universal and are not listed.

## 2. Contract: `mlc_protocol::capability` (new module, additive)

```rust
/// Order of `ALL` is the display order everywhere (UI, CLI, prompt line).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ImageIn, FileIn, AudioIn,          // group Reads
    ImageOut, AudioOut,                // group Makes
    Tools, Reasoning, StructuredOutput,// group Does
    WebSearch, WebFetch, Browser,      // group Web
}
impl Capability {
    pub const ALL: [Capability; 11];
    pub fn slug(self) -> &'static str;            // "image_in", … (== serde name)
    pub fn from_slug(s: &str) -> Option<Self>;
    pub fn label(self) -> &'static str;           // "Images", "PDFs and files", "Audio", "Makes images", "Makes audio",
                                                  // "Tools", "Reasoning", "Structured output", "Web search",
                                                  // "Reads web pages", "Browser"
    pub fn group(self) -> CapGroup;               // Reads | Makes | Does | Web
}

/// Where a native fact came from. Precedence when two sources disagree: Backend > ProviderApi > Override > Catalog >
/// Heuristic (the first wins).
#[serde(rename_all = "snake_case")]
pub enum FactSource { Backend, ProviderApi, Override, Catalog, Heuristic }

pub struct NativeFact {
    pub has: bool,
    pub source: FactSource,
    /// What does it natively: a backend tool ("Read", "WebSearch"), "always on" (Perplexity Sonar), or None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

/// Facts a provider/backend states explicitly. Serialized as a JSON object keyed by `Capability::slug`.
/// Deserializing SKIPS unknown keys (a newer peer may add a capability): implement Deserialize by reading
/// `BTreeMap<String, NativeFact>` and keeping `from_slug` hits. Absent key = unknown.
pub struct NativeFacts(BTreeMap<Capability, NativeFact>);
impl NativeFacts {
    pub fn get(&self, c: Capability) -> Option<&NativeFact>;
    /// Insert unless an existing fact has a stronger source (equal source: the new one wins).
    pub fn set(&mut self, c: Capability, fact: NativeFact);
    pub fn is_empty(&self) -> bool;
    pub fn iter(&self) -> impl Iterator<Item = (Capability, &NativeFact)>;
}
```

`ModelCaps` (reasoning.rs) gains one field:
`#[serde(default, skip_serializing_if = "NativeFacts::is_empty")] pub native: NativeFacts`.

### 2.1 Derived facts: `pub fn model_facts(provider: &ProviderId, caps: &ModelCaps) -> NativeFacts`

Starts from what `ModelCaps` already says, then lays `caps.native` over it with `set` (so explicit facts win by
precedence). Derived facts use source `Catalog`:

| Capability | has = true when | has = false when (else: unknown, no entry) |
|---|---|---|
| ImageIn | `vision` or input_modalities has `image` | input_modalities non-empty and has no `image`, and `!vision` |
| FileIn | input_modalities has `file` | input_modalities non-empty without `file` |
| AudioIn | input_modalities has `audio` | input_modalities non-empty without `audio` |
| ImageOut | output_modalities has `image` | output_modalities non-empty without `image` |
| AudioOut | output_modalities has `audio` | output_modalities non-empty without `audio` |
| Tools | `tools == Some(true)` | `tools == Some(false)` |
| Reasoning | `reasoning.supported` | never (absent = unknown) |
| StructuredOutput, WebSearch, WebFetch, Browser | only from `caps.native` | only from `caps.native` |

### 2.2 What Malachite provides: `HarnessServices`

```rust
pub struct HelperModel { pub provider: ProviderId, pub model: String, #[serde(default)] pub label: String }

/// What Malachite itself can provide right now (computed by the daemon; global, not per agent; the daemon adjusts
/// `browser` per route before resolving for one agent).
pub struct HarnessServices {
    /// Display name of the search provider `web_search` would use ("Brave Search", "Firecrawl"); None = no key.
    pub web_search: Option<String>,
    /// `web_fetch` works (no key needed; Firecrawl renders when a key exists).
    pub web_fetch: bool,
    /// The model that describes images for models that cannot see them (setting or automatic choice; None = off or
    /// nothing available).
    pub vision_helper: Option<HelperModel>,
    /// The model that transcribes audio for models that cannot hear it.
    pub audio_helper: Option<HelperModel>,
    /// PDF and office-document text extraction (macOS PDFKit / textutil) is on.
    pub file_text: bool,
    /// A model with image output that has a usable key (reached by spawning a child agent on it).
    pub image_maker: Option<HelperModel>,
    /// The sandbox browser (headless Chrome via the shell) is available on this route.
    pub browser: bool,
    /// The agent may spawn agents (`spawn_agent`).
    pub spawn: bool,
}
```
All fields `#[serde(default)]`; `Default` = nothing available.

### 2.3 What a route can carry: `pub fn carries(provider: &ProviderId) -> Carries`

`Carries { image: bool, file: bool, audio: bool }`: whether Malachite's request encoder for that provider sends that
kind of input (this wave adds the encoders, §5). Native input needs the model fact AND the route.

| Provider | image | file (PDF) | audio |
|---|---|---|---|
| ClaudeCode | yes (stream-json image block) | yes (Read on a materialized path) | no |
| OpenAi (ChatGPT, Responses API) | yes | yes | no |
| OpenRouter, Xai, Hosted(open_ai_chat rows), Custom(_) incl. mock | yes | yes | yes |
| Hosted(anthropic_messages) | yes | yes | no |
| Hosted(gemini_generate_content) | yes | yes | yes |

(The API style of a Hosted slug comes from the provider catalog in `crate::providers`.)

### 2.4 Resolution

```rust
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resolution {
    Native { #[serde(default)] via: Option<String> },
    /// `tool` is the Malachite tool the agent uses; `via` says who does the work ("Brave Search",
    /// "Gemini 3.5 Flash (Google Vertex)", "macOS PDFKit").
    Malachite { tool: String, #[serde(default)] via: Option<String> },
    Unavailable { #[serde(default)] fix: Option<String> },
}
pub struct ResolvedCap {
    pub cap: Capability,
    pub resolution: Resolution,
    /// Source of the native fact used (None when no fact existed).
    #[serde(default)] pub source: Option<FactSource>,
    /// True when the answer rests on an unknown fact taken as yes (tools unknown → assumed).
    #[serde(default)] pub assumed: bool,
}
/// Always one item per `Capability::ALL`, in that order. Deserializing skips items with an unknown `cap`.
pub struct ResolvedCapabilities { pub items: Vec<ResolvedCap> }
impl ResolvedCapabilities {
    pub fn get(&self, c: Capability) -> Option<&ResolvedCap>;
    pub fn is_native(&self, c: Capability) -> bool;
    /// Malachite tools NOT to offer because the capability is native: `web_search` when WebSearch is Native,
    /// `web_fetch` when WebFetch is Native. Sorted, deduplicated.
    pub fn suppressed_tools(&self) -> Vec<&'static str>;
    /// §4.
    pub fn prompt_line(&self, external: bool) -> String;
}
pub fn resolve(provider: &ProviderId, caps: &ModelCaps, services: &HarnessServices) -> ResolvedCapabilities;
```

Rules of `resolve` (pure, no I/O, deterministic; it runs in the UI for hundreds of models, keep it cheap):

1. `facts = model_facts(provider, caps)`, `route = carries(provider)`.
2. **Tools**: fact false → `Unavailable{fix: None}`; true → `Native`; unknown → `Native`, `assumed = true`.
   **A model whose Tools is Unavailable gets no `Malachite` resolutions** (it cannot call a tool): every row that
   would be `Malachite` becomes `Unavailable{fix: Some("This model cannot use tools")}`.
3. **ImageIn**: fact true and `route.image` → `Native{via: fact.via}`; else `vision_helper` set →
   `Malachite{tool: "read_file", via: "<label> (vision helper)"}`; else
   `Unavailable{fix: "Choose a vision helper in Settings → Models"}`.
4. **FileIn**: fact true and `route.file` → Native; else `file_text` →
   `Malachite{tool: "read_file", via: "text extracted by Malachite"}`; else `Unavailable{fix: "Turn on PDF text in Settings → Models"}`.
5. **AudioIn**: fact true and `route.audio` → Native; else `audio_helper` →
   `Malachite{tool: "read_file", via: "<label> (audio helper)"}`; else `Unavailable{fix: "Choose an audio helper in Settings → Models"}`.
6. **ImageOut**: fact true → Native; else `image_maker` set and `spawn` → `Malachite{tool: "spawn_agent", via: label}`;
   else Unavailable (fix: "Add a key for an image model" when `image_maker` is None, "Allow spawning in Settings →
   Agents" when only `spawn` is false).
7. **AudioOut**: fact true → Native; else `Unavailable{fix: None}` (speech arrives with workstream V).
8. **Reasoning**, **StructuredOutput**: fact true → Native; else `Unavailable{fix: None}`. (Display only; no tool.)
9. **WebSearch**: fact true → Native; else `web_search` set → `Malachite{tool: "web_search", via: name}`; else
   `Unavailable{fix: "Add a Brave Search or Firecrawl key in Settings → Keys"}`.
10. **WebFetch**: fact true → Native; else `web_fetch` → `Malachite{tool: "web_fetch", via: None}`; else Unavailable.
11. **Browser**: fact true → Native; else `browser` → `Malachite{tool: "run_command", via: "headless Chrome in the
    sandbox"}`; else `Unavailable{fix: None}`.

`source` = the fact's source when a fact was used; `assumed` only per rule 2.

## 3. Facts: where they come from

* **Catalog** (OpenRouter rows, `mlc-providers/src/catalog.rs`): modalities as today, plus `params` (the subset of
  `supported_parameters` Malachite cares about: tools, tool_choice, parallel_tool_calls, structured_outputs,
  response_format, web_search_options, reasoning, strict_tool_schemas). `structured_outputs` or `response_format` →
  `StructuredOutput` fact (Catalog). `web_search_options` and the `web_search` price are NOT a native WebSearch fact:
  Malachite does not send them, so search is not native on Malachite's route. The catalog refresh pages through
  `links.next`/`offset` so it never truncates silently. The embedded snapshot is regenerated so the facts exist
  before the first refresh.
* **Override table** (`mlc-providers/data/capabilities.json`, embedded): per-model facts the catalog cannot give,
  each row with `docs_url` and `checked` date. Match on provider (ProviderId string or catalog slug), vendor and
  model id (exact / prefix / contains). Applied once, in the daemon's `merge_models`, so every list (UI, CLI, tuning)
  carries the same facts. Never overrides a `ProviderApi` or `Backend` fact. First rows: Perplexity Sonar models →
  WebSearch has, via "always on"; Gemini (google-vertex, google-ai-studio) → StructuredOutput has.
* **Provider APIs**: the Anthropic Models API `capabilities` (image_input → ImageIn, pdf_input → FileIn,
  structured_outputs → StructuredOutput; source ProviderApi). Gemini keeps `vision` and `input_modalities`
  consistent. Direct ChatGPT/xAI rows get modalities from their tables.
* **Backend** (Claude Code, `mlc-claude-code` `model_caps`): ImageIn via "Read", FileIn via "Read", WebSearch via
  "WebSearch", WebFetch via "WebFetch" (source Backend); input_modalities `["text","image","file"]`. The daemon drops
  a Backend fact whose `via` names a tool the session disallows (the Chordinator disallows Read, WebSearch and
  WebFetch).

## 4. The prompt line

`prompt_line(external)` renders one line, about 30 tokens, never more than 200 characters, byte-identical for the
same input (it is part of the cached prompt prefix):

`- Can: see images, read PDFs (read_file); search the web (web_search, Brave Search); read pages (web_fetch). Cannot: hear audio, make images.`

* "Can" lists ImageIn, FileIn, AudioIn, ImageOut, WebSearch, WebFetch, Browser that are Native or Malachite, naming
  the tool for Malachite rows (for `external`, Claude Code's own tool names: "Read", "WebSearch", "WebFetch").
  Native rows name no tool unless `via` is a tool name.
* "Cannot" lists the Unavailable ones among the same capabilities, in short words.
* When ImageIn is Unavailable the line ends with "Never describe an image nobody looked at." (this replaces the fixed
  "You cannot see images" line in `mlc-agent/prompts/method.md`).
* Tools, Reasoning, StructuredOutput, AudioOut are never in the line. A model with Tools Unavailable gets
  "- You have no tools: answer with text or the file you make."

## 5. Input media (the routes `Native` and `read_file` rely on)

* `mlc_llm::Content::Media(MediaInput)` (additive; user turns only). `MediaInput { mime, name, data: MediaData,
  #[serde(default)] tokens: u32 }`; `MediaData(Arc<[u8]>)` serializes as base64 and its `Debug` prints only the size.
  `estimate_content_tokens`/`estimate_turn_tokens` count media by `tokens` (else 1,600), never by base64 length.
* `AgentSession::send_with_media(text, Vec<MediaInput>)` (default: `send(text)`), `AgentSessionConfig.extra_read_dirs`.
* Limits in `mlc_protocol::media`: `MAX_INPUT_IMAGE_EDGE` 1568, `MAX_INPUT_IMAGE_PIXELS` 1,150,000,
  `MAX_INPUT_IMAGE_BYTES` 3,750,000, `MAX_INPUT_MEDIA_PER_REQUEST` 8, `MAX_INPUT_MEDIA_BYTES_PER_REQUEST` 12 MiB,
  `MAX_NATIVE_PDF_PAGES` 100, `MAX_NATIVE_PDF_BYTES` 20 MiB, `MAX_AUDIO_SECONDS` 420, `PDF_TEXT_INLINE_CHARS` 30,000.
* Encoders: Chat Completions (`image_url` / `file` / `input_audio` parts; a text-only request stays a plain string),
  Responses (`input_image` / `input_file`), Anthropic (`image` / `document` blocks), Gemini (`inlineData`), Claude
  Code (stream-json image blocks; PDFs as a path Read opens). OpenRouter PDFs always name the `file-parser` engine
  (`native`), never the paid OCR default.
* Agent routing: an attachment or a `read_file` of an image/PDF/audio goes **native first** (`Content::Media` in the
  turn), else through the helper (description, extracted text or transcript, naming who made it), else the answer
  says plainly that nobody can look at it. Attachments reach agents with a handle (`attachment:att_<12hex>`) and,
  for Claude Code, a materialized path under `<data>/categories/<cat>/inbox/<agent>/` (outside the working copy).
  Old media from earlier turns becomes a short note; it is never re-sent.
* The daemon's perception service: `sips` resizes/converts images, `osascript -l JavaScript` + PDFKit extracts PDF
  text (scanned pages are rendered to PNG for the vision route), `textutil` reads office files, `afconvert`/`ffmpeg`
  normalize audio. Every process is tagged, in its own process group and reported to sub-zero. Results are cached by
  content hash under `<data>/perceive/`. Text extracted from a file is untrusted content and is fenced as such.

## 6. Settings (`mlc_protocol::tuning::settings`)

* `capabilities.vision_helper`, `capabilities.audio_helper`: JSON `"auto"` (default when unset) | `"off"` |
  `{"provider": <ProviderId>, "model": "<id>"}`, typed as `HelperChoice { Auto, Off, Model(HelperModel) }`.
  **Auto** = the cheapest signed-in model whose ImageIn (AudioIn) is native on its own route and that has a chat
  backend, preferring Google (Vertex Express / AI Studio) Flash models, then OpenRouter, then the `claude` CLI. The
  Models page says which model Auto picked.
* `capabilities.file_text`: `"extract"` (default) | `"off"`.

## 7. Wire

* `caps::CAPABILITIES_V1 = "capabilities.v1"` in `DAEMON`, `UI_WANTS`, `CLI_WANTS`, with a `describe()` text.
* `Request::HarnessServices` → `Response::HarnessServices(HarnessServices)`.
* `Request::ResolveCapabilities { provider, model, #[serde(default)] agent: Option<AgentId> }` →
  `Response::Capabilities(ResolvedCapabilities)`. With `agent`, the daemon applies that agent's route adjustments
  (disallowed backend tools, browser, spawn).
* `EffectiveTuning.capabilities: Option<ResolvedCapabilities>` (`#[serde(default)]`; None = unknown, filter nothing).
  The daemon fills it in `tuning::effective`; Claude Code sessions get it through `AgentSessionConfig.tuning`.
* The UI resolves model chips locally (`model_facts`/`resolve` with one `HarnessServices` fetch, refreshed on
  provider, catalog and setting changes) and asks the daemon (`ResolveCapabilities`) for a specific agent.

## 8. Tool lists

* Chat loop: after `guard::tools_for`, drop `ResolvedCapabilities::suppressed_tools()`; a model with Tools
  Unavailable gets no tools. A tool call naming a tool that was not offered this step is refused with a short
  answer naming the native route, and nothing runs.
* Claude Code: `ListTools`/`InvokeTool` for the agent drop `suppressed_tools()` (no `mcp__malachite__web_search` /
  `web_fetch` while WebSearch/WebFetch are native). Its native **WebSearch** is allowed without a card; its native
  **WebFetch** is allowed for `https` URLs whose host is a public name or public IP, and asks (card) for anything
  else (http, localhost, `.local`, private or link-local IPs). DECISIONS records this.

## 9. Decisions taken without the owner (logged in DECISIONS.md)

* "Native" means native on Malachite's route, not "the vendor can do it somewhere".
* Web search is two capabilities (search, reading pages); the UI may show them as one "Web" chip.
* Provider server-side search (Anthropic web_search, OpenAI Responses web_search, Gemini google_search, OpenRouter's
  web plugin) is not wired in this round: it costs per call and needs citation plumbing. Those models use Brave or
  Firecrawl through Malachite.
* Vision/audio helper default is Auto (§6); the owner can set Off.
* PDF text uses macOS PDFKit via `osascript` (no new dependency, nothing to install).
* Structured output is shown (Native/Unavailable) but drives no tool.
* Builders inherit the session's model (Opus), not Sonnet: the owner asked for this round to be perfect.
