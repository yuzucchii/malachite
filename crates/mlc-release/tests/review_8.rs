//! Adversarial review 8: a degenerate public key is accepted into a key set, and then anything verifies.
//!
//! `TrustedKey::public_bytes` and `KeyStatement::check_shape` only require 32 well-formed bytes whose hash is the
//! keyid. The encoding of the Ed25519 identity point (`01 00 .. 00`, a point of order 1) passes. Under such a
//! key the all-zero-S signature `R = identity, S = 0` verifies for ANY message, so one rotation statement that
//! slips one such key into the set (a typo or a hostile signer) makes every manifest and every later rotation
//! statement forgeable by anybody. (Verification is the plain RFC 8032 equation, which has no small-order check.)
//! The embedded and rotated sets are the only trust anchor, so the shape check is where this has to be stopped.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use mlc_release::keys::{KeyStatement, SigEntry, SignatureFile, TrustedKey, TrustedKeys, key_id};
use mlc_release::verify::verify_signature;

fn identity_key() -> TrustedKey {
    let mut public = [0u8; 32];
    public[0] = 1;
    TrustedKey { keyid: key_id(&public), alg: "ed25519".into(), public: B64.encode(public), not_before_ms: 0, not_after_ms: None, comment: "degenerate".into() }
}

#[test]
fn a_key_set_with_a_small_order_key_must_not_pass_the_shape_check() {
    let weak = identity_key();
    let statement = KeyStatement { format: 1, serial: 2, issued_ms: 1, threshold: 1, keys: vec![weak.clone()] };
    // First show what such a key is worth: a "signature" anyone can make, valid for any message.
    let set = TrustedKeys { format: 1, serial: 2, threshold: 1, keys: vec![weak.clone()] };
    let mut sig = [0u8; 64];
    sig[0] = 1; // R = identity, S = 0
    let file = SignatureFile { format: 1, signatures: vec![SigEntry { keyid: weak.keyid.clone(), alg: "ed25519".into(), sig: B64.encode(sig) }] };
    let forged = verify_signature(&set, b"any manifest bytes at all", &serde_json::to_vec(&file).unwrap(), 10);

    assert!(
        statement.check_shape().is_err() || forged.is_err(),
        "check_shape accepts a key set whose only key is the identity point, and a signature nobody had to compute \
         ({forged:?}) verifies under it: the shape check must refuse small-order and non-canonical public keys"
    );
}
