//! Bindings: paths into the JSON snapshot, `{path|filter}` templates,
//! truthiness, and how values are turned into text.

use std::fmt;

use serde_json::Value;

/// Where a path starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathRoot {
    /// Innermost list item that has the first segment (or a list alias), then the snapshot root.
    Auto,
    /// `$.a.b`: the snapshot root.
    Root,
    /// `.` / `$item.a`: the innermost list item.
    Item,
    /// `$index`: the innermost list item's 0-based index.
    Index,
}

/// A dotted path, e.g. `agents.0.name`, `selection.room`, `$.budget`, `.`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    pub root: PathRoot,
    pub segs: Vec<String>,
}

impl Path {
    pub fn parse(s: &str) -> Result<Path, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("empty path".into());
        }
        if s == "." || s == "$item" {
            return Ok(Path { root: PathRoot::Item, segs: Vec::new() });
        }
        if s == "$index" {
            return Ok(Path { root: PathRoot::Index, segs: Vec::new() });
        }
        if s == "$" {
            return Ok(Path { root: PathRoot::Root, segs: Vec::new() });
        }
        let (root, rest) = if let Some(r) = s.strip_prefix("$.") {
            (PathRoot::Root, r)
        } else if let Some(r) = s.strip_prefix("$item.") {
            (PathRoot::Item, r)
        } else if let Some(r) = s.strip_prefix('.') {
            (PathRoot::Item, r)
        } else if s.starts_with('$') {
            return Err(format!("unknown variable in `{s}` (use $.path, $item, $index)"));
        } else {
            (PathRoot::Auto, s)
        };
        let mut segs = Vec::new();
        for seg in rest.split('.') {
            if seg.is_empty() {
                return Err(format!("empty segment in path `{s}`"));
            }
            if seg.chars().any(|c| c.is_whitespace() || matches!(c, '{' | '}' | '|')) {
                return Err(format!("invalid character in path segment `{seg}`"));
            }
            segs.push(seg.to_string());
        }
        Ok(Path { root, segs })
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let joined = self.segs.join(".");
        match self.root {
            PathRoot::Auto => f.write_str(&joined),
            PathRoot::Root => write!(f, "$.{joined}"),
            PathRoot::Item if joined.is_empty() => f.write_str("."),
            PathRoot::Item => write!(f, "$item.{joined}"),
            PathRoot::Index => f.write_str("$index"),
        }
    }
}

/// Value formatting applied after `|` in a template.
#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    /// Bytes → "1.5 GiB".
    Bytes,
    /// Cores → "1.5".
    Cores,
    /// Length of an array / object / string.
    Len,
    Upper,
    Lower,
    /// Round to an integer.
    Round,
    /// Fraction → percent ("0.42" → "42%").
    Pct,
    /// Milliseconds → "5m 3s".
    Dur,
    /// First 8 characters (ids).
    Short,
    /// Text used when the value is empty/null/false.
    Default(String),
    /// Compact JSON.
    Json,
}

pub const FILTERS: &str = "bytes, cores, len, upper, lower, round, pct, dur, short, default:<text>, json";

impl Filter {
    fn parse(s: &str) -> Result<Filter, String> {
        let s = s.trim();
        if let Some(arg) = s.strip_prefix("default:") {
            return Ok(Filter::Default(arg.to_string()));
        }
        Ok(match s {
            "bytes" => Filter::Bytes,
            "cores" => Filter::Cores,
            "len" => Filter::Len,
            "upper" => Filter::Upper,
            "lower" => Filter::Lower,
            "round" => Filter::Round,
            "pct" => Filter::Pct,
            "dur" => Filter::Dur,
            "short" => Filter::Short,
            "json" => Filter::Json,
            other => return Err(format!("unknown filter `{other}` (known: {FILTERS})")),
        })
    }
}

/// A piece of a template.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Lit(String),
    Expr { path: Path, filters: Vec<Filter> },
}

/// Text with `{path|filter…}` holes; `{{` / `}}` are literal braces.
#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    pub parts: Vec<Part>,
}

impl Template {
    pub fn literal(s: &str) -> Template {
        Template { parts: if s.is_empty() { Vec::new() } else { vec![Part::Lit(s.to_string())] } }
    }

