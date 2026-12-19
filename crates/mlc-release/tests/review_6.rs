//! Adversarial review 6: URL rules are lexical only (SSRF / internal probing).
//!
//! The feed base, a signed artifact `url`, and every redirect only have to be `https`; loopback, private,
//! link-local and numeric-spelled hosts all pass. A feed host that answers with `302 -> https://169.254.169.254/`
//! (or a hijacked CDN) makes the updater send GET requests to services inside the user's machine or network.
//! Bodies are discarded (artifacts are hash-checked) so this is blind probing, not data theft.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::feed::HttpFeed;
use support::*;

#[test]
fn an_https_feed_on_an_internal_address_is_refused() {
    let mut accepted = Vec::new();
    for base in [
        "https://127.0.0.1:8443/feed",
        "https://localhost/feed",
        "https://169.254.169.254/latest/meta-data",
        "https://10.0.0.5/feed",
        "https://192.168.1.1/feed",
        "https://2130706433/feed",
        "https://0x7f.1/feed",
        "https://[::1]/feed",
    ] {
        if HttpFeed::new_with(base, false).is_ok() {
            accepted.push(base);
        }
    }
    assert!(accepted.is_empty(), "feed bases accepted although they name this machine or an internal network: {accepted:?}");
}

#[test]
fn a_signed_artifact_url_on_an_internal_address_is_refused_by_the_manifest_rules() {
    let release = Release::new("0.3.0");
    let mut accepted = Vec::new();
    for url in ["https://127.0.0.1/x", "https://169.254.169.254/x", "https://10.1.2.3/x", "https://2130706433/x", "https://0177.0.0.1/x"] {
        let mut manifest = release.manifest();
        manifest.artifacts[0].url = Some(url.into());
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        if mlc_release::manifest::Manifest::parse(&bytes).is_ok() {
            accepted.push(url);
        }
    }
    assert!(accepted.is_empty(), "artifact urls accepted although they point at loopback, link-local, private or numeric hosts: {accepted:?}");
}
