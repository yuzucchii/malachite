# Capabilities per model (round 3, workstream C)

Status: built (2026-12-19), commits `a6065b5..96392ef`. This was the contract every package built against; where the
code does something else, the section says so ("As built"). Section numbers are stable: code and reports cite them
(`capabilities.md §3`). §10 describes the surfaces as built; §11 lists what was checked live and what is still owed.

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

As built: `NativeFacts` also has `has(c) -> Option<bool>`, `remove`, `retain` and `len`; `NativeFact::yes/no(source)`
and `with_via`; `FactSource::outranks`. Every type decodes leniently (an unknown capability, fact source or
resolution kind is skipped, never an error) and serialization leaves out an empty `via`, `fix` or `label`. The fix
texts are constants in `capability::fixes`, so the UI and the CLI can recognise them and add their own way to the fix.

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

(The API style of a Hosted slug comes from the provider catalog in `crate::providers`; a slug with no direct API row
is treated like the Chat Completions rows.)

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

As built: the fix of rule 6 says "Allow spawning in Settings → Agents", but that page has no spawning switch (the
switches are the setting `agents.spawn.enabled`, an agent's "May spawn agents" under Tuning, and the spawn depth). The
CLI names the real fix, and the agent dialogs do when their own "May spawn agents" is the cause; the inspector still
links to the Agents page. Open (§11).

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

As built:
* Catalog: `KEPT_PARAMS` is the list above. StructuredOutput is false (Catalog) when a row lists params but neither
  `structured_outputs` nor `response_format`; a row with no params gives no fact. Paging stops with an error on a
  page that does not parse or repeats, instead of keeping a short list. The snapshot has 479 models.
* Override table: the file is an object `{"about", "rows": [...]}`; a row may carry a `note`. The provider is a
  built-in id (`openai`, `xai`, `claude-code`, `openrouter`), `hosted:<slug>`, `custom:<name>` or a catalog slug;
  aliases are refused, so a typo cannot name another provider. `id` / `id_prefix` compare without case against the
  whole id and its last `/` segment; `id_contains` against the whole id. A row with a problem is left out and named
  by `table_problems()`; `matching_rows()` says which rows touched a model. Rows today: Perplexity Sonar (on
  OpenRouter and on a Perplexity key) → WebSearch "always on"; Gemini on `google-ai-studio` and `google-vertex` →
  StructuredOutput.
* Anthropic Models API: read leniently (a missing block is no fact). Its `server_tools.web_search` is not a WebSearch
  fact, for the reason given for the catalog's `web_search_options`.
* Gemini: a model id the table does not know reads `[text, image, file, audio]` when it is `gemini-N` with N ≥ 2.
* ChatGPT rows: text, image and file in (audio too for `gpt-6.3-astra`). xAI rows: text and image only.
* Claude Code: `model_caps` also sets output_modalities `["text"]`. Its Backend facts fill only what the model list
  does not say; a fact from the list wins. For the Chordinator a disallowed Backend fact becomes an explicit "no"
  (source Backend), except ImageIn, which is removed: images still reach it inline in the turn.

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

As built:
* Consecutive "Can" items with the same parenthesis share it ("see images, read PDFs (read_file)"). When the line
  would pass 200 characters it says less, in this order: tools and the search provider; tools only; only the tools
  whose name does not say what they do (`read_file`, the shell) and backend tools; words only. A hard cut is the last
  resort and is never reached with today's words.
* `external` (Claude Code): Malachite tools are named `mcp__malachite__<tool>`, and `run_command` is its own `Bash`.
* mlc-agent adjusts the set before rendering (`capabilities::prompt_line(caps, external, browser_note)`): in the chat
  loop `run_command` is named `bash`; a Malachite route through a tool that loop is not offered becomes a "Cannot";
  and when the prompt has its own Browser line, the browser is left out of this one so it is said once.
* The line sits in the prompt's "## The harness" section. The Chordinator gets no line (it has a prompt of its own).
* A Claude Code session whose line changed (a helper was set, a key added) restarts with `--resume`, so its system
  prompt is current, and gets a `malachite-context` block "What you can do changed: …"; the chat shows a
  "Capabilities updated" chip.

## 5. Input media (the routes `Native` and `read_file` rely on)

* `mlc_llm::Content::Media(MediaInput)` (additive; user turns only). `MediaInput { mime, name, data: MediaData,
  #[serde(default)] tokens: u32 }`; `MediaData(Arc<[u8]>)` serializes as base64 and its `Debug` prints only the size.
  `estimate_content_tokens`/`estimate_turn_tokens` count media by `tokens` (else 1,600), never by base64 length.
* `AgentSession::send_with_media(text, Vec<MediaInput>)` (default: `send(text)`), `AgentSessionConfig.extra_read_dirs`.
* Limits in `mlc_protocol::media`: `MAX_INPUT_IMAGE_EDGE` 1568, `MAX_INPUT_IMAGE_PIXELS` 1,150,000,
  `MAX_INPUT_IMAGE_BYTES` 3,750,000, `MAX_INPUT_MEDIA_PER_REQUEST` 8, `MAX_INPUT_MEDIA_BYTES_PER_REQUEST` 12 MiB,
  `MAX_NATIVE_PDF_PAGES` 100, `MAX_NATIVE_PDF_BYTES` 20 MiB, `MAX_AUDIO_SECONDS` 420, `PDF_TEXT_INLINE_CHARS` 30,000.
* Image-making (media) models take larger input images (DECISIONS 270): `MAX_INPUT_IMAGE_EDGE_MEDIA` 2048 and
  `MAX_INPUT_IMAGE_PIXELS_MEDIA` 4,000,000, chosen by `media::input_image_limits(makes_media)`. The daemon applies them
  in `perceive::image_limits` (used by `service::prepare`, `perceive/image.rs` `prepare_image_within`); every other
  model keeps 1568 px / 1.15 MP.
* Encoders: Chat Completions (`image_url` / `file` / `input_audio` parts; a text-only request stays a plain string),
  Responses (`input_image` / `input_file`), Anthropic (`image` / `document` blocks), Gemini (`inlineData`), Claude
  Code (stream-json image blocks; PDFs as a path Read opens). OpenRouter PDFs always name the `file-parser` engine
  (`native`), never the paid OCR default.
* Agent routing: an attachment or a `read_file` of an image/PDF/audio goes **native first** (`Content::Media` in the
  turn), else through the helper (description, extracted text or transcript, naming who made it), else the answer
  says plainly that nobody can look at it. Attachments reach agents with a handle (`attachment:att_<12hex>`) and,
  for Claude Code, a materialized path under `<data>/categories/<cat>/inbox/<agent>/` (outside the working copy).
  Old media from earlier turns becomes a short note; only a request that was not finished brings its files again, and a
  model that only makes images sees its last picture again (skills.md §11).
* The daemon's perception service: `sips` resizes/converts images, `osascript -l JavaScript` + PDFKit extracts PDF
  text (scanned pages are rendered to PNG for the vision route), `textutil` reads office files, `afconvert`/`ffmpeg`
  normalize audio. Every process is tagged, in its own process group and reported to sub-zero. Results are cached by
  content hash under `<data>/perceive/`. Text extracted from a file is untrusted content and is fenced as such.

As built:
* Tokens: a turn counts 4 tokens of framing plus its parts; media without a count is 1,600
  (`mlc_llm::MEDIA_TOKENS_DEFAULT`). `media::input_kind` classes SVG as text (it is XML) and video as other (not
  carried). `media::HARD_MAX_BYTES` (200 MiB) is the most any single input may be.
* Encoders send media newest first within the request limits; older media in a turn becomes a note. The type is
  taken from the bytes, not the name. OpenRouter adds the `file-parser` plugin only when a request carries a file
  part. Gemini sends at most 15 MB inline per file and says GIF is not taken. Anthropic sends `text/*` as a text
  `document` block. The ChatGPT route (Responses) never sends audio.
* Claude Code: images go as stream-json image blocks with the media type sniffed from the bytes; an image over 8000
  px on a side is refused before it is sent. Attachment folders reach it with `--add-dir` (only absolute, existing
  directories), with `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` removed so no `CLAUDE.md` is loaded from them.
* `read_file` gains `question` (what to look for in an image or audio file) and `pages` (a PDF page range). It
  refuses a file over 200 MB by its size, before reading it. Claude Code is offered `read_file` over MCP too: it reads
  attachments, audio and office files its own Read cannot; its MCP description says so.
* A turn may look at any number of files (`perceive::make_room`, DECISIONS 421): when the files a step opened do not
  fit into the next request, older ones become notes that say how to look again, those of tools first and what a person
  attached last, down to half the limits at once (each change costs the provider's prompt cache). What does not fit
  into one step is not shown and is read in the next one; the helper is not asked for it.
* Text attachments delivered in a message share 24,000 characters (each keeps at least 4,000).
* Files: an attachment is marked for its category by an empty file `<data>/attachments/categories/<cat>/<64hex>`.
  Claude Code's copies are `<12hex>-<name>` in the inbox folder above (mode 0700), swept after 30 days.
  Folders `from-<sender>-<n>` beside them are files other agents sent (agentic-ui.md, "Files between agents"); they stay.
* Perception: `osascript` runs under its own narrow Seatbelt profile; every tool runs with
  `PATH=/usr/bin:/bin:/usr/sbin:/sbin` and a 30 s timeout. The cache is `<data>/perceive/cache/<2hex>/<64hex>.json`,
  at most 256 MB, entries up to 4 MB, kept 30 days, collected every 10 minutes. The daemon cleans extracted text;
  mlc-agent fences it. Transcripts ask for at most 4,000 output tokens; a helper on the `claude` CLI times out after
  90 s. `prepare_media` refuses a PDF or audio file over 12 MiB (the request limit, which is below
  `MAX_NATIVE_PDF_BYTES`). An attached file the request has no bytes left for is read by the helper instead of only
  being named. An office format textutil cannot read gets "Export it as PDF (a spreadsheet as CSV)".

## 6. Settings (`mlc_protocol::tuning::settings`)

* `capabilities.vision_helper`, `capabilities.audio_helper`: JSON `"auto"` (default when unset) | `"off"` |
  `{"provider": <ProviderId>, "model": "<id>"}`, typed as `HelperChoice { Auto, Off, Model(HelperModel) }`.
  **Auto** = the cheapest signed-in model whose ImageIn (AudioIn) is native on its own route and that has a chat
  backend, preferring Google (Vertex Express / AI Studio) Flash models, then OpenRouter, then the `claude` CLI. The
  Models page says which model Auto picked.
* `capabilities.file_text`: `"extract"` (default) | `"off"`.

As built:
* Auto picks, among models that read the kind natively on their own route, answer in text and make no media (not
  the mock, not a `:free` variant): tier 0 Google Flash direct (Vertex, AI Studio), 1 `google/*flash*` on
  OpenRouter, 2 other OpenRouter models, 3 other providers, 4 the `claude` CLI; then price (input + output per
  million; unknown is dearest), then the cheaper family (haiku/lite/mini before pro/opus), provider and id. The
  ChatGPT sign-in and the `claude` CLI never carry audio, so they are never the audio helper.
* `HelperChoice` reads leniently: `null` or an unreadable value is Auto, `"none"` is Off. `SetSetting` refuses a
  helper its own provider's list says cannot do the job ("Pic cannot see images itself: choose a model that can").
  The services answer says when a chosen helper is unfit, and it is then not used.
* `image_maker` is the cheapest usable non-mock model with ImageOut, Google Flash first at the same price.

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

As built:
* `HarnessServices` waits at most 2 s for the model lists the helpers are chosen from, so it answers in under 3 s
  with a provider down. `file_text` is also false when `/usr/bin/osascript` is missing.
* Route adjustments (`mlc-daemon` `capabilities.rs`): Claude Code's Backend facts fill the gaps of its list, then
  disallowed Backend tools are dropped (§3). The sandbox browser is off for Claude Code (its Bash runs outside the
  sandbox) and for the Chordinator. Spawning follows the agent (`agents.spawn.enabled`, its own switch, the depth).
  For the Chordinator, a `Malachite` row through a tool it is not offered (anything but `spawn_agent`) becomes
  `Unavailable{fix: None}`, except the three input rows: those stay `Malachite`, because an attachment is
  described, transcribed or turned into text when it is delivered, without a tool call. So the Chordinator shows
  web search and reading pages as unavailable and still makes images through a worker.
* With `agent`, a `ResolveCapabilities` for an empty model id of the agent's own provider means the agent's model.
* `mlc-client`: `harness_services()`, `resolve_capabilities(provider, model, agent)`.
* UI: `mlc-ui-state` keeps a local mirror of the route adjustments (`CapRoute`) so a picker row for an agent matches
  what mlcd answers; `AgentCapabilities` carries an `estimated` flag when the answer is the store's own (an older
  mlcd, the mock). The store re-asks when the capability revision changes.
* CLI: `mlc models --detail` has a CAPS column; `mlc capabilities [<provider:model> | --agent @a]` (alias `caps`)
  shows every row with how it is served (or Unknown when nobody says), the fix and the CLI command for that fix
  (`-v` adds where each fact comes from and the agent's prompt line); `mlc helpers` shows what each helper is set to
  and what Auto picked, and sets `vision`, `audio` and `pdf-text`.

## 8. Tool lists

* Chat loop: after `guard::tools_for`, drop `ResolvedCapabilities::suppressed_tools()`; a model with Tools
  Unavailable gets no tools. A tool call naming a tool that was not offered this step is refused with a short
  answer naming the native route, and nothing runs.
* Claude Code: `ListTools`/`InvokeTool` for the agent drop `suppressed_tools()` (no `mcp__malachite__web_search` /
  `web_fetch` while WebSearch/WebFetch are native). Its native **WebSearch** is allowed without a card; its native
  **WebFetch** is allowed for `https` URLs whose host is a public name or public IP, and asks (card) for anything
  else (http, localhost, `.local`, private or link-local IPs). DECISIONS records this.

As built:
* Chat loop refusal: "Not run: `web_search` is not offered to you. Your model searches the web by itself (always
  on): use that." or, with nobody to search, the fix ("…the owner can change it: Add a Brave Search or Firecrawl key
  in Settings → Keys").
* Claude Code is offered `read_file` over MCP (EXTERNAL_TOOLS); `bash`, `write_file` and `edit_file` over MCP stay
  refused (it has its own Bash, Write and Edit, under the permission bridge). Any other `mcp__malachite__*` name the
  bridge does not offer is refused.
* WebFetch (`mlc-daemon` `authorize.rs`): https only; IP literals are judged by `mlc_search::fetch::address_allowed`;
  the text of a name is read strictly (a dot, a real top-level domain, no local suffix such as `.local`,
  `.internal`, `.home.arpa`, `.test`). `example.com`/`.net`/`.org` ask (nothing real lives there). A name that passes
  is then looked up for at most 2 s, and asks if any address is private or local (`127.0.0.1.nip.io`); a lookup that
  fails or times out leaves it allowed (the fetch fails the same way). No card is needed in Full auto or once WebFetch
  was approved; the card's signature is `WebFetch`, so one approval covers every address. WebSearch is allowed
  without a card. The Chordinator is still refused both (it is started without them).

## 9. Decisions taken without the owner (logged in DECISIONS.md 238–250 and 262)

* "Native" means native on Malachite's route, not "the vendor can do it somewhere".
* Web search is two capabilities (search, reading pages); the UI may show them as one "Web" chip.
* Provider server-side search (Anthropic web_search, OpenAI Responses web_search, Gemini google_search, OpenRouter's
  web plugin) is not wired in this round: it costs per call and needs citation plumbing. Those models use Brave or
  Firecrawl through Malachite.
* Vision/audio helper default is Auto (§6); the owner can set Off.
* PDF text uses macOS PDFKit via `osascript` (no new dependency, nothing to install).
* Structured output is shown (Native/Unavailable) but drives no tool.
* Builders inherit the session's model (Opus), not Sonnet: the owner asked for this round to be perfect.
* Taken while building (DECISIONS records each): the prompt line's fallbacks and naming (§4), lenient decoding (§2),
  SVG as text, the perception sandbox and cache (§5), the Auto tiers (§6), the Chordinator's rows (§7), the WebFetch
  rule and `read_file` for Claude Code (§8), the badge looks (§10).

## 10. Surfaces as built

* Kit `CapBadge` (by slug, no protocol dependency): Native filled, Malachite an outline in the info colour,
  Unavailable dashed and struck through; the word is in the full badge, and the compact square has a tooltip and an
  accessible label with the whole sentence ("Images: provided by Malachite (read_file)"). `CapLegend` explains the
  three looks. Glyphs are Phosphor icons checked against the font's GSUB table (audio in an ear, image out a paint
  brush, audio out a speaker, reads pages a link); an unknown slug gets a puzzle piece and words from its slug.
