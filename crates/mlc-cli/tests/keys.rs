//! `mlc keys` and `mlc providers` against a fake `mlcd` that keeps key slots (and never hands a value back) and a
//! fake sub-zero that only says hello. Helpers follow tests/cli.rs.

use mlc_protocol::keys::*;
use mlc_protocol::providers::{ProviderEntry, ProviderKind};
use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

const MLC_TIMEOUT: Duration = Duration::from_secs(60);
const KEY: &str = "sk-or-v1-0123456789abcdefgood";

struct Fake {
    /// provider -> (slot, value); the value stays here, like in the daemon.
    stored: Mutex<Vec<(ProviderId, String, String)>>,
    requests: Mutex<Vec<String>>,
    refresh_error: bool,
}

fn state(id: ProviderId, name: &str, kind: ProviderKind, reach: Reach, keys: ProviderKeys) -> ProviderState {
    ProviderState {
        id,
        name: name.into(),
        kind,
        entry: Some(ProviderEntry { slug: name.to_lowercase(), name: name.into(), kind, key_env: vec!["X_API_KEY".into()], ..Default::default() }),
        keys,
        reach,
        models: Some(3),
        note: None,
    }
}

impl Fake {
    fn providers(&self) -> Vec<ProviderState> {
        let stored = self.stored.lock().unwrap();
        let slots_of = |p: &ProviderId| -> ProviderKeys {
            let slots: Vec<KeySlot> = stored
                .iter()
                .filter(|(q, ..)| q == p)
                .map(|(_, id, v)| KeySlot { id: id.clone(), label: id.clone(), source: KeySource::Stored, hint: mask_hint(v), created_ms: 1, last_used_ms: None, last_check: None })
                .collect();
            ProviderKeys { active: slots.first().map(|s| s.id.clone()), slots, ..Default::default() }
        };
        let or = ProviderId::OpenRouter;
        let groq = ProviderId::Hosted("groq".into());
        let mut groq_keys = slots_of(&groq);
        groq_keys.detected.push(DetectedKey { var: "GROQ_API_KEY".into(), provider: groq.clone(), source: KeySource::ShellRc { var: "GROQ_API_KEY".into(), file: "~/.zshrc".into() }, hint: "…wxyz".into(), saved: false, enabled: true });
        vec![
            state(or.clone(), "OpenRouter", ProviderKind::Gateway, Reach::Direct, slots_of(&or)),
            state(groq, "Groq", ProviderKind::Chat, Reach::Gateway, groq_keys),
            state(ProviderId::Hosted("brave-search".into()), "Brave Search", ProviderKind::Search, Reach::Unavailable, ProviderKeys::default()),
            ProviderState { entry: None, ..state(ProviderId::OpenAi, "OpenAI (ChatGPT sign-in)", ProviderKind::Chat, Reach::Subscription, ProviderKeys::default()) },
        ]
    }

    fn answer(&self, req: Request) -> Result<Response, RpcError> {
        self.requests.lock().unwrap().push(format!("{req:?}"));
        Ok(match req {
            Request::Hello { .. } => Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: None },
            Request::Subscribe { .. } => Response::Ok,
            Request::ListProviders { include_non_chat } => {
                let mut v = self.providers();
                if !include_non_chat {
                    v.retain(|s| s.kind != ProviderKind::Search);
                }
                Response::Providers(v)
            }
            Request::SetKey { provider, slot, key, .. } => {
                if key.contains("reject") {
                    // A careless daemon that echoes the key: the CLI must still not print it.
                    return Err(RpcError::bad_request(format!("provider refused {key}")));
                }
                let slot = slot.unwrap_or_else(|| "default".into());
                let mut s = self.stored.lock().unwrap();
                s.retain(|(p, id, _)| !(p == &provider && id == &slot));
                s.push((provider, slot, key));
                Response::Ok
            }
            Request::TestKey { provider, slot } => {
                let s = self.stored.lock().unwrap();
                let Some((_, _, v)) = s.iter().find(|(p, id, _)| p == &provider && slot.as_ref().is_none_or(|w| w == id)) else {
                    return Err(RpcError::not_found("key"));
                };
                let ok = v.ends_with("good");
                Response::KeyChecked(KeyCheck {
                    ok,
                    message: if ok { "Key accepted".into() } else { "401: the provider rejected this key".into() },
                    checked_ms: now_ms(),
                    detail: ok.then(|| "$4.10 of credit left".into()),
                })
            }
            Request::RemoveKey { provider, slot } => {
                self.stored.lock().unwrap().retain(|(p, id, _)| !(p == &provider && id == &slot));
                Response::Ok
            }
            Request::UseKey { .. } => Response::Ok,
            Request::ImportDetectedKeys { vars } => Response::Imported(ImportReport {
                imported: vec![(ProviderId::Hosted("groq".into()), "default".into())],
                skipped: vars.iter().map(|v| (v.clone(), "not a known key variable".into())).collect(),
            }),
            Request::RefreshCatalog => Response::Catalog(CatalogStatus {
                providers: 135,
                models: 477,
                source: if self.refresh_error { CatalogSource::Cache } else { CatalogSource::Live },
                fetched_ms: Some(now_ms()),
                error: self.refresh_error.then(|| "network unreachable".into()),
            }),
            Request::EnableProviderApi { provider } => Response::ApiEnabled(ApiEnable {
                outcome: if provider == ProviderId::Hosted("google-cloud".into()) { ApiEnableOutcome::PermissionDenied } else { ApiEnableOutcome::Done },
                message: "Your Google account may not turn APIs on in project p-1. It needs the Service Usage Admin role (roles/serviceusage.serviceUsageAdmin).".into(),
                service: "aiplatform.googleapis.com".into(),
                project: "p-1".into(),
                link: Some("https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=p-1".into()),
            }),
            other => return Err(RpcError::bad_request(format!("fake does not know {other:?}"))),
        })
    }
}

