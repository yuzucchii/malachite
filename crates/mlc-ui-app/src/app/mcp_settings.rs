//! Settings → *MCP servers*: the servers agents get tools from (docs/specs/mcp.md). One card per server with
//! its state, its tools and the switches "on" and "don't ask", and a form that adds one. The page shows only what the
//! daemon answers. Secret values are typed into masked boxes, sent once and never come back.

use std::collections::{BTreeMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mlc_protocol::{McpServer, McpServerStatus, McpState, McpTransport, Request, Response, valid_mcp_name};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, InputEvent, Switch, TabItem, Tabs, TabsVariant, TextInput, icons as ic};
use mlc_ui_state::{AppStore, is_unsupported};
use mlc_ui_theme::ActiveTheme as _;

use super::super::MalachiteRoot;
use super::{ROW_INSET, SECTION_GAP, Settings, glyph, line, page_heading, page_scroll, stack, table};

/// The open page (kept in the dialog's `Settings`).
pub(super) struct Mcp {
    page: Entity<McpPage>,
}

/// One variable or header of the form.
struct Pair {
    name: Entity<TextInput>,
    value: Entity<TextInput>,
    _subs: [Subscription; 2],
}

struct Form {
    /// A program on this computer, else a server at an address.
    local: bool,
    name: Entity<TextInput>,
    target: Entity<TextInput>,
    pairs: Vec<Pair>,
    this_project: bool,
    trust: bool,
    sandbox: bool,
    _subs: [Subscription; 2],
}

pub(super) struct McpPage {
    store: Entity<AppStore>,
    servers: Vec<McpServerStatus>,
    loaded: bool,
    outdated: bool,
    loads: u64,
    /// Servers with a request out (their controls wait); "" is the form's.
    busy: HashSet<String>,
    /// Servers whose tool list is open.
    open: HashSet<String>,
    form: Option<Form>,
    note: Option<SharedString>,
}

impl MalachiteRoot {
    pub(super) fn mcp_opened(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        if let Some(m) = &d.mcp {
            m.page.update(cx, |p, cx| p.reload(cx));
            return;
        }
        let store = self.store.clone();
        let page = cx.new(|cx| {
            let mut p = McpPage {
                store,
                servers: Vec::new(),
                loaded: false,
                outdated: false,
                loads: 0,
                busy: HashSet::new(),
                open: HashSet::new(),
                form: None,
                note: None,
            };
            p.reload(cx);
            p
        });
        d.mcp = Some(Mcp { page });
    }

    pub(super) fn mcp_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        page_scroll("mcp-body", inset, cx)
            .debug_selector(|| "settings-page:mcp".into())
            .child(page_heading("MCP servers", "Tools from outside, for your agents. A tool that may change something asks first.", cx))
            .children(d.mcp.as_ref().map(|m| m.page.clone()))
            .into_any_element()
    }
}

/// The words of a command line: spaces separate, quotes keep together. No variables, no escapes.
fn words(line: &str) -> Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("A quote is not closed.");
    }
    out.extend(word);
    Ok(out)
}

