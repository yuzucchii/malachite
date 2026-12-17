//! The widget AST and its parser (KDL v2 text → [`WidgetDoc`]).
//!
//! Parsing is strict: unknown nodes, unknown properties, bad values and
//! malformed templates are errors that name the line, so an agent gets a
//! precise message instead of a silently half-working widget. The only
//! non-fatal problems are action errors (unknown action, wrong argument
//! count): those render as a disabled button that explains itself.

use std::fmt;

use kdl::{KdlDocument, KdlNode, KdlValue};

use crate::action::{ActionSpec, parse_action};
use crate::bind::{Path, Template};

/// Maximum nesting depth of a widget file.
pub const MAX_DEPTH: usize = 32;

/// A parse error with a 1-based line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, col {}: {}", self.line, self.col, self.message)
    }
}

impl std::error::Error for ParseError {}

/// A parsed widget file.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetDoc {
    /// Tab title (may be a template). `None` → the file stem.
    pub title: Option<Template>,
    /// Glyph before the title.
    pub icon: Option<String>,
    /// Style of the implicit root column.
    pub style: Style,
    pub body: Vec<Node>,
}

/// One node of the widget tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// 1-based source line (for runtime messages).
    pub line: usize,
    pub style: Style,
    pub kind: NodeKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NodeKind {
    Col(Vec<Node>),
    Row(Vec<Node>),
    Text(Template),
    Badge(Template),
    /// A status dot; `color` may be a template resolving to a token or a state name.
    Dot(Option<Template>),
    Button { label: Template, action: Option<ActionSpec>, variant: Variant },
    /// Repeats `children` once per item of the bound array, inline in the parent.
    List { bind: Path, alias: Option<String>, limit: Option<usize>, empty: Option<Template>, children: Vec<Node> },
    /// Renders `then` when the condition holds, `otherwise` (`else { … }`) when not.
    If { cond: Cond, then: Vec<Node>, otherwise: Vec<Node> },
    Divider,
    Spacer,
}

/// Button look (maps to `mlc_ui_kit::ButtonVariant`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Variant {
    Primary,
    #[default]
    Subtle,
    Ghost,
    Danger,
    Outline,
}

/// `if` condition: `bind="p"` (truthy) or `not="p"` (falsy), optionally
/// compared with `eq="v"` / `ne="v"`.
#[derive(Clone, Debug, PartialEq)]
pub struct Cond {
    pub path: Path,
    pub negate: bool,
    pub eq: Option<Template>,
    pub ne: Option<Template>,
}

/// Length in px or a theme step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Len {
    Px(f32),
    Xs,
    Sm,
    Md,
    Lg,
}

/// Text size: a theme step or px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextSize {
    Xs,
    Sm,
    Base,
    Lg,
    Xl,
    Px(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Start,
    Center,
    End,
    Stretch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Justify {
    Start,
    Center,
    End,
    Between,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    Normal,
    Medium,
    Semibold,
    Bold,
}

/// Presentation props shared by nodes (each node kind accepts a subset).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub gap: Option<Len>,
    pub padding: Option<Len>,
    pub grow: bool,
    /// Text color (a color template).
    pub color: Option<Template>,
    /// Background color.
    pub bg: Option<Template>,
    /// Border color (draws a 1px border).
    pub border: Option<Template>,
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
    pub tooltip: Option<Template>,
}

/// Theme color tokens usable in `color`, `bg`, `border`.
pub const COLOR_TOKENS: &[&str] = &[
    "text", "muted", "faint", "accent", "accent-text", "accent-subtle", "success", "warning", "danger", "info", "background",
    "surface", "elevated", "sidebar", "border", "border-strong", "selected", "hover", "code", "idle", "busy", "waiting",
    "error",
];

/// State names that also work as colors (handy with `dot color="{status}"`).
pub const STATE_COLORS: &[&str] = &[
    "thinking", "running_tool", "awaiting_permission", "failed", "stopped", "finished", "running", "deprioritized",
    "overdue", "terminating", "exited", "online", "offline", "connected", "disconnected", "connecting", "good", "bad",
    "candidate",
];

