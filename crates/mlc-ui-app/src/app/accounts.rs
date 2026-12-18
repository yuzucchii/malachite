//! Model accounts ("subscriptions") shown in Settings and the status bar: one
//! app-wide [`Accounts`] book, a gpui global entity ([`book`]), installed by
//! `app::register_widgets` (so the store's accounts are right before any
//! window opens).
//!
//! * **Mock source (G6, design preview):** the archive's demo subscriptions
//!   (OpenAI Pro, Claude Code Work / Personal, xAI Pro, mock Sandbox) with
//!   environments (Local / Remote), 5-hour / 7-day quota windows and seed
//!   token counts. They can be added, renamed, moved between environments,
//!   removed (never the last one of a provider) and pinned to the status bar.
//!   Nothing is persisted or billed.
//! * **Daemon:** one account per provider that is signed in or delegated,
//!   derived from `AuthStatus` (ids as in [`ModelAccount::from_auth`]) and
//!   rebuilt whenever the auth state changes. No quotas, environments,
//!   editing or pinning ([`Accounts::is_demo`] is false, [`Plan::quota`] is
//!   `None`).
//!
//! Either way `store.prefs.model_accounts` follows the book (the chat model
//! picker and the agents inspector read it), and an account's tokens are the
//! `AgentInfo.input_tokens/output_tokens` of the agents running on it
//! ([`Plan::tokens`]).
//!
//! For the status bar: [`book`] → [`Accounts::active`] (the pinned account,
//! else the active chat agent's account, else the first one), [`Plan::quota`]
//! (demo only) with [`WindowUsage::remaining`] / [`WindowUsage::countdown`] /
//! [`WindowUsage::label`]; observe the book entity to follow pin changes.
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Entity, Global, Subscription};
use mlc_protocol::{AuthState, AuthStatus, ProviderId, Room};
use mlc_ui_state::{AppStore, ModelAccount, StoreState};

/// Demo environments (labels only).
pub(super) const ENVIRONMENTS: [&str; 2] = ["Local", "Remote"];
/// Length of the demo quota windows, in minutes.
const SESSION_MINUTES: u64 = 300;
const WEEK_MINUTES: u64 = 10_080;

/// The providers the demo book has subscriptions for, in display order.
pub(super) fn demo_providers() -> [ProviderId; 4] {
    use ProviderId::*;
    [OpenAi, ClaudeCode, Xai, Custom("mock".into())]
}

/// One quota window of a demo subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowUsage {
    /// Share of the window used, 0–100.
    pub percent: u8,
    /// Minutes until the window resets.
    minutes: u64,
}

impl WindowUsage {
    /// The window `elapsed` minutes after the plan was created: `percent`
    /// used until the first reset (`first` minutes in), then a fresh window
    /// every `period` minutes.
    pub fn at((percent, first): (u8, u64), period: u64, elapsed: u64) -> Self {
        if elapsed < first {
            Self { percent, minutes: first - elapsed }
        } else {
            Self { percent: 0, minutes: period - (elapsed - first) % period }
        }
    }

    pub fn remaining(self) -> u8 {
        100u8.saturating_sub(self.percent)
    }

    /// Time to the reset: "1d 9h", "3h 12m", "4m".
    pub fn countdown(self) -> String {
        let m = self.minutes;
        if m >= 1440 {
            format!("{}d {}h", m / 1440, m % 1440 / 60)
        } else if m >= 60 {
            format!("{}h {:02}m", m / 60, m % 60)
        } else {
            format!("{m}m")
        }
    }

    /// Local clock time of the reset ("08:20 +2d") given the local time in
    /// minutes since midnight; "in 3h 12m" without a clock.
    pub fn reset_at(self, local: Option<u16>) -> String {
        let Some(now) = local else {
            return format!("in {}", self.countdown());
        };
        let time = now as u64 + self.minutes;
        let days = match time / 1440 {
            0 => String::new(),
            d => format!(" +{d}d"),
        };
        format!("{:02}:{:02}{days}", time / 60 % 24, time % 60)
    }