* Model picker: compact badges per row (as many as fit, at most four in the narrow layout, native first, "+N" for
  the rest), filter chips under the search field (Vision, Files, …, Free) that keep models doing all of them natively,
  and search words that match capabilities ("vision", "pdf", "web", "free").
* New agent and Edit agent dialogs: a Capabilities block after the tuning controls, folded to one summary line. It
  follows the dialog's "May spawn agents" before saving: No makes image making Unavailable ("Set May spawn agents
  under Tuning to Automatic or Yes"). An agent card has a compact line of badges.
* Inspector: a Capabilities block, folded to a strip of badges by group; open, one row per capability with a link to
  the Settings page that closes a gap, and the line the agent is told.
* Composer attach hint: an attachment the recipient's model cannot open itself gets one line saying who will ("The
  image will be described by Gemini 3.5 Flash, the vision helper") or the fix. On an mlcd without `capabilities.v1`
  it says "This model may not open these files itself: update mlcd to see how they reach it".
* Settings → Models (cmd-7): helpers (Automatic says what it picked; Off; or a model that reads natively, cheapest
  first, searchable), PDF text, which web search is used, and every model's badges with the picker's filters
  (virtualised rows). A refused write puts the control back and says why. Settings pages open by name
  (`Surface::Settings(page)`), so a fix links straight to its page.
