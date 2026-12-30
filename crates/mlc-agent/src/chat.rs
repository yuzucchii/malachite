//! Chat loop over `mlc_llm::ChatBackend` (OpenAI, xAI, mock): Malachite runs
//! the tools itself.

use crate::actor::{ActorUi, Core, UserInput};
use crate::env::AgentCtx;
use crate::asks::{self, Asks, Source};
use crate::prompt::{is_coordinator, PromptOptions};
use crate::{compaction, guard, inject, limits};
use crate::skill_names::MEDIA_TOOLS;
use crate::tools::perceive::{self, Route, Routes};
use crate::tools::{agent_tool_defs_for, first_line, run_tool};
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{estimate_tokens, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, MediaInput, Role, Turn, Usage};
use crate::env::{GeneratedMedia, ReplyState};
use mlc_protocol::capability::{Capability, Resolution};
use mlc_protocol::media::input_kind;
use mlc_protocol::skills::hold;
use mlc_protocol::{AgentId, AgentState, Author, EffectiveTuning, FileChangeKind, Message, MessageId, MessageStatus, Part, ToolDef};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;

const DEFAULT_WINDOW: u32 = 128_000;

pub(crate) struct ChatState {
    pub(crate) backend: Arc<dyn ChatBackend>,
    pub transcript: Vec<Turn>,
    loaded: bool,
    repo_map: Option<String>,
    window: Option<u32>,
    /// Prompt size reported by the provider for the last request.
    pub(crate) last_prompt_tokens: u64,
    /// Guardrails of this agent (docs/specs/providers.md §7).
    pub(crate) guard: guard::GuardState,
    /// Turns in a row that ended on a rate limit the retries did not outlast (see [`RATE_PAUSES_MS`]).
    pub(crate) rate_pauses: usize,
    /// Why the last pause was not a rate limit (a transient failure), for its notice.
    pub(crate) pause_note: Option<String>,
    /// What compaction remembers (docs/specs/providers.md §9).
    pub(crate) compaction: compaction::CompactState,
    /// The assembled static prompt (docs/specs/providers.md §9.1).
    pub(crate) inject: inject::InjectCache,
    /// The loaded-skills block the last turn showed (`Part::ContextInjected`), to announce a change once.
    skills_seen: Option<String>,
    /// How to look again at each file the model was shown this turn ([`perceive::media_key`] → "read_file …"), for
    /// the note that replaces it when the turn ends.
    pub(crate) media_refs: HashMap<usize, String>,
    /// What it was asked, and what became of it.
    asks: Asks,
    /// The requests of the running turn that have their answer, when several were cut together.
    answered: Vec<Answered>,
    /// What waited when the process before went, as it was stored then ([`ChatState::recall`]).
    left: Option<Option<String>>,
    /// The media routes from the model's own facts (`ModelCaps`), read once per model, for when the daemon resolved
    /// none.
    fallback: Option<(String, Routes)>,
    /// What the provider said about its limits (docs/specs/usage.md §4).
    pub(crate) limits: limits::Limits,
}

impl ChatState {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self {
            backend,
            transcript: vec![],
            loaded: false,
            repo_map: None,
            window: None,
            last_prompt_tokens: 0,
            guard: Default::default(),
            rate_pauses: 0,
            pause_note: None,
            compaction: Default::default(),
            inject: Default::default(),
            skills_seen: None,
            media_refs: HashMap::new(),
            asks: Default::default(),
            answered: vec![],
            left: None,
            fallback: None,
            limits: Default::default(),
        }
    }

    /// Read what the process before left waiting. Before the first turn, because from then on the same place holds what
    /// waits now, and those messages get turns of their own.
    pub(crate) async fn recall(&mut self, core: &Core) {
        if self.left.is_none() {
            self.left = Some(core.env.load_waiting(&core.ctx()).await);
        }
    }

    /// How images, PDFs and audio reach the model this turn: what the daemon resolved, else the model's own facts.
    async fn routes(&mut self, core: &Core, eff: &EffectiveTuning) -> Routes {
        let provider = self.backend.provider();
        if let Some(caps) = eff.capabilities.as_ref().filter(|c| !c.items.is_empty()) {
            return Routes::resolve(Some(caps), &provider, None);
        }
        let model = core.shared.info.lock().spec.model.clone();
        if let Some((m, routes)) = &self.fallback
            && *m == model
        {
            return routes.clone();
        }
        let caps = match self.backend.models().await {
            Ok(models) => models.into_iter().find(|m| m.id == model).map(|m| m.caps),
            Err(e) => {
                tracing::debug!("model list unavailable, media goes to helpers: {e}");
                None
            }
        };
        let routes = Routes::resolve(None, &provider, caps.as_ref());
        self.fallback = Some((model, routes.clone()));
        routes
    }

    async fn window(&mut self, core: &Core) -> u32 {
        if let Some(w) = core.opts.context_window { return w; }
        if let Some(w) = self.window { return w; }
        let model = core.shared.info.lock().spec.model.clone();
        let w = match self.backend.models().await {
            Ok(models) => models.iter().find(|m| m.id == model).map(|m| m.context_window).unwrap_or(DEFAULT_WINDOW),
            Err(_) => DEFAULT_WINDOW,
        };
        let w = if w == 0 { DEFAULT_WINDOW } else { w };
        self.window = Some(w);
        w
    }
}

enum Outcome {
    Done,
    /// Ended because the agent kept hitting things that wait for the owner (`HELD:` / `DENIED:` results in a row).
    Waiting,
    /// Ended with a notice before a step the provider's limit or the agent's dollar cap would not let run
    /// (docs/specs/usage.md §4).
    Held,
    Cancelled,
    Failed(String),
}

/// How many times a turn waits and asks again when the provider says it is rate limiting (the free models do it a lot).
const RATE_RETRIES: u32 = 5;

/// A rate limit that outlasts the retries pauses the agent this long and the daemon continues it (1, 2, then 4
/// minutes in a row), instead of failing the turn for nobody to resume. Then the turn fails as before.
const RATE_PAUSES_MS: [u64; 3] = [60_000, 120_000, 240_000];

/// A failure that passes by itself: the provider or the network broke off (a dropped connection, a stream that
/// stopped, a 5xx or 529 "overloaded"). Such a turn pauses and continues like a rate limit instead of failing.
fn transient(err: &LlmError) -> bool {
    match err {
        LlmError::Transport(_) | LlmError::Protocol(_) => true,
        LlmError::Http { status, .. } => matches!(status, 500 | 502 | 503 | 504 | 520..=524 | 529),
        _ => false,
    }
}

/// `ms` and 0 to 30 % more: agents that hit one limit together do not come back at the same moment.
fn apart(ms: u64) -> u64 {
    // The last bits of a fresh id are random.
    let r = mlc_protocol::MessageId::new().to_string().bytes().rev().take(8).fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
    ms + ms * 3 / 10 * (r % 101) / 100
}

/// The provider would not have this request, whoever asks and whenever: its content is the reason.
fn refuses_content(err: &LlmError) -> bool { matches!(err, LlmError::Http { status: 400 | 413 | 415 | 422, .. } | LlmError::ContextOverflow(_) | LlmError::Other(_)) }

/// The pause a rate limit (or a transient failure) the retries did not outlast asks for, if any are left. A transient
/// failure is named in `st.pause_note` for the notice.
fn rate_pause(st: &mut ChatState, provider: &mlc_protocol::ProviderId, err: &LlmError) -> Option<crate::env::HoldRequest> {
    let rate = matches!(err, LlmError::RateLimited { .. } | LlmError::Http { status: 429, .. });
    if !rate && !transient(err) {
        return None;
    }
    let ms = apart(*RATE_PAUSES_MS.get(st.rate_pauses)?);
    st.rate_pauses += 1;
    st.pause_note = (!rate).then(|| {
        let what: String = err.to_string().split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
        format!("the provider broke off ({what})")
    });
    Some(crate::env::HoldRequest {
        provider: provider.clone(),
        until_ms: Some(mlc_protocol::now_ms() + ms),
        window: Some("rate".into()),
        reason: mlc_protocol::usage::HoldReason::Other,
        note: st.pause_note.clone(),
    })
}

/// Waits as long as the provider asked (else 2, 4, 8 ... seconds), at most 30 s; false when the turn was cancelled.
async fn rate_wait(attempt: u32, hint_ms: Option<u64>, cancel: &CancelToken) -> bool {
    let ms = hint_ms.unwrap_or(1000u64 << attempt.min(5)).clamp(1000, 30_000);
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => true,
        _ = cancel.cancelled() => false,
    }
}

/// Names of the skills in a loaded-skills block (`### name (hash)` headings), for the context chip.
fn skill_names(block: &str) -> Vec<&str> {
    block.lines().filter_map(|l| l.strip_prefix("### ")).filter_map(|l| l.split_whitespace().next()).collect()
}

/// Read the loaded-skills block for the system prompt, and show a chip when it changed since the last look. Never for
/// the Chordinator, and only where the skill tools are offered.
async fn refresh_skills(core: &Core, st: &mut ChatState, w: &mut MessageWriter, ctx: &AgentCtx, enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let block = core.env.loaded_skills_prompt(ctx).await.map(|b| b.trim().to_string()).filter(|b| !b.is_empty());
    if block != st.skills_seen {
        if let Some(b) = &block {
            let names = skill_names(b);
            w.push(Part::ContextInjected { summary: format!("Skills: {}", names.join(", ")), tokens: estimate_tokens(b) });
        }
        st.skills_seen = block.clone();
    }
    block
}