    pub fn bind(path: Path) -> Template { Template { parts: vec![Part::Expr { path, filters: Vec::new() }] } }

    pub fn parse(s: &str) -> Result<Template, String> {
        let mut parts = Vec::new();
        let mut lit = String::new();
        let mut chars = s.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            match c {
                '{' if chars.peek().map(|(_, c)| *c) == Some('{') => {
                    chars.next();
                    lit.push('{');
                }
                '}' if chars.peek().map(|(_, c)| *c) == Some('}') => {
                    chars.next();
                    lit.push('}');
                }
                '}' => return Err(format!("unmatched `}}` at offset {i} (write `}}}}` for a literal brace)")),
                '{' => {
                    let mut expr = String::new();
                    let mut closed = false;
                    for (_, c) in chars.by_ref() {
                        if c == '}' {
                            closed = true;
                            break;
                        }
                        if c == '{' {
                            return Err(format!("nested `{{` in template at offset {i}"));
                        }
                        expr.push(c);
                    }
                    if !closed {
                        return Err(format!("unclosed `{{` at offset {i} (write `{{{{` for a literal brace)"));
                    }
                    if !lit.is_empty() {
                        parts.push(Part::Lit(std::mem::take(&mut lit)));
                    }
                    let mut pieces = expr.split('|');
                    let path = Path::parse(pieces.next().unwrap_or(""))?;
                    let filters = pieces.map(Filter::parse).collect::<Result<Vec<_>, _>>()?;
                    parts.push(Part::Expr { path, filters });
                }
                c => lit.push(c),
            }
        }
        if !lit.is_empty() {
            parts.push(Part::Lit(lit));
        }
        Ok(Template { parts })
    }

    /// The text if this template has no holes.
    pub fn as_literal(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [] => Some(""),
            [Part::Lit(s)] => Some(s),
            _ => None,
        }
    }

    /// The single bound expression, if the template is exactly `{path}` with no filters.
    pub fn as_single_path(&self) -> Option<&Path> {
        match self.parts.as_slice() {
            [Part::Expr { path, filters }] if filters.is_empty() => Some(path),
            _ => None,
        }
    }

    /// Render against `scope`.
    pub fn render(&self, scope: &Scope<'_>) -> String {
        let mut out = String::new();
        for p in &self.parts {
            match p {
                Part::Lit(s) => out.push_str(s),
                Part::Expr { path, filters } => {
                    let v = scope.get(path);
                    out.push_str(&apply_filters(v, filters));
                }
            }
        }
        out
    }
}

/// One level of list iteration.
#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    pub item: &'a Value,
    pub index: usize,
    pub alias: Option<&'a str>,
}

/// Binding scope: the snapshot root plus the stack of enclosing list items.
#[derive(Clone, Debug)]
pub struct Scope<'a> {
    pub root: &'a Value,
    pub frames: Vec<Frame<'a>>,
}

static NULL: Value = Value::Null;

/// Result of walking a path: a borrowed value, or a computed `len`.
enum Got<'a> {
    Ref(&'a Value),
    Len(usize),
}

impl<'a> Got<'a> {
    fn owned(self) -> Value {
        match self {
            Got::Ref(v) => v.clone(),
            Got::Len(n) => Value::from(n),
        }
    }

    fn borrowed(self) -> &'a Value {
        match self {
            Got::Ref(v) => v,
            Got::Len(_) => &NULL,
        }
    }
}

impl<'a> Scope<'a> {
    pub fn new(root: &'a Value) -> Self { Self { root, frames: Vec::new() } }

    /// A child scope with one more list item on top.
    pub fn push(&self, item: &'a Value, index: usize, alias: Option<&'a str>) -> Scope<'a> {
        let mut frames = self.frames.clone();
        frames.push(Frame { item, index, alias });
        Scope { root: self.root, frames }
    }

    /// Look up a path; missing → `Value::Null`.
    pub fn get(&self, path: &Path) -> Value {
        if path.root == PathRoot::Index {
            return self.frames.last().map(|f| Value::from(f.index)).unwrap_or(Value::Null);
        }
        self.lookup(path).owned()
    }

