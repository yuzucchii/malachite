# Round 3 plan (drafted 2026-12-18 with the owner; U and C built 2026-12-19)

Six workstreams (U, V, P, B, C, W), from the owner's dictation. Each is one self-contained package that commits on its own, so a run
that has to stop (usage cap) never leaves half-done work. Order and budget are at the end.

Rule for every package: no Opus unless a package says so; Sonnet, medium/high effort; no full-suite reruns inside a
package (the integrator runs the suite once); tests use a temp `MLC_HOME`, never the owner's data, keys or sockets.
(U and C ran on Opus instead: the owner asked for that round to be perfect. DECISIONS 262.)

**Status (2026-12-19).** U and C are built: specs `a6065b5`, then 60 build commits, `b871ccb` through `96392ef`
(`git log a6065b5..96392ef`). The contracts and what the code does are in `docs/specs/usage.md` and
`docs/specs/capabilities.md` (each has "As built" notes per section and a "Verified / not verified" list); the
decisions are DECISIONS 238–262. This note does not track the other workstreams.

---

## U. Usage that matches how the owner pays (subscription windows, not tokens)

**Built 2026-12-19** (`docs/specs/usage.md`).

**Problem.** The app shows tokens in/out and dollar estimates. That fits API keys. A subscription (Claude Code through
the `claude` CLI, the ChatGPT sign-in) has no per-token bill; it has **windows** (a short session limit and a weekly
limit) that reset at a time. The owner cannot see the thing that actually runs out.

**Facts to verify first (spike U0, small, read-only):**
* Does `claude -p --output-format stream-json` emit a rate-limit event (status, window type, reset time, maybe a
  utilisation figure)? Believed yes in recent CLI versions; not verified here. Log one real run's event *names and
  fields* only.
* Does the ChatGPT sign-in backend return usage headers or a usage endpoint we may call with our own sign-in?
* Hard rule: we never read Claude subscription OAuth tokens, so Anthropic's usage endpoints are out. If the CLI gives
  only `allowed / warning / rejected` + reset time, that is what we show; we do not invent a percentage.
  (Answered by the spike: the CLI's `rate_limit_event` carries `unifiedWindows.<window>.utilization`, a real fraction,
  so the windows show a real percentage. Where a provider gives none, the status alone is shown.)

**Design.**
* Protocol (additive, cap `usage.v1`): `UsageMeter` = `Metered {tokens, est_cost}` (API keys) | `Windows [{label,
  used_pct?, status, resets_at}]` (subscriptions) | `Unknown`. Per provider and per agent.
* UI: the status bar and agent header show the meter that matches the provider: windows with the reset time for
  subscriptions ("Claude: weekly 90% . resets Fri 2:00 pm"), tokens and cost for API keys. Tokens stay in a tooltip.
* Honest fallback when no window data exists: Malachite's own count "N turns in the last 5 h", labelled as an estimate.
* Budgets: API-metered agents and swarms get a hard cap in dollars (stops the agents, says why). Subscription agents
  get "pause on warning".
* **Wait for the reset.** When a provider says "limit reached, resets at T", agents go to a `Waiting until T` state
  (visible, not an error) and resume by themselves at T. Retries added in round 2 cover seconds; this covers hours.
  This is the owner's own workflow ("hold until 2 pm") made automatic.

## V. Speech synthesis (read answers aloud), with a model the owner chooses

* Spike V0: how OpenRouter serves speech (audio output through chat completions, or a speech endpoint) and which
  catalog models list `audio` in `output_modalities` (the catalog already stores input/output modalities per model).
  Also OpenAI's direct speech endpoint. Prices come from the catalog.
* Free default that needs no account: the macOS system voice (offline, zero cost). Paid models are an option.
* Settings > Voice (new page): speech model picker filtered to audio-output models with price, voice, speed,
  "read: final answers only / everything / only when I dictated", auto-read on/off, per-agent override.
* Daemon: `Request::Speak {text, model, voice}` returns an audio file in a cache; the UI plays it. One voice at a
  time, a Stop button on the message and a global stop key. Before speaking, strip code blocks, diffs, long URLs and
  tool output (optionally a cheap model writes a 2-sentence spoken summary instead).