async fn serve(stream: UnixStream, f: Arc<Fake>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let result = f.answer(frame.request);
        if write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.is_err() {
            break;
        }
    }
}

async fn serve_sz(stream: UnixStream) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        let result = match frame.request {
            SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fakesz".into(), build: None }),
            _ => Ok(SzResponse::Ok),
        };
        if write_frame(&mut wr, &SzServerFrame::Response { id: frame.id, result }).await.is_err() {
            break;
        }
    }
}

fn listen(sock: &Path) -> UnixListener { UnixListener::bind(sock).unwrap() }

async fn start(dir: &Path, refresh_error: bool) -> (PathBuf, Arc<Fake>) {
    let sock = dir.join("mlcd.sock");
    let fake = Arc::new(Fake { stored: Default::default(), requests: Default::default(), refresh_error });
    let (l, f2) = (listen(&sock), fake.clone());
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(serve(s, f2.clone()));
        }
    });
    let l = listen(&dir.join("sz.sock"));
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(serve_sz(s));
        }
    });
    (sock, fake)
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn mlc(home: &Path, sock: &Path, stdin: Option<&str>, args: &[&str]) -> Out {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", home)
        .env("HOME", home)
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        .env_remove("MLC_NO_AUTOSTART")
        .env("NO_COLOR", "1")
        .kill_on_drop(true)
        .arg("--socket")
        .arg(sock)
        .arg("--no-autostart")
        .args(args)
        .stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(text) = stdin {
        use tokio::io::AsyncWriteExt;
        let mut si = child.stdin.take().unwrap();
        si.write_all(text.as_bytes()).await.unwrap();
        drop(si);
    }
    let o = tokio::time::timeout(MLC_TIMEOUT, child.wait_with_output()).await.expect("mlc timed out").unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into_owned(), stderr: String::from_utf8_lossy(&o.stderr).into_owned() }
}