    /// Borrowing lookup (no clone), for list sources. `len` and `$index` give null here.
    pub fn get_ref(&self, path: &Path) -> &'a Value {
        if path.root == PathRoot::Index {
            return &NULL;
        }
        self.lookup(path).borrowed()
    }

    fn lookup(&self, path: &Path) -> Got<'a> {
        match path.root {
            PathRoot::Index => Got::Ref(&NULL),
            PathRoot::Root => walk(self.root, &path.segs),
            PathRoot::Item => walk(self.frames.last().map(|f| f.item).unwrap_or(self.root), &path.segs),
            PathRoot::Auto => {
                let Some(first) = path.segs.first() else { return Got::Ref(&NULL) };
                for f in self.frames.iter().rev() {
                    if f.alias == Some(first.as_str()) {
                        return walk(f.item, &path.segs[1..]);
                    }
                    if f.alias.is_none()
                        && let Value::Object(m) = f.item
                        && m.contains_key(first)
                    {
                        return walk(f.item, &path.segs);
                    }
                }
                walk(self.root, &path.segs)
            }
        }
    }
}

/// `len` is a pseudo-key on arrays, strings and objects without a `len` key.
fn walk<'a>(mut v: &'a Value, segs: &[String]) -> Got<'a> {
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        v = match v {
            Value::Object(m) => match m.get(seg.as_str()) {
                Some(x) => x,
                None if seg == "len" && last => return Got::Len(m.len()),
                None => return Got::Ref(&NULL),
            },
            Value::Array(a) => match seg.parse::<usize>() {
                Ok(i) => a.get(i).unwrap_or(&NULL),
                Err(_) if seg == "len" && last => return Got::Len(a.len()),
                Err(_) => return Got::Ref(&NULL),
            },
            Value::String(s) if seg == "len" && last => return Got::Len(s.chars().count()),
            _ => return Got::Ref(&NULL),
        };
    }
    Got::Ref(v)
}

/// JS-like truthiness: null, false, 0, "", [] and {} are false.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// How a value is shown as text.
pub fn value_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{}", f as i64)
                } else {
                    let s = format!("{f:.2}");
                    s.trim_end_matches('0').trim_end_matches('.').to_string()
                }
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(value_text).collect::<Vec<_>>().join(" "),
        Value::Object(_) => v.to_string(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// "1.5 GiB", "512 MiB", "900 B".
pub fn format_bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b.max(0.0);
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 || v >= 100.0 { format!("{v:.0} {}", UNITS[u]) } else { format!("{v:.1} {}", UNITS[u]) }
}

/// "45s", "5m 3s", "2h 10m", "3d 4h".
pub fn format_duration_ms(ms: f64) -> String {
    let s = (ms.max(0.0) / 1000.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        _ => format!("{}d {}h", s / 86400, (s % 86400) / 3600),
    }
}