impl McpPage {
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loads += 1;
        let load = self.loads;
        self.note = None;
        let call = self.store.read(cx).source().call(Request::McpServers);
        cx.spawn(async move |this, cx| {
            let answer = call.await;
            let _ = this.update(cx, |p, cx| {
                if p.loads != load {
                    return;
                }
                match answer {
                    Ok(Response::McpServers(s)) => {
                        p.servers = s;
                        p.loaded = true;
                        p.outdated = false;
                    }
                    Ok(_) => p.note = Some("The daemon answered something unexpected.".into()),
                    Err(e) if is_unsupported(&e) => p.outdated = true,
                    Err(e) => p.note = Some(format!("Could not read the servers: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Send a change for `who`; the answer is the new list.
    fn send(&mut self, who: String, request: Request, added: bool, cx: &mut Context<Self>) {
        if !self.busy.insert(who.clone()) {
            return;
        }
        self.note = None;
        // An older reading that answers later must not undo this.
        self.loads += 1;
        let call = self.store.read(cx).source().call(request);
        cx.spawn(async move |this, cx| {
            let answer = call.await;
            let _ = this.update(cx, |p, cx| {
                p.busy.remove(&who);
                match answer {
                    Ok(Response::McpServers(s)) => {
                        p.servers = s;
                        p.loaded = true;
                        if added {
                            p.form = None;
                        }
                    }
                    Ok(_) => p.note = Some("The daemon answered something unexpected.".into()),
                    Err(e) => p.note = Some(format!("Not changed: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn pair(local: bool, w: &mut Window, cx: &mut Context<Self>) -> Pair {
        let (name_hint, value_hint) = if local { ("NAME", "value") } else { ("Authorization", "Bearer …") };
        let what = if local { "Variable" } else { "Header" };
        let name = cx.new(|cx| TextInput::single_line(cx).field(format!("{what} name")).placeholder(name_hint).mono(true));
        let value = cx.new(|cx| TextInput::single_line(cx).field(format!("{what} value")).placeholder(value_hint).mono(true).masked(true));
        let submit = |p: &mut Self, ev: &InputEvent, cx: &mut Context<Self>| {
            if matches!(ev, InputEvent::Submit(_)) {
                p.add(cx)
            }
        };
        let _subs = [
            cx.subscribe_in(&name, w, move |p, _, ev, _, cx| submit(p, ev, cx)),
            cx.subscribe_in(&value, w, move |p, _, ev, _, cx| submit(p, ev, cx)),
        ];
        Pair { name, value, _subs }
    }

    fn open_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| TextInput::single_line(cx).field("Server name").placeholder("linear"));
        let target = cx.new(|cx| TextInput::single_line(cx).field("Command or address").placeholder("npx -y @modelcontextprotocol/server-everything").mono(true));
        let _subs = [
            cx.subscribe_in(&name, w, |p, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    p.add(cx)
                }
            }),
            cx.subscribe_in(&target, w, |p, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    p.add(cx)
                }
            }),
        ];
        let pairs = vec![Self::pair(true, w, cx)];
        self.form = Some(Form { local: true, name, target, pairs, this_project: false, trust: false, sandbox: true, _subs });
        self.note = None;
        cx.notify();
    }

    fn set_local(&mut self, local: bool, w: &mut Window, cx: &mut Context<Self>) {
        if self.form.as_ref().is_none_or(|f| f.local == local) {
            return;
        }
        // Variables and headers are not the same thing: start the list again.
        let pairs = vec![Self::pair(local, w, cx)];
        if let Some(f) = &mut self.form {
            f.local = local;
            f.pairs = pairs;
            let hint = if local { "npx -y @modelcontextprotocol/server-everything" } else { "https://mcp.example.com/mcp" };
            f.target.update(cx, |i, cx| i.set_placeholder(hint, cx));
        }
        cx.notify();
    }

    /// The server the form describes.
    fn server(&self, cx: &App) -> Result<McpServer, String> {
        let f = self.form.as_ref().ok_or("No form is open.")?;
        let name = f.name.read(cx).text().trim().to_string();
        if !valid_mcp_name(&name) {
            return Err("A name is a lowercase letter, then letters, digits or -, at most 20.".into());
        }
        if self.servers.iter().any(|s| s.name == name) {
            return Err(format!("There is a server named {name} already. Remove it first."));
        }
        let target = f.target.read(cx).text().trim().to_string();
        let transport = if f.local {
            let mut words = words(&target)?.into_iter();
            let command = words.next().ok_or("Write the command that starts the server.")?;
            McpTransport::Stdio { command, args: words.collect() }
        } else if target.is_empty() {
            return Err("Write the address of the server.".into());
        } else {
            McpTransport::Http { url: target }
        };
        let mut pairs = BTreeMap::new();
        for p in &f.pairs {
            let (k, v) = (p.name.read(cx).text().trim().to_string(), p.value.read(cx).text().to_string());
            match (k.is_empty(), v.is_empty()) {
                (true, true) => {}
                (true, false) => return Err("A value has no name.".into()),
                _ => drop(pairs.insert(k, v)),
            }
        }
        let (env, headers) = if f.local { (pairs, BTreeMap::new()) } else { (BTreeMap::new(), pairs) };
        let projects = if f.this_project { self.store.read(cx).selected_category.into_iter().collect() } else { Vec::new() };
        Ok(McpServer { name, transport, env, headers, projects, enabled: true, trust: f.trust, sandbox: f.sandbox })
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        match self.server(cx) {
            Ok(server) => self.send(String::new(), Request::McpAdd { server }, true, cx),
            Err(e) => {
                self.note = Some(e.into());
                cx.notify();
            }
        }
    }

    // ── drawing ──

    fn card(&self, s: &McpServerStatus, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let name = s.name.clone();
        let busy = self.busy.contains(&name);
        let open = self.open.contains(&name);
        let (state, color): (String, _) = match &s.state {
            McpState::Off => ("Off".into(), c.text_muted),
            McpState::Connecting => ("Connecting…".into(), c.warning),
            McpState::Ready => (format!("Ready · {} tools", s.tools.len()), c.success),
            McpState::Failed { .. } => ("Did not connect".into(), c.warning),
        };
        let target = match &s.transport {
            McpTransport::Stdio { command, args } => std::iter::once(command).chain(args).cloned().collect::<Vec<_>>().join(" "),
            McpTransport::Http { url } => url.clone(),
        };
        let selector = |what: &str| {
            let v = format!("mcp:{what}:{name}");
            move || v.clone()
        };
        let id = |what: &str| SharedString::from(format!("mcp-{what}-{name}"));
        let switch = |what: &'static str, label: &'static str, on: bool, request: fn(String, bool) -> Request| {
            let who = name.clone();
            line().gap(px(8.)).child(div().text_size(t.metrics.text_sm).child(label)).child(
                div().debug_selector(selector(what)).child(
                    Switch::new(id(what), on)
                        .aria_label(format!("{name}: {label}"))
                        .disabled(busy)
                        .on_change(cx.listener(move |p, on: &bool, _, cx| p.send(who.clone(), request(who.clone(), *on), false, cx))),
                ),
            )
        };
        let button = |what: &'static str, label: &'static str, icon: &'static str| {
            Button::new(id(what), label).variant(ButtonVariant::Ghost).size(ButtonSize::Sm).icon(icon).disabled(busy)
        };
        let (restart, remove, tools) = (name.clone(), name.clone(), name.clone());
        table(c)
            .child(
                stack()
                    .debug_selector(selector("server"))
                    .gap(px(8.))
                    .p(px(ROW_INSET))
                    .child(
                        line()
                            .flex_wrap()
                            .gap(px(12.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                            .child(div().debug_selector(selector("state")).text_size(t.metrics.text_sm).text_color(color).child(if busy { "Working…".into() } else { state }))
                            .child(div().flex_1())
                            .child(switch("on", "On", s.enabled, |name, on| Request::McpSet { name, enabled: Some(on), trust: None }))
                            .child(switch("trust", "Don't ask", s.trust, |name, on| Request::McpSet { name, enabled: None, trust: Some(on) })),
                    )
                    .child(div().min_w_0().truncate().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).text_color(c.text_muted).child(target))
                    .when(!s.sandbox && matches!(s.transport, McpTransport::Stdio { .. }), |d| {
                        d.child(div().text_size(t.metrics.text_sm).text_color(c.warning).child("Runs outside the sandbox."))
                    })
                    .when(!s.projects.is_empty(), |d| {
                        let store = self.store.read(cx);
                        let names: Vec<String> = s.projects.iter().filter_map(|id| store.category(*id).map(|c| c.name.clone())).collect();
                        d.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(format!("Only for: {}", names.join(", "))))
                    })
                    .when_some(if let McpState::Failed { error } = &s.state { Some(error.clone()) } else { None }, |d, error| {
                        d.child(div().debug_selector(selector("error")).text_size(t.metrics.text_sm).text_color(c.warning).child(error))
                    })
                    .child(
                        line()
                            .flex_wrap()
                            .gap(px(8.))
                            .when(!s.tools.is_empty(), |d| {
                                d.child(div().debug_selector(selector("tools")).child(
                                    button("tools", if open { "Hide tools" } else { "Show tools" }, ic::CAPABILITY).on_click(cx.listener(move |p, _, _, cx| {
                                        if !p.open.remove(&tools) {
                                            p.open.insert(tools.clone());
                                        }
                                        cx.notify();
                                    })),
                                ))
                            })
                            .child(div().debug_selector(selector("restart")).child(
                                button("restart", "Reconnect", ic::REFRESH)
                                    .on_click(cx.listener(move |p, _, _, cx| p.send(restart.clone(), Request::McpRestart { name: restart.clone() }, false, cx))),
                            ))
                            .child(div().debug_selector(selector("remove")).child(
                                button("remove", "Remove", ic::TRASH)
                                    .on_click(cx.listener(move |p, _, _, cx| p.send(remove.clone(), Request::McpRemove { name: remove.clone() }, false, cx))),
                            )),
                    ),
            )
            .when(open, |card| {
                card.children(s.tools.iter().map(|tool| {
                    stack()
                        .gap(px(2.))
                        .py(px(8.))
                        .px(px(ROW_INSET))
                        .border_t_1()
                        .border_color(c.border)
                        .child(
                            line()
                                .gap(px(8.))
                                .child(div().min_w_0().truncate().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).child(tool.name.clone()))
                                .when(tool.read_only, |d| d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_muted).child("only reads"))),
                        )
                        .child(div().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(tool.description.lines().next().unwrap_or("").to_string()))
                }))
            })
    }

    fn form_card(&self, f: &Form, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let busy = self.busy.contains("");
        let field = |label: &'static str, selector: &'static str, input: &Entity<TextInput>| {
            stack()
                .gap(px(4.))
                .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(label))
                .child(div().debug_selector(move || selector.into()).child(input.clone()))
        };
        let toggle = |selector: &'static str, label: &'static str, on: bool, set: fn(&mut Form, bool)| {
            line()
                .gap(px(8.))
                .child(div().debug_selector(move || selector.into()).child(Switch::new(selector, on).aria_label(label).on_change(cx.listener(
                    move |p, on: &bool, _, cx| {
                        if let Some(f) = &mut p.form {
                            set(f, *on);
                        }
                        cx.notify();
                    },
                ))))
                .child(div().flex_1().min_w_0().text_size(t.metrics.text_sm).child(label))
        };
        let kind = Tabs::new("mcp-kind")
            .label("Where the server is")
            .variant(TabsVariant::Segmented)
            .item(TabItem::new("A program here"))
            .item(TabItem::new("At an address"))
            .selected(usize::from(!f.local))
            .on_select(cx.listener(|p, ix: &usize, w, cx| p.set_local(*ix == 0, w, cx)));
        table(c).child(
            stack()
                .debug_selector(|| "mcp:form".into())
                .gap(px(12.))
                .p(px(ROW_INSET))
                .child(line().debug_selector(|| "mcp:kind".into()).child(kind))
                .child(field("Name", "mcp:name", &f.name))
                .child(field(if f.local { "Command" } else { "Address" }, "mcp:target", &f.target))
                .child(
                    div()
                        .text_size(t.metrics.text_sm)
                        .text_color(c.text_muted)
                        .child(if f.local { "Variables it needs (values are hidden and never shown again)" } else { "Headers it needs (values are hidden and never shown again)" }),
                )
                .children(f.pairs.iter().map(|p| {
                    line().gap(px(8.)).child(div().flex_1().min_w_0().child(p.name.clone())).child(div().flex_1().min_w_0().child(p.value.clone()))
                }))
                .child(line().child(
                    Button::new("mcp-more", if f.local { "Another variable" } else { "Another header" })
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .icon(ic::PLUS)
                        .on_click(cx.listener(|p, _, w, cx| {
                            let Some(local) = p.form.as_ref().map(|f| f.local) else { return };
                            let pair = Self::pair(local, w, cx);
                            if let Some(f) = &mut p.form {
                                f.pairs.push(pair);
                            }
                            cx.notify();
                        })),
                ))
                .when(self.store.read(cx).selected_category.is_some(), |d| {
                    d.child(toggle("mcp:this-project", "Only for the open project", f.this_project, |f, on| f.this_project = on))
                })
                .child(toggle("mcp:form-trust", "Don't ask before its tools change something", f.trust, |f, on| f.trust = on))
                .when(f.local, |d| d.child(toggle("mcp:form-sandbox", "Keep it in the sandbox (it can't see your files)", f.sandbox, |f, on| f.sandbox = on)))
                .child(
                    line()
                        .gap(px(8.))
                        .child(div().flex_1())
                        .child(div().debug_selector(|| "mcp:cancel".into()).child(
                            Button::new("mcp-cancel", "Cancel").variant(ButtonVariant::Ghost).size(ButtonSize::Sm).disabled(busy).on_click(cx.listener(|p, _, _, cx| {
                                p.form = None;
                                p.note = None;
                                cx.notify();
                            })),
                        ))
                        .child(div().debug_selector(|| "mcp:save".into()).child(
                            Button::primary("mcp-save", if busy { "Connecting…" } else { "Add and connect" })
                                .size(ButtonSize::Sm)
                                .icon(ic::PLUG)
                                .disabled(busy)
                                .on_click(cx.listener(|p, _, _, cx| p.add(cx))),
                        )),
                ),
        )
    }
}

impl Render for McpPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let page = stack().w_full().flex_none().gap(px(SECTION_GAP));
        if self.outdated {
            return page.child(
                div().debug_selector(|| "mcp:outdated".into()).text_color(c.warning).child("This mlcd can't connect MCP servers yet. Update mlcd to use this page."),
            );
        }
        page.when(!self.loaded && self.note.is_none(), |d| d.child(div().text_color(c.text_muted).child("Loading…")))
            .children(self.servers.iter().map(|s| self.card(s, cx)))
            .when(self.loaded && self.servers.is_empty() && self.form.is_none(), |d| {
                d.child(div().debug_selector(|| "mcp:empty".into()).text_color(c.text_muted).child("No servers yet."))
            })
            .map(|d| match &self.form {
                Some(f) => d.child(self.form_card(f, cx)),
                None => d.child(line().child(div().debug_selector(|| "mcp:add".into()).child(
                    Button::new("mcp-add", "Add a server")
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .icon(ic::PLUS)
                        .disabled(!self.loaded)
                        .on_click(cx.listener(|p, _, w, cx| p.open_form(w, cx))),
                ))),
            })
            .when_some(self.note.clone(), |d, note| {
                d.child(
                    line()
                        .id("mcp-note")
                        .debug_selector(|| "mcp:note".into())
                        .role(Role::Alert)
                        .aria_label(note.clone())
                        .gap(px(8.))
                        .text_size(t.metrics.text_sm)
                        .text_color(c.warning)
                        .child(glyph(ic::WARNING))
                        .child(div().flex_1().min_w_0().child(note)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_splits_into_words() {
        assert_eq!(words(r#"npx -y  pkg "a b" ''"#).unwrap(), ["npx", "-y", "pkg", "a b", ""]);
        assert_eq!(words("  ").unwrap(), Vec::<String>::new());
        assert!(words("say \"no").is_err());
    }
}