    /// "5 hours · 48% used · resets in 3h 12m" (status bar tooltips).
    pub fn label(self, name: &str) -> String {
        format!("{name} · {}% used · resets in {}", self.percent, self.countdown())
    }
}

/// An account a provider's agents run on.
pub(super) struct Plan {
    pub id: usize,
    pub provider: ProviderId,
    pub name: String,
    /// Index into [`ENVIRONMENTS`] (demo only).
    pub env: usize,
    /// Demo quota windows (percent used, minutes to the first reset) for the
    /// 5-hour and 7-day periods. `None` for real accounts.
    windows: Option<[(u8, u64); 2]>,
    created: Instant,
    /// Demo usage recorded before this session (input, output).
    tokens: (u64, u64),
}

impl Plan {
    fn demo(id: usize, provider: ProviderId, name: &str, env: usize, windows: [(u8, u64); 2], tokens: (u64, u64)) -> Self {
        Plan { id, provider, name: name.into(), env, windows: Some(windows), created: Instant::now(), tokens }
    }

    /// The 5-hour and 7-day windows (demo subscriptions only).
    pub fn quota(&self) -> Option<[WindowUsage; 2]> {
        let windows = self.windows?;
        let elapsed = self.created.elapsed().as_secs() / 60;
        Some([WindowUsage::at(windows[0], SESSION_MINUTES, elapsed), WindowUsage::at(windows[1], WEEK_MINUTES, elapsed)])
    }

    /// Input and output tokens of the agents on this account (the account the
    /// store's prefs give them), plus the demo seed. Widened so totals and
    /// microdollar estimates stay exact.
    pub fn tokens(&self, s: &StoreState) -> (u128, u128) {
        let base = (u128::from(self.tokens.0), u128::from(self.tokens.1));
        s.agents
            .values()
            .filter(|a| a.spec.provider == self.provider && s.account_for(a).is_some_and(|acc| acc.id == self.id))
            .fold(base, |(i, o), a| (i + u128::from(a.input_tokens), o + u128::from(a.output_tokens)))
    }
}

/// The app's model accounts (see the module docs).
pub(super) struct Accounts {
    pub plans: Vec<Plan>,
    /// Account pinned to the status bar (demo); `None` follows the active chat.
    pub pinned: Option<usize>,
    demo: bool,
    next: usize,
    /// Daemon: the auth list the plans were built from.
    auth: Vec<AuthStatus>,
    _watch: Option<Subscription>,
}

impl Accounts {
    /// The design preview's subscriptions (mock source).
    pub fn demo() -> Self {
        use ProviderId::*;
        let plans = vec![
            Plan::demo(0, OpenAi, "Pro", 0, [(48, 192), (63, 1980)], (0, 0)),
            Plan::demo(1, ClaudeCode, "Work", 1, [(42, 168), (27, 1500)], (154_200, 24_800)),
            Plan::demo(2, ClaudeCode, "Personal", 0, [(12, 64), (19, 1620)], (81_300, 8_900)),
            Plan::demo(3, Xai, "Pro", 0, [(24, 76), (36, 4560)], (0, 0)),
            Plan::demo(4, Custom("mock".into()), "Sandbox", 0, [(0, 300), (0, 10080)], (0, 0)),
        ];
        Accounts { next: plans.len(), plans, pinned: None, demo: true, auth: Vec::new(), _watch: None }
    }

    /// One account per signed-in or delegated provider (daemon).
    pub fn from_auth(auth: &[AuthStatus]) -> Self {
        let mut accounts = Accounts { plans: Vec::new(), pinned: None, demo: false, next: 0, auth: Vec::new(), _watch: None };
        accounts.set_auth(auth);
        accounts
    }

    /// Demo subscriptions (mock source), editable and with quotas.
    pub fn is_demo(&self) -> bool {
        self.demo
    }

