# Planned: speech, a browser for agents, voice calls

**Planned, no code yet:** V (reading answers aloud), B (a browser that agents drive), W (voice calls).

**Built, described elsewhere:** U, usage (`usage.md`); C, capabilities (`capabilities.md`); P, plans and questions (`skills.md` §8, short below); L, where a
new widget goes and how a widget shows its items (`widgets.md`).

The letters stay because the code and other documents cite them. Prices, protocols and limits of providers named here are assumptions until somebody
has looked: each part begins with a small trial.

## P. Plan, then approve

The model never writes UI. It calls `ask_user` or `submit_plan` with a small JSON form, the app draws a card, and the answer comes back as a message
(`skills.md` §8). How much a model may ask is `FormTier`: `Standard` (at most 3 simple questions) or `Open` (at most 6, every type).

Not built: forms that Malachite itself makes for small models (a fixed brief: goal, done when, do not touch, context), choosing the tier by the strength
of the model (today a setting decides, `Open` without one), and "no child agents before the plan is approved".

## V. Speech: answers read aloud

* First find out how OpenRouter serves speech (audio output through chat completions, or a speech endpoint) and which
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

## B. A browser that agents drive

* First choose the engine: (a) drive the installed Chrome/Chromium straight over the DevTools protocol from Rust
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
* **Which browser:** Settings lists the browsers of the Chromium family on the machine (Brave, Chrome, Edge, Arc, Chromium) and drives the chosen one.
  Brave's blocking of ads is off in the temporary profile, so that pages look as others see them. Playwright is not needed.

## W. Voice calls with several AIs

**Goal.** Join a call and talk, out loud, to one or several AIs at once: Claude, ChatGPT, Gemini, any model
with a voice.

**Two ways to give a model a voice; both are wanted, chosen per agent:**
1. **Pipeline (works with every model, including Claude through the `claude` CLI):** mic -> speech-to-text -> the
   agent's normal turn -> text-to-speech (V). Latency about 1-3 s. Claude has no native realtime speech in
   our harness, so Claude always uses this route.
2. **Native realtime (lowest latency, a model that listens and speaks itself):** OpenAI's Realtime API and Gemini's
   Live API, each as a backend adapter. Believed available; **exact protocols, prices and limits are to be checked first**.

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
  voice when it is done or needs a decision (cards can be answered by voice).
* **Record:** the call transcript is saved into the room as messages (chat is never deleted); audio is not stored
  unless the owner turns recording on.
* **Where it lives:** the UI app captures the microphone and plays audio; the daemon runs the call session (adapters:
  Pipeline, OpenAI Realtime, Gemini Live), streams audio frames over a dedicated side connection (not the JSON event
  stream), and enforces limits. The capability would be `voice.v1`.
* **Cost and limits:** realtime audio models are priced per audio minute and are expensive; the meter of `usage.md`
  shows minutes and cost during the call; a per-call cap in minutes/dollars ends the call by itself.
* **Privacy:** the microphone is open only while joined, with an always-visible indicator and a mute that really stops
  capture; the setting names which provider receives the audio.

**To find out first:**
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

## Order

V first (W needs a voice), then stage 1 and 2 of W directly after each other: push-to-talk is only a step, a natural talk without hands and with
interruption is the goal. B does not depend on them.