fn apply_filters(v: Value, filters: &[Filter]) -> String {
    let mut cur = v;
    let mut text: Option<String> = None;
    for f in filters {
        let s = match f {
            Filter::Len => {
                cur = Value::from(match &cur {
                    Value::Array(a) => a.len(),
                    Value::Object(o) => o.len(),
                    Value::String(s) => s.chars().count(),
                    Value::Null => 0,
                    _ => 1,
                });
                text = None;
                continue;
            }
            Filter::Default(d) => {
                let empty = match &text {
                    Some(t) => t.is_empty(),
                    None => !truthy(&cur) && !matches!(cur, Value::Number(_)),
                };
                if empty {
                    text = Some(d.clone());
                }
                continue;
            }
            Filter::Bytes => num(&cur).map(format_bytes).unwrap_or_default(),
            Filter::Cores => num(&cur).map(|c| format!("{c:.1}")).unwrap_or_default(),
            Filter::Round => num(&cur).map(|c| format!("{}", c.round() as i64)).unwrap_or_default(),
            Filter::Pct => num(&cur).map(|c| format!("{}%", (c * 100.0).round() as i64)).unwrap_or_default(),
            Filter::Dur => num(&cur).map(format_duration_ms).unwrap_or_default(),
            Filter::Upper => text.take().unwrap_or_else(|| value_text(&cur)).to_uppercase(),
            Filter::Lower => text.take().unwrap_or_else(|| value_text(&cur)).to_lowercase(),
            Filter::Short => text.take().unwrap_or_else(|| value_text(&cur)).chars().take(8).collect(),
            Filter::Json => cur.to_string(),
        };
        cur = Value::String(s.clone());
        text = Some(s);
    }
    text.unwrap_or_else(|| value_text(&cur))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paths_parse() {
        assert_eq!(Path::parse("a.b.0").unwrap().segs, vec!["a", "b", "0"]);
        assert_eq!(Path::parse(".").unwrap().root, PathRoot::Item);
        assert_eq!(Path::parse("$.x").unwrap(), Path { root: PathRoot::Root, segs: vec!["x".into()] });
        assert_eq!(Path::parse("$index").unwrap().root, PathRoot::Index);
        assert!(Path::parse("a..b").is_err());
        assert!(Path::parse("$foo").is_err());
        assert!(Path::parse("").is_err());
    }

    #[test]
    fn templates_parse_and_render() {
        let root = json!({"name": "Atlas", "n": 3, "mem": 1610612736u64, "tags": ["a", "b"], "f": 0.4219});
        let s = Scope::new(&root);
        let t = Template::parse("Hi {name}, {n} items, {mem|bytes}, {{literal}}").unwrap();
        assert_eq!(t.render(&s), "Hi Atlas, 3 items, 1.5 GiB, {literal}");
        assert_eq!(Template::parse("{tags|len}").unwrap().render(&s), "2");
        assert_eq!(Template::parse("{tags}").unwrap().render(&s), "a b");
        assert_eq!(Template::parse("{f|pct}").unwrap().render(&s), "42%");
        assert_eq!(Template::parse("{f}").unwrap().render(&s), "0.42");
        assert_eq!(Template::parse("{missing|default:none}").unwrap().render(&s), "none");
        assert_eq!(Template::parse("{name|upper|short}").unwrap().render(&s), "ATLAS");
        assert_eq!(Template::parse("{tags.len}").unwrap().render(&s), "2");
        assert!(Template::parse("{name").is_err());
        assert!(Template::parse("name}").is_err());
        assert!(Template::parse("{name|nope}").is_err());
        assert_eq!(Template::parse("plain").unwrap().as_literal(), Some("plain"));
    }

    #[test]
    fn scopes_resolve_items_aliases_and_root() {
        let root = json!({"title": "root", "agents": [{"name": "A", "tags": ["x"]}, {"name": "B"}]});
        let s = Scope::new(&root);
        let agents = s.get_ref(&Path::parse("agents").unwrap()).as_array().unwrap();
        let s1 = s.push(&agents[1], 1, None);
        assert_eq!(s1.get(&Path::parse("name").unwrap()), json!("B"));
        assert_eq!(s1.get(&Path::parse("title").unwrap()), json!("root"), "falls back to the root");
        assert_eq!(s1.get(&Path::parse("$index").unwrap()), json!(1));
        assert_eq!(s1.get(&Path::parse(".").unwrap()), agents[1]);
        let s2 = s.push(&agents[0], 0, Some("agent"));
        let tag = &agents[0]["tags"][0];
        let s3 = s2.push(tag, 0, None);
        assert_eq!(s3.get(&Path::parse("agent.name").unwrap()), json!("A"));
        assert_eq!(s3.get(&Path::parse(".").unwrap()), json!("x"));
        assert_eq!(s3.get(&Path::parse("$.title").unwrap()), json!("root"));
    }

    #[test]
    fn truthiness() {
        for v in [json!(null), json!(false), json!(0), json!(""), json!([]), json!({})] {
            assert!(!truthy(&v), "{v}");
        }
        for v in [json!(true), json!(1), json!("x"), json!([1]), json!({"a": 1})] {
            assert!(truthy(&v), "{v}");
        }
    }

    #[test]
    fn formats() {
        assert_eq!(format_bytes(900.0), "900 B");
        assert_eq!(format_bytes(512.0 * 1024.0 * 1024.0), "512 MiB");
        assert_eq!(format_duration_ms(303_000.0), "5m 3s");
        assert_eq!(format_duration_ms(45_000.0), "45s");
    }
}
