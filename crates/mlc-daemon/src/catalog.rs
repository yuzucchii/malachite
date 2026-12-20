//! The OpenRouter provider and model catalog at run time (docs/specs/providers.md §4). **Owner: package N2
//! (`backends-registry`).**
//!
//! The binary ships a snapshot; this module keeps a fresher one: a cached file under the data directory, refreshed
//! about daily from OpenRouter's public lists (anonymous GET, no key; off with the `catalog.refresh` setting) and on
//! `Request::RefreshCatalog`. A failed refresh keeps what was there and says why in `CatalogStatus::error`.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where the lists come from (`GET {ORIGIN}/api/v1/models`).
const ORIGIN: &str = "https://openrouter.ai";
/// Setting: `"off"` switches every automatic fetch off.
pub(crate) const REFRESH_SETTING: &str = "catalog.refresh";
/// Refresh at start-up when the catalog in use is older than this.
const STALE_AFTER: Duration = Duration::from_secs(20 * 3600);
const START_DELAY: Duration = Duration::from_secs(30);
const PERIOD: Duration = Duration::from_secs(24 * 3600);

/// What the daemon knows about the catalog besides the catalog itself (one entry per data directory: tests run
/// several daemons in one process).
#[derive(Clone)]
struct Known {
    source: CatalogSource,
    error: Option<String>,
}

fn known() -> &'static Mutex<HashMap<PathBuf, Known>> {
    static K: std::sync::OnceLock<Mutex<HashMap<PathBuf, Known>>> = std::sync::OnceLock::new();
    K.get_or_init(Default::default)
}

fn set_known(dir: &Path, source: Option<CatalogSource>, error: Option<String>) {
    let mut m = known().lock().unwrap_or_else(|e| e.into_inner());
    let e = m.entry(dir.to_path_buf()).or_insert(Known { source: CatalogSource::Snapshot, error: None });
    if let Some(s) = source {
        e.source = s;
    }
    e.error = error;
}

fn cache_dir(core: &Core) -> PathBuf { core.cfg.data_dir.join("catalog") }

fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

fn status(core: &Core) -> CatalogStatus {
    let k = known().lock().unwrap_or_else(|e| e.into_inner()).get(&core.cfg.data_dir).cloned().unwrap_or(Known { source: CatalogSource::Snapshot, error: None });
    let cur = mlc_providers::catalog::current();
    CatalogStatus {
        providers: u32::try_from(mlc_protocol::providers::catalog().len()).unwrap_or(u32::MAX),
        models: u32::try_from(cur.models.len()).unwrap_or(u32::MAX),
        source: k.source,
        fetched_ms: (cur.snapshot_ms > 0).then_some(cur.snapshot_ms),
        error: k.error,
    }
}

fn refresh_is_off(core: &Core) -> bool { matches!(core.store.get_setting(REFRESH_SETTING), Ok(Some(Value::String(s))) if s.trim().eq_ignore_ascii_case("off")) }

/// Starts the refresh schedule (called once at daemon start; never blocks start).
pub(crate) fn start(core: &Arc<Core>) {
    // Base-URL overrides live in the settings table, which the registry built in `Daemon::start` has not seen.
    crate::backends::reload_backends(core);
    // The Google sign-in can appear after a login: looked at every 5 minutes (gemini.md §5).
    crate::google::start(core);
    if refresh_is_off(core) {
        return;
    }
    load_cached(core);
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        // A catalog older than 20 hours is refreshed soon after start (not at once: start-up has other work),
        // and then every day whatever its age.
        let stale = weak.upgrade().is_some_and(|c| !c.is_shutting_down() && now_ms().saturating_sub(mlc_providers::catalog::current().snapshot_ms) > STALE_AFTER.as_millis() as u64);
        if stale {
            tokio::time::sleep(START_DELAY).await;
            if !scheduled_refresh(&weak).await {
                return;
            }
        }
        loop {
            tokio::time::sleep(period_with_jitter()).await;
            if !scheduled_refresh(&weak).await {
                return;
            }
        }
    });
}

/// Makes the cached list (a refresh of an earlier run) the catalog in use. A missing or damaged cache changes nothing.
fn load_cached(core: &Core) {
    if let Some(c) = mlc_providers::catalog::load_cache(&cache_dir(core)) {
        mlc_providers::catalog::set_current(c);
        set_known(&core.cfg.data_dir, Some(CatalogSource::Cache), None);
    }
}

