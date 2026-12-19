//! `HttpFeed` against a hand-rolled local server that behaves like a broken or hostile one (spec §6): bodies
//! that are too long, lie about their length or never end, servers that stall, redirects that must be refused,
//! and the rules about which URLs may be fetched at all.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::feed::{Feed, HttpFeed};
use mlc_release::manifest::{Artifact, ArtifactKind, Manifest};
use mlc_release::ReleaseError;
use mlc_release::updater::{Available, CheckOutcome, Updater};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};
use support::*;

const MLC: &str = "/stable/macos-aarch64/files/0.3.0/bin/mlc";
const MLCD: &str = "/stable/macos-aarch64/files/0.3.0/bin/mlcd";
const RELEASE_JSON: &str = "/stable/macos-aarch64/release.json";

fn nop() -> impl Fn(&str, u64, u64) + Send + Sync {
    |_, _, _| {}
}

async fn available(updater: &Updater) -> Box<Available> {
    match updater.check().await.unwrap() {
        CheckOutcome::Available(found) => found,
        other => panic!("expected an available release, got {other:?}"),
    }
}

/// A rig with 0.3.0 published, the release found, and the server.
async fn rig_with_release() -> (Rig, Box<Available>) {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0").asset("assets/defaults/widgets/hello.kdl", b"hello".to_vec()));
    let found = available(&rig.updater).await;
    (rig, found)
}

fn server(rig: &Rig) -> &TestServer {
    rig.server.as_ref().unwrap()
}

fn nothing_left(rig: &Rig) {
    assert!(rig.world.installed_ids().is_empty(), "nothing is installed");
    assert!(rig.world.staging_leftovers().is_empty(), "the staging directory is gone");
}

/// Wait until `endless_ended` is at least `n` (the server saw the client hang up).
async fn wait_ended(server: &TestServer, n: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if server.state.endless_ended.load(std::sync::atomic::Ordering::Relaxed) >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the client never hung up on the endless body");
}

// ───────────────────────────────────── what is sent ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_get_requests_with_only_the_user_agent_as_identity() {
    let (rig, found) = rig_with_release().await;
    rig.updater.stage(&found, &nop()).await.unwrap();
    let hits = server(&rig).hits();
    // manifest, signature, keys.json (absent), then 6 artifacts.
    assert!(hits.len() >= 9, "{hits:?}");
    let expected_agent = format!("malachite-updater/{}", env!("CARGO_PKG_VERSION"));
    for hit in &hits {
        assert_eq!(hit.method, "GET", "{hit:?}");
        assert_eq!(hit.header("user-agent"), Some(expected_agent.as_str()), "{hit:?}");
        for (name, _) in &hit.headers {
            assert!(["host", "user-agent", "accept"].contains(&name.as_str()), "unexpected request header {name} in {hit:?}");
        }
    }
    // The paths are exactly the layout of §5.1.
    let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
    for expected in [
        "/keys.json",
        "/stable/macos-aarch64/release.json",
        "/stable/macos-aarch64/release.json.sig",
        "/stable/macos-aarch64/files/0.3.0/bin/mlcd",
        "/stable/macos-aarch64/files/0.3.0/assets/defaults/widgets/hello.kdl",
    ] {
        assert!(paths.contains(&expected), "{expected} was not requested: {paths:?}");
    }
}

