//! Binding pass: [`WidgetDoc`] + snapshot → [`RNode`] tree with every
//! template, condition, list and action already resolved. Rendering then only
//! maps `RNode`s to GPUI elements; this tree is what the widget memoizes.

use serde_json::Value;

use crate::action::{Action, resolve_action};
use crate::ast::{Align, Justify, Len, Node, NodeKind, Style, TextSize, Variant, Weight, WidgetDoc};
use crate::bind::{Scope, Template, truthy, value_text};

/// Items rendered per `list` at most (the rest is summarized).
pub const MAX_LIST_ITEMS: usize = 500;
/// Nodes rendered per widget at most.
pub const MAX_NODES: usize = 5000;

/// Resolved presentation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RStyle {
    /// Where the node stands in the file, and for which item of the lists around it (`"2.0.1"`; the widget itself is
    /// `"root"`): what its element id is made of. Set for the nodes that keep something between two renders: a box
    /// that scrolls (its position) and anything with a tooltip. It does not depend on how many nodes the data
    /// produces before it, so a widget that shows one agent more is still scrolled to where the reader left it.
    pub key: Option<String>,
    pub gap: Option<Len>,
    pub padding: Option<Len>,
    pub grow: bool,
    pub color: Option<String>,
    pub bg: Option<String>,
    pub border: Option<String>,
    pub rounded: bool,
    pub size: Option<TextSize>,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub align: Option<Align>,
    pub justify: Option<Justify>,
    pub wrap: bool,
    pub scroll: bool,
    pub weight: Option<Weight>,
    pub mono: bool,
    pub truncate: bool,
    pub tooltip: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RNode {
    Col { style: RStyle, children: Vec<RNode> },
    Row { style: RStyle, children: Vec<RNode> },
    Text { style: RStyle, text: String },
    Badge { style: RStyle, text: String },
    Dot { style: RStyle, color: Option<String> },
    /// `id` is unique within the widget (resolution order); `action` is the
    /// bound action or the reason the button is disabled.
    Button { id: usize, style: RStyle, label: String, variant: Variant, action: Result<Action, String> },
    Divider { style: RStyle },
    Spacer { style: RStyle },
}

/// A resolved widget: title plus root column.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub title: Option<String>,
    pub root: RNode,
    /// Set when [`MAX_NODES`] was hit.
    pub truncated: bool,
}

struct Ctx {
    buttons: usize,
    nodes: usize,
    truncated: bool,
    /// The way from the root of the file to the node being resolved (see [`RStyle::key`]).
    path: Vec<usize>,
}

impl Ctx {
    fn key(&self) -> String {
        if self.path.is_empty() {
            return "root".into();
        }
        self.path.iter().map(usize::to_string).collect::<Vec<_>>().join(".")
    }
}

fn opt(t: &Option<Template>, scope: &Scope<'_>) -> Option<String> {
    t.as_ref().map(|t| t.render(scope)).filter(|s| !s.is_empty())
}

fn style(s: &Style, scope: &Scope<'_>, cx: &Ctx) -> RStyle {
    let tooltip = opt(&s.tooltip, scope);
    RStyle {
        key: (s.scroll || tooltip.is_some()).then(|| cx.key()),
        gap: s.gap,
        padding: s.padding,
        grow: s.grow,
        color: opt(&s.color, scope),
        bg: opt(&s.bg, scope),
        border: opt(&s.border, scope),
        rounded: s.rounded,
        size: s.size,
        width: s.width,
        height: s.height,
        align: s.align,
        justify: s.justify,
        wrap: s.wrap,
        scroll: s.scroll,
        weight: s.weight,
        mono: s.mono,
        truncate: s.truncate,
        tooltip,
    }
}

/// Resolve `doc` against `snapshot`.
pub fn resolve(doc: &WidgetDoc, snapshot: &Value) -> Resolved {
    let scope = Scope::new(snapshot);
    let mut cx = Ctx { buttons: 0, nodes: 0, truncated: false, path: Vec::new() };
    let mut children = Vec::new();
    resolve_nodes(&doc.body, &scope, &mut cx, &mut children);
    let title = doc.title.as_ref().map(|t| t.render(&scope)).filter(|t| !t.trim().is_empty());
    // The root column fills the widget (so `scroll` has a bounded height).
    let root_style = RStyle { grow: true, ..style(&doc.style, &scope, &cx) };
    Resolved { title, root: RNode::Col { style: root_style, children }, truncated: cx.truncated }
}