/// Steps left in a turn at which the model is told to wrap up.
const STEPS_LEFT_WARNING: u32 = 4;

/// Turns used to end at the step cap with no word to the owner (six of sixteen long turns in one project). The
/// results of the step `left` steps before the end carry a notice: a warning at [`STEPS_LEFT_WARNING`] (with the reason
/// when a message `waits`), and at 1 that the next answer is the report (of its tool calls only `finish_task` runs).
/// Appended to the last result, so the cached prefix of the conversation stays as it is.
fn step_notice(results: &mut [Content], left: u32, waits: bool) {
    let why = if waits { "a new message waits for you and is your next turn. " } else { "" };
    let note = match left {
        1 => "[Malachite: this turn's steps are used up. Your next answer is the last one of the turn: no tool runs in it except `finish_task`. Write your report now, in the owner's language: what is done (with the check that showed it), what is not, and the next step or the one question you need answered. If another agent spawned you, give that report to `finish_task`.]".to_string(),
        STEPS_LEFT_WARNING => format!("[Malachite: {why}{} more steps with tools are left in this turn, then you report. Finish a part that works; do not start anything new.]", left - 1),
        _ => return,
    };
    if let Some(Content::ToolResult { output, .. }) = results.iter_mut().rev().find(|c| matches!(c, Content::ToolResult { .. })) {
        output.push_str("\n\n");
        output.push_str(&note);
    }
}

fn push_text(content: &mut Vec<Content>, t: &str) {
    if let Some(Content::Text { text }) = content.last_mut() {
        text.push_str(t);
    } else {
        content.push(Content::Text { text: t.to_string() });
    }
}

/// How the line that stands for a file the model made starts and ends ([`close_with_files`]).
const MADE_START: &str = "[Malachite: ";
const MADE_END: &str = "; that request is finished. This line is a record, not an answer: a new request needs a new file.]";

/// End an answer that made files: the turns never carry a file the model made, so without a word about it its request
/// looks unanswered and the model carries it out again. The words say so at the end of the answer's text (in front of
/// its tool calls), the same live and reloaded. An answer that is only a copy of such a line made nothing: it is
/// dropped, so its request stays open.
fn close_with_files(content: &mut Vec<Content>, made: &mut Vec<String>) {
    let copied = |t: &str| t.starts_with(MADE_START) && t.ends_with(MADE_END) && !t.contains('\n');
    content.retain(|c| !matches!(c, Content::Text { text } if copied(text.trim())));
    if made.is_empty() {
        return;
    }
    let were = if made.len() == 1 { "was" } else { "were" };
    let record = format!("{MADE_START}{} {were} made and sent for the request above{MADE_END}", std::mem::take(made).join(", "));
    let at = content.iter().position(|c| matches!(c, Content::ToolCall { .. })).unwrap_or(content.len());
    match at.checked_sub(1).and_then(|i| content.get_mut(i)) {
        Some(Content::Text { text }) => {
            text.push_str("\n\n");
            text.push_str(&record);
        }
        _ => content.insert(at, Content::Text { text: record }),
    }
}

/// A model that makes images and cannot call tools (unknown: no). It takes every picture and request in front of it as
/// something to draw, so a request that brings its own pictures goes to it alone.
fn only_makes_images(eff: &EffectiveTuning) -> bool {
    eff.capabilities.as_ref().is_some_and(|c| c.no_tools() && c.is_native(Capability::ImageOut))
}

/// Said at the end of a request nobody answered (its turn failed or was stopped), to a model that only makes images.
const UNANSWERED: &str = "[Malachite: the request above got no answer and is closed. Do it only if a later message asks to try it again or to continue.]";

/// The turns for a model that only makes images: a request with no answer before the next message is one it would
/// draw instead of the newest. Only this request says so; the transcript stays as it is.
fn close_unanswered(turns: &mut [Turn]) {
    for i in 1..turns.len() {
        if turns[i - 1].role == Role::User && turns[i].role == Role::User {
            push_text(&mut turns[i - 1].content, &format!("\n\n{UNANSWERED}"));
        }
    }
}

/// Between an unfinished request and the words that came after it.
const THEN: &str = "[Malachite: the request above was not finished. Go on with it, or change it, as the next words say; if they ask for something else, do only that.]";
/// Above the files that a request which was not finished brings again.
const AGAIN: &str = "[Malachite: files of the request that was not finished, shown again:]";
/// Above the words of the request to go on with, when the conversation does not have them any more.
const WORDS: &str = "[Malachite: the request to go on with:]";

/// One request to a model that only makes images: it draws what is in front of it, so what goes along is chosen. The
/// transcript stays as it is.
struct Plan {
    /// The request it is for ([`Asks::list`]).
    ask: Option<usize>,
    /// The conversation before it goes along; `false`: it brings its own pictures and goes alone.
    talk: bool,
    /// The turn it goes on with starts with these words: the conversation goes along up to there.
    upto: Option<String>,
    /// What the model gets instead of the turn's message.
    turn: Option<Turn>,
    /// Turns after the turn's message that belong to the requests answered before this one.
    done_turns: usize,
}

/// What a request said, and its answer.
struct Answered {
    text: String,
    answer: Turn,
}

impl Plan {
    fn new(ask: Option<usize>, talk: bool) -> Plan { Plan { ask, talk, upto: None, turn: None, done_turns: 0 } }

    /// The turns that go to the model. `answered`: the requests before this one, whose answers the conversation (`all`)
    /// has behind the turn's message; here each follows its request.
    fn turns(&self, all: &[Turn], answered: &[Answered]) -> Vec<Turn> {
        let cur = all.iter().rposition(compaction::starts_exchange).unwrap_or(0);
        let end = if self.talk { self.upto.as_deref().and_then(|t| find_request(&all[..cur], t)).unwrap_or(cur) } else { 0 };
        let mut turns = all[..end].to_vec();
        for a in answered {
            if let Some(i) = find_request(&turns, &a.text)
                && turns.get(i + 1).is_none_or(|t| t.role == Role::User)
            {
                turns.insert(i + 1, a.answer.clone());
            }
        }
        turns.extend(self.turn.clone().or_else(|| all.get(cur).cloned()));
        turns.extend(all.iter().skip(cur + 1 + self.done_turns).cloned());
        close_unanswered(&mut turns);
        turns
    }
}

/// What a turn (or a request) says, without the lines around it that are not its words: who wrote them, the notes of
/// files, and Malachite's own between two requests. A live conversation and a reloaded one have other ones.
fn sayings(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') && (l.ends_with(']') || l.starts_with("[Attached: ")) {
            out.push(String::new());
        } else if let Some(s) = out.last_mut() {
            s.push_str(line);
            s.push('\n');
        }
    }
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The turn of a request in the conversation, by its words: all that somebody said there, not a part of it (the room
/// also has the names it was addressed with).
fn find_request(turns: &[Turn], text: &str) -> Option<usize> {
    let words = sayings(text);
    if words.is_empty() {
        return None;
    }
    let same = |(said, word): (&String, &String)| said == word || mlc_protocol::mention::parse(said).body.trim() == word;
    let says = |c: &Content| matches!(c, Content::Text { text } if sayings(text).windows(words.len()).any(|w| w.iter().zip(&words).all(same)));
    turns.iter().rposition(|t| t.role == Role::User && t.content.iter().any(says))
}

/// What a model that only makes images gets for the first of [`Asks::now`]. `goes_on`: the system says to go on with
/// what was cut.
async fn next_plan(core: &Core, st: &ChatState, ctx: &AgentCtx, words: &str, routes: &Routes, goes_on: bool) -> Plan {
    let Some(&i) = st.asks.now.first() else { return Plan::new(None, true) };
    let chain = st.asks.chain(i);
    let own = chain.iter().rposition(|&j| st.asks.list[j].has_picture());
    let mut plan = Plan::new(Some(i), own.is_none());
    // The requests it is made of: from the last one with a picture, else from the first one the conversation does not
    // have whole any more (that goes along up to there). None: it goes as it came.
    let last = chain.len() - 1;
    let first = own.unwrap_or_else(|| {
        let cur = st.transcript.iter().rposition(compaction::starts_exchange).unwrap_or(0);
        let native = |a: &mlc_protocol::Attachment| routes.for_kind(input_kind(&a.mime, &a.name)) == Route::Native;
        let known = |t: &str| find_request(&st.transcript[..cur], t).is_some();
        chain.iter().position(|&j| (j != i || goes_on) && st.asks.lost(j, native, known)).unwrap_or(last)
    });
    let parts = if goes_on || first < last { &chain[first..] } else { &[] };
    let mut turn = st.transcript.iter().rfind(|t| compaction::starts_exchange(t)).cloned();
    if !parts.is_empty() {
        let texts: Vec<&str> = parts.iter().map(|&j| st.asks.list[j].text.trim()).filter(|t| !t.is_empty()).collect();
        let files: Vec<_> = parts.iter().flat_map(|&j| st.asks.list[j].files.iter().cloned()).collect();
        let shown = perceive::attachments_for_turn(&*core.env, ctx, &files, routes, false, perceive::room_left(&[])).await;
        let mut text = perceive::with_notes(texts.join(&format!("\n\n{THEN}\n\n")), &shown.notes);
        if goes_on {
            text = format!("{text}\n\n{words}");
        }
        turn = Some(Turn::user_with_media(text, shown.media.into_iter().map(|(m, _)| m).collect()));
    }
    if own.is_none() {
        plan.upto = parts.first().map(|&j| st.asks.list[j].text.clone());
        if let Some(t) = &mut turn
            && routes.image == Route::Native
        {
            add_pictures(core, ctx, st.asks.pictures_for(i), t).await;
        }
    }
    plan.turn = turn;
    plan
}

/// Put the pictures a request is about into its turn, each named in the text, as many as one request can carry.
async fn add_pictures(core: &Core, ctx: &AgentCtx, pictures: Option<asks::Pictures>, turn: &mut Turn) {
    let Some(p) = pictures else { return };
    let (mut notes, mut media) = (vec![], vec![]);
    let (mut slots, mut bytes) = perceive::room_left(std::slice::from_ref(turn));
    for (file, k, n) in &p.files {
        if slots == 0 {
            break;
        }
        let m = match core.env.attachment_media(ctx, file).await {
            Ok(m) if m.data.len() <= bytes => m,
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!("agent {}: {} does not go along with the request: {e:#}", ctx.agent, file.name);
                continue;
            }
        };
        slots -= 1;
        bytes -= m.data.len();
        let what = match (p.source, *n > 1) {
            (Source::Made { mine: false }, false) => "the last picture you made here".to_string(),
            (Source::Made { mine: true }, false) => "the last picture you made for this agent".to_string(),
            (Source::Made { mine: false }, true) => format!("picture {k} of the {n} you made last here"),
            (Source::Made { mine: true }, true) => format!("picture {k} of the {n} you made last for this agent"),
            (Source::Reference, false) => "the picture of the request before".to_string(),
            (Source::Reference, true) => format!("picture {k} of the {n} of the request before"),
        };
        notes.push(format!("[Attached: {}, {what}", file.name));
        media.push(Content::Media(m));
    }
    let text = match notes.len() {
        0 => return,
        1 => format!("{}. If the request changes or refers to it, work from it exactly as it is; if the request asks for a new picture, ignore it.]", notes[0]),
        _ => format!("{}.]\n[If the request changes or refers to one of them, work from it exactly as it is; if the request asks for a new picture, ignore them.]", notes.join(".]\n")),
    };
    let at = turn.content.iter().rposition(|c| matches!(c, Content::Text { .. }));
    match at.map(|i| &mut turn.content[i]) {
        Some(Content::Text { text: t }) => t.push_str(&format!("\n\n{text}")),
        _ => turn.content.insert(0, Content::Text { text }),
    }
    turn.content.extend(media);
}