/// One automatic refresh; `false` once the daemon is gone or going.
async fn scheduled_refresh(weak: &std::sync::Weak<Core>) -> bool {
    let Some(core) = weak.upgrade() else { return false };
    if core.is_shutting_down() {
        return false;
    }
    if !refresh_is_off(&core)
        && let Some(e) = refresh_from(&core, ORIGIN).await.error
    {
        tracing::info!("catalog refresh failed: {e}");
    }
    true
}

/// 24 h plus or minus up to an hour, so that machines started together do not ask together.
fn period_with_jitter() -> Duration {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) as u64;
    let jitter = nanos % (2 * 3600);
    PERIOD.saturating_sub(Duration::from_secs(3600)).saturating_add(Duration::from_secs(jitter))
}

pub(crate) async fn refresh(core: &Arc<Core>) -> RpcResult<Response> {
    if refresh_is_off(core) {
        let mut st = status(core);
        st.error = Some("catalog refresh is switched off (setting catalog.refresh)".into());
        return Ok(Response::Catalog(st));
    }
    Ok(Response::Catalog(refresh_from(core, ORIGIN).await))
}

/// Fetch `{origin}/api/v1/models`, validate, store as the cache and make it the catalog in use. Any failure keeps
/// the catalog and the cache file as they were. Publishes `Event::CatalogChanged` either way.
pub(crate) async fn refresh_from(core: &Core, origin: &str) -> CatalogStatus {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ONE_AT_A_TIME.lock().await;
    let result = fetch_and_install(core, origin).await;
    match result {
        Ok(()) => set_known(&core.cfg.data_dir, Some(CatalogSource::Live), None),
        Err(e) => set_known(&core.cfg.data_dir, None, Some(e)),
    }
    let st = status(core);
    core.publish(Event::CatalogChanged(st.clone()));
    st
}

async fn fetch_and_install(core: &Core, origin: &str) -> Result<(), String> {
    // The catalog crate fetches, validates, and replaces the cache file only with a list it accepts.
    let catalog = mlc_providers::catalog::refresh_from(&mlc_search::http_client(), origin, &cache_dir(core)).await?;
    mlc_providers::catalog::set_current(catalog);
    crate::tuning::forget_models(core);
    Ok(())
}

