//! The OpenRouter model catalog (docs/specs/providers.md §4). **Owner: package P4 (`model-catalog`).**
//!
//! The binary embeds `data/openrouter-models.json` (written by `script/gen-catalog.py`). This module parses it,
//! turns rows into `ModelInfo` with capabilities, and (P4) layers a cached/refreshed copy on top, and matches a
//! provider's own model ids to catalog rows so effort levels are known for direct providers too.

use mlc_protocol::{Capability, FactSource, ModelCaps, ModelInfo, ModelPrice, NativeFact, NativeFacts, ProviderId, ReasoningCaps};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};

static SNAPSHOT: &str = include_str!("../data/openrouter-models.json");

/// The entries of OpenRouter's `supported_parameters` a row keeps (docs/specs/capabilities.md §3), in this order.
/// `script/gen-catalog.py` keeps the same list.
pub const KEPT_PARAMS: [&str; 8] =
    ["tools", "tool_choice", "parallel_tool_calls", "structured_outputs", "response_format", "web_search_options", "reasoning", "strict_tool_schemas"];

/// `params` of a row: the [`KEPT_PARAMS`] that `has` says yes to, in that order, each once.
fn kept_params(has: impl Fn(&str) -> bool) -> Vec<String> { KEPT_PARAMS.iter().filter(|p| has(p)).map(|p| p.to_string()).collect() }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RawReasoning {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub default_enabled: Option<bool>,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub max_tokens: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RawPrice {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    /// Every other price key of the row (`request`, `image`, `image_output`, `audio`, `audio_output`, `web_search`,
    /// per-second video SKUs, ...), as the number OpenRouter gives (per unit, not per million). A negative value
    /// means "present but unknown or malformed" and is never free. Empty on rows written before this field existed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, f64>,
}

impl RawPrice {
    /// Free only if input and output are exactly zero and every other price key present is exactly zero.
    pub fn is_free(&self) -> bool { self.input == Some(0.0) && self.output == Some(0.0) && self.extra.values().all(|v| *v == 0.0) }
}

/// One row of the catalog.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub name: String,
    pub vendor: String,
    #[serde(default)]
    pub context: u32,
    #[serde(default)]
    pub max_out: Option<u32>,
    #[serde(default, rename = "in")]
    pub input: Vec<String>,
    #[serde(default, rename = "out")]
    pub output: Vec<String>,
    #[serde(default)]
    pub tools: bool,
    /// The request parameters OpenRouter lists for the model that Malachite cares about ([`KEPT_PARAMS`]). Empty on
    /// rows written before the field existed: nothing is known from them then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<String>,
    #[serde(default)]
    pub reasoning: RawReasoning,
    #[serde(default)]
    pub price: Option<RawPrice>,
    #[serde(default)]
    pub open: bool,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub expires: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Snapshot {
    #[serde(default)]
    snapshot_ms: u64,
    #[serde(default)]
    models: Vec<CatalogModel>,
}

/// The parsed catalog.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub snapshot_ms: u64,
    pub models: Vec<CatalogModel>,
}

impl Catalog {
    /// The snapshot compiled into the binary.
    pub fn embedded() -> &'static Catalog {
        static C: OnceLock<Catalog> = OnceLock::new();
        C.get_or_init(|| {
            let s: Snapshot = serde_json::from_str(SNAPSHOT).unwrap_or_default();
            Catalog { snapshot_ms: s.snapshot_ms, models: s.models }
        })
    }

    pub fn get(&self, id: &str) -> Option<&CatalogModel> { self.models.iter().find(|m| m.id == id) }
}

impl CatalogModel {
    /// Whether using this model costs nothing: every price key present is exactly zero (see [`RawPrice::is_free`]).
    /// A model that produces something other than text and has no recorded media price keys (a snapshot older than
    /// the `extra` field) is not known to be free: `google/lyria-*` shows 0 / 0 for tokens and charges per request.
    pub fn is_free(&self) -> bool {
        let Some(p) = &self.price else { return false };
        let media = self.output.iter().any(|o| !o.eq_ignore_ascii_case("text"));
        p.is_free() && !(media && p.extra.is_empty())
    }

    /// Capabilities of this row.
    pub fn caps(&self) -> ModelCaps {
        let r = &self.reasoning;
        ModelCaps {
            reasoning: ReasoningCaps::from_levels(r.supported, r.mandatory, r.default_enabled, &r.efforts, r.default_effort.as_deref(), r.max_tokens),
            tools: Some(self.tools),
            vision: self.input.iter().any(|m| m == "image"),
            max_output: self.max_out,
            price: self.price.as_ref().map(|p| {
                // `ModelPrice::is_free` only looks at the two token prices. A model that is not free by the full
                // rule must not say "free" there, so its output price is left unknown instead of a false zero.
                let output = if p.output == Some(0.0) && !self.is_free() { None } else { p.output };
                ModelPrice { input: p.input, output, cache_read: p.cache_read }
            }),
            vendor: Some(self.vendor.clone()),
            intelligence: None,
            fast: None,
            open_weight: self.open,
            input_modalities: self.input.clone(),
            output_modalities: self.output.clone(),
            native: self.native_facts(),
        }
    }

    /// Does OpenRouter list `param` among the model's request parameters (only [`KEPT_PARAMS`] are kept)?
    pub fn has_param(&self, param: &str) -> bool { self.params.iter().any(|p| p == param) }

    /// Facts only the parameters tell (capabilities.md §3): structured output, when OpenRouter lists
    /// `structured_outputs` or `response_format`. A row without parameters (an older snapshot or cache) states
    /// nothing. `web_search_options` and a `web_search` price are not native search: Malachite sends neither, so the
    /// model does not search on Malachite's route.
    fn native_facts(&self) -> NativeFacts {
        let mut facts = NativeFacts::new();
        if !self.params.is_empty() {
            let structured = self.has_param("structured_outputs") || self.has_param("response_format");
            facts.set(Capability::StructuredOutput, NativeFact::new(structured, FactSource::Catalog));
        }
        facts
    }

    /// As a model of `provider` (the id is OpenRouter's).
    pub fn to_info(&self, provider: &ProviderId) -> ModelInfo {
        let caps = self.caps();
        ModelInfo {
            provider: provider.clone(),
            id: self.id.clone(),
            display_name: self.name.clone(),
            context_window: self.context,
            supports_reasoning: caps.reasoning.supported,
            caps,
        }
    }
}

// ───────────────────────────── the catalog in use ─────────────────────────────

static CURRENT: RwLock<Option<Arc<Catalog>>> = RwLock::new(None);

/// The catalog the process uses: the embedded snapshot until [`set_current`] installs a fresher one.
pub fn current() -> Arc<Catalog> {
    if let Some(c) = CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return c;
    }
    static EMBEDDED: OnceLock<Arc<Catalog>> = OnceLock::new();
    EMBEDDED.get_or_init(|| Arc::new(Catalog::embedded().clone())).clone()
}

/// Makes `catalog` the one [`current`] returns (a refresh, or the cache loaded at start-up).
pub fn set_current(catalog: Catalog) { *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(catalog)); }

/// Tests of this crate that install a catalog hold this, so they do not see each other's.
#[cfg(test)]
pub(crate) static TEST_CURRENT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Every OpenRouter model as `ModelInfo` of `ProviderId::OpenRouter` (text output only: what an agent can use).
pub fn openrouter_models() -> Vec<ModelInfo> {
    current().models.iter().filter(|m| m.output.iter().any(|o| o == "text")).map(|m| m.to_info(&ProviderId::OpenRouter)).collect()
}

// ───────────────────────────── cache and refresh ─────────────────────────────

/// File name of the cached list inside the catalog directory.
pub const CACHE_FILE: &str = "openrouter-models.json";
/// The cache is read only up to this size: it is a file on disk like any other input.
const MAX_CACHE_BYTES: u64 = 8 * 1024 * 1024;
/// OpenRouter's answer carries long descriptions that the catalog drops, so its cap is higher than the cache's.
const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;
/// A list with fewer rows than this is an error page, a partial answer or a different API, not the catalog.
const MIN_MODELS: usize = 50;
const MAX_MODELS: usize = 5000;
const MAX_ID_LEN: usize = 256;
const MAX_NAME_LEN: usize = 512;
const MAX_LIST: usize = 32;
const MAX_ITEM_LEN: usize = 64;
/// OpenRouter answers up to 1000 rows a page (500 by default); a list needing more pages than this is not the
/// catalog.
const MAX_PAGES: usize = 20;
const MAX_LINK_LEN: usize = 2048;
const DEFAULT_ORIGIN: &str = "https://openrouter.ai";

/// Reads `<dir>/openrouter-models.json`. A missing, oversized, malformed or too small file gives `None`: the caller
/// keeps the catalog it has.
pub fn load_cache(dir: &Path) -> Option<Catalog> {
    use std::io::Read;
    let file = std::fs::File::open(dir.join(CACHE_FILE)).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    // The length can change between the check and the read; the cap holds either way.
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    if u64::try_from(bytes.len()).map_or(true, |n| n > MAX_CACHE_BYTES) {
        return None;
    }
    parse_cache(&bytes).ok()
}

/// `{"snapshot_ms", "models": [...]}` (the snapshot's format). Rows that do not fit the schema are dropped; the
/// file is accepted when enough good ones remain.
fn parse_cache(bytes: &[u8]) -> Result<Catalog, String> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| "the catalog file is not JSON".to_string())?;
    let rows = v.get("models").and_then(Value::as_array).ok_or("the catalog file has no model list")?;
    let mut seen = HashSet::new();
    let models: Vec<CatalogModel> = rows
        .iter()
        .take(MAX_MODELS)
        .filter_map(|r| serde_json::from_value::<CatalogModel>(r.clone()).ok())
        .filter_map(sanitize)
        .filter(|m| seen.insert(m.id.clone()))
        .collect();
    if models.len() < MIN_MODELS {
        return Err(format!("the catalog file has only {} usable models", models.len()));
    }
    Ok(Catalog { snapshot_ms: v.get("snapshot_ms").and_then(Value::as_u64).unwrap_or(0), models })
}