* An mlcd without `capabilities.v1` gets the store's estimate everywhere, captioned "estimated".

## 11. Verified / not verified

Verified live:
* The `claude` CLI 2.1.353 takes a stream-json image block (a red PNG answered "Red"; `live_claude.rs`, run by hand).
* The perception tools on this Mac (`sips`, PDFKit through `osascript`, `textutil`, `afconvert`) in the daemon's
  tests; `ffmpeg` only where installed.

Not verified (unit tests against canned bodies only; check before relying on them):
* Gemini: `inlineData` next to a `functionResponse` in the same user turn.
* Anthropic: an image or PDF inside a `tool_result`, and `text/plain` document blocks.
* ChatGPT (Codex): `input_file` with a PDF.
* OpenRouter: the `file-parser` plugin on a model whose row does not list `file`.
* Strict Chat Completions hosts that refuse a user message right after tool messages (media from `read_file` is
  sent that way).
* The Claude Code helper route (the `claude` CLI as the vision helper) has no test.
* UI: layouts are checked by bounds in GPUI tests, not by pixels.

Open:
* The fix "Allow spawning in Settings → Agents" names a page with no spawning switch (§2.4).
* The inspector's "told" preview (mlc-ui-chat `inspector/capabilities.rs`) still counts `read_file` as unavailable
  to Claude Code, which is now offered it over MCP, so the preview can differ from the real line.