/// The agent stops with these inputs waiting: it is asked to go on with them when it is back.
pub(crate) async fn inputs_dropped(core: &Core, st: &mut ChatState, inputs: &VecDeque<UserInput>) {
    let ctx = core.ctx();
    if !st.loaded {
        let room = core.env.history(&ctx, ctx.room, core.opts.history_limit).await.unwrap_or_default();
        st.recall(core).await;
        st.asks = asks::load(core, &ctx, &room, st.left.as_mut().and_then(Option::take), &inputs.iter().filter_map(|i| i.message).collect::<Vec<_>>()).await;
    }
    for i in inputs {
        st.asks.dropped(i, &ctx);
    }
    core.env.save_requests(&ctx, st.asks.stored()).await;
}

pub(crate) async fn run_turn(core: &Core, st: &mut ChatState, input: UserInput, cancel: CancelToken, queued: &[MessageId]) {
    st.answered.clear();
    let mut follows = false;
    while answer(core, st, &input, &cancel, queued, follows).await {
        follows = true;
    }
}

/// One answer (a message) to `input`. When a model that only makes images goes on with several requests that were cut
/// together, each has its own: `true` says that another one `follows`, chosen now, since it may be about the picture
/// that was just made.
async fn answer(core: &Core, st: &mut ChatState, input: &UserInput, cancel: &CancelToken, queued: &[MessageId], follows: bool) -> bool {
    let ctx0 = core.ctx();
    let window = st.window(core).await;
    // What the daemon resolved for this turn (guardrail preset, speed, compaction, ...), once. A threshold set
    // through `AgentOptions` (tests, embedders) still wins over the policy default.
    let mut eff = core.env.effective(&ctx0).await;
    st.guard.workdir = Some(ctx0.workdir.clone());
    eff.window = window;
    if (core.opts.compact_threshold - 0.7).abs() > f32::EPSILON {
        eff.compaction.threshold_pct = (core.opts.compact_threshold * 100.0).round().clamp(1.0, 99.0) as u8;
    }
    st.guard.begin_turn();
    st.compaction.this_turn = 0;
    st.media_refs.clear();
    st.limits.begin_turn();
    let provider = st.backend.provider();
    let routes = st.routes(core, &eff).await;
    if !st.loaded {
        st.loaded = true;
        let room = match compaction::restore(core, st, &ctx0).await {
            Some(msgs) => msgs,
            None => load_history(core, st, &ctx0, input, queued, &eff).await,
        };
        let own_turn: Vec<MessageId> = queued.iter().copied().chain(input.message).collect();
        st.asks = asks::load(core, &ctx0, &room, st.left.as_mut().and_then(Option::take), &own_turn).await;
    }
    let images_only = only_makes_images(&eff);
    st.asks.images_only = images_only;
    st.asks.reopens = !eff.capabilities.as_ref().is_some_and(|c| c.no_tools());
    let words = input.turn_text(ctx0.agent, ctx0.room);
    let mut goes_on = follows;
    if !follows {
        st.asks.forget_gone(core, &ctx0).await;
        goes_on = st.asks.begin(input, words.clone());
        core.env.save_requests(&ctx0, st.asks.stored()).await;
    }
    if goes_on && let Some(asked) = st.asks.answering() {
        *core.shared.input.lock() = Some(asked);
    }
    let mut w = MessageWriter::create(core.env.clone(), &ctx0);
    *core.shared.current.lock() = Some(w.id());
    core.set_state(AgentState::Thinking);

    // Repo map, injected once (and after it becomes available). Never for
    // the Chordinator: it acts without any upfront scan of the project.
    let coordinator = is_coordinator(&ctx0);
    if st.repo_map.is_none()
        && !coordinator
        && let Some(budget) = inject::repo_map_budget(&eff, core.opts.repo_map_budget, window)
    {
        match core.env.repo_map(&ctx0, budget, Some(&input.text)).await {
            Ok((text, tokens)) if !text.trim().is_empty() => {
                let tokens = if tokens == 0 { estimate_tokens(&text) } else { tokens };
                let files = text.lines().filter(|l| !l.starts_with(char::is_whitespace) && !l.trim().is_empty()).count();
                w.push(Part::ContextInjected { summary: format!("Repository map ({files} entries)"), tokens });
                st.repo_map = Some(text);
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("repo map unavailable: {e:#}"),
        }
    }

    if !follows {
        let turn = user_turn(core, st, &mut w, &ctx0, input, words.clone(), &routes, goes_on, cancel).await;
        st.transcript.push(turn);
    }
    let mut plan = None;
    if images_only {
        let done_turns = st.transcript.len() - 1 - st.transcript.iter().rposition(compaction::starts_exchange).unwrap_or(0);
        tokio::select! {
            p = next_plan(core, st, &ctx0, &words, &routes, goes_on) => plan = Some(Plan { done_turns, ..p }),
            _ = cancel.cancelled() => {}
        }
    }

    let tools = guard::tools_for(&eff, agent_tool_defs_for(&*core.env, &ctx0, false));
    let role = if coordinator { Some(core.env.coordinator_prompt(&ctx0).await) } else { None };
    let offered = |n: &str| tools.iter().any(|t| t.name == n);
    let prompt_opts = PromptOptions {
        delegates: if offered("delegate") { core.env.delegates() } else { vec![] },
        decisions: offered("submit_plan"),
        skills: offered("skill_load"),
        media: offered("send_media"),
        project_root: core.env.project_root(&ctx0).await.map(|p| p.display().to_string()),
        pragma: eff.pragma.clone(),
        ..Default::default()
    };
    let skills_on = prompt_opts.skills && !coordinator;
    let mut skills_text = refresh_skills(core, st, &mut w, &ctx0, skills_on).await;
    let tools_tokens = estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default()) as u64;
    // Read once per turn, so a soul the owner edits between turns takes effect on the next one.
    let (model, effort, spec_prompt, soul) = {
        let info = core.shared.info.lock();
        (info.spec.model.clone(), info.spec.reasoning_effort.clone(), info.spec.system_prompt.clone(), info.spec.tuning.soul_text())
    };
    let session_key = Some(ctx0.agent.to_string());
    let mut usage = Usage::default();
    let mut outcome = Outcome::Done;
    let mut overflow_retried = false;
    let mut rate_retries: u32 = 0;
    let mut step = 0u32;
    // The step the turn ends at. It comes closer when the turn is long and a message waits.
    let (share_steps, mut max_steps) = guard::steps(&eff, &core.opts);
    let mut makes_way = false;
    // Summary of a successful `finish_task` (ends the turn after its batch).
    let mut finish: Option<String> = None;
    // Files a model produced itself (`ChatEvent::Media`) this turn.
    let mut generated = 0usize;
    // Set when the blocked-result counter says the owner has to act: nothing more runs, the turn ends.
    let mut waiting = false;
    // A provider's limit ended the turn: the daemon holds the agent until the reset (docs/specs/usage.md §4).
    let mut held: Option<crate::env::HoldRequest> = None;
    // The steps are used up, and the model did not say that it was done.
    let mut out_of_steps = false;
    let mut refused = false;
    // The model was asked something.
    let mut asked = false;

    'steps: loop {
        if cancel.is_cancelled() {
            outcome = Outcome::Cancelled;
            break;
        }
        if images_only && goes_on && st.asks.now.is_empty() {
            // Asked to go on, an image model would make another picture.
            use mlc_protocol::usage::NOTHING_LEFT_ANSWER;
            w.text(NOTHING_LEFT_ANSWER);
            st.transcript.push(Turn::assistant(NOTHING_LEFT_ANSWER));
            break;
        }
        if step >= max_steps {
            out_of_steps = true;
            w.text(&format!("\n\n_(Stopped after {max_steps} steps. Send a message to continue.)_"));
            break;
        }
        // Asked before every model step (compaction's summary included): over its dollar cap, or while its account
        // waits for a limit, nothing more runs and the turn ends with the daemon's notice.
        if let Some(notice) = core.env.spend_check(&ctx0).await {
            w.text(&limits::notice_text(&w.msg.text(), &notice));
            outcome = Outcome::Held;
            break;
        }
        let ctx = core.ctx();
        let system = inject::system(st.repo_map.as_deref(), &mut st.inject, &ctx, inject::SpecTexts { role: spec_prompt.as_deref(), soul: soul.as_deref(), skills: skills_text.as_deref() }, &prompt_opts, role.as_deref(), &eff);

        // Compaction at the threshold (a share of the window, at most `compaction::WORKING_SET_CAP`): old tool outputs
        // are trimmed first (no model call); the older part is summarized only when that does not leave room.
        // A request that goes alone has nothing older to make smaller.
        let alone = plan.as_ref().is_some_and(|p| !p.talk);
        let est = estimate_tokens(&system) as u64 + compaction::estimate_turns(&st.transcript) + tools_tokens;
        if !alone && compaction::due(&eff, est, st.last_prompt_tokens, window) {
            let saved = compaction::trim_tool_results(&mut st.transcript, &eff);
            compaction::note_trimmed(&mut st.compaction, saved);
            let prompt = est.max(st.last_prompt_tokens);
            st.last_prompt_tokens = st.last_prompt_tokens.saturating_sub(saved);
            if compaction::needs_summary(&eff, prompt, saved, window)
                && let Err(()) = compaction::compact(core, st, &mut w, window, cancel, &eff).await {
                    outcome = Outcome::Cancelled;
                    break;
                }
        }

        let turns = match &plan {
            Some(p) => p.turns(&st.transcript, &st.answered),
            None => st.transcript.clone(),
        };
        let req = ChatRequest {
            model: model.clone(),
            system,
            turns,
            tools: tools.clone(),
            reasoning_effort: mlc_protocol::reasoning::request_effort(effort.as_deref()).map(str::to_string),
            max_output_tokens: None,
            session_key: session_key.clone(),
            extras: mlc_llm::ChatExtras { speed: eff.speed, key: eff.key.clone(), route: eff.route.clone(), cache: true },
        };
        if !asked && !goes_on {
            st.asks.hold_over();
        }
        asked = true;
        let started = tokio::select! {
            r = st.backend.stream(req) => r,
            _ = cancel.cancelled() => { outcome = Outcome::Cancelled; break; }
        };
        // A limit that lasts longer than a retry: no retries are spent on it.
        if let Err(e) = &started
            && let Some(req) = st.limits.hold_for(&provider, e, mlc_protocol::now_ms())
        {
            held = Some(req);
            break;
        }
        let mut stream = match started {
            Ok(s) => s,
            Err(LlmError::ContextOverflow(_)) if !overflow_retried && !alone => {
                overflow_retried = true;
                st.last_prompt_tokens = u64::MAX / 2;
                continue;
            }
            Err(LlmError::RateLimited { retry_after_ms, .. }) if rate_retries < RATE_RETRIES => {
                rate_retries += 1;
                if !rate_wait(rate_retries, retry_after_ms, cancel).await {
                    outcome = Outcome::Cancelled;
                    break;
                }
                continue;
            }
            Err(e) => {
                if let Some(req) = rate_pause(st, &provider, &e) {
                    held = Some(req);
                    break;
                }
                refused = refuses_content(&e);
                outcome = Outcome::Failed(e.to_string());
                break;
            }
        };
        step += 1;

        let mut content: Vec<Content> = vec![];
        let mut calls: Vec<(String, String, String)> = vec![];
        // Names of the files the model made in this step.
        let mut made: Vec<String> = vec![];
        let mut streamed_reasoning = false;
        let mut stream_err: Option<LlmError> = None;
        let mut was_cancelled = false;
        loop {
            let ev = tokio::select! {
                ev = stream.next() => ev,
                _ = cancel.cancelled() => { was_cancelled = true; break; }
            };
            match ev {
                None => break,
                Some(Err(e)) => {
                    stream_err = Some(e);
                    break;
                }
                Some(Ok(ev)) => match ev {
                    ChatEvent::TextDelta { text } => {
                        w.text(&text);
                        push_text(&mut content, &text);
                    }
                    ChatEvent::ReasoningDelta { text } => {
                        streamed_reasoning = true;
                        w.reasoning(&text);
                    }
                    ChatEvent::ReasoningItem { summary, .. } => {
                        // Shown (if it was not streamed), never kept: reasoning
                        // items, encrypted or not, are not re-sent.
                        if !streamed_reasoning && !summary.is_empty() { w.reasoning(&summary); }
                        streamed_reasoning = false;
                    }
                    ChatEvent::ToolCall { call_id, name, arguments } => {
                        content.push(Content::ToolCall { call_id: call_id.clone(), name: name.clone(), arguments: arguments.clone() });
                        calls.push((call_id, name, arguments));
                    }
                    ChatEvent::Usage(u) => {
                        usage.input_tokens += u.input_tokens;
                        usage.output_tokens += u.output_tokens;
                        usage.cached_tokens += u.cached_tokens;
                        st.last_prompt_tokens = u.input_tokens + u.output_tokens;
                    }
                    ChatEvent::Done { .. } => break,
                    // What the provider says about the account's usage (docs/specs/usage.md §4): not content. The
                    // daemon books it; a window at its limit makes a refused request a hold.
                    ChatEvent::Meter(meter) => {
                        st.limits.observe(&provider, &meter);
                        core.env.record_meter(&ctx0, meter).await;
                    }
                    // A file the model produced: stored and shown as an attachment of this message. The file never
                    // enters the turns (the model cannot read it back, and it would not survive masking), only a line
                    // that says it was made ([`close_with_files`]).
                    ChatEvent::Media { mime, name, data } => {
                        if generated >= mlc_protocol::media::MAX_ITEMS_PER_REPLY {
                            continue;
                        }
                        generated += 1;
                        match core.env.store_media(&ctx0, GeneratedMedia { mime, name, data }).await {
                            Ok(attachment) => {
                                made.push(attachment.name.clone());
                                w.push(Part::Attachment { attachment });
                            }
                            Err(e) => {
                                tracing::warn!("storing generated media failed: {e:#}");
                                const UNSAVED: &str = "\n\n_(A file the model produced could not be saved.)_";
                                w.text(UNSAVED);
                                push_text(&mut content, UNSAVED);
                            }
                        }
                    }
                },
            }
        }
        drop(stream);
        close_with_files(&mut content, &mut made);

        if !was_cancelled
            && let Some(e) = &stream_err
            && let Some(req) = st.limits.hold_for(&provider, e, mlc_protocol::now_ms())
        {
            // Stopped by a limit: the text so far is kept, half-finished tool calls are dropped.
            content.retain(|c| matches!(c, Content::Text { .. }));
            if !content.is_empty() { st.transcript.push(Turn { role: Role::Assistant, content }); }
            held = Some(req);
            break;
        }
        if let Some(LlmError::RateLimited { retry_after_ms, .. }) = &stream_err
            && !was_cancelled
            && content.is_empty()
            && rate_retries < RATE_RETRIES
        {
            // Refused before anything arrived: wait as the provider asked and ask again.
            rate_retries += 1;
            if !rate_wait(rate_retries, *retry_after_ms, cancel).await {
                outcome = Outcome::Cancelled;
                break;
            }
            continue;
        }
        if was_cancelled || stream_err.is_some() {
            // Keep whatever text was produced; drop half-finished tool calls.
            content.retain(|c| matches!(c, Content::Text { .. }));
            if !content.is_empty() { st.transcript.push(Turn { role: Role::Assistant, content }); }
            if !was_cancelled
                && let Some(e) = &stream_err
                && let Some(req) = rate_pause(st, &provider, e)
            {
                held = Some(req);
                break;
            }
            refused = !was_cancelled && stream_err.as_ref().is_some_and(refuses_content);
            outcome = match stream_err {
                Some(e) => Outcome::Failed(e.to_string()),
                None => Outcome::Cancelled,
            };
            break;
        }
        // The last step of the turn is the report (it was told so with the results of the step before): its words
        // are kept and the turn ends. Of the tools it asks for only `finish_task` runs, the way a spawned agent's
        // report reaches its parent.
        if step >= max_steps && !calls.is_empty() {
            calls.retain(|(_, name, _)| name == "finish_task");
            calls.truncate(1);
            content.retain(|c| match c {
                Content::Text { .. } => true,
                Content::ToolCall { call_id, .. } => calls.first().is_some_and(|(id, _, _)| id == call_id),
                _ => false,
            });
            if calls.is_empty() {
                if content.is_empty() {
                    out_of_steps = true;
                    w.text(&format!("\n\n_(Stopped after {max_steps} steps. Send a message to continue.)_"));
                } else {
                    st.transcript.push(Turn { role: Role::Assistant, content });
                }
                break;
            }
        }
        if calls.is_empty() && !content.is_empty() && let Some(i) = plan.as_ref().and_then(|p| p.ask) {
            st.answered.push(Answered { text: st.asks.list[i].text.clone(), answer: Turn { role: Role::Assistant, content: content.clone() } });
        }
        if !content.is_empty() {
            match st.transcript.last_mut() {
                // The answers to two requests that were cut together.
                Some(t) if t.role == Role::Assistant => t.content.extend(content),
                _ => st.transcript.push(Turn { role: Role::Assistant, content }),
            }
        }
        if calls.is_empty() {
            break;
        }

        // Execute tool calls in order. Files `read_file` shows the model share the room of one request.
        let mut results: Vec<Content> = vec![];
        let mut cancelled_at: Option<usize> = None;
        let scope = perceive::MediaScope::new(routes.clone());
        for (i, (call_id, name, args)) in calls.iter().enumerate() {
            if finish.is_some() || waiting {
                // Nothing runs after `finish_task`, or once the turn is stopped to wait for the owner.
                let output = if waiting { "Not run: the turn stopped to wait for the owner.".to_string() } else { "Not run: the task was already finished.".to_string() };
                let input = serde_json::from_str(args).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
                w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input });
                w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
                continue;
            }
            if !offered(name) {
                // Not offered this step (dropped because the model does it natively, or not a tool at all): nothing
                // runs, and the answer says what to use instead.
                let output = not_offered(&eff, name, &tools);
                let input = serde_json::from_str(args).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
                w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input });
                w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
                continue;
            }
            let mut parsed: Result<serde_json::Value, _> =
                if args.trim().is_empty() { Ok(serde_json::json!({})) } else { serde_json::from_str(args) };
            if parsed.is_err()
                && let Some(fixed) = guard::repair_arguments(&eff, name, args) {
                    parsed = Ok(fixed);
                }
            let shown = parsed.as_ref().map(Clone::clone).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
            w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input: shown.clone() });
            let verdict = match &parsed {
                Ok(input) => guard::before_call(&mut st.guard, &eff, name, input),
                Err(_) => guard::Verdict::Allow,
            };
            // What the call came to: the text, whether it is an error, the commit it made, how a skill/plan/media tool
            // ended, parts for the message, and whether the guard refused it instead of running it.
            let mut state = ReplyState::Error;
            let mut parts: Vec<Part> = vec![];
            let mut media: Vec<MediaInput> = vec![];
            let mut guard_denied = false;
            let (output, is_error, commit) = match (parsed, verdict) {
                (Err(e), _) => (guard::invalid_arguments_message(&eff, name, &e.to_string()), true, None),
                (Ok(_), guard::Verdict::Deny(message)) => {
                    guard_denied = true;
                    (message, true, None)
                }
                (Ok(input), verdict) => {
                    let input = match verdict {
                        guard::Verdict::Rewrite(v) => v,
                        _ => input,
                    };
                    core.set_state(AgentState::RunningTool { name: name.clone() });
                    let ctx = core.ctx();
                    let run = {
                        let mut ui = ActorUi { writer: &mut w, core, tool: name.clone(), index: None };
                        tokio::select! {
                            r = perceive::scoped(scope.clone(), run_tool(&*core.env, &ctx, name, input, Some(&mut ui))) => Some(r),
                            _ = cancel.cancelled() => None,
                        }
                    };
                    match run {
                        Some(r) => {
                            if r.finish.is_some() {
                                finish = r.finish;
                            }
                            state = r.state;
                            if !r.output.is_error && state == ReplyState::Error {
                                state = ReplyState::Done;
                            }
                            parts = r.parts;
                            media = r.media;
                            (r.output.output, r.output.is_error, r.commit)
                        }
                        None => {
                            cancelled_at = Some(i);
                            break;
                        }
                    }
                }
            };
            let output = guard::clip_result(&eff, output);
            let output = match guard::after_call(&mut st.guard, &eff, name, is_error, &output) {
                Some(nudge) => format!("{output}\n\n{nudge}"),
                None => output,
            };
            if guard::observe(&mut st.guard, name, &shown, state, &output, guard_denied) {
                waiting = true;
            }
            w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error });
            if let Some(cs) = commit {
                w.push(Part::Commit { changeset: cs.id, summary: first_line(&cs.message).to_string(), files_changed: cs.files_changed });
            }
            // The caption and files of `send_media`, the card of a plan: after the result, in the agent's own message.
            for part in parts {
                w.push(part);
            }
            // A load or a plan can change the skills block: read it again for the next step.
            if skills_on && matches!(name.as_str(), "skill_load" | "skill_install" | "submit_plan") {
                skills_text = refresh_skills(core, st, &mut w, &ctx0, true).await;
            }
            results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error });
            // A file the model reads itself goes right after the result that returned it (this request only).
            for m in media {
                if let Some(path) = shown.get("path").and_then(serde_json::Value::as_str) {
                    st.media_refs.insert(perceive::media_key(&m), format!("read_file {path}"));
                }
                results.push(Content::Media(m));
            }
        }
        if let Some(i) = cancelled_at {
            for (call_id, _, _) in &calls[i..] {
                let output = "Cancelled by the user.".to_string();
                if call_id == &calls[i].0 {
                    w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                }
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
            }
            st.transcript.push(Turn { role: Role::User, content: results });
            outcome = Outcome::Cancelled;
            break 'steps;
        }
        if finish.is_none() && !waiting {
            // Messages wait until the turn ends: a long one makes way for them, and goes on while there are none.
            if !makes_way && step >= share_steps && core.shared.pending.load(Ordering::SeqCst) > 0 {
                makes_way = true;
                max_steps = max_steps.min(step + STEPS_LEFT_WARNING);
            }
            step_notice(&mut results, max_steps.saturating_sub(step), makes_way);
        }
        perceive::make_room(&mut st.transcript, &results, &mut st.media_refs);
        st.transcript.push(Turn { role: Role::User, content: results });
        if finish.is_some() {
            break;
        }
        if waiting {
            w.text(&format!("\n\n_({})_", hold::WAITING_NOTICE));
            outcome = Outcome::Waiting;
            break;
        }
        core.set_state(AgentState::Thinking);
    }
    if matches!(outcome, Outcome::Done) && held.is_none() {
        st.rate_pauses = 0;
    }
    if let Some(req) = &held {
        let mut notice = limits::notice(req, mlc_protocol::now_ms());
        if let Some(note) = st.pause_note.take()
            && let Some((_, when)) = notice.split_once(". ")
        {
            notice = format!("Paused: {note}. {when}");
        }
        w.text(&limits::notice_text(&w.msg.text(), &notice));
        outcome = Outcome::Held;
    }

    let finished = matches!(outcome, Outcome::Done) && !out_of_steps;
    let failed = matches!(outcome, Outcome::Failed(_));
    let mut pictures: Vec<mlc_protocol::Attachment> = asks::files_of(&w.msg.parts).filter(|a| asks::is_image(a)).cloned().collect();
    if matches!(outcome, Outcome::Held) && !asked && !goes_on {
        st.asks.set_back();
    }
    // A plan is for one request; else the turn was for all of them, the last one last.
    let running = plan.as_ref().and_then(|p| p.ask).map_or_else(|| st.asks.now.clone(), |i| vec![i]);
    for &i in running.iter().rev() {
        if refused {
            st.asks.refused(i);
        }
        st.asks.end(i, w.id(), std::mem::take(&mut pictures), finished);
        if failed && plan.is_some() {
            st.asks.failed(i);
        }
    }

    if !matches!(outcome, Outcome::Cancelled) && core.opts.auto_commit {
        auto_commit(core, &mut w, input).await;
    }
    // After the turn: mask old tool results, persist the rolling summary, and report what the agent did.
    compaction::end_of_turn(core, st, &eff).await;
    let mut stats = guard::take_stats(&mut st.guard, failed);
    stats.compactions = st.compaction.this_turn;
    stats.saved_tokens = compaction::saved(&st.compaction);
    core.env.record_stats(&ctx0, stats).await;
    let mut more = false;
    if matches!(outcome, Outcome::Held | Outcome::Cancelled) || cancel.is_cancelled() {
        st.asks.cut();
    } else if images_only && goes_on {
        st.asks.forget_gone(core, &ctx0).await;
        st.asks.go_on();
        more = !st.asks.now.is_empty();
    }
    // With the end of the message: a crash before it asks for this one again, one after it does not.
    core.env.save_requests(&ctx0, st.asks.stored()).await;
    // Before the turn ends, so the hold is in place when the agent goes idle.
    if let Some(req) = held {
        core.env.limit_reached(&ctx0, req).await;
    }
    finish_turn(core, &mut w, usage, outcome, more);
    if let Some(summary) = finish {
        *core.shared.finish.lock() = Some(summary);
    }
    more
}