/// Bounds the free-text and list fields of a row; a row without a usable id, name or vendor is dropped.
fn sanitize(mut m: CatalogModel) -> Option<CatalogModel> {
    if m.id.is_empty() || m.id.len() > MAX_ID_LEN || m.name.len() > MAX_NAME_LEN || m.vendor.is_empty() || m.vendor.len() > MAX_ID_LEN {
        return None;
    }
    let bound = |v: &mut Vec<String>| {
        v.retain(|s| s.len() <= MAX_ITEM_LEN);
        v.truncate(MAX_LIST);
    };
    bound(&mut m.input);
    bound(&mut m.output);
    // Only the known parameters, once each and in one order, so a hostile list cannot grow the row.
    let params = std::mem::take(&mut m.params);
    m.params = kept_params(|k| params.iter().any(|p| p == k));
    if let Some(p) = m.price.as_mut() {
        // An oversized table must not turn into a smaller one that happens to be all zeros.
        let bad = p.extra.len() > MAX_LIST || p.extra.keys().any(|k| k.len() > MAX_ITEM_LEN) || p.extra.values().any(|v| !v.is_finite());
        if bad {
            p.extra = p.extra.iter().filter(|(k, v)| k.len() <= MAX_ITEM_LEN && v.is_finite()).take(MAX_LIST - 1).map(|(k, v)| (k.clone(), *v)).collect();
            p.extra.insert("_overflow".into(), -1.0);
        }
    }
    bound(&mut m.reasoning.efforts);
    if m.reasoning.default_effort.as_ref().is_some_and(|e| e.len() > MAX_ITEM_LEN) {
        m.reasoning.default_effort = None;
    }
    if m.expires.as_ref().is_some_and(|e| e.len() > MAX_ITEM_LEN) {
        m.expires = None;
    }
    Some(m)
}

/// Fetches OpenRouter's public model list (every page of it), converts it, writes the cache and returns the new
/// catalog. Any failure leaves the cache file as it was. The caller decides whether to [`set_current`].
pub async fn refresh(client: &reqwest::Client, dir: &Path) -> Result<Catalog, String> { refresh_from(client, DEFAULT_ORIGIN, dir).await }

/// [`refresh`] against another origin (`{base}/api/v1/models`), for tests.
pub async fn refresh_from(client: &reqwest::Client, base: &str, dir: &Path) -> Result<Catalog, String> {
    let rows = fetch_all(client, base).await?;
    let catalog = convert_rows(&rows, now_ms())?;
    let text = snapshot_text(&catalog)?;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || write_atomic(&dir, text.as_bytes())).await.map_err(|e| format!("catalog refresh stopped: {e}"))??;
    Ok(catalog)
}

/// Every row of `{base}/api/v1/models`. The first page is asked for as it is; after it come the pages `links.next`
/// names (on the same site and path only), or, without a link, `?offset=<rows so far>` while `total_count` says
/// more rows exist. A list that ends before `total_count` is an error, never a shorter catalog.
async fn fetch_all(client: &reqwest::Client, base: &str) -> Result<Vec<Value>, String> {
    let first = reqwest::Url::parse(&format!("{}/api/v1/models", base.trim_end_matches('/'))).map_err(|_| "the model list address is not a URL".to_string())?;
    let mut url = first.clone();
    let mut rows: Vec<Value> = Vec::new();
    let mut fetched: HashSet<String> = HashSet::new();
    // One budget for the whole list, so many pages cannot add up to more than one oversized answer.
    let mut budget = MAX_ANSWER_BYTES;
    for _ in 0..MAX_PAGES {
        fetched.insert(url.as_str().to_string());
        let body = fetch_page(client, url.clone(), &mut budget).await?;
        let page = parse_page(&body)?;
        let got = page.rows.len();
        rows.extend(page.rows);
        if rows.len() > MAX_MODELS {
            return Err("the model list is larger than expected".into());
        }
        match next_page(&first, page.next.as_deref(), page.total, rows.len(), got)? {
            None => return Ok(rows),
            Some(next) if fetched.contains(next.as_str()) => return Err("OpenRouter's model list pages go round in a circle".into()),
            Some(next) => url = next,
        }
    }
    Err("OpenRouter's model list has more pages than expected".into())
}

/// One page, read up to what is left of `budget` (which it uses up).
async fn fetch_page(client: &reqwest::Client, url: reqwest::Url, budget: &mut usize) -> Result<Vec<u8>, String> {
    // Anonymous: the client's own User-Agent and nothing else is sent.
    let mut resp = client.get(url).timeout(std::time::Duration::from_secs(60)).send().await.map_err(|e| if e.is_timeout() { "OpenRouter did not answer in time".to_string() } else { "could not reach OpenRouter".to_string() })?;
    if !resp.status().is_success() {
        return Err(format!("OpenRouter answered {}", resp.status().as_u16()));
    }
    let too_big = || "the model list is larger than expected".to_string();
    if resp.content_length().is_some_and(|n| n > *budget as u64) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "the connection to OpenRouter broke".to_string())? {
        if body.len().saturating_add(chunk.len()) > *budget {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    *budget -= body.len();
    Ok(body)
}

/// One page of OpenRouter's answer: its rows, `links.next` and `total_count`.
struct Page {
    rows: Vec<Value>,
    next: Option<String>,
    total: Option<u64>,
}

fn parse_page(body: &[u8]) -> Result<Page, String> {
    let mut v: Value = serde_json::from_slice(body).map_err(|_| "OpenRouter's model list is not JSON".to_string())?;
    let Some(Value::Array(rows)) = v.get_mut("data").map(Value::take) else { return Err("OpenRouter's answer has no model list".into()) };
    let next = match v.pointer("/links/next") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) if s.len() <= MAX_LINK_LEN => Some(s.trim().to_string()),
        Some(_) => return Err("OpenRouter's next-page link is not usable".into()),
    };
    Ok(Page { rows, next, total: v.get("total_count").and_then(Value::as_u64) })
}

/// Where the rest of the list is, or `None` when it is complete. `listed` counts every row so far, `got` this page's.
fn next_page(first: &reqwest::Url, next: Option<&str>, total: Option<u64>, listed: usize, got: usize) -> Result<Option<reqwest::Url>, String> {
    // An empty page ends the list whatever it links to.
    if got > 0 {
        if let Some(link) = next {
            let url = first.join(link).map_err(|_| "OpenRouter's next-page link is not usable".to_string())?;
            let same_list = url.scheme() == first.scheme()
                && url.host_str() == first.host_str()
                && url.port_or_known_default() == first.port_or_known_default()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path().trim_end_matches('/') == first.path();
            if !same_list {
                return Err("OpenRouter's next-page link leaves its model list".into());
            }
            return Ok(Some(url));
        }
        if total.is_some_and(|t| (listed as u64) < t) {
            let mut url = first.clone();
            url.query_pairs_mut().append_pair("offset", &listed.to_string());
            return Ok(Some(url));
        }
    }
    match total {
        Some(t) if (listed as u64) < t => Err(format!("OpenRouter's model list ended after {listed} of {t} models")),
        _ => Ok(None),
    }
}

fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)) }

fn snapshot_text(c: &Catalog) -> Result<String, String> {
    let doc = serde_json::json!({"snapshot_ms": c.snapshot_ms, "source": "https://openrouter.ai/api/v1/models", "models": c.models});
    serde_json::to_string(&doc).map_err(|e| e.to_string())
}

/// Temp file in the same directory, then rename: a reader sees the old file or the new one, never half of one.
fn write_atomic(dir: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let fail = |e: std::io::Error| format!("cannot write the catalog cache: {e}");
    std::fs::create_dir_all(dir).map_err(fail)?;
    let tmp = dir.join(format!(".{CACHE_FILE}.{}-{}.tmp", std::process::id(), now_ms()));
    let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()));
    let done = written.and_then(|_| std::fs::rename(&tmp, dir.join(CACHE_FILE)));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done.map_err(fail)
}

/// One page of OpenRouter's `/api/v1/models` answer as catalog rows (what [`convert_rows`] makes of its `data`).
#[cfg(test)]
fn convert_answer(body: &[u8], snapshot_ms: u64) -> Result<Catalog, String> { convert_rows(&parse_page(body)?.rows, snapshot_ms) }

/// The rows of OpenRouter's `/api/v1/models` answer (all pages) as the catalog. The mapping is
/// `script/gen-catalog.py`'s; the answer is untrusted, so every field is optional, bounded and type-checked. A row
/// without an id is skipped, and a row listed twice (pages may overlap) counts once.
fn convert_rows(data: &[Value], snapshot_ms: u64) -> Result<Catalog, String> {
    let mut seen = HashSet::new();
    let mut models: Vec<CatalogModel> = data.iter().take(MAX_MODELS).filter_map(row_from_answer).filter_map(sanitize).filter(|m| seen.insert(m.id.clone())).collect();
    if models.len() < MIN_MODELS {
        return Err(format!("OpenRouter's list has only {} usable models", models.len()));
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Catalog { snapshot_ms, models })
}

/// Python truthiness of a JSON value, which is what the script's `bool(...)` and `or` use.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn as_u32(v: Option<&Value>) -> Option<u32> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(u32::try_from(n).unwrap_or(u32::MAX));
    }
    v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.min(f64::from(u32::MAX)).round() as u32)
}

fn strings(v: Option<&Value>) -> Vec<String> { v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default() }