#[tokio::test]
async fn a_key_from_stdin_is_stored_trimmed_and_never_printed() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, fake) = start(dir.path(), false).await;

    let o = mlc(dir.path(), &sock, Some(&format!("  {KEY}\n")), &["keys", "set", "openrouter", "-", "--activate"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("stored key `default` (…good) for openrouter, active"), "{}", o.stdout);
    assert_eq!(fake.stored.lock().unwrap()[0].2, KEY, "trimmed, whole");
    for text in [&o.stdout, &o.stderr] {
        assert!(!text.contains(KEY));
    }

    // A second key named from a label ends up beside the first.
    let o = mlc(dir.path(), &sock, Some("sk-second-key-0000-1111"), &["keys", "set", "openrouter", "-", "--slot", "work"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("stored key `work`"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["keys", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("openrouter") && o.stdout.contains("default") && o.stdout.contains("…good") && o.stdout.contains('*'), "{}", o.stdout);
    assert!(o.stdout.contains("Detected, not saved") && o.stdout.contains("GROQ_API_KEY") && o.stdout.contains("~/.zshrc"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["--json", "keys", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(!o.stdout.contains(KEY) && !o.stdout.contains("sk-second"), "the states carry hints only");
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["keys"]["slots"].as_array().map(Vec::len), Some(2), "{v}");

    let o = mlc(dir.path(), &sock, None, &["keys", "rm", "openrouter", "work"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(fake.stored.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_daemon_error_that_echoes_the_key_is_scrubbed_and_bad_input_is_refused_early() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, fake) = start(dir.path(), false).await;
    let secret = "sk-reject-me-0123456789";
    let o = mlc(dir.path(), &sock, Some(secret), &["keys", "set", "groq", "-"]).await;
    assert_eq!(o.code, 1);
    assert!(!o.stderr.contains(secret) && !o.stdout.contains(secret), "{}", o.stderr);
    assert!(o.stderr.contains("provider refused <key>"), "{}", o.stderr);

    let before = fake.requests.lock().unwrap().len();
    // The sign-in providers take no key; an empty stdin and a bad slot or provider never reach the daemon.
    let o = mlc(dir.path(), &sock, Some("sk-anything-0123456789"), &["keys", "set", "openai", "-"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("signs in"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, Some("  \n"), &["keys", "set", "groq", "-"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no key given"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, None, &["keys", "use", "groq", "Bad Slot"]).await;
    assert_eq!(o.code, 1);
    let o = mlc(dir.path(), &sock, None, &["keys", "ls", "nosuchprovider"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("unknown provider") && o.stderr.contains("hosted:<slug>"), "{}", o.stderr);
    let sent = fake.requests.lock().unwrap().len();
    assert!(fake.requests.lock().unwrap()[before..].iter().all(|r| !r.contains("SetKey")), "{sent}");
}

#[tokio::test]
async fn test_exits_one_on_a_failed_check_and_shows_the_detail_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _fake) = start(dir.path(), false).await;
    assert_eq!(mlc(dir.path(), &sock, Some(KEY), &["keys", "set", "openrouter", "-"]).await.code, 0);
    assert_eq!(mlc(dir.path(), &sock, Some("sk-bad-key-0123456789"), &["keys", "set", "openrouter", "-", "--slot", "old"]).await.code, 0);

    let o = mlc(dir.path(), &sock, None, &["keys", "test", "openrouter"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("ok  Key accepted") && o.stdout.contains("$4.10 of credit left"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["keys", "test", "openrouter", "old"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stdout.contains("fail  401: the provider rejected this key"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["--json", "keys", "test", "openrouter", "old"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&o.stdout).unwrap()["ok"], false);
}

#[tokio::test]
async fn import_reports_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _fake) = start(dir.path(), false).await;
    let o = mlc(dir.path(), &sock, None, &["keys", "import", "FOO_KEY"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("imported groq as `default`") && o.stdout.contains("skipped FOO_KEY: not a known key variable"), "{}", o.stdout);
}

#[tokio::test]
async fn providers_list_filter_show_and_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _fake) = start(dir.path(), false).await;

    let o = mlc(dir.path(), &sock, None, &["providers", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let (open, groq) = (o.stdout.find("OpenRouter").unwrap(), o.stdout.find("Groq").unwrap());
    assert!(open < groq, "the daemon's order is kept: {}", o.stdout);
    assert!(o.stdout.contains("via OpenRouter") && o.stdout.contains("sign-in") && !o.stdout.contains("Brave"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["providers", "ls", "--all", "BRAVE"]).await;
    assert!(o.stdout.contains("Brave Search") && o.stdout.contains("unavailable") && !o.stdout.contains("Groq"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, None, &["providers", "show", "groq"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("X_API_KEY") && o.stdout.contains("through OpenRouter"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, None, &["providers", "show", "hosted:nope"]).await;
    assert_eq!(o.code, 1);

    let o = mlc(dir.path(), &sock, None, &["providers", "refresh"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("135 providers, 477 models (fetched just now"), "{}", o.stdout);

    let (sock2, _f) = {
        let d2 = dir.path().join("b");
        std::fs::create_dir(&d2).unwrap();
        (start(&d2, true).await.0, d2)
    };
    let o = mlc(&dir.path().join("b"), &sock2, None, &["providers", "refresh"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("network unreachable"), "{}", o.stderr);
}

#[tokio::test]
async fn enable_api_asks_first_and_says_what_google_said() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, fake) = start(dir.path(), false).await;
    let sent = |f: &Fake| f.requests.lock().unwrap().iter().filter(|r| r.starts_with("EnableProviderApi")).count();

    // Without a terminal and without --yes: refused, nothing sent.
    let o = mlc(dir.path(), &sock, None, &["providers", "enable-api", "google-cloud"]).await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("without --yes"), "{}", o.stderr);
    assert_eq!(sent(&fake), 0);

    // Only the Google rows.
    let o = mlc(dir.path(), &sock, None, &["providers", "enable-api", "openrouter", "--yes"]).await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("only google-cloud"), "{}", o.stderr);
    assert_eq!(sent(&fake), 0);

    // With --yes: sent once; a refusal exits 1 with Google's sentence and the page.
    let o = mlc(dir.path(), &sock, None, &["providers", "enable-api", "google-cloud", "--yes"]).await;
    assert_eq!(o.code, 1, "{}", o.stderr);
    assert!(o.stdout.contains("not done:") && o.stdout.contains("roles/serviceusage.serviceUsageAdmin"), "{}", o.stdout);
    assert!(o.stdout.contains("https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=p-1"), "{}", o.stdout);
    assert_eq!(sent(&fake), 1);
    let o = mlc(dir.path(), &sock, None, &["providers", "enable-api", "google-adk", "-y"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("done:"), "{}", o.stdout);
}

#[tokio::test]
async fn agents_cannot_enable_an_api() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, fake) = start(dir.path(), false).await;
    let o = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"))
        .env("MLC_HOME", dir.path())
        .env("HOME", dir.path())
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", dir.path().join("sz.sock"))
        .env("MLC_AGENT_ID", "01ARZ3NDEKTSV4RRFFQ69G5FAV")
        .env("NO_COLOR", "1")
        .arg("--socket")
        .arg(&sock)
        .arg("--no-autostart")
        .args(["providers", "enable-api", "google-cloud", "--yes"])
        .output()
        .await
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("for a person to run"));
    assert!(fake.requests.lock().unwrap().is_empty(), "nothing asked of mlcd");
}