* `MAX_NATIVE_PDF_BYTES` (20 MiB) is above the per-request limit (12 MiB), so the smaller one always wins.
* xAI and Mistral file input are not facts yet (no row says so).
* The WebFetch name check cannot stop DNS rebinding between the check and Claude Code's own fetch.
* No event tells the UI that a setting changed; it refreshes on its own writes and on reconnect.
* CLAUDE.md's command list does not name `mlc capabilities`, `mlc helpers` or `mlc usage` yet.

## 12. Background removal: `remove_background` (DECISIONS 271–273, 281)

Image models return opaque pictures (Gemini cannot make transparency), and an agent's sandbox refuses `osascript`, so
the daemon cuts subjects out for it with Apple Vision. Cap `media.cutout`.

* **Tool.** `remove_background {input, output, subjects?, crop?, region?}` (`mlc_protocol::media::RemoveBackgroundInput`,
  checked by `validate()`): `output` must end in `.png`; `output == input` is refused when the input is not a PNG;
  `subjects` is `all` (default), `largest`, `each` or numbers like `"1,3"`; `crop` (default false) trims to the kept
  subjects; `region {x, y, w, h}` (each side at least 16 px) limits the search. It is in `MEDIA_TOOLS` and counts
  toward the 8 files per turn. The description tells models never to regenerate an image to get transparency and to
  ask image models for a plain flat light background (not green).