// ───────────────────────────────────── bodies that are wrong ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_longer_than_the_manifest_says_is_cut_off() {
    let (rig, found) = rig_with_release().await;
    server(&rig).rule(MLC, Rule::ChunkedPlus(10_000));
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::ArtifactMismatch { name, reason } if name == "mlc" && reason.contains("more than")), "{err:?}");
    nothing_left(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_one_byte_too_long_is_refused() {
    let (rig, found) = rig_with_release().await;
    server(&rig).rule(MLC, Rule::ChunkedPlus(1));
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::ArtifactMismatch { .. }), "{err:?}");
    nothing_left(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lying_content_length_is_refused_before_a_byte_is_stored() {
    let (rig, found) = rig_with_release().await;
    let size = found.manifest.artifact("mlc").unwrap().size;
    for lie in [size + 1, size - 1, 0, 1 << 40] {
        server(&rig).rule(MLC, Rule::Length(lie));
        let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
        assert!(matches!(&err, ReleaseError::ArtifactMismatch { name, reason } if name == "mlc" && reason.contains("announces")), "length {lie}: {err:?}");
        nothing_left(&rig);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_body_is_cut_off_after_the_declared_size() {
    let (rig, found) = rig_with_release().await;
    server(&rig).rule(MLCD, Rule::Endless);
    let started = Instant::now();
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::ArtifactMismatch { name, reason } if name == "mlcd" && reason.contains("more than")), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(20), "it must not read forever");
    nothing_left(&rig);
    // The client hung up, and the server could not get much into the socket before that.
    wait_ended(server(&rig), 1).await;
    let sent = server(&rig).state.endless_sent.load(std::sync::atomic::Ordering::Relaxed);
    assert!(sent < 32 << 20, "the server managed to send {sent} bytes into an endless body");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_manifest_is_cut_off_at_the_cap() {
    let (rig, _found) = rig_with_release().await;
    server(&rig).rule(RELEASE_JSON, Rule::Endless);
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::TooLarge { limit, .. } if limit == 1 << 20), "{err:?}");
    wait_ended(server(&rig), 1).await;
    let sent = server(&rig).state.endless_sent.load(std::sync::atomic::Ordering::Relaxed);
    assert!(sent < 32 << 20, "sent {sent}");
    assert!(rig.world.state().last_error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_document_is_refused_by_its_announced_length() {
    let (rig, _found) = rig_with_release().await;
    for (path, limit) in [(RELEASE_JSON, 1u64 << 20), ("/stable/macos-aarch64/release.json.sig", 16 << 10)] {
        server(&rig).rule(path, Rule::Length(limit + 1));
        let err = rig.updater.check().await.unwrap_err();
        assert!(matches!(err, ReleaseError::TooLarge { limit: l, .. } if l == limit), "{path}: {err:?}");
        server(&rig).remove_rule(path);
    }
    server(&rig).rule(RELEASE_JSON, Rule::Body(vec![b' '; (1 << 20) + 1]));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::TooLarge { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_that_stops_early_is_an_error() {
    let (rig, found) = rig_with_release().await;
    server(&rig).rule(MLC, Rule::Cut(100));
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::Network(_) | ReleaseError::ArtifactMismatch { .. }), "{err:?}");
    nothing_left(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_side_content_encoding_is_refused() {
    let (rig, found) = rig_with_release().await;
    server(&rig).rule(MLC, Rule::Encoded(vec![0x1f, 0x8b, 0x08, 0x00]));
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("Content-Encoding")), "{err:?}");
    nothing_left(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_statuses_are_network_errors_and_nothing_is_installed() {
    let (rig, found) = rig_with_release().await;
    for status in [403u16, 404, 500] {
        server(&rig).rule(MLC, Rule::Status(status));
        let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
        assert!(matches!(&err, ReleaseError::Network(m) if m.contains(&format!("HTTP {status}"))), "{status}: {err:?}");
        nothing_left(&rig);
    }
    server(&rig).remove_rule(MLC);
    server(&rig).rule(RELEASE_JSON, Rule::Status(404));
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("HTTP 404")), "{err:?}");
}

// ───────────────────────────────────── servers that stall ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_never_answers_is_a_network_error_within_the_timeout() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    let mut feed = rig.world.http_feed(server(&rig));
    feed.request_timeout = Duration::from_millis(400);
    let updater = rig.world.updater(Box::new(feed));
    server(&rig).rule(RELEASE_JSON, Rule::Hang);

    let started = Instant::now();
    let err = updater.check().await.unwrap_err();
    let took = started.elapsed();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("timed out")), "{err:?}");
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(5), "took {took:?}");
    assert!(rig.world.state().last_error.as_deref().is_some_and(|e| e.contains("timed out")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_drips_is_cut_off_by_the_idle_timeout() {
    let (rig, found) = rig_with_release().await;
    let mut feed = rig.world.http_feed(server(&rig));
    feed.idle_timeout = Duration::from_millis(300);
    let updater = rig.world.updater(Box::new(feed));
    // One byte a second of a 3 KB artifact would take an hour; the silence between bytes is what is limited.
    server(&rig).rule(MLC, Rule::Drip(1000));
    let started = Instant::now();
    let err = updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("timed out")), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    nothing_left(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_whole_request_has_a_deadline_too() {
    let (rig, found) = rig_with_release().await;
    let mut feed = rig.world.http_feed(server(&rig));
    // Bytes keep coming (so the idle timeout never fires), but the request as a whole is too slow.
    feed.request_timeout = Duration::from_millis(500);
    feed.idle_timeout = Duration::from_secs(30);
    let updater = rig.world.updater(Box::new(feed));
    server(&rig).rule(MLC, Rule::Drip(100));
    let started = Instant::now();
    let err = updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("timed out")), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    nothing_left(&rig);
}

#[tokio::test]
async fn a_refused_connection_is_a_network_error() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let feed = HttpFeed::new_with(&format!("http://127.0.0.1:{port}"), true).unwrap();
    let started = Instant::now();
    let err = feed.manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("could not connect")), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(feed.key_statement().await.is_err());
}

