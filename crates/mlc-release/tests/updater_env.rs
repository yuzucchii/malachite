//! `MLC_UPDATE_ALLOW_LOCALHOST_HTTP` is read by `HttpFeed::new`. This binary has exactly one test, because
//! changing the environment of a process is only sound while no other thread reads it.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::ReleaseError;
use mlc_release::feed::{ENV_ALLOW_LOCALHOST_HTTP, Feed, HttpFeed};
use support::*;

#[test]
fn the_environment_switch_is_exactly_one() {
    assert_eq!(ENV_ALLOW_LOCALHOST_HTTP, "MLC_UPDATE_ALLOW_LOCALHOST_HTTP");
    let set = |value: Option<&str>| {
        // SAFETY: this is the only test of this binary, so no other thread touches the environment.
        unsafe {
            match value {
                Some(v) => std::env::set_var(ENV_ALLOW_LOCALHOST_HTTP, v),
                None => std::env::remove_var(ENV_ALLOW_LOCALHOST_HTTP),
            }
        }
    };

    // Unset, "0", "true", "yes", "": plain http is refused.
    for value in [None, Some("0"), Some("true"), Some("yes"), Some(""), Some("1 ")] {
        set(value);
        assert!(matches!(HttpFeed::new("http://127.0.0.1:9"), Err(ReleaseError::Network(_))), "{value:?}");
        assert!(HttpFeed::new("https://updates.example.com").is_ok());
    }

    // "1": loopback only.
    set(Some("1"));
    assert!(HttpFeed::new("http://127.0.0.1:9").is_ok());
    assert!(HttpFeed::new("http://localhost:9/feed").is_ok());
    assert!(HttpFeed::new("http://updates.example.com").is_err());
    assert!(HttpFeed::new("http://10.0.0.1").is_err());

    // And a real fetch through a feed made that way.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let world = World::new();
        let published = world.publish(&Release::new("0.3.0"));
        let server = TestServer::start(&world.feed).await;
        let feed = HttpFeed::new(&server.base()).unwrap();
        assert!(feed.allow_localhost_http);
        let raw = feed.manifest("stable", "macos-aarch64").await.unwrap();
        assert_eq!(raw.manifest, published.manifest_bytes);
    });

    set(None);
    assert!(HttpFeed::new("http://127.0.0.1:9").is_err());
}