/// Whether `s` is a color the renderer understands (token, state name or `#rrggbb`).
pub fn is_known_color(s: &str) -> bool {
    COLOR_TOKENS.contains(&s.replace('_', "-").as_str()) || STATE_COLORS.contains(&s) || parse_hex(s).is_some()
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa` → 0xRRGGBBAA.
pub fn parse_hex(s: &str) -> Option<u32> {
    let h = s.strip_prefix('#')?;
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match h.len() {
        3 => {
            let v = u32::from_str_radix(h, 16).ok()?;
            let (r, g, b) = ((v >> 8) & 0xf, (v >> 4) & 0xf, v & 0xf);
            Some((r * 17) << 24 | (g * 17) << 16 | (b * 17) << 8 | 0xff)
        }
        6 => Some(u32::from_str_radix(h, 16).ok()? << 8 | 0xff),
        8 => u32::from_str_radix(h, 16).ok(),
        _ => None,
    }
}

// ───────────────────────────── parsing ─────────────────────────────

/// Line and column (1-based) of byte offset `off` in `src`.
pub fn line_col(src: &str, off: usize) -> (usize, usize) {
    let off = off.min(src.len());
    let before = &src.as_bytes()[..off];
    let line = before.iter().filter(|b| **b == b'\n').count() + 1;
    let line_start = before.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
    let col = String::from_utf8_lossy(&before[line_start..]).chars().count() + 1;
    (line, col)
}

struct P<'a> {
    src: &'a str,
}

impl P<'_> {
    fn err(&self, node: &KdlNode, msg: impl Into<String>) -> ParseError {
        let (line, col) = line_col(self.src, node.span().offset());
        ParseError { line, col, message: msg.into() }
    }

    fn line(&self, node: &KdlNode) -> usize { line_col(self.src, node.span().offset()).0 }
}

/// Parse a widget file.
pub fn parse_widget(src: &str) -> Result<WidgetDoc, ParseError> {
    let doc = KdlDocument::parse_v2(src).map_err(|e| kdl_error(src, &e))?;
    let p = P { src };
    let nodes = doc.nodes();
    if let Some(w) = nodes.iter().find(|n| n.name().value() == "widget") {
        if nodes.len() != 1 {
            return Err(p.err(w, "a `widget` node must be the only top-level node"));
        }
        let props = Props::of(&p, w, &["title", "icon", "gap", "padding", "scroll", "bg", "color"])?;
        if props.args.len() > 1 {
            return Err(p.err(w, "`widget` takes at most one argument (the title)"));
        }
        let title = match (props.args.first().copied(), props.get("title")) {
            (Some(_), Some(_)) => return Err(p.err(w, "give the title either as argument or as title=, not both")),
            (Some(v), None) | (None, Some(v)) => Some(props.template(v)?),
            (None, None) => None,
        };
        let icon = props.get("icon").map(|v| props.string(v)).transpose()?;
        let mut style = Style { scroll: true, ..Style::default() };
        props.apply_style(&mut style)?;
        let body = match w.children() {
            Some(d) => parse_nodes(&p, d, 1)?,
            None => Vec::new(),
        };
        Ok(WidgetDoc { title, icon, style, body })
    } else {
        let body = parse_nodes(&p, &doc, 0)?;
        Ok(WidgetDoc { title: None, icon: None, style: Style { scroll: true, ..Style::default() }, body })
    }
}

fn kdl_error(src: &str, e: &kdl::KdlError) -> ParseError {
    let Some(d) = e.diagnostics.first() else {
        return ParseError { line: 1, col: 1, message: "invalid KDL".into() };
    };
    let (line, col) = line_col(src, d.span.offset());
    let mut message = d.message.clone().unwrap_or_else(|| "invalid KDL".into());
    if let Some(help) = &d.help {
        message.push_str(&format!(". {help}"));
    }
    let line_text = src.lines().nth(line - 1).unwrap_or("");
    if line_text.contains("=true") || line_text.contains("=false") || line_text.contains("=null") {
        message.push_str(". Note: KDL v2 writes booleans as #true / #false and null as #null");
    }
    if e.diagnostics.len() > 1 {
        message.push_str(&format!(" (+{} more)", e.diagnostics.len() - 1));
    }
    ParseError { line, col, message }
}

const NODE_NAMES: &str = "col, row, text, badge, dot, button, list, if, divider, spacer";
const BOX_PROPS: &[&str] = &[
    "gap", "padding", "grow", "color", "bg", "border", "rounded", "size", "width", "height", "align", "justify", "wrap",
    "scroll", "tooltip",
];
const TEXT_PROPS: &[&str] =
    &["value", "bind", "color", "bg", "size", "weight", "mono", "truncate", "grow", "padding", "width", "tooltip"];

fn parse_nodes(p: &P<'_>, doc: &KdlDocument, depth: usize) -> Result<Vec<Node>, ParseError> {
    doc.nodes().iter().map(|n| parse_node(p, n, depth)).collect()
}

fn children(p: &P<'_>, node: &KdlNode, depth: usize) -> Result<Vec<Node>, ParseError> {
    if depth >= MAX_DEPTH {
        return Err(p.err(node, format!("nesting deeper than {MAX_DEPTH} levels")));
    }
    match node.children() {
        Some(d) => parse_nodes(p, d, depth + 1),
        None => Ok(Vec::new()),
    }
}

fn no_children(p: &P<'_>, node: &KdlNode) -> Result<(), ParseError> {
    match node.children() {
        Some(d) if !d.nodes().is_empty() => Err(p.err(node, format!("`{}` cannot have children", node.name().value()))),
        _ => Ok(()),
    }
}

fn parse_node(p: &P<'_>, node: &KdlNode, depth: usize) -> Result<Node, ParseError> {
    let name = node.name().value();
    let line = p.line(node);
    let mut style = Style::default();
    let kind = match name {
        "col" | "row" => {
            let props = Props::of(p, node, BOX_PROPS)?;
            props.no_args()?;
            props.apply_style(&mut style)?;
            let kids = children(p, node, depth)?;
            if name == "col" { NodeKind::Col(kids) } else { NodeKind::Row(kids) }
        }
        "text" | "badge" => {
            let allowed: &[&str] = if name == "text" { TEXT_PROPS } else { &["value", "bind", "color", "tooltip"] };
            let props = Props::of(p, node, allowed)?;
            no_children(p, node)?;
            props.apply_style(&mut style)?;
            let content = props.content(&["value"])?.unwrap_or_else(|| Template::literal(""));
            if name == "text" { NodeKind::Text(content) } else { NodeKind::Badge(content) }
        }
        "dot" => {
            let props = Props::of(p, node, &["color", "bind", "size", "tooltip"])?;
            no_children(p, node)?;
            props.no_args()?;
            // `color` here is the dot's own color, not a text color.
            let color = match (props.get("color"), props.get("bind")) {
                (Some(_), Some(_)) => return Err(p.err(node, "give `dot` either color= or bind=, not both")),
                (Some(v), None) => Some(props.color(v)?),
                (None, Some(v)) => Some(Template::bind(props.path(v)?)),
                (None, None) => None,
            };
            if let Some(v) = props.get("size") {
                style.width = Some(props.number(v)? as f32);
            }
            if let Some(v) = props.get("tooltip") {
                style.tooltip = Some(props.template(v)?);
            }
            NodeKind::Dot(color)
        }
        "button" => {
            let props = Props::of(p, node, &["label", "bind", "on-click", "variant", "tooltip", "grow", "width"])?;
            no_children(p, node)?;
            props.apply_style(&mut style)?;
            let label = props.content(&["label"])?.unwrap_or_else(|| Template::literal("Button"));
            let action = props.get("on-click").map(|v| props.string(v)).transpose()?.map(|s| parse_action(&s));
            let variant = match props.get("variant").map(|v| props.string(v)).transpose()?.as_deref() {
                None => Variant::default(),
                Some("primary") => Variant::Primary,
                Some("subtle") => Variant::Subtle,
                Some("ghost") => Variant::Ghost,
                Some("danger") => Variant::Danger,
                Some("outline") => Variant::Outline,
                Some(other) => {
                    return Err(p.err(
                        node,
                        format!("unknown variant `{other}` (use primary, subtle, ghost, danger or outline)"),
                    ));
                }
            };
            NodeKind::Button { label, action, variant }
        }
        "list" => {
            let props = Props::of(p, node, &["bind", "as", "limit", "empty"])?;
            let bind = match (props.args.first().copied(), props.get("bind")) {
                (Some(v), None) | (None, Some(v)) => props.path(v)?,
                (Some(_), Some(_)) => return Err(p.err(node, "give the list path either as argument or as bind=")),
                (None, None) => return Err(p.err(node, "`list` needs bind=\"path\" (an array in the snapshot)")),
            };
            if props.args.len() > 1 {
                return Err(p.err(node, "`list` takes at most one argument"));
            }
            let alias = props.get("as").map(|v| props.string(v)).transpose()?;
            if let Some(a) = &alias
                && (a.is_empty() || !a.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || a.starts_with('$'))
            {
                return Err(p.err(node, format!("`as` must be a plain name (letters, digits, _), got `{a}`")));
            }
            let limit = props.get("limit").map(|v| props.number(v)).transpose()?.map(|n| n.max(0.0) as usize);
            let empty = props.get("empty").map(|v| props.template(v)).transpose()?;
            NodeKind::List { bind, alias, limit, empty, children: children(p, node, depth)? }
        }
        "if" => {
            let props = Props::of(p, node, &["bind", "not", "eq", "ne"])?;
            props.no_args()?;
            let (path, negate) = match (props.get("bind"), props.get("not")) {
                (Some(v), None) => (props.path(v)?, false),
                (None, Some(v)) => (props.path(v)?, true),
                _ => return Err(p.err(node, "`if` needs exactly one of bind=\"path\" or not=\"path\"")),
            };
            let eq = props.get("eq").map(|v| props.template(v)).transpose()?;
            let ne = props.get("ne").map(|v| props.template(v)).transpose()?;
            let mut then = Vec::new();
            let mut otherwise = Vec::new();
            if depth >= MAX_DEPTH {
                return Err(p.err(node, format!("nesting deeper than {MAX_DEPTH} levels")));
            }
            if let Some(d) = node.children() {
                let kids = d.nodes();
                for (i, k) in kids.iter().enumerate() {
                    if k.name().value() == "else" {
                        if i + 1 != kids.len() {
                            return Err(p.err(k, "`else` must be the last child of `if`"));
                        }
                        let props = Props::of(p, k, &[])?;
                        props.no_args()?;
                        otherwise = children(p, k, depth + 1)?;
                    } else {
                        then.push(parse_node(p, k, depth + 1)?);
                    }
                }
            }
            NodeKind::If { cond: Cond { path, negate, eq, ne }, then, otherwise }
        }
        "divider" => {
            let props = Props::of(p, node, &["color"])?;
            props.no_args()?;
            no_children(p, node)?;
            props.apply_style(&mut style)?;
            NodeKind::Divider
        }
        "spacer" => {
            let props = Props::of(p, node, &["size"])?;
            props.no_args()?;
            no_children(p, node)?;
            if let Some(v) = props.get("size") {
                style.width = Some(props.number(v)? as f32);
            } else {
                style.grow = true;
            }
            NodeKind::Spacer
        }
        "else" => return Err(p.err(node, "`else` is only allowed as the last child of `if`")),
        "widget" => return Err(p.err(node, "`widget` is only allowed as the single top-level node")),
        other => return Err(p.err(node, format!("unknown node `{other}` (known: {NODE_NAMES})"))),
    };
    Ok(Node { line, style, kind })
}

/// Arguments and properties of one node, with typed accessors.
struct Props<'a> {
    p: &'a P<'a>,
    node: &'a KdlNode,
    args: Vec<&'a KdlValue>,
    props: Vec<(&'a str, &'a KdlValue)>,
}

impl<'a> Props<'a> {
    fn of(p: &'a P<'a>, node: &'a KdlNode, allowed: &[&str]) -> Result<Self, ParseError> {
        let mut args = Vec::new();
        let mut props: Vec<(&str, &KdlValue)> = Vec::new();
        for e in node.entries() {
            match e.name() {
                None => args.push(e.value()),
                Some(k) => {
                    let k = k.value();
                    if !allowed.contains(&k) {
                        let known = if allowed.is_empty() { "none".to_string() } else { allowed.join(", ") };
                        return Err(p.err(
                            node,
                            format!("unknown property `{k}` on `{}` (known: {known})", node.name().value()),
                        ));
                    }
                    if props.iter().any(|(n, _)| *n == k) {
                        return Err(p.err(node, format!("property `{k}` given twice")));
                    }
                    props.push((k, e.value()));
                }
            }
        }
        Ok(Self { p, node, args, props })
    }

    fn err(&self, msg: impl Into<String>) -> ParseError { self.p.err(self.node, msg) }

    fn get(&self, k: &str) -> Option<&'a KdlValue> { self.props.iter().find(|(n, _)| *n == k).map(|(_, v)| *v) }

    fn no_args(&self) -> Result<(), ParseError> {
        if self.args.is_empty() {
            Ok(())
        } else {
            Err(self.err(format!("`{}` takes no arguments (use properties)", self.node.name().value())))
        }
    }

    fn string(&self, v: &KdlValue) -> Result<String, ParseError> {
        match v {
            KdlValue::String(s) => Ok(s.clone()),
            KdlValue::Integer(i) => Ok(i.to_string()),
            KdlValue::Float(f) => Ok(f.to_string()),
            KdlValue::Bool(b) => Ok(b.to_string()),
            KdlValue::Null => Err(self.err("expected a string, got #null")),
        }
    }

    fn template(&self, v: &KdlValue) -> Result<Template, ParseError> {
        let s = self.string(v)?;
        Template::parse(&s).map_err(|e| self.err(format!("in \"{s}\": {e}")))
    }

    fn path(&self, v: &KdlValue) -> Result<Path, ParseError> {
        let s = self.string(v)?;
        Path::parse(&s).map_err(|e| self.err(format!("in \"{s}\": {e}")))
    }

    fn number(&self, v: &KdlValue) -> Result<f64, ParseError> {
        match v {
            KdlValue::Integer(i) => Ok(*i as f64),
            KdlValue::Float(f) if f.is_finite() => Ok(*f),
            KdlValue::String(s) => {
                s.trim().trim_end_matches("px").parse::<f64>().map_err(|_| self.err(format!("expected a number, got \"{s}\"")))
            }
            other => Err(self.err(format!("expected a number, got {other}"))),
        }
    }

    fn flag(&self, k: &str) -> Result<bool, ParseError> {
        match self.get(k) {
            None => Ok(false),
            Some(KdlValue::Bool(b)) => Ok(*b),
            Some(KdlValue::String(s)) if s == "true" => Ok(true),
            Some(KdlValue::String(s)) if s == "false" => Ok(false),
            Some(other) => Err(self.err(format!("`{k}` expects #true or #false, got {other}"))),
        }
    }

    fn color(&self, v: &KdlValue) -> Result<Template, ParseError> {
        let t = self.template(v)?;
        if let Some(lit) = t.as_literal()
            && !is_known_color(lit)
        {
            return Err(self.err(format!(
                "unknown color `{lit}` (theme tokens: {}; or #rrggbb; or a template like \"{{status}}\")",
                COLOR_TOKENS.join(", ")
            )));
        }
        Ok(t)
    }

    fn len(&self, v: &KdlValue) -> Result<Len, ParseError> {
        if let KdlValue::String(s) = v {
            match s.as_str() {
                "xs" => return Ok(Len::Xs),
                "sm" => return Ok(Len::Sm),
                "md" => return Ok(Len::Md),
                "lg" => return Ok(Len::Lg),
                _ => {}
            }
        }
        let n = self.number(v).map_err(|_| self.err(format!("expected px or xs/sm/md/lg, got {v}")))?;
        Ok(Len::Px(n.clamp(0.0, 512.0) as f32))
    }

    /// Text content: first argument, a named literal prop (`value`/`label`),
    /// or `bind="path"`. At most one of them.
    fn content(&self, named: &[&str]) -> Result<Option<Template>, ParseError> {
        let mut found: Vec<Template> = Vec::new();
        if self.args.len() > 1 {
            return Err(self.err(format!("`{}` takes at most one argument", self.node.name().value())));
        }
        if let Some(v) = self.args.first() {
            found.push(self.template(v)?);
        }
        for n in named {
            if let Some(v) = self.get(n) {
                found.push(self.template(v)?);
            }
        }
        if let Some(v) = self.get("bind") {
            found.push(Template::bind(self.path(v)?));
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            _ => Err(self.err("give the content once: as argument, as a property, or as bind=")),
        }
    }

    fn apply_style(&self, s: &mut Style) -> Result<(), ParseError> {
        for (k, v) in &self.props {
            match *k {
                "gap" => s.gap = Some(self.len(v)?),
                "padding" => s.padding = Some(self.len(v)?),
                "grow" => s.grow = self.flag(k)?,
                "color" => s.color = Some(self.color(v)?),
                "bg" => s.bg = Some(self.color(v)?),
                "border" => s.border = Some(self.color(v)?),
                "rounded" => s.rounded = self.flag(k)?,
                "wrap" => s.wrap = self.flag(k)?,
                "scroll" => s.scroll = self.flag(k)?,
                "mono" => s.mono = self.flag(k)?,
                "truncate" => s.truncate = self.flag(k)?,
                "width" => s.width = Some(self.number(v)?.clamp(0.0, 4096.0) as f32),
                "height" => s.height = Some(self.number(v)?.clamp(0.0, 4096.0) as f32),
                "tooltip" => s.tooltip = Some(self.template(v)?),
                "size" => {
                    s.size = Some(match v {
                        KdlValue::String(t) if t == "xs" => TextSize::Xs,
                        KdlValue::String(t) if t == "sm" => TextSize::Sm,
                        KdlValue::String(t) if t == "base" || t == "md" => TextSize::Base,
                        KdlValue::String(t) if t == "lg" => TextSize::Lg,
                        KdlValue::String(t) if t == "xl" => TextSize::Xl,
                        other => TextSize::Px(
                            self.number(other)
                                .map_err(|_| self.err(format!("size expects xs/sm/base/lg/xl or px, got {other}")))?
                                .clamp(4.0, 96.0) as f32,
                        ),
                    })
                }
                "align" => {
                    s.align = Some(match self.string(v)?.as_str() {
                        "start" => Align::Start,
                        "center" => Align::Center,
                        "end" => Align::End,
                        "stretch" => Align::Stretch,
                        o => return Err(self.err(format!("align expects start/center/end/stretch, got `{o}`"))),
                    })
                }
                "justify" => {
                    s.justify = Some(match self.string(v)?.as_str() {
                        "start" => Justify::Start,
                        "center" => Justify::Center,
                        "end" => Justify::End,
                        "between" => Justify::Between,
                        o => return Err(self.err(format!("justify expects start/center/end/between, got `{o}`"))),
                    })
                }
                "weight" => {
                    s.weight = Some(match self.string(v)?.as_str() {
                        "normal" => Weight::Normal,
                        "medium" => Weight::Medium,
                        "semibold" => Weight::Semibold,
                        "bold" => Weight::Bold,
                        o => return Err(self.err(format!("weight expects normal/medium/semibold/bold, got `{o}`"))),
                    })
                }
                // Content / behaviour props handled by the node itself.
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_counts_lines_and_chars() {
        let s = "a\nbé c\n";
        assert_eq!(line_col(s, 0), (1, 1));
        assert_eq!(line_col(s, 2), (2, 1));
        assert_eq!(line_col(s, 5), (2, 3));
        assert_eq!(line_col(s, 999), (3, 1));
    }

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex("#fff"), Some(0xffffffff));
        assert_eq!(parse_hex("#102030"), Some(0x102030ff));
        assert_eq!(parse_hex("#10203040"), Some(0x10203040));
        assert_eq!(parse_hex("#12"), None);
        assert_eq!(parse_hex("red"), None);
    }
}