// ───────────────────────────────────── redirects ─────────────────────────────────────

/// `release.json` is answered by a chain of `hops` redirects ending in the real manifest.
fn redirect_chain(rig: &Rig, hops: usize, manifest: &[u8]) {
    let mut from = RELEASE_JSON.to_owned();
    for i in 1..=hops {
        let to = format!("/hop{i}");
        server(rig).rule(&from, Rule::Redirect(to.clone()));
        from = to;
    }
    server(rig).rule(&from, Rule::Body(manifest.to_vec()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_to_three_redirects_are_followed() {
    let rig = Rig::new(Kind::Http).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    redirect_chain(&rig, 3, &published.manifest_bytes);
    let raw = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap();
    assert_eq!(raw.manifest, published.manifest_bytes);
    assert_eq!(raw.signature, published.sig_bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fourth_redirect_is_refused() {
    let rig = Rig::new(Kind::Http).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    redirect_chain(&rig, 4, &published.manifest_bytes);
    let err = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("more than 3 redirects")), "{err:?}");
    // It stopped at the limit instead of following the chain to its end.
    assert!(server(&rig).hits_for("/hop4").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_loop_is_cut_off() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    server(&rig).rule(RELEASE_JSON, Rule::Redirect(RELEASE_JSON.into()));
    let err = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(_)), "{err:?}");
    assert_eq!(server(&rig).hits_for("release.json").len(), 4, "the original request and three redirects");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_to_plain_http_elsewhere_is_refused_without_connecting() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    for location in [
        "http://updates.example.com/stable/macos-aarch64/release.json",
        "http://127.0.0.1.evil.example/x",
        "http://user:pw@127.0.0.1:1/x",
        "ftp://updates.example.com/x",
        "file:///etc/passwd",
        "https://user:pw@updates.example.com/x",
    ] {
        server(&rig).rule(RELEASE_JSON, Rule::Redirect(location.into()));
        let err = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap_err();
        assert!(matches!(&err, ReleaseError::Network(m) if m.contains("redirect")), "{location}: {err:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_between_loopback_names_is_followed_under_the_switch() {
    let rig = Rig::new(Kind::Http).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    redirect_chain(&rig, 1, &published.manifest_bytes);
    // `localhost` instead of `127.0.0.1`: still plain http to loopback, which the switch covers.
    let other = format!("http://localhost:{}/hop1", server(&rig).addr.port());
    server(&rig).rule(RELEASE_JSON, Rule::Redirect(other));
    let raw = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap();
    assert_eq!(raw.manifest, published.manifest_bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_to_https_is_followed_to_the_connection_attempt() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    // Nothing listens there (the name does not resolve): the point is that policy lets https through to a public name
    // (an https redirect to loopback or a private address is refused, see the test after this one).
    server(&rig).rule(RELEASE_JSON, Rule::Redirect("https://updates-redirect-target.invalid:1/x".into()));
    let err = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if !m.contains("refused: ")), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The localhost switch (on in this rig) covers loopback only, so these are private and link-local targets.
async fn a_redirect_to_an_internal_address_is_refused_before_any_connection() {
    for target in ["https://169.254.169.254/latest/meta-data", "https://10.0.0.5/x", "https://192.168.1.1/x", "https://[fd00::1]/x"] {
        let rig = Rig::new(Kind::Http).await;
        rig.world.publish(&Release::new("0.3.0"));
        server(&rig).rule(RELEASE_JSON, Rule::Redirect(target.into()));
        let err = rig.world.http_feed(server(&rig)).manifest("stable", "macos-aarch64").await.unwrap_err();
        assert!(matches!(&err, ReleaseError::Network(m) if m.contains("refused: ") && m.contains("internal network")), "{target}: {err:?}");
    }
}

// ───────────────────────────────────── which URLs may be used ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_needs_the_switch_and_the_switch_only_covers_loopback() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    let base = server(&rig).base();

    // Without the switch the constructor refuses, and so does a feed whose switch was turned off afterwards.
    assert!(matches!(HttpFeed::new_with(&base, false), Err(ReleaseError::Network(_))));
    let mut feed = HttpFeed::new_with(&base, true).unwrap();
    feed.allow_localhost_http = false;
    let err = feed.manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(_)), "{err:?}");
    assert!(feed.key_statement().await.is_err());
    assert!(server(&rig).hits().is_empty(), "no request left the process");

    // The base cannot be swapped for something else either.
    let mut feed = HttpFeed::new_with(&base, true).unwrap();
    feed.base = "http://updates.example.com/feed".into();
    assert!(feed.manifest("stable", "macos-aarch64").await.is_err());
    feed.base = "https://user:pw@updates.example.com/feed".into();
    assert!(feed.manifest("stable", "macos-aarch64").await.is_err());
    assert!(server(&rig).hits().is_empty());

    // And with the switch on it works.
    let raw = HttpFeed::new_with(&base, true).unwrap().manifest("stable", "macos-aarch64").await.unwrap();
    assert!(!raw.manifest.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_pieces_never_become_part_of_a_url() {
    let rig = Rig::new(Kind::Http).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    let feed = rig.world.http_feed(server(&rig));
    for channel in ["..", "../..", "stable/../..", "a b", "", "stable?x=1", "stable#x"] {
        assert!(feed.manifest(channel, "macos-aarch64").await.is_err(), "channel {channel:?}");
        assert!(feed.manifest("stable", channel).await.is_err(), "platform {channel:?}");
    }
    let art = published.manifest.artifact("mlcd").unwrap().clone();
    let dest = rig.world.tmp.path().join("out");
    for path in ["../../../etc/passwd", "/etc/passwd", "bin//mlcd", "bin/./mlcd", "bin/mlcd?x=1"] {
        let mut bad = art.clone();
        bad.path = path.into();
        let err = feed.download(&published.manifest, &bad, &dest, &nop()).await.unwrap_err();
        assert!(matches!(err, ReleaseError::BadPath(_)), "{path}: {err:?}");
    }
    let mut bad_manifest = published.manifest.clone();
    bad_manifest.version = "../0.3.0".into();
    assert!(feed.download(&bad_manifest, &art, &dest, &nop()).await.is_err());
    assert!(!dest.exists());
    assert!(server(&rig).hits().is_empty(), "nothing hostile was ever requested");
}

// ───────────────────────────────────── the key statement over HTTP ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_key_statement_is_none_and_an_unsigned_one_is_an_error() {
    let rig = Rig::new(Kind::Http).await;
    let feed = rig.world.http_feed(server(&rig));
    assert!(feed.key_statement().await.unwrap().is_none(), "404");
    // Object stores answer 403 for what is not there.
    server(&rig).rule("/keys.json", Rule::Status(403));
    assert!(feed.key_statement().await.unwrap().is_none());
    server(&rig).clear_rules();

    rig.world.publish_statement(b"{\"serial\": 1}", None);
    assert!(matches!(feed.key_statement().await.unwrap_err(), ReleaseError::BadSignature(_)));
    rig.world.publish_statement(b"{\"serial\": 1}", Some(b"{\"format\":1,\"signatures\":[]}"));
    let raw = feed.key_statement().await.unwrap().unwrap();
    assert_eq!(raw.manifest, b"{\"serial\": 1}");
    // A server error is an error, not "no statement".
    server(&rig).rule("/keys.json", Rule::Status(500));
    assert!(matches!(feed.key_statement().await.unwrap_err(), ReleaseError::Network(_)));
}

// ───────────────────────────────────── downloading to a file ─────────────────────────────────────

fn hand_built(url: Option<String>, data: &[u8]) -> (Manifest, Artifact) {
    let mut manifest = Release::new("0.3.0").manifest();
    let art = Artifact {
        name: "blob".into(),
        kind: ArtifactKind::Asset,
        path: "assets/blob".into(),
        size: data.len() as u64,
        sha256: mlc_release::verify::sha256_hex(data),
        mode: 0o644,
        url,
    };
    manifest.artifacts.push(art.clone());
    (manifest, art)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_with_its_own_url_is_fetched_from_there_when_the_url_is_allowed() {
    let rig = Rig::new(Kind::Http).await;
    let data = filler("blob", 5000);
    let (manifest, art) = hand_built(Some(format!("{}/cdn/blob", server(&rig).base())), &data);
    server(&rig).rule("/cdn/blob", Rule::Body(data.clone()));
    let dest = rig.world.tmp.path().join("blob");
    rig.world.http_feed(server(&rig)).download(&manifest, &art, &dest, &nop()).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(server(&rig).hits().len(), 1);

    // The same url with the switch off is refused before any request.
    let before = server(&rig).hits().len();
    let mut off = rig.world.http_feed(server(&rig));
    off.allow_localhost_http = false;
    let dest2 = rig.world.tmp.path().join("blob2");
    assert!(off.download(&manifest, &art, &dest2, &nop()).await.is_err());
    assert!(!dest2.exists());
    assert_eq!(server(&rig).hits().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_never_overwrites_and_cleans_up_after_itself() {
    let rig = Rig::new(Kind::Http).await;
    let data = filler("blob", 5000);
    let (manifest, art) = hand_built(Some(format!("{}/cdn/blob", server(&rig).base())), &data);
    let feed = rig.world.http_feed(server(&rig));
    server(&rig).rule("/cdn/blob", Rule::Body(data.clone()));

    // An existing file is not ours: not overwritten, not removed.
    let dest = rig.world.tmp.path().join("existing");
    std::fs::write(&dest, b"keep me").unwrap();
    assert!(matches!(feed.download(&manifest, &art, &dest, &nop()).await.unwrap_err(), ReleaseError::Io(_)));
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep me");

    // A symlink at the destination is not followed.
    let victim = rig.world.tmp.path().join("victim");
    std::fs::write(&victim, b"untouched").unwrap();
    let link = rig.world.tmp.path().join("link");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    assert!(feed.download(&manifest, &art, &link, &nop()).await.is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

    // A transfer that fails leaves no file behind.
    for rule in [Rule::ChunkedPlus(10), Rule::Cut(10), Rule::Body(data[..data.len() - 1].to_vec()), Rule::Status(500)] {
        server(&rig).rule("/cdn/blob", rule.clone());
        let failed = rig.world.tmp.path().join("failed");
        assert!(feed.download(&manifest, &art, &failed, &nop()).await.is_err(), "{rule:?}");
        assert!(!failed.exists(), "{rule:?} left a partial file");
    }
    // A short body is a size mismatch (the declared length was honoured but the manifest wants more).
    server(&rig).rule("/cdn/blob", Rule::Body(data[..data.len() - 1].to_vec()));
    let err = feed.download(&manifest, &art, &rig.world.tmp.path().join("short"), &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::ArtifactMismatch { .. }), "{err:?}");
}