/// The turn of the incoming message: its text, a note per attachment (with its handle), and the files the model
/// reads itself, then those of a request that goes on with it. Helpers look at the others at the same time; a chip
/// shows each one that did.
#[allow(clippy::too_many_arguments)]
async fn user_turn(core: &Core, st: &mut ChatState, w: &mut MessageWriter, ctx: &AgentCtx, input: &UserInput, mut text: String, routes: &Routes, goes_on: bool, cancel: &CancelToken) -> Turn {
    let mut files = input.attachments.clone();
    // (What a model that only makes images gets again is chosen in [`next_plan`].)
    if !st.asks.images_only {
        let known = |t: &str| find_request(&st.transcript, t).is_some();
        let lost = st.asks.words_again(goes_on, known);
        if goes_on {
            for words in &lost {
                text.push_str(&format!("\n\n{WORDS}\n{words}"));
            }
        } else {
            for words in lost.iter().rev() {
                text = format!("{words}\n\n{THEN}\n\n{text}");
            }
        }
        let native = |a: &mlc_protocol::Attachment| routes.for_kind(input_kind(&a.mime, &a.name)) == Route::Native;
        let again = st.asks.files_again(goes_on, native, known);
        files.extend(again.into_iter().filter(|a| input.attachments.iter().all(|i| i.id != a.id)).take(mlc_protocol::media::MAX_INPUT_MEDIA_PER_REQUEST));
    }
    if files.is_empty() {
        return Turn::user(text);
    }
    let own = input.attachments.len();
    let room = perceive::room_left(&st.transcript);
    let mut files = tokio::select! {
        f = perceive::attachments_for_turn(&*core.env, ctx, &files, routes, false, room) => f,
        // Stopped while helpers looked: the notes alone (the turn ends right away).
        _ = cancel.cancelled() => {
            let coordinator = is_coordinator(ctx);
            let notes: Vec<String> = input.attachments.iter().map(|a| perceive::history_note(a, coordinator)).collect();
            return Turn::user(perceive::with_notes(text, &notes));
        }
    };
    if files.notes.len() > own {
        files.notes.insert(own, AGAIN.into());
    }
    for (summary, tokens) in files.chips {
        w.push(Part::ContextInjected { summary, tokens });
    }
    let mut media = Vec::with_capacity(files.media.len());
    for (m, reopen) in files.media {
        st.media_refs.insert(perceive::media_key(&m), reopen);
        media.push(m);
    }
    Turn::user_with_media(perceive::with_notes(text, &files.notes), media)
}