    /// Daemon: rebuild the accounts from `auth`, keeping a pin on the same
    /// provider. Returns whether anything changed.
    fn set_auth(&mut self, auth: &[AuthStatus]) -> bool {
        if self.demo || self.auth == auth {
            return false;
        }
        let pinned = self.pinned.and_then(|id| self.plans.iter().find(|p| p.id == id)).map(|p| p.provider.clone());
        self.plans = ModelAccount::from_auth(auth)
            .into_iter()
            .map(|a| {
                let name = auth.iter().find(|s| s.provider == a.provider).and_then(account_name).unwrap_or(a.label);
                Plan { id: a.id, provider: a.provider, name, env: 0, windows: None, created: Instant::now(), tokens: (0, 0) }
            })
            .collect();
        self.next = self.plans.len();
        self.pinned = pinned.and_then(|p| self.plans.iter().find(|plan| plan.provider == p)).map(|p| p.id);
        self.auth = auth.to_vec();
        true
    }

    /// The pinned account, else the first account of `active`'s provider,
    /// else the first account.
    pub fn selected(&self, active: Option<&ProviderId>) -> Option<&Plan> {
        self.plans
            .iter()
            .find(|p| Some(p.id) == self.pinned)
            .or_else(|| self.plans.iter().find(|p| Some(&p.provider) == active))
            .or_else(|| self.plans.first())
    }

    /// The account the status bar shows: the pinned one, else the account of
    /// the agent in `room` (its assignment, else its provider's first), else
    /// the first account.
    pub fn active(&self, s: &StoreState, room: Option<Room>) -> Option<&Plan> {
        let agent = room.and_then(|room| s.agent_in_room(room));
        if self.pinned.is_none()
            && let Some(agent) = agent
            && let Some(id) = s.prefs.agent_accounts.get(&agent.id)
            && let Some(plan) = self.plans.iter().find(|plan| plan.id == *id && plan.provider == agent.spec.provider)
        {
            return Some(plan);
        }
        self.selected(agent.map(|a| &a.spec.provider))
    }

    /// Accounts of `provider` (in environment `env` when given).
    pub fn group(&self, provider: &ProviderId, env: Option<usize>) -> Vec<&Plan> {
        self.plans.iter().filter(|p| p.provider == *provider && env.is_none_or(|v| v == p.env)).collect()
    }

    /// Add (`id: None`) or edit a demo subscription. Names are 1–24
    /// characters and unique per provider (ignoring case).
    pub fn save(&mut self, id: Option<usize>, provider: ProviderId, name: &str, env: usize) -> Result<(), &'static str> {
        if !self.demo {
            return Err("Accounts come from your sign-in.");
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 24 {
            return Err("Enter a name with 1 to 24 characters.");
        }
        if self.plans.iter().any(|p| Some(p.id) != id && p.provider == provider && p.name.eq_ignore_ascii_case(name)) {
            return Err("Choose a unique name for this provider.");
        }
        let env = env.min(ENVIRONMENTS.len() - 1);
        if let Some(id) = id {
            let plan = self.plans.iter_mut().find(|p| p.id == id).ok_or("Subscription no longer available.")?;
            plan.name = name.into();
            plan.env = env;
        } else {
            self.plans.push(Plan::demo(self.next, provider, name, env, [(0, SESSION_MINUTES), (0, WEEK_MINUTES)], (0, 0)));
            self.next += 1;
        }
        Ok(())
    }

    /// Remove a demo subscription (never a provider's last one). Its agents
    /// move to the provider's first remaining account.
    pub fn remove(&mut self, id: usize) {
        if !self.demo {
            return;
        }
        let Some(index) = self.plans.iter().position(|p| p.id == id) else {
            return;
        };
        if self.group(&self.plans[index].provider, None).len() < 2 {
            return;
        }
        self.plans.remove(index);
        if self.pinned == Some(id) {
            self.pinned = None
        }
    }

    /// The accounts as the store's `prefs.model_accounts`.
    pub fn model_accounts(&self) -> Vec<ModelAccount> {
        self.plans.iter().map(|p| ModelAccount { id: p.id, provider: p.provider.clone(), label: p.name.clone() }).collect()
    }

    /// How long until a demo countdown changes (they tick per minute).
    pub fn next_countdown_change(&self) -> Option<Duration> {
        self.plans
            .iter()
            .filter(|p| p.windows.is_some())
            .map(|p| {
                let into_minute = p.created.elapsed().as_millis() % 60_000;
                Duration::from_millis((60_000 - into_minute) as u64 + 20)
            })
            .min()
    }
}