/// Price per million tokens from OpenRouter's per-token decimal string. Unknown, malformed and negative values
/// (`-1` marks a router with no fixed price) are `None`.
fn per_million(v: Option<&Value>) -> Option<f64> {
    let f = match v? {
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    (f.is_finite() && f >= 0.0).then(|| (f * 1_000_000.0 * 1e6).round() / 1e6)
}

/// Every price key other than the three kept as per-million fields. Values stay per unit. Anything that is not a
/// finite non-negative number is recorded as `-1`, which is "not free".
fn extra_prices(pr: Option<&Value>) -> BTreeMap<String, f64> {
    const KEPT: [&str; 3] = ["prompt", "completion", "input_cache_read"];
    let Some(o) = pr.and_then(Value::as_object) else { return BTreeMap::new() };
    let mut out = BTreeMap::new();
    for (k, v) in o.iter().filter(|(k, _)| !KEPT.contains(&k.as_str())) {
        if out.len() >= MAX_LIST - 1 || k.len() > MAX_ITEM_LEN {
            out.insert("_overflow".to_string(), -1.0);
            continue;
        }
        let f = match v {
            Value::String(s) => s.trim().parse::<f64>().ok(),
            Value::Number(n) => n.as_f64(),
            Value::Null => continue,
            _ => None,
        };
        out.insert(k.clone(), f.filter(|f| f.is_finite() && *f >= 0.0).unwrap_or(-1.0));
    }
    out
}

fn row_from_answer(m: &Value) -> Option<CatalogModel> {
    let id = m.get("id")?.as_str()?.to_string();
    let sp: HashSet<&str> = m.get("supported_parameters").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let arch = m.get("architecture");
    let top = m.get("top_provider");
    let pr = m.get("pricing");
    let r = m.get("reasoning").filter(|r| r.is_object());
    let rf = |k: &str| r.and_then(|r| r.get(k));
    let modalities = |k: &str, default: &str| {
        let v = strings(arch.and_then(|a| a.get(k)));
        if v.is_empty() { vec![default.to_string()] } else { v }
    };
    Some(CatalogModel {
        name: m.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&id).to_string(),
        vendor: id.split('/').next().unwrap_or_default().trim_start_matches('~').to_string(),
        context: as_u32(m.get("context_length")).filter(|c| *c > 0).or_else(|| as_u32(top.and_then(|t| t.get("context_length")))).unwrap_or(0),
        max_out: as_u32(top.and_then(|t| t.get("max_completion_tokens"))).filter(|n| *n > 0),
        input: modalities("input_modalities", "text"),
        output: modalities("output_modalities", "text"),
        tools: sp.contains("tools"),
        params: kept_params(|k| sp.contains(k)),
        reasoning: RawReasoning {
            supported: sp.contains("reasoning") || truthy(r),
            mandatory: truthy(rf("mandatory")),
            default_enabled: rf("default_enabled").and_then(Value::as_bool),
            efforts: strings(rf("supported_efforts")),
            default_effort: rf("default_effort").and_then(Value::as_str).map(str::to_string),
            max_tokens: truthy(rf("supports_max_tokens")),
        },
        price: Some(RawPrice {
            input: per_million(pr.and_then(|p| p.get("prompt"))),
            output: per_million(pr.and_then(|p| p.get("completion"))),
            cache_read: per_million(pr.and_then(|p| p.get("input_cache_read"))),
            extra: extra_prices(pr),
        }),
        open: truthy(m.get("is_open_weight")),
        created: m.get("created").and_then(Value::as_u64),
        expires: m.get("expiration_date").and_then(Value::as_str).map(str::to_string),
        id,
    })
}

// ───────────────────────────── matching ─────────────────────────────

/// The row of `catalog` that describes a provider's own model id, or `None` when there is none or it is not
/// unique. `vendor_ids` are the catalog vendors the provider row names (`ProviderEntry::vendor_ids`), `provider_slug`
/// the provider itself. See [`Matcher`] for the rules.
pub fn match_model<'a>(catalog: &'a Catalog, vendor_ids: &[String], provider_slug: &str, model_id: &str) -> Option<&'a CatalogModel> {
    Matcher::new(catalog).find(vendor_ids, provider_slug, model_id)
}

/// Capabilities of a provider's model: the matched row's, or the defaults (tools unknown, no effort levels).
pub fn caps_for(catalog: &Catalog, vendor_ids: &[String], provider_slug: &str, model_id: &str) -> ModelCaps {
    match_model(catalog, vendor_ids, provider_slug, model_id).map(CatalogModel::caps).unwrap_or_default()
}

/// A catalog prepared for many lookups (a model list asks once per model).
///
/// Names are normalized (lowercase, `.` `_` and Fireworks' `4p6` unified to `-`, org prefix and `:variant`
/// dropped) and compared in three steps, each only when the one before found nothing: the whole name; the name
/// without a trailing date (`-20250219`, `-2025-02-19`, `-0613`, `-2507`, `-06-05`); the name without dates,
/// `-latest`, `-preview` and quantization tags. Candidates are looked for among the vendors in this order: the
/// vendor named in the id (`deepseek-ai/...`), the provider's `vendor_ids`, the provider's own slug, any vendor. A
/// step that finds several rows even after preferring plain rows over `:variant`, `~alias` and dated rows gives
/// `None`: a wrong capability set is worse than none.
pub struct Matcher<'a> {
    rows: Vec<Row<'a>>,
}

struct Row<'a> {
    model: &'a CatalogModel,
    vendor: String,
    /// Normalized name, then without a date, then without everything the fallback drops.
    keys: [String; 3],
    /// A `:variant` of a model or a `~alias` row: used only when no plain row competes.
    secondary: bool,
}

impl<'a> Matcher<'a> {
    pub fn new(catalog: &'a Catalog) -> Self {
        let rows = catalog
            .models
            .iter()
            .map(|m| {
                let name = m.id.rsplit('/').next().unwrap_or(&m.id);
                Row { model: m, vendor: vendor_key(&m.vendor), keys: keys_of(name), secondary: m.id.contains(':') || m.id.starts_with('~') }
            })
            .collect();
        Matcher { rows }
    }

    pub fn find(&self, vendor_ids: &[String], provider_slug: &str, model_id: &str) -> Option<&'a CatalogModel> {
        let id = model_id.trim();
        if id.is_empty() || id.len() > MAX_ID_LEN {
            return None;
        }
        let id = strip_prefix_ci(id, "models/");
        let mut parts: Vec<&str> = id.split('/').map(str::trim).collect();
        let name = parts.pop().filter(|n| !n.is_empty())?;
        let hint = parts.pop().filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("models")).map(vendor_key);
        let keys = keys_of(name);
        if keys[0].is_empty() {
            return None;
        }
        let provider: Vec<String> = vendor_ids.iter().map(|v| vendor_key(v)).collect();
        let slug = vendor_key(provider_slug);
        // `None` is "any vendor", not "no hint", so a missing hint is left out rather than stored as `None`.
        let mut scopes: Vec<Option<Vec<String>>> = hint.map(|h| Some(vec![h])).into_iter().collect();
        scopes.extend([Some(provider), Some(vec![slug]), None]);
        let mut tried: Vec<&Option<Vec<String>>> = Vec::new();
        for scope in &scopes {
            if scope.as_ref().is_some_and(|s| s.iter().all(String::is_empty)) || tried.contains(&scope) {
                continue;
            }
            tried.push(scope);
            for (tier, key) in keys.iter().enumerate() {
                if key.is_empty() {
                    break;
                }
                match self.pick(scope.as_deref(), tier, &keys) {
                    Pick::One(m) => return Some(m),
                    Pick::Ambiguous => return None,
                    Pick::Nothing => {}
                }
            }
        }
        None
    }

    fn pick(&self, scope: Option<&[String]>, tier: usize, keys: &[String; 3]) -> Pick<'a> {
        // (secondary, stripped): plain rows first, and among them the ones that needed no stripping.
        let mut best: Option<((bool, bool), &Row<'a>)> = None;
        let mut count = 0usize;
        for row in &self.rows {
            if row.keys[tier] != keys[tier] || scope.is_some_and(|s| !s.contains(&row.vendor)) {
                continue;
            }
            let rank = (row.secondary, row.keys[0] != row.keys[tier]);
            match &best {
                Some((b, _)) if rank > *b => {}
                Some((b, _)) if rank == *b => count += 1,
                _ => {
                    best = Some((rank, row));
                    count = 1;
                }
            }
        }
        match (best, count) {
            (None, _) => Pick::Nothing,
            (Some((_, row)), 1) => Pick::One(row.model),
            _ => Pick::Ambiguous,
        }
    }
}

enum Pick<'a> {
    One(&'a CatalogModel),
    Ambiguous,
    Nothing,
}

fn strip_prefix_ci<'s>(s: &'s str, prefix: &str) -> &'s str {
    match s.get(..prefix.len()) {
        Some(p) if p.eq_ignore_ascii_case(prefix) => &s[prefix.len()..],
        _ => s,
    }
}

/// Vendors compare without punctuation (`z-ai` = `z.ai` = `zai`) and through the spellings other hosts use for
/// the same company.
pub(crate) fn vendor_key(v: &str) -> String {
    let k: String = v.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
    match k.as_str() {
        "deepseekai" => "deepseek",
        "zaiorg" | "zhipuai" | "zhipu" => "zai",
        "meta" => "metallama",
        "mistral" => "mistralai",
        "moonshot" => "moonshotai",
        "minimaxai" => "minimax",
        "alibaba" | "alibabacloud" | "dashscope" => "qwen",
        _ => return k,
    }
    .to_string()
}

/// The three comparison keys of a model name (the part after the last `/`).
fn keys_of(name: &str) -> [String; 3] {
    let base = compact_date(&normalize(name));
    let undated = join(&strip_dates(tokens(&base)));
    let loose = join(&strip_fallback(tokens(&base)));
    [base, undated, loose]
}