fn resolve_nodes(nodes: &[Node], scope: &Scope<'_>, cx: &mut Ctx, out: &mut Vec<RNode>) {
    for (ix, n) in nodes.iter().enumerate() {
        cx.path.push(ix);
        resolve_node(n, scope, cx, out);
        cx.path.pop();
    }
}

fn resolve_node(n: &Node, scope: &Scope<'_>, cx: &mut Ctx, out: &mut Vec<RNode>) {
    if cx.nodes >= MAX_NODES {
        cx.truncated = true;
        return;
    }
    match &n.kind {
        NodeKind::List { bind, alias, limit, empty, children } => {
            let items: Vec<&Value> = match scope.get_ref(bind) {
                Value::Array(a) => a.iter().collect(),
                Value::Object(m) => m.values().collect(),
                Value::Null => Vec::new(),
                other => vec![other],
            };
            if items.is_empty() {
                if let Some(e) = empty {
                    cx.nodes += 1;
                    out.push(RNode::Text { style: RStyle { color: Some("faint".into()), ..RStyle::default() }, text: e.render(scope) });
                }
                return;
            }
            let cap = limit.unwrap_or(MAX_LIST_ITEMS).min(MAX_LIST_ITEMS);
            for (i, item) in items.iter().take(cap).enumerate() {
                let inner = scope.push(item, i, alias.as_deref());
                cx.path.push(i);
                resolve_nodes(children, &inner, cx, out);
                cx.path.pop();
                if cx.truncated {
                    return;
                }
            }
            if items.len() > cap && limit.is_none() {
                cx.nodes += 1;
                out.push(RNode::Text {
                    style: RStyle { color: Some("faint".into()), size: Some(TextSize::Xs), ..RStyle::default() },
                    text: format!("… {} more", items.len() - cap),
                });
            }
        }
        NodeKind::If { cond, then, otherwise } => {
            let v = scope.get(&cond.path);
            let text = value_text(&v);
            let mut ok = match (&cond.eq, &cond.ne) {
                (None, None) => truthy(&v),
                (eq, ne) => {
                    eq.as_ref().is_none_or(|e| text == e.render(scope)) && ne.as_ref().is_none_or(|e| text != e.render(scope))
                }
            };
            if cond.negate {
                ok = !ok;
            }
            // The two branches are different nodes, also where both begin with the same kind of box.
            cx.path.push(usize::from(!ok));
            resolve_nodes(if ok { then } else { otherwise }, scope, cx, out);
            cx.path.pop();
        }
        kind => {
            cx.nodes += 1;
            let st = style(&n.style, scope, cx);
            let node = match kind {
                NodeKind::Col(kids) | NodeKind::Row(kids) => {
                    let mut children = Vec::new();
                    resolve_nodes(kids, scope, cx, &mut children);
                    if matches!(kind, NodeKind::Col(_)) {
                        RNode::Col { style: st, children }
                    } else {
                        RNode::Row { style: st, children }
                    }
                }
                NodeKind::Text(t) => RNode::Text { style: st, text: t.render(scope) },
                NodeKind::Badge(t) => RNode::Badge { style: st, text: t.render(scope) },
                NodeKind::Dot(c) => RNode::Dot { style: st, color: c.as_ref().map(|c| c.render(scope)).filter(|c| !c.is_empty()) },
                NodeKind::Button { label, action, variant } => {
                    let id = cx.buttons;
                    cx.buttons += 1;
                    let action = match action {
                        Some(spec) => resolve_action(spec, scope).map_err(|e| format!("line {}: {e}", n.line)),
                        None => Err("this button has no on-click".into()),
                    };
                    RNode::Button { id, style: st, label: label.render(scope), variant: *variant, action }
                }
                NodeKind::Divider => RNode::Divider { style: st },
                NodeKind::Spacer => RNode::Spacer { style: st },
                // Handled by the arms above.
                NodeKind::List { .. } | NodeKind::If { .. } => return,
            };
            out.push(node);
        }
    }
}