/// Short account name for a provider's auth state (daemon accounts). The
/// delegated Claude Code login's long how-to text is not a name.
fn account_name(status: &AuthStatus) -> Option<String> {
    match &status.state {
        AuthState::SignedIn { account: Some(account), .. } => Some(account.clone()),
        AuthState::SignedIn { account: None, .. } => Some(mlc_ui_nav::provider_label(&status.provider)),
        AuthState::External { .. } if status.provider == ProviderId::ClaudeCode => Some("claude CLI login".into()),
        AuthState::External { .. } => Some("Built-in".into()),
        _ => None,
    }
}

struct Book(Entity<Accounts>);
impl Global for Book {}

/// The app's account book (installed on first use).
pub(super) fn book(cx: &mut App) -> Entity<Accounts> {
    match cx.try_global::<Book>() {
        Some(book) => book.0.clone(),
        None => install(cx),
    }
}

/// Create the book for the global store's source and point the store's
/// model accounts at it. On the daemon the book follows the auth state.
pub(super) fn install(cx: &mut App) -> Entity<Accounts> {
    if let Some(book) = cx.try_global::<Book>() {
        return book.0.clone();
    }
    let store = AppStore::global(cx);
    let entity = cx.new(|cx| {
        let s = store.read(cx);
        if s.source_name() == "mock" {
            return Accounts::demo();
        }
        let mut accounts = Accounts::from_auth(&s.auth);
        // Metadata only (auth changes bump it): no work per streamed token.
        let mut seen = s.meta_revision;
        accounts._watch = Some(cx.observe(&store, move |accounts: &mut Accounts, store, cx| {
            let s = store.read(cx);
            if s.meta_revision == seen {
                return;
            }
            seen = s.meta_revision;
            if accounts.set_auth(&s.auth) {
                let list = accounts.model_accounts();
                store.update(cx, |s, cx| s.set_model_accounts(list, cx));
                cx.notify();
            }
        }));
        accounts
    });
    cx.set_global(Book(entity.clone()));
    sync(&entity, cx);
    entity
}

/// Point the store's model accounts at the book.
fn sync(book: &Entity<Accounts>, cx: &mut App) {
    let list = book.read(cx).model_accounts();
    AppStore::global(cx).update(cx, |s, cx| s.set_model_accounts(list, cx));
}

/// Change the book (observers are notified); the store's model accounts
/// follow when the account list changed.
pub(super) fn edit<R>(cx: &mut App, f: impl FnOnce(&mut Accounts) -> R) -> R {
    let book = book(cx);
    let (result, changed) = book.update(cx, |accounts, cx| {
        let before = accounts.model_accounts();
        let result = f(accounts);
        cx.notify();
        (result, accounts.model_accounts() != before)
    });
    if changed {
        sync(&book, cx);
    }
    result
}

/// The book, if installed (render paths that only have `&App`).
pub(super) fn read(cx: &App) -> Option<&Accounts> {
    cx.try_global::<Book>().map(|book| book.0.read(cx))
}