/// A backend tool name ("WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

/// The answer to a call of a tool that was not offered this step (docs/specs/capabilities.md section 8).
fn not_offered(eff: &EffectiveTuning, name: &str, tools: &[ToolDef]) -> String {
    let shown: String = name.chars().filter(|c| !c.is_control() && *c != '`').take(64).collect();
    let caps = eff.capabilities.as_ref();
    if tools.is_empty() || caps.is_some_and(|c| c.no_tools()) {
        return format!("Not run: this model has no tools here, so `{shown}` cannot run. Answer with text.");
    }
    let native = |cap: Capability, does: &str| -> Option<String> {
        let item = caps?.get(cap)?;
        Some(match (&item.resolution, item.resolution.via()) {
            (Resolution::Native { .. }, Some(v)) if is_tool_name(v) => format!("Use your own {v}."),
            (Resolution::Native { .. }, Some(v)) => format!("Your model {does} by itself ({v}): use that."),
            (Resolution::Native { .. }, None) => format!("Your model {does} by itself: use that."),
            (Resolution::Unavailable { fix: Some(fix) }, _) => format!("Nobody here {does} for you; say so if it matters (the owner can change it: {fix})."),
            _ => return None,
        })
    };
    let instead = match name {
        "web_search" => native(Capability::WebSearch, "searches the web"),
        "web_fetch" => native(Capability::WebFetch, "reads web pages"),
        _ => None,
    };
    match instead {
        Some(instead) => format!("Not run: `{shown}` is not offered to you. {instead}"),
        None => {
            let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
            format!("Not run: `{shown}` is not one of your tools. Your tools: {}.", names.join(", "))
        }
    }
}

