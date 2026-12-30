//! What a widget puts in its pane header: the same places for every widget, so that a person learns them once.
//!
//! ```text
//! ⠿ icon Title ⌄  context                 [action] [action]  ⋯   ⛶ ✕
//! ```
//!
//! * The widget has **no bar of its own** under the header. Its name, its controls and its options are all in this one row.
//! * At most two [`WidgetAction`]s are buttons (search, and the one thing people come to do: "New agent"). When the header is
//!   narrow they become the first entries of the menu; the menu's button never goes.
//! * Everything else is in the one menu, in [`MenuGroup`]s, each with its title: how it is shown, what is shown, the order. A
//!   choice has a check mark. **A menu never opens another menu.**
//! * A filter that hides something is said in `context` ("torothemes-era · Live"), so nobody wonders where the rest went.

use std::rc::Rc;

use gpui::{App, Context, Entity, SharedString, Window};

/// What a button or an entry does.
pub type Run = Rc<dyn Fn(&mut Window, &mut App)>;

/// A button of the header.
#[derive(Clone)]
pub struct WidgetAction {
    /// Also the `debug_selector` of the button and of its entry in the menu.
    pub id: SharedString,
    pub icon: &'static str,
    /// What it does, in the words of the menu ("New agent"); the tooltip too.
    pub label: SharedString,
    /// The shortcut, as `mlc_ui_theme::keys::label` writes it.
    pub keys: Option<SharedString>,
    /// It is on: the search is open.
    pub selected: bool,
    pub disabled: bool,
    pub run: Run,
}

impl WidgetAction {
    pub fn new(id: impl Into<SharedString>, icon: &'static str, label: impl Into<SharedString>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { id: id.into(), icon, label: label.into(), keys: None, selected: false, disabled: false, run: Rc::new(run) }
    }

    pub fn keys(mut self, keys: impl Into<SharedString>) -> Self {
        self.keys = Some(keys.into());
        self
    }

    pub fn selected(mut self, on: bool) -> Self {
        self.selected = on;
        self
    }

    pub fn disabled(mut self, on: bool) -> Self {
        self.disabled = on;
        self
    }
}

/// An entry of the menu.
#[derive(Clone)]
pub struct MenuChoice {
    /// Also its `debug_selector`.
    pub id: SharedString,
    pub icon: Option<&'static str>,
    pub label: SharedString,
    pub keys: Option<SharedString>,
    /// `Some` for one of several: whether it is the one chosen.
    pub chosen: Option<bool>,
    pub disabled: bool,
    pub danger: bool,
    pub run: Run,
}

impl MenuChoice {
    /// Does something.
    pub fn act(id: impl Into<SharedString>, icon: &'static str, label: impl Into<SharedString>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { id: id.into(), icon: Some(icon), label: label.into(), keys: None, chosen: None, disabled: false, danger: false, run: Rc::new(run) }
    }

    /// One of several, or a switch.
    pub fn choose(id: impl Into<SharedString>, label: impl Into<SharedString>, chosen: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { id: id.into(), icon: None, label: label.into(), keys: None, chosen: Some(chosen), disabled: false, danger: false, run: Rc::new(run) }
    }

    pub fn keys(mut self, keys: impl Into<SharedString>) -> Self {
        self.keys = Some(keys.into());
        self
    }

    pub fn disabled(mut self, on: bool) -> Self {
        self.disabled = on;
        self
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

/// Entries that belong together. The order in every widget: "View", "Show", "Sort by", then what acts, without a title.
#[derive(Clone, Default)]
pub struct MenuGroup {
    pub title: SharedString,
    pub items: Vec<MenuChoice>,
}

impl MenuGroup {
    pub fn new(title: impl Into<SharedString>, items: Vec<MenuChoice>) -> Self { Self { title: title.into(), items } }
}

/// Everything a widget puts in its header.
#[derive(Clone, Default)]
pub struct WidgetControls {
    /// Beside the title, quiet: the project or folder shown and the filter that is on.
    pub context: Option<SharedString>,
    /// At most two are drawn as buttons, in this order; the others go into the menu.
    pub actions: Vec<WidgetAction>,
    pub menu: Vec<MenuGroup>,
}

impl WidgetControls {
    pub fn is_empty(&self) -> bool { self.context.is_none() && self.actions.is_empty() && self.menu.iter().all(|g| g.items.is_empty()) }

    /// What a button or an entry of `this` widget runs: `f` on the widget, and nothing once the widget is gone.
    pub fn on<T: 'static>(this: &Entity<T>, f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static) -> impl Fn(&mut Window, &mut App) + 'static {
        let this = this.downgrade();
        move |window, cx| {
            let _ = this.update(cx, |this, cx| f(this, window, cx));
        }
    }

    /// The entry of the menu with this id.
    pub fn choice(&self, id: &str) -> Option<&MenuChoice> { self.menu.iter().flat_map(|g| &g.items).find(|c| c.id == id) }

    /// What the button or the entry with this id does (`None`: there is none, or it is off).
    pub fn run(&self, id: &str) -> Option<Run> {
        let action = self.actions.iter().find(|a| a.id == id && !a.disabled).map(|a| a.run.clone());
        action.or_else(|| self.choice(id).filter(|c| !c.disabled).map(|c| c.run.clone()))
    }

    /// What breaks the rules at the top of this file (for the tests of the widgets).
    pub fn problems(&self) -> Vec<String> {
        const ORDER: [&str; 3] = ["View", "Show", "Sort by"];
        let mut out = Vec::new();
        if self.actions.len() > 2 {
            out.push(format!("{} buttons", self.actions.len()));
        }
        let mut ids: Vec<&SharedString> = self.actions.iter().map(|a| &a.id).chain(self.menu.iter().flat_map(|g| &g.items).map(|c| &c.id)).collect();
        ids.sort();
        out.extend(ids.windows(2).filter(|w| w[0] == w[1]).map(|w| format!("`{}` is there twice", w[0])));
        // What a widget calls a group of its own comes after the ones that every widget has; what acts comes last.
        let place = |g: &MenuGroup| if g.title.is_empty() { 4 } else { ORDER.iter().position(|t| g.title == *t).unwrap_or(3) };
        if !self.menu.is_sorted_by_key(place) {
            out.push(format!("the groups are out of order: {:?}", self.menu.iter().map(|g| g.title.to_string()).collect::<Vec<_>>()));
        }
        out.extend(self.menu.iter().filter(|g| g.items.is_empty()).map(|g| format!("the group `{}` is empty", g.title)));
        out
    }
}