/// Local wall-clock time in minutes since midnight (quota reset times).
pub(super) fn local_minutes() -> Option<u16> {
    #[cfg(unix)]
    {
        // SAFETY: `time` with a null pointer only returns the time; `localtime_r`
        // reads `now` and writes the zeroed `tm` it is given.
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
            return None;
        }
        u16::try_from(tm.tm_hour * 60 + tm.tm_min).ok()
    }
    #[cfg(not(unix))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_overrides_chat_and_removal_restores_automatic_selection() {
        let mut a = Accounts::demo();
        let pinned = a.group(&ProviderId::ClaudeCode, Some(0))[0].id;
        a.pinned = Some(pinned);
        assert_eq!(a.selected(Some(&ProviderId::Xai)).unwrap().id, pinned);
        a.remove(pinned);
        assert_eq!(a.selected(Some(&ProviderId::Xai)).unwrap().provider, ProviderId::Xai);
        let last = a.selected(Some(&ProviderId::ClaudeCode)).unwrap().id;
        a.remove(last);
        assert_eq!(a.group(&ProviderId::ClaudeCode, None).len(), 1);
    }

    #[test]
    fn accounts_are_independent_and_filterable() {
        let mut a = Accounts::demo();
        let original = a.selected(Some(&ProviderId::OpenAi)).unwrap();
        let usage = original.quota().unwrap()[0].percent;
        let duplicate = format!("  {} ", original.name.to_uppercase());
        assert!(a.save(None, ProviderId::OpenAi, &duplicate, 1).is_err());
        a.save(None, ProviderId::OpenAi, "Second", 1).unwrap();
        let second = a.group(&ProviderId::OpenAi, Some(1))[0];
        assert_eq!(second.quota().unwrap()[0].percent, 0);
        assert_eq!(a.group(&ProviderId::OpenAi, Some(0))[0].quota().unwrap()[0].percent, usage);
        a.save(Some(second.id), ProviderId::OpenAi, "Personal", 0).unwrap();
        assert!(a.group(&ProviderId::OpenAi, Some(1)).is_empty());
        assert!(a.save(None, ProviderId::OpenAi, &"x".repeat(25), 0).is_err());
        assert!(a.next_countdown_change().is_some_and(|d| d <= Duration::from_secs(61)));
    }

    #[test]
    fn countdown_and_period_rollover() {
        let at = |minute| WindowUsage::at((48, 192), 300, minute);
        assert_eq!(at(0).countdown(), "3h 12m");
        assert_eq!(at(191).countdown(), "1m");
        assert_eq!(at(192).percent, 0);
        assert_eq!(at(192).countdown(), "5h 00m");
        assert_eq!(at(493).minutes, 299);
    }

    #[test]
    fn reset_crosses_midnight() {
        let window = WindowUsage { minutes: 1980, percent: 63 };
        assert_eq!(window.countdown(), "1d 9h");
        assert_eq!(window.reset_at(Some(23 * 60 + 20)), "08:20 +2d");
        assert_eq!(window.reset_at(None), "in 1d 9h");
        assert_eq!(window.label("7 days"), "7 days · 63% used · resets in 1d 9h");
    }

    #[test]
    fn daemon_accounts_follow_auth() {
        let status = |provider, state| AuthStatus { provider, state };
        let mut auth = vec![
            status(ProviderId::OpenAi, AuthState::SignedOut),
            status(ProviderId::ClaudeCode, AuthState::External { detail: "Uses your own `claude` login (/bin/claude).".into() }),
            status(ProviderId::Custom("mock".into()), AuthState::External { detail: "Built-in backend: no sign-in needed.".into() }),
        ];
        let mut a = Accounts::from_auth(&auth);
        assert!(!a.is_demo());
        let names: Vec<_> = a.plans.iter().map(|p| (p.id, p.name.as_str())).collect();
        assert_eq!(names, vec![(0, "claude CLI login"), (1, "Built-in")]);
        assert!(a.plans.iter().all(|p| p.quota().is_none()));
        // Ids and providers are the ones `ModelAccount::from_auth` gives.
        let ids: Vec<_> = ModelAccount::from_auth(&auth).into_iter().map(|m| (m.id, m.provider)).collect();
        assert_eq!(a.model_accounts().into_iter().map(|m| (m.id, m.provider)).collect::<Vec<_>>(), ids);
        // No editing on real accounts.
        assert!(a.save(None, ProviderId::ClaudeCode, "Extra", 0).is_err());
        a.remove(0);
        assert_eq!(a.plans.len(), 2);

        // Signing in to OpenAI adds its account first; a pin stays on its provider.
        a.pinned = Some(0);
        auth[0].state = AuthState::SignedIn { account: Some("me@example.com".into()), expires_ms: None };
        assert!(a.set_auth(&auth));
        assert!(!a.set_auth(&auth));
        assert_eq!(a.plans[0].name, "me@example.com");
        assert_eq!(a.pinned, Some(1));
        assert_eq!(a.selected(None).unwrap().provider, ProviderId::ClaudeCode);
        auth.truncate(1);
        a.set_auth(&auth);
        assert_eq!((a.plans.len(), a.pinned), (1, None));
    }
}