* Privacy line in the setting: reading aloud with a paid model sends that text to the provider. Default: system voice.
* Later, separate: dictation INTO Malachite and voice commands ("approve", "stop everyone").

## P. Plan, then approve (declarative forms)

**Concept.** The model never writes UI code. It calls a tool with a small JSON form; the app renders it as a card in
the chat; the owner's answers come back as a structured tool result.

* `ask_user` tool: up to 6 questions; types `choice`, `multi`, `yes_no`, `text`, `number`; each has `id`, `label`,
  optional `help`, options. Validated strictly; invalid forms are rejected with a short corrective message. A pending
  form survives restarts and shows a notification badge.
* `submit_plan` tool: phases (waves), per task: goal, acceptance criteria, files it may edit, agent role, estimated
  cost. The UI shows Approve / Edit / Reject. While "Plan first" is on, an agent cannot spawn children until the plan
  is approved. Builds on the phases/waves prompt text from round 2.
* **Cost control (the owner's concern).** Tool schema kept to about 250 tokens; the worked example lives only in the
  High guide; nothing is injected for agents that do not have the tools. A test measures the added prompt tokens per
  preset and fails above the budget (High <= 400, Moderate <= 120, Basic = 0).
* **In every preset, with the amount of hand-holding set by model strength (owner decision, 2026-12-18):** the weaker
  the model, the MORE specific plan-then-approve is; the stronger the model, the LESS specific.
  * **Guided (small models):** the harness does the asking, not the model: a fixed brief form shown before the task
    (Goal / Done when / Do not touch / Context), prefilled options wherever possible, then the task text built from the
    answers (the meta-prompt path). The model's plan is a fill-in template (a few short fixed fields per task), checked
    by the harness; a malformed plan is sent back with the exact missing field. The model is never asked to design a
    form itself.
  * **Standard (mid models):** the model may call `ask_user` with at most 3 simple questions (choice / yes-no /
    short text) and submits the plan in the template.
  * **Open (strong models):** full forms (up to 6 questions, all types) and a free-form plan with phases; a short
    "ask only what you really cannot decide" instruction; may skip questions when the task is clear.
  * The tier comes from the catalog intelligence score and size class (`strength_tier`), shown in the agent's
    settings and overridable per agent. This replaces the idea of gating by preset name (the preset names stay as
    they are: Basic = strongest, Moderate = small/medium, High = harness work).

---

## B. Browser control and a screenshot feedback loop

* Spike B0 (decide the engine): (a) drive the installed Chrome/Chromium straight over the DevTools protocol from Rust
  (no Node, one binary; recommended), (b) a Playwright sidecar (heavier, downloads its own browsers), (c) the Playwright
  MCP server. Pick on a one-hour proof: open a local page, click, type, screenshot.
* Safety (non-negotiable): every browser process is tagged, in its own process group and reported to sub-zero; a fresh
  temporary profile (never the owner's profile, cookies or sessions); URL policy reuses the web_fetch address guard
  (no private ranges); localhost allowed only for a dev server the agent started; time and page limits.
* Tools: `browser_open`, `browser_snapshot` (accessibility tree as text: cheap, works for text-only models),
  `browser_click`, `browser_type`, `browser_screenshot`, `browser_close`.
* **Screenshots and models without vision.** The screenshot goes to the model only when its resolved capabilities
  include image input. Otherwise the tool returns the accessibility snapshot plus a description from a **vision
  helper model** the owner chooses in Settings (cheap), and says which route was used.
* Feedback loop: start dev server, open page, screenshot, compare with the task's acceptance text, fix, repeat; a
  verifier role can run the same loop. A dock "Browser" widget showing what the agent sees comes later.

## C. Capabilities, listed and resolved (native first, harness second)

**Built 2026-12-19** (`docs/specs/capabilities.md`).

* Capability list per model: input (text, image, PDF/file, audio), output (text, image, audio), tools, reasoning,
  structured output, web search, browser. Source: the catalog (modalities already stored; add `file` and audio) plus
  our own override table for direct providers.
* Shown as chips in the model picker and in Settings, and as a **Capabilities** block when creating an agent: per
  capability one of `Native` (the model/provider does it), `Provided by Malachite (tool X)` or `Unavailable`.
* Resolution rule: **native wins**. Claude Code agents already search the web, so Malachite's own web search tools
  are not injected for them (fewer tools, less context, no double billing). A model without search gets Brave/Firecrawl
  through us. Images for a text-only model: the vision helper. PDFs for a model without file input: extract text.
* The resolved set drives the agent's tool list, and one short line in its prompt states what it has and lacks
  (about 30 tokens), so each agent's role and abilities are explicit.

## W. Voice calls with several AIs (a Discord-style voice channel)

**Goal (owner).** Join a call and talk, out loud, to one or several AIs at once: Claude, ChatGPT, Gemini, any model
with a voice. Must happen; the engine is up to us.

**Two ways to give a model a voice; we build both and choose per agent:**
1. **Pipeline (works with every model, including Claude through the `claude` CLI):** mic -> speech-to-text -> the
   agent's normal turn -> text-to-speech (workstream V). Latency about 1-3 s. Claude has no native realtime speech in
   our harness, so Claude always uses this route.
2. **Native realtime (lowest latency, a model that listens and speaks itself):** OpenAI's Realtime API and Gemini's
   Live API, each as a backend adapter. Believed available; **exact protocols, prices and limits are verified in the
   spike, not assumed**.

**Design.**
* A new room kind, **Voice channel**, in a project next to text channels. Join, leave, mute; participants shown with a
  speaking indicator. The owner picks which agents are in the call.
* **Floor control (the hard part).** Several AIs must not talk over each other: one speaker at a time; an agent speaks
  when addressed by name ("Atlas, ...") or, if the owner says "everyone", in a fixed order; a short queue; the owner
  can always **barge in** (speaking cancels playback and the generation in progress). Push-to-talk first, hands-free
  voice-activity detection after.
* **Spoken style:** a call-mode line in each agent's prompt: 1-3 short sentences, no code or lists read out; anything
  long becomes a message in the room and the voice says "I posted the details in the channel".
* **Work continues during the call:** "go fix that" starts normal agent work (and spawning); the agent reports back by
  voice when it is done or needs a decision (the plan/approve forms of workstream P can be answered by voice).
* **Record:** the call transcript is saved into the room as messages (chat is never deleted); audio is not stored
  unless the owner turns recording on.
* **Where it lives:** the UI app captures the microphone and plays audio; the daemon runs the call session (adapters:
  Pipeline, OpenAI Realtime, Gemini Live), streams audio frames over a dedicated side connection (not the JSON event
  stream), and enforces limits. Protocol additions are additive, cap `voice.v1`.
* **Cost and limits:** realtime audio models are priced per audio minute and are expensive; the meter from workstream U
  shows minutes and cost during the call; a per-call cap in minutes/dollars ends the call by itself.
* **Privacy:** the microphone is open only while joined, with an always-visible indicator and a mute that really stops
  capture; the setting names which provider receives the audio.

**Risks to settle in the spike (W0):**
* macOS microphone permission: the app is launched as a bare binary, not an `.app` bundle; permission prompts normally
  need a bundle with `NSMicrophoneUsageDescription`. We may have to package the UI as a signed-in-place app bundle.
* Echo: without headphones the AIs hear themselves. Start with a "use headphones" note; echo cancellation later.
* Which rust audio stack is good enough (capture, playback, resampling, voice-activity detection) and whether
  speech-to-text runs locally (a small local model, free) or through a provider.

**Build stages (each usable on its own):**
1. 1:1 push-to-talk call with one agent through the Pipeline (needs V for the voice, plus speech-to-text).
2. Hands-free (voice-activity detection) and barge-in.
3. Several agents in one call with floor control.
4. Native realtime adapters (OpenAI Realtime, then Gemini Live) for the agents that support them.

---

## L. Placement style for new widgets + per-widget item views (owner correction, 2026-12-18; build TODAY after the drag fix)

Round 2 built "arrangement modes" (Tiles/Grid/List/Cards) that convert the WHOLE dock, switched from the widgets. That
is wrong. Two separate things instead:

1. **Placement style (Settings > Layout).** Decides only where a NEW widget lands when it is opened. It never moves
   widgets that already exist (those move by drag and the four arrows). Styles: **Fibonacci** (the new widget takes half
   of the focused one, alternating right/bottom, spiral), **Master and stack**, **Columns**, **Rows**, **Carousel** (one
   widget large, neighbours peeking at the sides, arrow keys / swipe to move), **Tabbed** ("swallow": the new widget
   becomes a tab of the focused group; a horizontal tab strip along the top to switch quickly), and **Split** (what
   opens a widget today). Pure functions on the layout tree (`place(new, tree, focus, style)`), unit-tested for each
   style (no widget lost, deterministic). Persisted in settings; the current behaviour stays the default until chosen.
2. **Item view per widget (List / Grid / Cards).** A segmented control in the HEADER of widgets that hold a collection
   (Agents first; then channels/rooms, schedules, models, files where it makes sense). It changes how the items INSIDE
   the widget are laid out; the widget keeps its place and size. Stored per widget instance in the layout snapshot.
   One shared kit component (`ItemCollection` with row / tile / card renderers and keyboard navigation) so widgets do
   not each reimplement it.
3. **Remove** the whole-dock Tiles/Grid/List/Cards switcher, its menu, key bindings and palette entries; saved layouts
   that carry an arrangement mode keep their widgets and ignore the field.

---

## Order and budget

The owner has about 8% of the weekly cap left and the reset is at 2 pm. Reference point: the round-2 lean run was 14
agents, about 1.6 M subagent tokens, 39 minutes. I cannot convert that into a percentage of the owner's plan.

1. **Wave 0 (tiny, read-only spikes):** U0, V0, B0, W0. They decide the unknowns before anything is built.
2. **Wave 1 (cheapest, most valuable):** U (meters + wait-for-reset), C (capability chips and the resolver). Built
   2026-12-19 (`a6065b5..96392ef`).
3. **Wave 2:** P (forms, plan, meta-prompt path), then V.
   Voice calls (W) start after V: stage 1 (1:1 push-to-talk) first, the rest in later rounds.
4. **After the reset:** B (largest), then the dock Browser widget.
5. Each package commits on its own branch state; the integrator runs the suite once with API-key variables unset,
   merges, builds release, restarts the daemon, and pushes only when the owner says so.
6. Hold when usage reaches 1%; resume after 2 pm.

## Decisions (owner, 2026-12-18)

1. **Plan-then-approve goes into all presets**; specificity runs opposite to model strength (section P). Tiers:
   Guided / Standard / Open.
2. **Speech:** the macOS system voice is the default and paid voices are opt-in. Available voices depend on the macOS
   version: the app lists what the machine really has at runtime (enhanced/premium voices may need a download from
   System Settings) and offers a paid model when no good system voice exists.
3. **Wait-for-reset:** agents resume by themselves at the reset time. No click needed (a visible "resumes at 2:00 pm"
   state, with a Resume now and a Cancel).
4. **Voice calls:** push-to-talk is only the bare minimum and a stepping stone, not the goal. The goal is a natural,
   hands-free conversation with interruption (barge-in). Build order stays staged, but hands-free + barge-in (stage 2)
   is the milestone that counts and follows immediately after stage 1.
5. **Browser:** the owner has Brave, not Chrome. Settings gets a browser picker that lists the Chromium-family
   browsers found on the machine (Brave, Chrome, Edge, Arc, Chromium) and drives the chosen one over the DevTools
   protocol with a temporary profile (never the owner's profile). Brave's ad/tracker blocking (Shields) is switched off
   in that temporary profile so pages render the way a normal user sees them, unless the owner asks otherwise.
   Playwright is **not required**; it is an optional engine the owner can select in the same setting.

## Still open
* Nothing blocking. Confirm tomorrow, before building P, the exact Guided brief questions (the four fields above are a
  proposal).