* **Where it runs.** `crates/mlc-daemon/src/perceive/cutout.rs` runs a JXA script (`VNGenerateForegroundInstanceMaskRequest`,
  macOS 14+) through `Runner::run_narrow("osascript", ...)` like `perceive/pdf.rs`, never in the agent sandbox. The
  bytes are copied into a scratch folder first, so the script never touches a working copy. One cut at a time per
  daemon, 180 s (`CUTOUT_TIMEOUT`), 100 MP at most (`CUTOUT_MAX_PIXELS`), results up to 200 MB in all
  (`MAX_PNG_BYTES`); past a limit the agent gets a sentence saying to crop, give a region, pick fewer subjects or
  shrink the image. Subjects are numbered in reading order (rows top to bottom, then left to right).
* **The tool side** (`crates/mlc-daemon/src/cutout_tool.rs`). Read-only agents are refused. The input must be a regular
  file in the working copy (not `.git`, the skill shelves or a credential location; `O_NOFOLLOW`, checked again after
  opening). The output and, for `each`, every `<stem>-<n>.png` are checked before Vision runs and before anything is
  written; the cut is written through a temporary file and a rename, so a link is replaced, never followed. It may
  replace an existing file (VCS keeps history) and the report says so; for `each` it also names leftover pieces of an
  earlier cut.
* **Reply.** Each file with its box and its offset in the input, every subject in reading order with its share, how
  much was kept (a warning above 90 % or below 0.5 %), warnings. The cut PNGs (up to 8) are attached to the chat; up to
  2 are shown inline to a model that sees images.
* **Errors.** "Background removal is not available on this Mac" when `osascript` or the Vision request is missing (the
  tool then adds: do not script around it or regenerate); "Vision could not analyse X: ..." when Vision itself failed;
  "no subject" only when Vision ran and found nothing.
* **Image children.** `ask_child` / `spawn_agent` with `remove_background: true` cut each saved image
  (`spawn::remove_background_of_saved` → `cutout_tool::cut_saved`): the original is renamed to `<stem>-raw.<ext>`, the
  cut is written as `<stem>.png`, and the `SavedFile`, the report's attachment, the chat and the Gallery show the cut.
* **Not verified.** Vision under launchd / sub-zero from a release mlcd; a real 100 MP `each` cut against 180 s; an
  over-200 MB result.