pub(crate) fn finish_turn_status(core: &Core, w: &mut MessageWriter, usage: Usage, status: MessageStatus) { finish_message(core, w, usage, status, false) }

/// `more`: only this message ends, the agent goes on with another one.
fn finish_message(core: &Core, w: &mut MessageWriter, usage: Usage, status: MessageStatus, more: bool) {
    if usage.input_tokens + usage.output_tokens > 0 {
        w.push(Part::Usage { input_tokens: usage.input_tokens, output_tokens: usage.output_tokens, cached_tokens: usage.cached_tokens });
        core.add_usage(usage.input_tokens, usage.output_tokens);
    }
    let state = match &status {
        MessageStatus::Failed { error } => AgentState::Failed { error: error.clone() },
        _ => AgentState::Idle,
    };
    if !more {
        core.shared.begun.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    // Update the snapshot first so observers of `MessageFinished` see the final state.
    let info = {
        let mut info = core.shared.info.lock();
        if !more {
            info.state = state;
        }
        info.clone()
    };
    *core.shared.current.lock() = None;
    w.finish(status);
    // Always emit so token counters reach the daemon even if the state is unchanged.
    core.env.emit(mlc_protocol::Event::AgentUpserted(info));
}

fn finish_turn(core: &Core, w: &mut MessageWriter, usage: Usage, outcome: Outcome, more: bool) {
    let status = match outcome {
        Outcome::Done | Outcome::Waiting | Outcome::Held => MessageStatus::Complete,
        Outcome::Cancelled => MessageStatus::Cancelled,
        Outcome::Failed(error) => MessageStatus::Failed { error },
    };
    finish_message(core, w, usage, status, more);
}

/// Commit leftover changes after a turn and show a `Part::Commit`. It is named after what was asked; a turn that began on
/// a notice of the system ("go on where you stopped") after the files.
pub(crate) async fn auto_commit(core: &Core, w: &mut MessageWriter, input: &UserInput) {
    let ctx = core.ctx();
    let changes = match core.env.vcs_status(&ctx).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("auto-commit: vcs status failed: {e:#}");
            return;
        }
    };
    if changes.is_empty() { return; }
    let mut summary: String = if input.author == Author::System { String::new() } else { first_line(&input.text).chars().take(72).collect() };
    if summary.is_empty() {
        let c = &changes[0];
        let did = match c.kind {
            FileChangeKind::Added => "Add",
            FileChangeKind::Removed => "Remove",
            _ => "Change",
        };
        let more = match changes.len() - 1 {
            0 => String::new(),
            1 => " and 1 more file".into(),
            n => format!(" and {n} more files"),
        };
        summary = format!("{did} {}{more}", c.path);
    }
    let mut message = format!("{summary}\n\nAuto-committed by {} at the end of its turn.\n", ctx.name);
    for c in changes.iter().take(50) {
        message.push_str(&format!("\n{:?} {}", c.kind, c.path));
    }
    match crate::tools::do_commit(&*core.env, &ctx, &message).await {
        Ok(Some(cs)) => {
            w.push(Part::Commit { changeset: cs.id, summary, files_changed: cs.files_changed });
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("auto-commit failed: {e:#}"),
    }
}

// ─────────────────────────────── history ─────────────────────────────────────

/// Build the conversation from the room; answers the messages it is made of.
async fn load_history(core: &Core, st: &mut ChatState, ctx: &AgentCtx, input: &UserInput, queued: &[MessageId], eff: &mlc_protocol::EffectiveTuning) -> Vec<Message> {
    let limit = inject::history_limit(eff, core.opts.history_limit);
    if limit == 0 { return vec![]; }
    let mut msgs = match core.env.history(ctx, ctx.room, limit).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("loading history failed: {e:#}");
            return vec![];
        }
    };
    msgs.retain(|m| Some(m.id) != input.message && !queued.contains(&m.id));
    // The message that triggered this turn may already be persisted.
    if input.message.is_none()
        && let Some(last) = msgs.last()
            && last.author == input.author && last.text().trim() == input.text.trim() {
                msgs.pop();
            }
    let notices = core.env.notices_taken(ctx).await;
    st.transcript = transcript_from_history(&msgs, ctx.agent, is_coordinator(ctx), &notices);
    msgs
}

/// Rebuild model turns from persisted messages of the agent's room. `coordinator`: the Chordinator's notes name a
/// worker for opening a file again, not a tool it lacks. `notices`: the system messages that were an input of this
/// agent ([`crate::env::AgentEnv::notices_taken`]); the others are for people and stay out, as in the live turns.
pub(crate) fn transcript_from_history(msgs: &[Message], me: AgentId, coordinator: bool, notices: &[MessageId]) -> Vec<Turn> {
    let mut turns = Vec::new();
    for s in told_in_order(msgs, me) {
        message_turns(s.message(msgs), s.continued, me, coordinator, notices, &mut turns);
    }
    turns
}

/// A message of the history, or a block of one that others interrupted.
pub(crate) struct Told {
    /// Index of its message.
    pub msg: usize,
    block: Option<Message>,
    /// Its turn began in a block above.
    pub continued: bool,
}