/// `current()` is process-wide: tests that change or read it exactly take turns.
#[cfg(test)]
pub(crate) mod test_support {
    pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_auth::{AuthManager, MemoryTokenStore};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::test_support::SERIAL;
    use serde_json::json;

    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let e = mlc_providers::catalog::Catalog::embedded();
            mlc_providers::catalog::set_current(mlc_providers::catalog::Catalog { snapshot_ms: e.snapshot_ms, models: e.models.clone() });
        }
    }

    fn core(dir: &Path) -> Arc<Core> {
        let cfg = crate::config::DaemonConfig::with_data_dir(dir);
        let store = mlc_store::Store::open(cfg.db_path()).unwrap();
        let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default()))
    }

    /// A one-purpose HTTP server: answers every request with the same status and body, remembers the request heads.
    async fn serve(status: u16, body: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let heads: Arc<Mutex<Vec<String>>> = Default::default();
        let seen = heads.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (body, seen) = (body.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&buf).into_owned());
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (origin, heads)
    }

    /// An answer of OpenRouter's `/api/v1/models` (the catalog crate wants at least 50 usable rows).
    fn answer(ids: &[&str]) -> Vec<u8> {
        let mut data: Vec<Value> = ids.iter().map(|id| row(id)).collect();
        data.extend((0..60).map(|i| row(&format!("filler/model-{i}"))));
        serde_json::to_vec(&json!({ "data": data })).unwrap()
    }

    fn row(id: &str) -> Value {
        json!({
            "id": id, "name": format!("Name of {id}"), "context_length": 200000,
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
            "top_provider": {"max_completion_tokens": 64000},
            "pricing": {"prompt": "0.000003", "completion": "0.000015", "input_cache_read": "0.0000003"},
            "supported_parameters": ["tools", "reasoning"],
            "reasoning": {"supported_efforts": ["low", "high"], "default_effort": "high"},
            "is_open_weight": false, "created": 1700000000
        })
    }

    fn cache_files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir.join("catalog")).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    #[tokio::test]
    async fn a_good_answer_becomes_the_catalog_and_the_cache_and_is_announced() {
        let _turn = SERIAL.lock().await;
        let _restore = Restore;
        let tmp = tempfile::tempdir().unwrap();
        let core = core(tmp.path());
        let mut events = core.bus.subscribe();
        let (origin, heads) = serve(200, answer(&["anthropic/claude-test", "zzz/other"])).await;

        let st = refresh_from(&core, &origin).await;
        assert_eq!(st.error, None);
        assert_eq!((st.models, st.source), (62, CatalogSource::Live));
        assert_eq!(st.providers as usize, mlc_protocol::providers::catalog().len());
        assert!(st.fetched_ms.is_some_and(|ms| ms > 1_700_000_000_000));
        let cur = mlc_providers::catalog::current();
        let m = cur.get("anthropic/claude-test").expect("the fetched model is in use");
        assert_eq!((m.vendor.as_str(), m.context, m.max_out), ("anthropic", 200000, Some(64000)));
        assert!(m.caps().reasoning.supported && m.caps().vision);
        assert_eq!(cache_files(tmp.path()), [mlc_providers::catalog::CACHE_FILE], "the cache, and no scratch files");
        assert!(matches!(events.try_recv(), Ok(Event::CatalogChanged(s)) if s == st));

        // Anonymous: the path, a user agent, and no credentials.
        let head = heads.lock().unwrap()[0].to_lowercase();
        assert!(head.starts_with("get /api/v1/models "), "{head}");
        assert!(head.contains("user-agent: malachite/") && !head.contains("authorization") && !head.contains("cookie"));
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_catalog_and_the_cache_and_says_why() {
        let _turn = SERIAL.lock().await;
        let _restore = Restore;
        let tmp = tempfile::tempdir().unwrap();
        let core = core(tmp.path());
        let (good, _) = serve(200, answer(&["a/one"])).await;
        assert_eq!(refresh_from(&core, &good).await.models, 61);
        let cache = tmp.path().join("catalog").join(mlc_providers::catalog::CACHE_FILE);
        let before = std::fs::read(&cache).unwrap();

        let (down, _) = serve(503, b"overloaded".to_vec()).await;
        let (junk, _) = serve(200, b"<html>not json</html>".to_vec()).await;
        let (empty, _) = serve(200, br#"{"data":[]}"#.to_vec()).await;
        let (wrong, _) = serve(200, br#"{"data":[{"name":"no id"},{"id":7},42,null]}"#.to_vec()).await;
        for origin in [down, junk, empty, wrong] {
            let st = refresh_from(&core, &origin).await;
            assert!(st.error.as_deref().is_some_and(|e| !e.is_empty()), "no error for {origin}");
            assert_eq!((st.models, st.source), (61, CatalogSource::Live), "the catalog in use is untouched");
            assert_eq!(std::fs::read(&cache).unwrap(), before, "the cache is untouched");
        }
        // Nothing listens there at all.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert!(refresh_from(&core, &dead).await.error.is_some());
        assert_eq!(cache_files(tmp.path()).len(), 1);
        // The next good answer clears the error.
        let st = refresh_from(&core, &good).await;
        assert_eq!((st.error, st.models), (None, 61));
    }

    #[tokio::test]
    async fn the_cache_of_an_earlier_run_is_used_unless_it_is_damaged() {
        let _turn = SERIAL.lock().await;
        let _restore = Restore;
        let tmp = tempfile::tempdir().unwrap();
        let core = core(tmp.path());
        let (origin, _) = serve(200, answer(&["cached/model"])).await;
        refresh_from(&core, &origin).await;
        let file = tmp.path().join("catalog").join(mlc_providers::catalog::CACHE_FILE);
        let good = std::fs::read(&file).unwrap();

        // A new run starts on the embedded snapshot.
        mlc_providers::catalog::set_current(mlc_providers::catalog::Catalog::embedded().clone());

        std::fs::write(&file, b"{ truncated").unwrap();
        load_cached(&core);
        assert!(mlc_providers::catalog::current().get("cached/model").is_none(), "a damaged cache changes nothing");

        std::fs::write(&file, good).unwrap();
        load_cached(&core);
        assert!(mlc_providers::catalog::current().get("cached/model").is_some());
        assert_eq!(status(&core).source, CatalogSource::Cache);
    }

    #[tokio::test]
    async fn the_setting_off_refuses_a_refresh_without_touching_the_network() {
        let _turn = SERIAL.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let core = core(tmp.path());
        core.store.set_setting(REFRESH_SETTING, &json!("off")).unwrap();
        let Ok(Response::Catalog(st)) = refresh(&core).await else { panic!("a status is the answer") };
        assert!(st.error.is_some_and(|e| e.contains("catalog.refresh")));
        assert!(refresh_is_off(&core));
    }
}
