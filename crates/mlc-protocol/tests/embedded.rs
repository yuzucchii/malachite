//! The identity a binary embeds (`embed_build_info!`) can be read from the file, without running it
//! (docs/specs/updates.md §3.5). Run in release too: the linker must not strip the blob.

mlc_protocol::embed_build_info!("embedded-test");

#[test]
fn the_binary_carries_its_identity_and_it_can_be_read_back_from_the_file() {
    let exe = std::env::current_exe().unwrap();
    let b = mlc_protocol::build::read_embedded(&exe).expect("this test binary embeds its identity");
    assert_eq!(b.product, "malachite");
    assert_eq!(b.component, "embedded-test");
    assert_eq!(b.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(b.commit, mlc_protocol::build::COMMIT);
    assert_eq!(b.channel, mlc_protocol::build::CHANNEL);
    assert_eq!((b.api, b.min_peer_api), (mlc_protocol::build::API_LEVEL, mlc_protocol::build::MIN_PEER_API));
    assert!(b.caps.is_empty() && b.wants.is_empty(), "the blob has identity only");
}