impl Told {
    pub fn message<'a>(&'a self, msgs: &'a [Message]) -> &'a Message { self.block.as_ref().unwrap_or(&msgs[self.msg]) }
}

/// The messages in the order an agent is told of them: as people see them ([`mlc_protocol::timeline::project`]), so what
/// another agent said later in a long turn comes after what was posted meanwhile.
///
/// The agent's own turns stay whole, where they began. A message that came while one ran was given to it after that
/// turn, so this is the conversation it had: the provider's prompt cache still knows it after a restart, every call is
/// followed by its results, and it does not look as if the agent had read the message and gone on without a word.
pub(crate) fn told_in_order(msgs: &[Message], me: AgentId) -> Vec<Told> {
    let own = |m: &Message| m.author == Author::Agent(me);
    if msgs.iter().all(|m| own(m) || m.place.cuts.is_empty()) {
        return (0..msgs.len()).map(|msg| Told { msg, block: None, continued: false }).collect();
    }
    let mut room = msgs.to_vec();
    room.iter_mut().filter(|m| own(m)).for_each(|m| m.place.cuts.clear());
    mlc_protocol::timeline::project(&room, 0)
        .iter()
        .map(|s| Told { msg: s.msg, block: (!room[s.msg].place.cuts.is_empty()).then(|| s.excerpt(&room)), continued: s.continued() })
        .collect()
}

pub(crate) fn message_turns(m: &Message, continued: bool, me: AgentId, coordinator: bool, notices: &[MessageId], turns: &mut Vec<Turn>) {
    match m.author {
        Author::Human => {
            let t = perceive::with_notes(m.text(), &attachment_notes(m, coordinator));
            if !t.trim().is_empty() { turns.push(Turn::user(t)); }
        }
        Author::System if notices.contains(&m.id) => {
            let t = m.text();
            if !t.trim().is_empty() { turns.push(Turn::user(format!("[System notice]\n{t}"))); }
        }
        Author::System => {}
        Author::Agent(id) if id != me => {
            let t = perceive::with_notes(m.text(), &attachment_notes(m, coordinator));
            let continued = if continued { ", continued" } else { "" };
            if !t.trim().is_empty() { turns.push(Turn::user(format!("[Message from agent {id}{continued}]\n{t}"))); }
        }
        Author::Agent(_) => own_message_turns(m, turns),
    }
}

/// The files of a message in a reloaded conversation: a note with each handle; the files themselves are not sent again.
/// Those another agent sent (`send_files`): where they are.
fn attachment_notes(m: &Message, coordinator: bool) -> Vec<String> {
    let sent = m.parts.iter().filter_map(|p| if let Part::FilesSent { sent } = p { Some(sent.note()) } else { None });
    sent.chain(m.parts.iter().flat_map(Part::files).map(|a| perceive::history_note(a, coordinator))).collect()
}

