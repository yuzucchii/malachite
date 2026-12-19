//! Adversarial review 9: "signed" is a label that nothing authenticates after staging.
//!
//! `Staging::commit(.., Source::Signed { keyids })` only checks that the signature bytes and the key id list are
//! non-empty, and `Releases::reverify` (the pre-activation check of spec §7.1) hashes files against the
//! release's own `release.json` without ever looking at `release.json.sig` again. A writer with the user's
//! rights (not a sandboxed agent, which cannot write there) can therefore swap a binary, rewrite `release.json`
//! to match, and the release stays "signed by <key>" in `mlc update status`, in the GUI, and for the activation
//! preconditions. Defence in depth: the signature should be re-verified from the stored bytes before a
//! release is activated, and `Source::Signed` should only be constructible from a verification result.

mod layout_common;

use layout_common::*;
use mlc_release::layout::Source;
use mlc_release::manifest::ReleaseId;
use std::fs;

#[test]
fn a_release_with_a_signature_that_is_not_a_signature_must_not_be_labelled_signed() {
    let fx = Fx::new();
    let files = Files::new("a", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let info = staging.commit(&fx.rel, &m, &bytes, b"x", Source::Signed { keyids: vec!["not-even-a-key-id".into()] });
    assert!(
        info.as_ref().map_or(true, |i| !i.signed),
        "a release whose signature file is the single byte `x` and whose key id is `not-even-a-key-id` is stored as signed \
         (signed_by = {:?})",
        info.map(|i| i.signed_by)
    );
}

#[test]
fn reverify_must_notice_a_swapped_binary_with_a_rewritten_manifest_in_a_release_that_claims_a_signature() {
    let fx = Fx::new();
    let info = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let id = ReleaseId::parse(&info.id).unwrap();
    let dir = fx.rel.dir(&id);

    // Swap mlcd and make release.json and meta.json agree with the new bytes (same user rights).
    let evil = b"#!/bin/sh\necho owned\n".to_vec();
    force_write(&dir.join("bin/mlcd"), &evil);
    let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("release.json")).unwrap()).unwrap();
    for a in manifest["artifacts"].as_array_mut().unwrap() {
        if a["name"] == "mlcd" {
            a["size"] = evil.len().into();
            a["sha256"] = mlc_release::verify::sha256_hex(&evil).into();
        }
    }
    force_write(&dir.join("release.json"), &serde_json::to_vec_pretty(&manifest).unwrap());

    let still_ok = fx.rel.reverify(&id).is_ok();
    let signed = fx.rel.get(&id).map(|i| i.signed).unwrap_or(false);
    assert!(
        !(still_ok && signed),
        "reverify passes and the release is still reported as signed although release.json no longer is the document the \
         stored release.json.sig covers (the signature is never re-checked)"
    );
}