/// Lowercase, `.` `_` and a decimal `p` between digits (`4p6`) become `-`, the `:variant` is cut off.
fn normalize(name: &str) -> String {
    let name = name.split(':').next().unwrap_or_default().trim().to_lowercase();
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    for (i, &c) in chars.iter().enumerate() {
        let decimal_p = c == 'p' && i > 0 && chars.get(i - 1).is_some_and(char::is_ascii_digit) && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        let c = if matches!(c, '.' | '_' | ' ') || decimal_p { '-' } else { c };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    out.trim_end_matches('-').to_string()
}

/// A date at the end is written one way: `-2025-02-19` and `-20250219`, `-06-05` and `-0605` are the same date.
fn compact_date(s: &str) -> String {
    let t = tokens(s);
    let n = t.len();
    let at = |k: usize| t.get(n.wrapping_sub(k)).copied().unwrap_or("");
    let cut = match (digits(at(3), 4), digits(at(2), 2), digits(at(1), 2)) {
        (Some(y), Some(m), Some(d)) if (1990..2100).contains(&y) && month_day(m, d) && n > 3 => 3,
        (_, Some(m), Some(d)) if month_day(m, d) && n > 2 && digits(at(3), 4).is_none() => 2,
        _ => return s.to_string(),
    };
    let (head, tail) = t.split_at(n - cut);
    let mut out = head.to_vec();
    let merged = tail.concat();
    out.push(&merged);
    join(&out)
}

fn tokens(s: &str) -> Vec<&str> { s.split('-').filter(|t| !t.is_empty()).collect() }

fn join(t: &[&str]) -> String { t.join("-") }

fn digits(t: &str, n: usize) -> Option<u32> { if t.len() == n && t.bytes().all(|b| b.is_ascii_digit()) { t.parse().ok() } else { None } }

fn month_day(m: u32, d: u32) -> bool { (1..=12).contains(&m) && (1..=31).contains(&d) }

/// Drops one trailing release date, if there is one and something is left.
fn strip_date(t: &mut Vec<&str>) -> bool {
    let n = t.len();
    let last = |k: usize| t.get(n.wrapping_sub(k)).copied().unwrap_or("");
    let year = |v: u32| (1990..2100).contains(&v);
    let cut = if let Some(v) = digits(last(1), 8) {
        // 20250219
        (year(v / 10_000) && month_day(v / 100 % 100, v % 100)).then_some(1)
    } else if let (Some(y), Some(m), Some(d)) = (digits(last(3), 4), digits(last(2), 2), digits(last(1), 2)) {
        // 2025-02-19
        (year(y) && month_day(m, d)).then_some(3)
    } else if let (Some(y), Some(m)) = (digits(last(2), 4), digits(last(1), 2)) {
        // 2025-02
        (year(y) && (1..=12).contains(&m)).then_some(2)
    } else if let (Some(m), Some(d)) = (digits(last(2), 2), digits(last(1), 2)) {
        // 06-05 (Gemini previews)
        month_day(m, d).then_some(2)
    } else if let Some(v) = digits(last(1), 6) {
        // 250219
        ((20..30).contains(&(v / 10_000)) && month_day(v / 100 % 100, v % 100)).then_some(1)
    } else if let Some(v) = digits(last(1), 4) {
        // 2507 (year, month) or 0613 (month, day)
        let (hi, lo) = (v / 100, v % 100);
        (((20..30).contains(&hi) && (1..=12).contains(&lo)) || month_day(hi, lo)).then_some(1)
    } else {
        None
    };
    match cut {
        Some(k) if n > k => {
            t.truncate(n - k);
            true
        }
        _ => false,
    }
}

fn strip_dates(mut t: Vec<&str>) -> Vec<&str> {
    strip_date(&mut t);
    t
}

/// Quantization and throughput tags hosts append to an otherwise identical model.
const DROPPED_TAGS: [&str; 8] = ["latest", "preview", "fp8", "fp4", "fp16", "bf16", "int4", "tput"];

fn strip_fallback(mut t: Vec<&str>) -> Vec<&str> {
    loop {
        let before = t.len();
        strip_date(&mut t);
        if t.len() > 1 && t.last().is_some_and(|l| DROPPED_TAGS.contains(l)) {
            t.pop();
        }
        if t.len() == before {
            return t;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn the_embedded_snapshot_parses_and_carries_effort_levels() {
        let c = Catalog::embedded();
        assert!(c.models.len() > 300, "{} models", c.models.len());
        let withl = c.models.iter().filter(|m| !m.caps().reasoning.efforts.is_empty()).count();
        assert!(withl > 100, "only {withl} models with effort levels");
        assert!(openrouter_models().iter().all(|m| m.provider == ProviderId::OpenRouter));
    }

    // ── conversion of OpenRouter's answer ──

    /// Rows in the shape OpenRouter answers with (descriptions and unused fields included).
    const GLM: &str = r#"{"id":"z-ai/glm-4.6","canonical_slug":"z-ai/glm-4.6-20250930","name":"Z.AI: GLM 4.6","created":1759235576,"description":"Long text.","context_length":202752,
        "architecture":{"modality":"text->text","input_modalities":["text"],"output_modalities":["text"],"tokenizer":"Other","instruct_type":null},
        "pricing":{"prompt":"0.0000004","completion":"0.00000175","input_cache_read":"0.0000001","web_search":"0"},
        "top_provider":{"context_length":202752,"max_completion_tokens":65536,"is_moderated":false},
        "supported_parameters":["include_reasoning","max_tokens","reasoning","tools"],
        "reasoning":{"mandatory":false,"default_enabled":true,"supported_efforts":["high","low"],"default_effort":"high","supports_max_tokens":true},
        "is_open_weight":true,"expiration_date":null}"#;
    const VISION_FREE: &str = r#"{"id":"~vendor/some-vision:free","name":"","context_length":0,
        "architecture":{"input_modalities":["text","image"],"output_modalities":[]},
        "pricing":{"prompt":"0","completion":"0"},"top_provider":{"context_length":32768,"max_completion_tokens":null},
        "supported_parameters":["max_tokens"],"is_open_weight":false,"expiration_date":"2027-01-31"}"#;
    const ROUTER: &str = r#"{"id":"openrouter/auto","name":"Auto Router","context_length":2000000,"pricing":{"prompt":"-1","completion":"-1"},"architecture":{"input_modalities":["text"],"output_modalities":["text"]},"supported_parameters":["tools"]}"#;

    /// `n` plain filler rows so that a list passes the size check.
    fn answer(rows: &[&str], filler: usize) -> String {
        let mut all: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
        all.extend((0..filler).map(|i| format!(r#"{{"id":"filler/model-{i:03}","name":"Filler {i}","context_length":8192}}"#)));
        format!(r#"{{"data":[{}]}}"#, all.join(","))
    }

    #[test]
    fn an_openrouter_answer_becomes_catalog_rows_the_way_the_generator_script_does() {
        let body = answer(&[VISION_FREE, GLM, ROUTER, r#"{"name":"no id"}"#, "7", r#"{"id":5}"#], 60);
        let c = convert_answer(body.as_bytes(), 42).unwrap();
        assert_eq!(c.snapshot_ms, 42);
        assert_eq!(c.models.len(), 63, "rows without a string id are skipped");
        assert!(c.models.windows(2).all(|w| w[0].id < w[1].id), "sorted by id like the snapshot");

        let glm = c.get("z-ai/glm-4.6").unwrap();
        assert_eq!((glm.vendor.as_str(), glm.name.as_str(), glm.context, glm.max_out), ("z-ai", "Z.AI: GLM 4.6", 202752, Some(65536)));
        assert!(glm.tools && glm.open && glm.created == Some(1759235576) && glm.expires.is_none());
        let r = &glm.reasoning;
        assert!(r.supported && !r.mandatory && r.default_enabled == Some(true) && r.max_tokens);
        assert_eq!((r.efforts.as_slice(), r.default_effort.as_deref()), (["high".to_string(), "low".to_string()].as_slice(), Some("high")));
        let p = glm.price.as_ref().unwrap();
        assert_eq!((p.input, p.output, p.cache_read), (Some(0.4), Some(1.75), Some(0.1)), "per token to per million, without float dust");

        // Missing pieces take the script's defaults: the vendor loses `~`, the context comes from the provider block.
        let v = c.get("~vendor/some-vision:free").unwrap();
        assert_eq!((v.vendor.as_str(), v.name.as_str(), v.context, v.max_out), ("vendor", "~vendor/some-vision:free", 32768, None));
        assert_eq!((v.input.as_slice(), v.output.as_slice()), (["text".to_string(), "image".to_string()].as_slice(), ["text".to_string()].as_slice()));
        assert!(!v.tools && !v.reasoning.supported && !v.open);
        assert_eq!(v.price.as_ref().map(|p| (p.input, p.output, p.cache_read)), Some((Some(0.0), Some(0.0), None)));
        assert_eq!(v.expires.as_deref(), Some("2027-01-31"));
        assert!(v.caps().vision);

        // A router that has no fixed price must not show a negative one.
        assert_eq!(c.get("openrouter/auto").unwrap().price.as_ref().map(|p| p.input), Some(None));
    }

    #[test]
    fn a_reasoning_object_alone_marks_a_model_as_reasoning() {
        let m = r#"{"id":"acme/thinker","reasoning":{"mandatory":true},"supported_parameters":[]}"#;
        let c = convert_answer(answer(&[m], 60).as_bytes(), 0).unwrap();
        let r = &c.get("acme/thinker").unwrap().reasoning;
        assert!(r.supported && r.mandatory && r.efforts.is_empty());
    }

    #[test]
    fn answers_that_are_not_a_model_list_are_refused() {
        let few = answer(&[GLM], 10);
        for (body, why) in [
            ("<html>Service Unavailable</html>".to_string(), "html"),
            (String::new(), "empty"),
            (r#"{"data":3}"#.to_string(), "data is not a list"),
            (r#"{"error":{"message":"rate limited"}}"#.to_string(), "an error object"),
            (r#"[1,2,3]"#.to_string(), "a bare array"),
            (few, "too few rows"),
            (answer(&[], 49), "one short of the minimum"),
        ] {
            assert!(convert_answer(body.as_bytes(), 0).is_err(), "{why}");
        }
        assert!(convert_answer(answer(&[], 50).as_bytes(), 0).is_ok());
    }

    #[test]
    fn hostile_fields_are_bounded_and_do_not_panic() {
        let long = "x".repeat(1000);
        let rows = [
            format!(r#"{{"id":"{long}/model"}}"#),
            format!(r#"{{"id":"a/b","name":"{long}"}}"#),
            r#"{"id":"a/c","context_length":1e30,"top_provider":{"max_completion_tokens":-5},"pricing":{"prompt":"NaN","completion":"1e999","input_cache_read":[1]},"created":-1,"supported_parameters":"tools"}"#.to_string(),
            r#"{"id":"a/d","architecture":{"input_modalities":"text","output_modalities":[1,null,"text"]},"reasoning":"yes","is_open_weight":"true"}"#.to_string(),
        ];
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        let c = convert_answer(answer(&refs, 60).as_bytes(), 0).unwrap();
        assert_eq!(c.models.len(), 62, "the over-long id and the over-long name are dropped");
        let m = c.get("a/c").unwrap();
        assert_eq!((m.context, m.max_out, m.created, m.tools), (u32::MAX, None, None, false));
        assert_eq!(m.price.as_ref().map(|p| (p.input, p.output, p.cache_read)), Some((None, None, None)));
        let d = c.get("a/d").unwrap();
        assert_eq!((d.input.as_slice(), d.output.as_slice()), (["text".to_string()].as_slice(), ["text".to_string()].as_slice()));
        assert!(!d.reasoning.supported && d.open, "a string is not a reasoning object; a non-empty string is truthy for the open flag");
    }

    // ── request parameters and the facts they give ──

    const STRUCTURED: &str = r#"{"id":"acme/structured","name":"Acme S","context_length":8192,"created":1760000000,
        "architecture":{"input_modalities":["text"],"output_modalities":["text"]},
        "pricing":{"prompt":"0.000001","completion":"0.000002","web_search":"0.01"},
        "supported_parameters":["web_search_options","max_tokens","structured_outputs","tool_choice","tools","seed"]}"#;
    const JSON_MODE: &str = r#"{"id":"acme/json-mode","name":"Acme J","context_length":4096,"supported_parameters":["response_format","temperature"]}"#;
    const SEARCHER: &str = r#"{"id":"perplexity/sonar","name":"Perplexity: Sonar","context_length":127072,
        "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
        "pricing":{"prompt":"0.000001","completion":"0.000001","web_search":"0.005"},"supported_parameters":["web_search_options"]}"#;
    const PAINTER: &str = r#"{"id":"acme/painter","name":"Painter","architecture":{"input_modalities":["text","image"],"output_modalities":["image","text"]},
        "pricing":{"prompt":"0.0000003","completion":"0.0000025","image":"0.001238","image_output":"0.00003","request":"0"},
        "supported_parameters":["response_format","max_tokens"],"top_provider":{"context_length":32768,"max_completion_tokens":0}}"#;

    #[test]
    fn kept_parameters_give_the_structured_output_fact_and_nothing_about_search() {
        let c = convert_answer(answer(&[STRUCTURED, JSON_MODE, SEARCHER, GLM, VISION_FREE], 60).as_bytes(), 0).unwrap();
        let s = c.get("acme/structured").unwrap();
        assert_eq!(s.params, ["tools", "tool_choice", "structured_outputs", "web_search_options"], "the kept ones, in KEPT_PARAMS order");
        assert!(s.has_param("structured_outputs") && !s.has_param("seed"));
        let caps = s.caps();
        assert_eq!(caps.native.get(Capability::StructuredOutput), Some(&NativeFact::yes(FactSource::Catalog)));
        assert_eq!(caps.native.get(Capability::WebSearch), None, "web_search_options and a search price are not native search");
        assert_eq!(caps.native.len(), 1);
        assert_eq!(c.get("acme/json-mode").unwrap().caps().native.has(Capability::StructuredOutput), Some(true), "response_format counts");
        let sonar = c.get("perplexity/sonar").unwrap().caps();
        assert_eq!(sonar.native.has(Capability::StructuredOutput), Some(false), "parameters known, none for structured output");
        assert_eq!(sonar.native.get(Capability::WebSearch), None);
        let glm = c.get("z-ai/glm-4.6").unwrap();
        assert_eq!(glm.params, ["tools", "reasoning"]);
        assert_eq!(glm.caps().native.has(Capability::StructuredOutput), Some(false));
        // A row with none of the kept parameters says nothing: it cannot be told from a row written before them.
        let v = c.get("~vendor/some-vision:free").unwrap();
        assert!(v.params.is_empty() && v.caps().native.is_empty());

        // Resolved: structured output is native for the row that lists it; search stays Malachite's (or unavailable).
        let services = mlc_protocol::HarnessServices { web_search: Some("Brave Search".into()), ..Default::default() };
        let r = mlc_protocol::capability::resolve(&ProviderId::OpenRouter, &caps, &services);
        assert!(r.is_native(Capability::StructuredOutput));
        assert_eq!(r.get(Capability::WebSearch).map(|i| i.resolution.tool()), Some(Some("web_search")));
        assert!(!mlc_protocol::capability::resolve(&ProviderId::OpenRouter, &sonar, &services).is_native(Capability::StructuredOutput));
    }

    #[test]
    fn params_round_trip_through_the_cache_and_an_old_cache_without_them_still_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = convert_answer(answer(&[STRUCTURED], 60).as_bytes(), 7).unwrap();
        let text = snapshot_text(&fresh).unwrap();
        assert_eq!(text.matches(r#""params""#).count(), 1, "a row without parameters is written without the key");
        write_cache(tmp.path(), &text);
        let back = load_cache(tmp.path()).unwrap();
        let (a, b) = (back.get("acme/structured").unwrap(), fresh.get("acme/structured").unwrap());
        assert_eq!((&a.params, a.caps()), (&b.params, b.caps()));

        // A cache written before params existed: every row loads, and structured output is unknown, not "no".
        let old = (0..55).map(|i| format!(r#"{{"id":"v/m{i}","name":"M{i}","vendor":"v","tools":true,"in":["text","image"],"out":["text"]}}"#)).collect::<Vec<_>>().join(",");
        write_cache(tmp.path(), &format!(r#"{{"snapshot_ms":5,"models":[{old}]}}"#));
        let c = load_cache(tmp.path()).unwrap();
        assert_eq!(c.models.len(), 55);
        for m in &c.models {
            let caps = m.caps();
            assert!(m.params.is_empty() && caps.native.is_empty(), "{}", m.id);
            let facts = mlc_protocol::capability::model_facts(&ProviderId::OpenRouter, &caps);
            assert_eq!(facts.get(Capability::StructuredOutput), None);
            assert_eq!(facts.has(Capability::ImageIn), Some(true), "the rest of the row still says what it did");
        }
    }

    #[test]
    fn hostile_params_are_bounded() {
        let junk: Vec<String> = (0..1000).map(|i| format!("\"p{i}\"")).collect();
        let long = "s".repeat(10_000);
        let row = format!(r#"{{"id":"a/params","supported_parameters":[1,null,{{"x":1}},"{long}",{},"tools","tools","structured_outputs","TOOLS"]}}"#, junk.join(","));
        let not_a_list = r#"{"id":"a/string","supported_parameters":"structured_outputs,tools"}"#;
        let c = convert_answer(answer(&[&row, not_a_list], 60).as_bytes(), 0).unwrap();
        assert_eq!(c.get("a/params").unwrap().params, ["tools", "structured_outputs"]);
        assert!(c.get("a/string").unwrap().params.is_empty());

        // The cache is untrusted too: unknown, repeated and over-long entries go, and the order is fixed.
        let tmp = tempfile::tempdir().unwrap();
        let rows = (0..50).map(|i| format!(r#"{{"id":"v/m{i}","name":"M{i}","vendor":"v"}}"#)).collect::<Vec<_>>().join(",");
        let many = (0..1000).map(|i| format!("\"x{i}\"")).collect::<Vec<_>>().join(",");
        let p = format!(r#"{{"id":"v/p","name":"P","vendor":"v","params":[{many},"{long}","response_format","tools","response_format"]}}"#);
        let bad = r#"{"id":"v/bad","name":"B","vendor":"v","params":[1,2]}"#;
        write_cache(tmp.path(), &format!(r#"{{"models":[{rows},{p},{bad}]}}"#));
        let c = load_cache(tmp.path()).unwrap();
        assert_eq!(c.get("v/p").unwrap().params, ["tools", "response_format"]);
        assert!(c.get("v/bad").is_none(), "a row of the wrong shape is dropped, the rest stay");
        assert_eq!(c.models.len(), 51);
    }

    // ── the generator script makes the same rows ──

    /// Runs `cmd` in its own process group, tagged and reported like every child, and waits at most 30 s.
    fn run_bounded(cmd: &mut std::process::Command) -> std::process::Output {
        use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        let owner = ProcOwner::Other("test:gen-catalog".into());
        let deadline = now_ms() + 30_000;
        cmd.envs(tag_env_here(&owner, LifetimeKind::Bounded, Some(deadline), None))
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        report_spawn(Spawned { pid: child.id(), owner, lifetime: LifetimeKind::Bounded, deadline_ms: Some(deadline), signature: None });
        // The answer is small (well under a pipe's buffer), so waiting before reading cannot block the child.
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the script did not finish in 30 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        child.stdout.take().unwrap().read_to_end(&mut stdout).unwrap();
        child.stderr.take().unwrap().read_to_end(&mut stderr).unwrap();
        std::process::Output { status, stdout, stderr }
    }

    /// Equal JSON, numbers to 1e-9 (Python rounds in decimal, Rust in binary).
    fn assert_same_json(a: &Value, b: &Value, at: &str) {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => {
                let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
                assert!((x - y).abs() <= 1e-9 * x.abs().max(1.0), "{at}: {x} != {y}");
            }
            (Value::Array(x), Value::Array(y)) => {
                assert_eq!(x.len(), y.len(), "{at}");
                for (i, (x, y)) in x.iter().zip(y).enumerate() {
                    assert_same_json(x, y, &format!("{at}[{i}]"));
                }
            }
            (Value::Object(x), Value::Object(y)) => {
                let keys = |o: &serde_json::Map<String, Value>| o.keys().cloned().collect::<std::collections::BTreeSet<_>>();
                assert_eq!(keys(x), keys(y), "{at}");
                for (k, v) in x {
                    assert_same_json(v, &y[k], &format!("{at}.{k}"));
                }
            }
            _ => assert_eq!(a, b, "{at}"),
        }
    }

    #[test]
    fn the_generator_script_makes_the_same_rows_as_the_refresh() {
        let Some(python) = ["/usr/bin/python3", "/opt/homebrew/bin/python3", "/usr/local/bin/python3"].into_iter().map(Path::new).find(|p| p.exists()) else {
            eprintln!("python3 not found; skipping");
            return;
        };
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../script/gen-catalog.py");
        let dup = r#"{"id":"acme/json-mode","name":"Second copy","supported_parameters":["tools"]}"#;
        let body = answer(&[GLM, VISION_FREE, ROUTER, STRUCTURED, JSON_MODE, SEARCHER, PAINTER, dup], 50);
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("answer.json");
        std::fs::write(&file, &body).unwrap();
        let out = run_bounded(std::process::Command::new(python).arg("-I").arg(&script).arg("--convert").arg(&file));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let from_script = &doc["models"];
        let from_rust = serde_json::to_value(&convert_answer(body.as_bytes(), 0).unwrap().models).unwrap();
        assert_eq!(from_script.as_array().map(Vec::len), Some(57), "every row once");
        assert_same_json(from_script, &from_rust, "models");
    }

    // ── cache ──

    fn write_cache(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(CACHE_FILE), body).unwrap();
    }

    #[test]
    fn the_cache_is_read_in_the_snapshot_format_and_judged_like_untrusted_input() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(load_cache(dir).is_none(), "no file");

        // The embedded snapshot is itself a valid cache.
        write_cache(dir, SNAPSHOT);
        let c = load_cache(dir).unwrap();
        assert_eq!((c.snapshot_ms, c.models.len()), (Catalog::embedded().snapshot_ms, Catalog::embedded().models.len()));

        let rows = |n: usize| (0..n).map(|i| format!(r#"{{"id":"v/m{i}","name":"M{i}","vendor":"v"}}"#)).collect::<Vec<_>>().join(",");
        write_cache(dir, &format!(r#"{{"snapshot_ms":5,"models":[{}]}}"#, rows(49)));
        assert!(load_cache(dir).is_none(), "fewer than 50 models");
        write_cache(dir, &format!(r#"{{"snapshot_ms":5,"models":[{}]}}"#, rows(50)));
        assert_eq!(load_cache(dir).map(|c| c.models.len()), Some(50));
        // Rows of the wrong shape are dropped one by one; duplicates count once.
        write_cache(dir, &format!(r#"{{"snapshot_ms":5,"models":[{},{{"id":"v/m1","name":"again","vendor":"v"}},{{"id":7}},"x",{{"id":"v/bad","name":"B","vendor":"v","context":-1}}]}}"#, rows(55)));
        assert_eq!(load_cache(dir).map(|c| c.models.len()), Some(55));

        for junk in ["", "not json", "[]", r#"{"snapshot_ms":1}"#, r#"{"models":3}"#, r#"{"models":[]}"#] {
            write_cache(dir, junk);
            assert!(load_cache(dir).is_none(), "{junk:?}");
        }

        // A file over the size cap is not even read, however valid its start.
        let mut big = format!(r#"{{"snapshot_ms":5,"models":[{}]}}"#, rows(60)).into_bytes();
        big.resize(usize::try_from(MAX_CACHE_BYTES).unwrap() + 1, b' ');
        std::fs::write(dir.join(CACHE_FILE), &big).unwrap();
        assert!(load_cache(dir).is_none());
        // A directory where the file should be is not a file.
        std::fs::remove_file(dir.join(CACHE_FILE)).unwrap();
        std::fs::create_dir(dir.join(CACHE_FILE)).unwrap();
        assert!(load_cache(dir).is_none());
    }

    // ── refresh against a local fake server ──

    /// Answers every request with `status` and `body`; returns the origin and the raw request heads it saw.
    async fn serve(status: u16, body: String) -> (String, std::sync::Arc<Mutex<Vec<String>>>) { serve_with(move |_| (status, body.clone())).await }

    /// Answers each request with what `route` gives for its target (`/api/v1/models?offset=30`).
    async fn serve_with(route: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let route = std::sync::Arc::new(route);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { return };
                let (seen, route) = (s2.clone(), route.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).to_string();
                    let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    seen.lock().unwrap().push(head);
                    let (status, body) = route(&target);
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (origin, seen)
    }

    fn client() -> reqwest::Client { reqwest::Client::builder().user_agent("malachite/test").build().unwrap() }

    #[tokio::test]
    async fn refresh_fetches_anonymously_and_writes_a_private_cache_that_loads_back() {
        use std::os::unix::fs::PermissionsExt;
        let (origin, seen) = serve(200, answer(&[GLM, VISION_FREE], 60)).await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("catalog");
        let fresh = refresh_from(&client(), &format!("{origin}/"), &dir).await.unwrap();
        assert_eq!(fresh.models.len(), 62);
        assert!(fresh.snapshot_ms > 1_700_000_000_000, "stamped with the time of the fetch");

        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 1);
        let head = heads[0].to_ascii_lowercase();
        assert!(head.starts_with("get /api/v1/models "), "{head}");
        assert!(head.contains("user-agent: malachite/test"));
        assert!(!head.contains("authorization") && !head.contains("cookie") && !head.contains("x-api-key"), "anonymous: {head}");

        let file = dir.join(CACHE_FILE);
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names, [CACHE_FILE], "no temp file is left behind");
        let back = load_cache(&dir).unwrap();
        assert_eq!(back.snapshot_ms, fresh.snapshot_ms);
        let ids = |c: &Catalog| c.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&back), ids(&fresh));
        let (a, b) = (back.get("z-ai/glm-4.6").unwrap(), fresh.get("z-ai/glm-4.6").unwrap());
        assert_eq!(a.caps(), b.caps());
    }

    #[tokio::test]
    async fn a_refused_answer_leaves_the_cache_exactly_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (good_origin, _) = serve(200, answer(&[GLM], 60)).await;
        refresh_from(&client(), &good_origin, dir).await.unwrap();
        let before = std::fs::read(dir.join(CACHE_FILE)).unwrap();

        for (status, body) in [
            (200, "<html>maintenance</html>".to_string()),
            (200, answer(&[GLM], 5)),
            (200, r#"{"data":"nope"}"#.to_string()),
            (200, String::new()),
            (503, answer(&[GLM], 60)),
            (404, "not found".to_string()),
        ] {
            let (origin, _) = serve(status, body.clone()).await;
            let err = refresh_from(&client(), &origin, dir).await.unwrap_err();
            assert!(!err.is_empty() && !err.contains("maintenance"), "{status}: {err}");
            assert_eq!(std::fs::read(dir.join(CACHE_FILE)).unwrap(), before, "{status} {body:.20}");
        }
        // Nobody listening.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert!(refresh_from(&client(), &dead, dir).await.is_err());
        assert_eq!(std::fs::read(dir.join(CACHE_FILE)).unwrap(), before);
        let leftovers = std::fs::read_dir(dir).unwrap().count();
        assert_eq!(leftovers, 1, "no temp files");
    }

    #[tokio::test]
    async fn an_oversized_answer_is_refused_before_it_is_parsed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut body = answer(&[GLM], 60);
        body.truncate(body.len() - 2);
        body.push_str(&format!(r#","{}"]}}"#, "x".repeat(MAX_ANSWER_BYTES)));
        let (origin, _) = serve(200, body).await;
        let err = refresh_from(&client(), &origin, tmp.path()).await.unwrap_err();
        assert!(err.contains("larger"), "{err}");
        assert!(!tmp.path().join(CACHE_FILE).exists());
    }

    // ── paging ──

    /// A page of filler rows `from..to` (the same rows [`answer`] makes) with `extra` members after `data`.
    fn page(from: usize, to: usize, extra: &str) -> String {
        let rows: Vec<String> = (from..to).map(|i| format!(r#"{{"id":"filler/model-{i:03}","name":"Filler {i}","context_length":8192}}"#)).collect();
        let extra = if extra.is_empty() { String::new() } else { format!(",{extra}") };
        format!(r#"{{"data":[{}]{extra}}}"#, rows.join(","))
    }

    fn targets(seen: &Mutex<Vec<String>>) -> Vec<String> { seen.lock().unwrap().iter().map(|h| h.split_whitespace().nth(1).unwrap_or("").to_string()).collect() }

    #[tokio::test]
    async fn refresh_follows_next_links_and_offsets_so_a_long_list_is_never_cut() {
        // links.next: relative, then absolute on the same site; the last page has none.
        let site: std::sync::Arc<OnceLock<String>> = std::sync::Arc::new(OnceLock::new());
        let s2 = site.clone();
        let (origin, seen) = serve_with(move |t| match t {
            "/api/v1/models" => (200, page(0, 30, r#""links":{"next":"/api/v1/models?offset=30"}"#)),
            "/api/v1/models?offset=30" => (200, page(30, 45, &format!(r#""links":{{"next":"{}/api/v1/models?offset=45"}}"#, s2.get().unwrap()))),
            "/api/v1/models?offset=45" => (200, page(45, 60, r#""links":{"next":null},"total_count":60"#)),
            _ => (404, "{}".into()),
        })
        .await;
        site.set(origin.clone()).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let c = refresh_from(&client(), &origin, tmp.path()).await.unwrap();
        assert_eq!(c.models.len(), 60);
        assert_eq!(targets(&seen), ["/api/v1/models", "/api/v1/models?offset=30", "/api/v1/models?offset=45"]);
        for head in seen.lock().unwrap().iter() {
            let head = head.to_ascii_lowercase();
            assert!(!head.contains("authorization") && !head.contains("cookie"), "every page is fetched anonymously: {head}");
        }
        assert_eq!(load_cache(tmp.path()).map(|c| c.models.len()), Some(60));

        // No link but a total: offsets until the total is reached; rows two pages share count once.
        let (origin, seen) = serve_with(|t| match t {
            "/api/v1/models" => (200, page(0, 40, r#""total_count":70"#)),
            "/api/v1/models?offset=40" => (200, page(35, 70, r#""total_count":70"#)),
            _ => (404, "{}".into()),
        })
        .await;
        let c = refresh_from(&client(), &origin, tmp.path()).await.unwrap();
        assert_eq!(c.models.len(), 70);
        assert_eq!(targets(&seen), ["/api/v1/models", "/api/v1/models?offset=40"]);
    }

    #[tokio::test]
    async fn a_list_that_ends_early_or_pages_off_site_is_refused_and_the_cache_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (good, _) = serve(200, answer(&[GLM], 60)).await;
        refresh_from(&client(), &good, tmp.path()).await.unwrap();
        let before = std::fs::read(tmp.path().join(CACHE_FILE)).unwrap();
        type Route = fn(&str) -> (u16, String);
        let cases: [(Route, &str, usize); 7] = [
            // The total says 100, the second page is empty.
            (|t| (200, if t == "/api/v1/models" { page(0, 60, r#""total_count":100"#) } else { page(0, 0, r#""total_count":100"#) }), "ended after 60 of 100", 2),
            // The second page fails.
            (|t| if t == "/api/v1/models" { (200, page(0, 60, r#""links":{"next":"/api/v1/models?offset=60"}"#)) } else { (503, "{}".into()) }, "503", 2),
            // Another site, another path, a link that is not text: not followed.
            (|_| (200, page(0, 60, r#""links":{"next":"http://evil.invalid/api/v1/models?offset=60"}"#)), "leaves", 1),
            (|_| (200, page(0, 60, r#""links":{"next":"/api/v1/keys"}"#)), "leaves", 1),
            (|_| (200, page(0, 60, r#""links":{"next":7}"#)), "not usable", 1),
            // Pages that link back to the first.
            (|t| (200, if t == "/api/v1/models" { page(0, 30, r#""links":{"next":"?offset=30"}"#) } else { page(30, 60, r#""links":{"next":"/api/v1/models"}"#) }), "circle", 2),
            // A list that never ends.
            (|t| {
                let at: usize = t.split("offset=").nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
                (200, page(at, at + 1, &format!(r#""links":{{"next":"/api/v1/models?offset={}"}}"#, at + 1)))
            }, "more pages", MAX_PAGES),
        ];
        for (route, want, requests) in cases {
            let (origin, seen) = serve_with(route).await;
            let err = refresh_from(&client(), &origin, tmp.path()).await.unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
            assert_eq!(seen.lock().unwrap().len(), requests, "{want}: {:?}", targets(&seen));
            assert_eq!(std::fs::read(tmp.path().join(CACHE_FILE)).unwrap(), before, "{want}");
        }
    }

    #[test]
    fn the_next_page_is_on_the_same_list_or_there_is_none() {
        let first = reqwest::Url::parse("https://openrouter.ai/api/v1/models").unwrap();
        let next = |link: Option<&str>, total: Option<u64>, listed: usize, got: usize| next_page(&first, link, total, listed, got).map(|u| u.map(String::from));
        assert_eq!(next(None, None, 500, 500), Ok(None));
        assert_eq!(next(None, Some(500), 500, 500), Ok(None));
        assert_eq!(next(Some("/api/v1/models?offset=500&limit=500"), None, 500, 500), Ok(Some("https://openrouter.ai/api/v1/models?offset=500&limit=500".into())));
        assert_eq!(next(Some("?offset=500"), Some(900), 500, 500), Ok(Some("https://openrouter.ai/api/v1/models?offset=500".into())), "the link wins over the total");
        assert_eq!(next(Some("https://openrouter.ai:443/api/v1/models/?offset=9"), None, 9, 9), Ok(Some("https://openrouter.ai/api/v1/models/?offset=9".into())));
        assert_eq!(next(None, Some(900), 500, 500), Ok(Some("https://openrouter.ai/api/v1/models?offset=500".into())));
        // An empty page ends the list: complete, or an error when the total says more.
        assert_eq!(next(Some("/api/v1/models?offset=500"), None, 500, 0), Ok(None));
        assert!(next(None, Some(900), 500, 0).unwrap_err().contains("500 of 900"));
        for bad in [
            "http://openrouter.ai/api/v1/models?offset=1",
            "https://evil.example/api/v1/models",
            "https://openrouter.ai.evil.example/api/v1/models",
            "//evil.example/api/v1/models",
            "https://user:pw@openrouter.ai/api/v1/models",
            "https://openrouter.ai:8443/api/v1/models",
            "/api/v1/keys",
            "/api/v1/models/../keys",
            "https://openrouter.ai/api/v1/models-other",
        ] {
            assert!(next(Some(bad), None, 1, 1).is_err(), "{bad}");
        }
    }

    // ── the catalog in use ──

    #[test]
    fn set_current_replaces_what_openrouter_models_lists() {
        let _one_at_a_time = TEST_CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = Catalog::embedded().clone();
        let n = c.models.len();
        c.models.push(CatalogModel { id: "probe/set-current-marker".into(), name: "Marker".into(), vendor: "probe".into(), output: vec!["text".into()], ..Default::default() });
        set_current(c);
        assert!(openrouter_models().iter().any(|m| m.id == "probe/set-current-marker"));
        assert!(current().get("probe/set-current-marker").is_some());
        assert!(current().models.len() > n);
    }

    // ── matching ──

    fn ids(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    /// (the provider's vendors, the provider slug, the id it lists) -> the catalog row, from the embedded snapshot.
    #[test]
    fn provider_ids_are_matched_to_snapshot_rows() {
        let c = Catalog::embedded();
        let m = Matcher::new(c);
        let table: &[(&[&str], &str, &str, Option<&str>)] = &[
            // z-ai: case, separators, a variant-only sibling, the provider's own slug spelled differently
            (&[], "z-ai", "glm-4.6", Some("z-ai/glm-4.6")),
            (&["z-ai"], "zai", "GLM-4.6", Some("z-ai/glm-4.6")),
            (&[], "z.ai", "glm-4-6", Some("z-ai/glm-4.6")),
            (&["z-ai"], "zai", "glm-5.3-flash", Some("z-ai/glm-5.3-flash")),
            (&[], "z-ai", "glm-5.1", Some("z-ai/glm-5.1")),
            (&["z-ai"], "z-ai", "glm-9-imaginary", None),
            // deepseek
            (&["deepseek"], "deepseek", "deepseek-chat", Some("deepseek/deepseek-chat")),
            (&["deepseek"], "deepseek", "deepseek-v3.2-exp", Some("deepseek/deepseek-v3.2-exp")),
            (&["deepseek"], "deepseek", "deepseek-reasoner", None),
            (&[], "together", "deepseek-ai/DeepSeek-R1-0528", Some("deepseek/deepseek-r1-0528")),
            // dated ids: the exact dated row when there is one, else the undated model
            (&["anthropic"], "anthropic", "claude-sonnet-4-5-20250929", Some("anthropic/claude-sonnet-4.5")),
            (&["openai"], "openai", "gpt-4o-2024-08-06", Some("openai/gpt-4o-2024-08-06")),
            (&["openai"], "openai", "gpt-4o-2024-12-17", Some("openai/gpt-4o")),
            (&["openai"], "openai", "gpt-4o-mini", Some("openai/gpt-4o-mini")),
            (&["google"], "google", "models/gemini-3-flash-preview", Some("google/gemini-3-flash-preview")),
            (&["google"], "google", "gemini-3.1-pro-preview-05-06", Some("google/gemini-3.1-pro-preview")),
            (&["google"], "google", "gemini-3.5-flash-latest", Some("google/gemini-3.5-flash")),
            // org-prefixed ids of Together and Fireworks
            (&[], "together", "Qwen/Qwen3-235B-A22B-2507", Some("qwen/qwen3-235b-a22b-2507")),
            (&[], "fireworks", "accounts/fireworks/models/glm-4p6", Some("z-ai/glm-4.6")),
            (&[], "fireworks", "accounts/fireworks/models/deepseek-v3p2", Some("deepseek/deepseek-v3.2")),
            // the vendor's own slug resolves a name with no vendor in the id
            (&[], "moonshotai", "kimi-k2.5", Some("moonshotai/kimi-k2.5")),
            // unknown, empty and degenerate
            (&[], "x", "home-grown-7b", None),
            (&[], "x", "", None),
            (&[], "x", "/", None),
            (&[], "x", "glm", None),
            (&[], "", "---", None),
        ];
        for (vendors, slug, id, want) in table {
            let got = m.find(&ids(vendors), slug, id).map(|r| r.id.as_str());
            assert_eq!(got, *want, "{slug} {id}");
            assert_eq!(match_model(c, &ids(vendors), slug, id).map(|r| r.id.as_str()), *want, "match_model {slug} {id}");
        }
    }

    fn cat(rows: &[&str]) -> Catalog {
        Catalog { snapshot_ms: 0, models: rows.iter().map(|id| CatalogModel { id: id.to_string(), name: id.to_string(), vendor: id.split('/').next().unwrap_or("").trim_start_matches('~').to_string(), tools: true, ..Default::default() }).collect() }
    }

    #[test]
    fn an_ambiguous_match_is_no_match() {
        let c = cat(&["acme/foo-1", "bolt/foo-1", "acme/bar-2025-01-02", "acme/bar-2025-03-04", "acme/baz:free", "acme/baz:batch", "acme/qux:batch", "acme/qux-2024-05-06"]);
        let f = |vendors: &[&str], slug: &str, id: &str| match_model(&c, &ids(vendors), slug, id).map(|m| m.id.clone());
        // Two vendors have the name: nothing says which, unless the provider's vendor or the id's prefix does.
        assert_eq!(f(&[], "other", "foo-1"), None);
        assert_eq!(f(&["acme"], "other", "foo-1").as_deref(), Some("acme/foo-1"));
        assert_eq!(f(&[], "bolt", "foo-1").as_deref(), Some("bolt/foo-1"));
        assert_eq!(f(&[], "other", "bolt/foo-1").as_deref(), Some("bolt/foo-1"));
        // Two dated rows and no plain one: either could be meant.
        assert_eq!(f(&["acme"], "acme", "bar-2025-06-07"), None);
        assert_eq!(f(&["acme"], "acme", "bar-2025-03-04").as_deref(), Some("acme/bar-2025-03-04"));
        // Two variants and no plain row.
        assert_eq!(f(&["acme"], "acme", "baz"), None);
        // The exact name, even as a lone variant, beats a dated sibling that would need the date stripped.
        assert_eq!(f(&["acme"], "acme", "qux").as_deref(), Some("acme/qux:batch"));
        assert_eq!(f(&["acme"], "acme", "qux-20240506").as_deref(), Some("acme/qux-2024-05-06"), "the date may be written either way");
    }

    #[test]
    fn a_plain_row_beats_its_variants_aliases_and_dated_siblings() {
        let c = cat(&["acme/m", "acme/m:batch", "acme/m-2025-01-01", "~acme/m-latest"]);
        let f = |id: &str| match_model(&c, &ids(&["acme"]), "acme", id).map(|m| m.id.clone());
        assert_eq!(f("m").as_deref(), Some("acme/m"));
        assert_eq!(f("m-20250101").as_deref(), Some("acme/m-2025-01-01"));
        assert_eq!(f("m-20250202").as_deref(), Some("acme/m"));
        assert_eq!(f("m-latest").as_deref(), Some("~acme/m-latest"), "an alias is matched by its own name");
        assert_eq!(f("M_latest").as_deref(), Some("~acme/m-latest"));
    }

    #[test]
    fn dropping_latest_and_preview_is_only_a_fallback() {
        let c = cat(&["acme/pro", "acme/pro-preview", "acme/flash", "acme/lite-preview"]);
        let f = |id: &str| match_model(&c, &ids(&["acme"]), "acme", id).map(|m| m.id.clone());
        assert_eq!(f("pro-preview").as_deref(), Some("acme/pro-preview"), "the exact name wins over the shorter one");
        assert_eq!(f("flash-preview").as_deref(), Some("acme/flash"));
        assert_eq!(f("flash-latest").as_deref(), Some("acme/flash"));
        assert_eq!(f("lite").as_deref(), Some("acme/lite-preview"));
        assert_eq!(f("flash-preview-04-17").as_deref(), Some("acme/flash"), "date and tag together");
        assert_eq!(f("preview"), None, "a name that is only a tag is not stripped to nothing");
    }

    #[test]
    fn model_numbers_are_not_mistaken_for_dates() {
        let c = cat(&["acme/gpt-4", "acme/mix-8x7b-32768", "acme/net-1024-x"]);
        let f = |id: &str| match_model(&c, &ids(&["acme"]), "acme", id).map(|m| m.id.clone());
        assert_eq!(f("gpt-4-0613").as_deref(), Some("acme/gpt-4"));
        assert_eq!(f("mix-8x7b-32768").as_deref(), Some("acme/mix-8x7b-32768"));
        assert_eq!(f("mix-8x7b").as_deref(), None);
        assert_eq!(f("gpt-5"), None);
        assert_eq!(f("0613"), None, "a date alone is not a name");
    }

    #[test]
    fn caps_come_from_the_matched_row_or_are_unknown() {
        let c = Catalog::embedded();
        let glm = caps_for(c, &ids(&["z-ai"]), "zai", "glm-4.6");
        assert_eq!((glm.vendor.as_deref(), glm.tools), (Some("z-ai"), Some(true)));
        assert_eq!(glm, c.get("z-ai/glm-4.6").unwrap().caps());
        // A row with effort levels hands them to the provider's own id for the model.
        let m = Matcher::new(c);
        let row = c.models.iter().find(|r| !r.id.contains([':', '~']) && !r.reasoning.efforts.is_empty() && m.find(&[], &r.vendor, &r.id).is_some_and(|x| x.id == r.id)).unwrap();
        let name = row.id.rsplit('/').next().unwrap();
        let got = caps_for(c, &[], &row.vendor, name);
        assert!(!got.reasoning.efforts.is_empty());
        assert_eq!(got, row.caps());
        let unknown = caps_for(c, &[], "x", "home-grown-7b");
        assert_eq!(unknown, ModelCaps::default());
        assert_eq!(unknown.tools, None, "unknown tool support is not `no`");
        assert!(unknown.can_drive_agent());
    }

    #[test]
    fn matching_every_snapshot_row_by_its_own_name_is_fast_and_finds_itself_or_nothing_wrong() {
        let c = Catalog::embedded();
        let m = Matcher::new(c);
        let started = std::time::Instant::now();
        let mut wrong = Vec::new();
        for row in &c.models {
            let name = row.id.rsplit('/').next().unwrap_or("");
            if let Some(got) = m.find(&[], "", name)
                && got.id.split(':').next() != row.id.split(':').next()
                && normalize(got.id.rsplit('/').next().unwrap_or("")) != normalize(name)
            {
                wrong.push(format!("{} -> {}", row.id, got.id));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    }

    // ───────────── "free" is over every price key ─────────────

    fn priced(prompt: &str, completion: &str, extra: &[(&str, &str)], out: &[&str]) -> String {
        let mut pricing = format!(r#""prompt":"{prompt}","completion":"{completion}""#);
        for (k, v) in extra {
            pricing.push_str(&format!(r#","{k}":"{v}""#));
        }
        let out: Vec<String> = out.iter().map(|o| format!("\"{o}\"")).collect();
        format!(r#"{{"id":"x/m","name":"M","context_length":8192,"architecture":{{"input_modalities":["text"],"output_modalities":[{}]}},"pricing":{{{pricing}}}}}"#, out.join(","))
    }

    fn row(json: &str) -> CatalogModel { row_from_answer(&serde_json::from_str(json).unwrap()).unwrap() }

    #[test]
    fn zero_tokens_with_a_media_price_is_not_free() {
        let muse = row(&priced("0", "0", &[("image_output", "0.04")], &["text", "image"]));
        assert_eq!(muse.price.as_ref().unwrap().extra.get("image_output"), Some(&0.04), "kept per unit, not per million");
        assert!(!muse.is_free());
        let caps = muse.caps();
        assert!(!caps.price.as_ref().unwrap().is_free(), "the protocol-level check must not say free either");
        assert_eq!(caps.price.as_ref().unwrap().input, Some(0.0));
        for key in ["request", "image", "audio", "audio_output", "web_search", "internal_reasoning", "video_second_1080p"] {
            assert!(!row(&priced("0", "0", &[(key, "0.000001")], &["text"])).is_free(), "{key}");
        }
    }

    #[test]
    fn every_key_zero_is_free_and_roundtrips() {
        let free = row(&priced("0", "0", &[("request", "0"), ("image", "0"), ("image_output", "0")], &["text", "image"]));
        assert!(free.is_free() && free.caps().price.unwrap().is_free());
        let back: CatalogModel = serde_json::from_str(&serde_json::to_string(&free).unwrap()).unwrap();
        assert!(back.is_free());
        assert_eq!(back.price.unwrap().extra.len(), 3);
        // A plain text row with no extra keys is free when both token prices are zero.
        assert!(row(&priced("0", "0", &[], &["text"])).is_free());
        assert!(!row(&priced("0", "0.000001", &[], &["text"])).is_free());
    }

    #[test]
    fn unknown_or_malformed_prices_are_never_free() {
        assert!(!row(&priced("0", "0", &[("image_output", "abc")], &["text"])).is_free());
        assert!(!row(&priced("0", "0", &[("request", "-1")], &["text"])).is_free());
        assert!(!row(&priced("-1", "-1", &[], &["text"])).is_free(), "a router with no fixed price");
        let nan: CatalogModel = serde_json::from_str(r#"{"id":"a/b","name":"B","vendor":"a","price":{"input":0.0,"output":0.0,"extra":{"image":-1.0}}}"#).unwrap();
        assert!(!nan.is_free());
    }

    #[test]
    fn a_snapshot_row_that_makes_media_and_has_no_media_prices_is_not_known_free() {
        // The embedded snapshot predates the extra keys; google/lyria shows 0 / 0 and charges per request.
        let c = Catalog::embedded();
        let media_rows: Vec<&CatalogModel> = c.models.iter().filter(|m| m.output.iter().any(|o| o != "text")).collect();
        assert!(!media_rows.is_empty());
        for m in media_rows.iter().filter(|m| m.price.as_ref().is_some_and(|p| p.extra.is_empty())) {
            assert!(!m.is_free(), "{}", m.id);
            assert!(!m.caps().price.is_some_and(|p| p.is_free()), "{}", m.id);
        }
        assert!(!c.get("google/lyria-4").is_some_and(CatalogModel::is_free));
        // Plain text rows keep their free flag.
        assert!(c.models.iter().any(|m| m.output == ["text"] && m.is_free()), "the snapshot has free text models");
    }

    #[test]
    fn an_oversized_price_table_cannot_shrink_into_free() {
        let mut m = row(&priced("0", "0", &[], &["text"]));
        let mut extra: BTreeMap<String, f64> = (0..40).map(|i| (format!("k{i:02}"), 0.0)).collect();
        extra.insert("zz_expensive".into(), 5.0);
        m.price.as_mut().unwrap().extra = extra;
        let m = sanitize(m).unwrap();
        assert!(!m.is_free());
        assert!(m.price.unwrap().extra.len() <= MAX_LIST);
    }
}