fn own_message_turns(m: &Message, turns: &mut Vec<Turn>) {
    let mut asst: Vec<Content> = vec![];
    let mut results: Vec<Content> = vec![];
    let mut pending: Vec<String> = vec![];
    let mut in_results = false;
    // The path of each `read_file` call, for the note on a file it showed the model (which is not sent again).
    let mut read_paths: HashMap<String, String> = HashMap::new();
    // Files the model made since its last call, and whose the next files are: those right after the result of a media
    // tool are that tool's (its result speaks of them), any other the model made itself.
    let mut made: Vec<String> = vec![];
    let mut media_calls: Vec<&str> = vec![];
    let mut tool_files = false;
    let mut last_was_file = false;

    fn flush_asst(turns: &mut Vec<Turn>, asst: &mut Vec<Content>, made: &mut Vec<String>) {
        close_with_files(asst, made);
        if !asst.is_empty() { turns.push(Turn { role: Role::Assistant, content: std::mem::take(asst) }); }
    }
    fn flush_results(turns: &mut Vec<Turn>, results: &mut Vec<Content>, pending: &mut Vec<String>) {
        for id in pending.drain(..) {
            results.push(Content::ToolResult { call_id: id, output: "(interrupted)".into(), is_error: true });
        }
        if !results.is_empty() { turns.push(Turn { role: Role::User, content: std::mem::take(results) }); }
    }

    for p in &m.parts {
        let after_file = std::mem::replace(&mut last_was_file, matches!(p, Part::Attachment { .. }));
        match p {
            Part::Text { text } => {
                if text.is_empty() { continue; }
                // A caption comes before the tool's files; text after them is the model's next step.
                tool_files &= !after_file;
                if in_results || !pending.is_empty() {
                    flush_asst(turns, &mut asst, &mut made);
                    flush_results(turns, &mut results, &mut pending);
                    in_results = false;
                }
                push_text(&mut asst, text);
            }
            Part::Attachment { attachment } if !tool_files => {
                if in_results || !pending.is_empty() {
                    flush_asst(turns, &mut asst, &mut made);
                    flush_results(turns, &mut results, &mut pending);
                    in_results = false;
                }
                made.push(attachment.name.clone());
            }
            Part::ToolCall { call_id, name, input } => {
                if in_results {
                    flush_results(turns, &mut results, &mut pending);
                    in_results = false;
                }
                tool_files = false;
                if MEDIA_TOOLS.contains(&name.as_str()) {
                    media_calls.push(call_id);
                }
                let arguments = match input {
                    serde_json::Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                if name == "read_file"
                    && let Some(path) = serde_json::from_str::<serde_json::Value>(&arguments).ok().and_then(|v| v.get("path")?.as_str().map(str::to_string))
                {
                    read_paths.insert(call_id.clone(), path);
                }
                asst.push(Content::ToolCall { call_id: call_id.clone(), name: name.clone(), arguments });
                pending.push(call_id.clone());
            }
            Part::ToolResult { call_id, output, is_error } => {
                let Some(pos) = pending.iter().position(|p| p == call_id) else { continue };
                pending.remove(pos);
                if !in_results {
                    flush_asst(turns, &mut asst, &mut made);
                    in_results = true;
                }
                tool_files = !*is_error && media_calls.contains(&call_id.as_str());
                // A file `read_file` showed the model went with that request only: say so, as the live turn did.
                let output = match read_paths.get(call_id) {
                    Some(path) if !*is_error => perceive::replayed_result(output, Some(&format!("read_file {path}"))).unwrap_or_else(|| output.clone()),
                    _ => output.clone(),
                };
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: *is_error });
            }
            _ => {}
        }
    }
    flush_asst(turns, &mut asst, &mut made);
    flush_results(turns, &mut results, &mut pending);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{CategoryId, ChannelId, Room};

    fn msg(author: Author, parts: Vec<Part>) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::nil(),
            room: Room::channel(ChannelId::nil()),
            author,
            created_ms: 0,
            parts,
            status: MessageStatus::Complete,
            place: Default::default(),
        }
    }

    #[test]
    fn history_roundtrip() {
        let me = AgentId::new();
        let msgs = vec![
            msg(Author::Human, vec![Part::Text { text: "hi".into() }]),
            msg(
                Author::Agent(me),
                vec![
                    Part::ContextInjected { summary: "map".into(), tokens: 3 },
                    Part::Text { text: "let me look".into() },
                    Part::ToolCall { call_id: "a".into(), name: "read_file".into(), input: serde_json::json!({"path": "x"}) },
                    Part::ToolResult { call_id: "a".into(), output: "1".into(), is_error: false },
                    Part::ToolCall { call_id: "b".into(), name: "bash".into(), input: serde_json::json!({"command": "ls"}) },
                    Part::Text { text: "done".into() },
                ],
            ),
        ];
        let t = transcript_from_history(&msgs, me, false, &[]);
        assert_eq!(t.len(), 6, "{t:#?}");
        assert_eq!(t[0], Turn::user("hi"));
        assert_eq!(t[1].role, Role::Assistant);
        assert!(matches!(&t[2].content[0], Content::ToolResult { call_id, .. } if call_id == "a"));
        assert!(matches!(&t[3].content[0], Content::ToolCall { call_id, .. } if call_id == "b"));
        assert!(matches!(&t[4].content[0], Content::ToolResult { call_id, is_error: true, .. } if call_id == "b"));
        assert_eq!(t[5], Turn::assistant("done"));
    }

    #[test]
    fn a_reloaded_conversation_keeps_the_notices_the_agent_was_given() {
        let me = AgentId::new();
        let text = |t: &str| vec![Part::Text { text: t.into() }];
        let msgs = vec![
            msg(Author::System, text("It now uses another model.")),
            msg(Author::System, text("Workflow \"job\" is done.")),
            msg(Author::Agent(me), text("Good.")),
        ];
        let given = [msgs[1].id];
        // The same form as the live turn's input (`UserInput::turn_text`).
        assert_eq!(transcript_from_history(&msgs, me, false, &given), [Turn::user("[System notice]\nWorkflow \"job\" is done."), Turn::assistant("Good.")]);
        assert_eq!(transcript_from_history(&msgs, me, false, &[]), [Turn::assistant("Good.")]);
    }

    #[test]
    fn another_agents_long_turn_is_told_in_the_order_people_see_and_the_agents_own_stay_whole() {
        use mlc_protocol::{Cut, Place, Pos};
        let (me, other) = (AgentId::new(), AgentId::new());
        let text = |t: &str| Part::Text { text: t.into() };
        let call = |id: &str| Part::ToolCall { call_id: id.into(), name: "grep".into(), input: serde_json::json!({}) };
        let result = |id: &str| Part::ToolResult { call_id: id.into(), output: format!("of {id}"), is_error: false };
        let cut = |seq, n, part, open: &[usize]| Cut { at: Pos { seq, n }, ms: 1, part, offset: 0, open: open.to_vec() };
        let at = |seq: u64, cuts: Vec<Cut>, m: Message| Message { place: Place { seq, cuts }, ..m };
        let msgs = [
            at(1, vec![], msg(Author::Human, vec![text("fix it")])),
            // The other one worked through everything that follows.
            at(2, vec![cut(4, 1, 1, &[])], msg(Author::Agent(other), vec![text("I look."), text("It was the parser.")])),
            // This agent was interrupted between a call and its result, and went on.
            at(3, vec![cut(4, 2, 2, &[1])], msg(Author::Agent(me), vec![text("Me too."), call("a"), result("a"), text("Done.")])),
            at(4, vec![], msg(Author::Human, vec![text("and the tests?")])),
        ];
        let turns = transcript_from_history(&msgs, me, false, &[]);
        let result = Content::ToolResult { call_id: "a".into(), output: "of a".into(), is_error: false };
        assert_eq!(
            turns,
            [
                Turn::user("fix it"),
                Turn::user(format!("[Message from agent {other}]\nI look.")),
                Turn { role: Role::Assistant, content: vec![Content::Text { text: "Me too.".into() }, Content::ToolCall { call_id: "a".into(), name: "grep".into(), arguments: "{}".into() }] },
                Turn { role: Role::User, content: vec![result] },
                Turn::assistant("Done."),
                Turn::user("and the tests?"),
                Turn::user(format!("[Message from agent {other}, continued]\nIt was the parser.")),
            ]
        );
    }

    #[test]
    fn a_reloaded_read_file_result_says_its_file_is_not_sent_again() {
        let me = AgentId::new();
        let shown = "(shot.png: PNG 1280x800, 32 B, shown below.)";
        let msgs = vec![msg(
            Author::Agent(me),
            vec![
                Part::ToolCall { call_id: "a".into(), name: "read_file".into(), input: serde_json::json!({"path": "shots/shot.png"}) },
                // An older store kept the arguments as JSON text.
                Part::ToolCall { call_id: "b".into(), name: "read_file".into(), input: serde_json::Value::String("{\"path\":\"attachment:att_3f9a12bc45de\"}".into()) },
                Part::ToolCall { call_id: "c".into(), name: "read_file".into(), input: serde_json::json!({"path": "notes.txt"}) },
                Part::ToolResult { call_id: "a".into(), output: shown.into(), is_error: false },
                Part::ToolResult { call_id: "b".into(), output: "(doc.pdf: PDF, 2.0 MB, shown below.)".into(), is_error: false },
                Part::ToolResult { call_id: "c".into(), output: "     1\t(x: y, shown below.)".into(), is_error: false },
                Part::Text { text: "It is a dialog.".into() },
            ],
        )];
        let t = transcript_from_history(&msgs, me, false, &[]);
        let outputs: Vec<&str> = t[1]
            .content
            .iter()
            .filter_map(|c| match c {
                Content::ToolResult { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            outputs,
            [
                "(shot.png: PNG 1280x800, 32 B, shown below.)\n[image shot.png was shown in an earlier turn and is not sent again; read_file shots/shot.png to look at it again]",
                "(doc.pdf: PDF, 2.0 MB, shown below.)\n[PDF doc.pdf was shown in an earlier turn and is not sent again; read_file attachment:att_3f9a12bc45de to look at it again]",
                "     1\t(x: y, shown below.)",
            ]
        );
        assert!(t.iter().all(|turn| !turn.content.iter().any(|c| matches!(c, Content::Media(_)))));
    }

    #[test]
    fn a_tool_that_was_not_offered_gets_a_short_answer() {
        use mlc_protocol::capability::{resolve, HarnessServices};
        let tools = vec![ToolDef { name: "read_file".into(), description: String::new(), input_schema: serde_json::json!({}) }];
        let mock = mlc_protocol::ProviderId::Custom("mock".into());
        let mut eff = EffectiveTuning::default();
        assert_eq!(not_offered(&eff, "web_search", &tools), "Not run: `web_search` is not one of your tools. Your tools: read_file.");
        assert_eq!(not_offered(&eff, "x`y", &[]), "Not run: this model has no tools here, so `xy` cannot run. Answer with text.");
        eff.capabilities = Some(resolve(&mock, &mlc_protocol::ModelCaps { tools: Some(true), ..Default::default() }, &HarnessServices::default()));
        assert_eq!(
            not_offered(&eff, "web_search", &tools),
            "Not run: `web_search` is not offered to you. Nobody here searches the web for you; say so if it matters (the owner can change it: Add a Brave Search or Firecrawl key in Settings → Providers)."
        );
        let mut caps = eff.capabilities.clone().unwrap();
        for item in caps.items.iter_mut().filter(|i| i.cap == Capability::WebSearch) {
            item.resolution = Resolution::Native { via: Some("always on".into()) };
        }
        eff.capabilities = Some(caps);
        assert_eq!(not_offered(&eff, "web_search", &tools), "Not run: `web_search` is not offered to you. Your model searches the web by itself (always on): use that.");
        eff.capabilities = Some(resolve(&mock, &mlc_protocol::ModelCaps { tools: Some(false), ..Default::default() }, &HarnessServices::default()));
        assert!(not_offered(&eff, "read_file", &tools).starts_with("Not run: this model has no tools here"));
    }

    #[test]
    fn attachments_of_reloaded_messages_are_notes_with_handles() {
        let me = AgentId::new();
        let att = mlc_protocol::Attachment {
            id: mlc_protocol::AttachmentId::parse(&format!("3f9a12bc45de{}", "0".repeat(52))).unwrap(),
            name: "shot.png".into(),
            size: 2048,
            mime: "image/png".into(),
            kind: mlc_protocol::AttachmentKind::Image,
            language: None,
        };
        let other = AgentId::new();
        let msgs = vec![
            msg(Author::Human, vec![Part::Attachment { attachment: att.clone() }]),
            msg(Author::Agent(other), vec![Part::Text { text: "mine".into() }, Part::Attachment { attachment: att.clone() }]),
            msg(Author::Agent(me), vec![Part::Text { text: "made it".into() }, Part::Attachment { attachment: att }]),
        ];
        let t = transcript_from_history(&msgs, me, false, &[]);
        let note = "[Attached: shot.png (PNG, 2.0 KB), handle attachment:att_3f9a12bc45de; not shown again, read_file it to look at it]";
        assert_eq!(t[0], Turn::user(note));
        assert_eq!(t[1], Turn::user(format!("[Message from agent {other}]\nmine\n\n{note}")));
        let record = "[Malachite: shot.png was made and sent for the request above; that request is finished. This line is a record, not an answer: a new request needs a new file.]";
        assert_eq!(t[2], Turn::assistant(format!("made it\n\n{record}")), "the agent's own files are said to be made, without a handle");

        // The files of a media tool are its result's business; one the model makes in the step after it is not.
        let file = || Part::Attachment { attachment: msgs[0].parts.iter().find_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.clone()) } else { None }).unwrap() };
        let sent = |tail: Vec<Part>| {
            let mut parts = vec![
                Part::ToolCall { call_id: "s".into(), name: "send_media".into(), input: serde_json::json!({"path": "a.png"}) },
                Part::ToolResult { call_id: "s".into(), output: "Sent.".into(), is_error: false },
                Part::Text { text: "caption".into() },
                file(),
            ];
            parts.extend(tail);
            transcript_from_history(&[msg(Author::Agent(me), parts)], me, false, &[])
        };
        assert_eq!(sent(vec![])[2..], [Turn::assistant("caption")]);
        assert_eq!(sent(vec![Part::Text { text: "; mine:".into() }, file()])[2..], [Turn::assistant(format!("caption; mine:\n\n{record}"))]);
        let listed = |tail: Vec<Part>| {
            let mut parts = vec![
                Part::ToolCall { call_id: "l".into(), name: "list_dir".into(), input: serde_json::json!({}) },
                Part::ToolResult { call_id: "l".into(), output: "a".into(), is_error: false },
            ];
            parts.extend(tail);
            transcript_from_history(&[msg(Author::Agent(me), parts)], me, false, &[])
        };
        assert_eq!(listed(vec![file()])[2..], [Turn::assistant(record)]);
    }

    #[test]
    fn a_copied_record_is_not_an_answer() {
        let mut content = vec![Content::Text { text: "a cat".into() }];
        close_with_files(&mut content, &mut vec!["1.png".into(), "2.png".into()]);
        let Content::Text { text } = &content[0] else { panic!() };
        let record = text.strip_prefix("a cat\n\n").unwrap().to_string();
        assert!(record.starts_with("[Malachite: 1.png, 2.png were made and sent"), "{record}");
        let mut copy = vec![Content::Text { text: format!(" {record}\n") }];
        close_with_files(&mut copy, &mut vec![]);
        assert!(copy.is_empty(), "nothing was made: the request stays open");
        // Words around it are an answer.
        let mut quoted = vec![Content::Text { text: format!("It says: {record}") }];
        close_with_files(&mut quoted, &mut vec![]);
        assert_eq!(quoted.len(), 1);
    }
}
