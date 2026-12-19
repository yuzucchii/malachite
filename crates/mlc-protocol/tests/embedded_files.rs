//! `read_embedded` on files: no blob, a missing file, a blob that straddles the 1 MiB read boundary.
//! (Separate from `embedded.rs`: the fixture below is a literal blob, which would sit in this test binary
//! ahead of the real one and make a test of the binary's own identity meaningless.)

#[test]
fn a_file_without_a_blob_reads_as_none() {
    let dir = std::env::temp_dir().join(format!("mlc-embedded-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let plain = dir.join("plain");
    std::fs::write(&plain, vec![7u8; 3 << 20]).unwrap();
    assert_eq!(mlc_protocol::build::read_embedded(&plain), None);
    assert_eq!(mlc_protocol::build::read_embedded(&dir.join("missing")), None);
    // A blob split across the read boundary (1 MiB chunks) is still found.
    let blob = b"MLC-BUILDINFO-V1\n{\"product\":\"malachite\",\"component\":\"x\",\"version\":\"9.9.9\",\"commit\":\"c\",\"channel\":\"d\",\"api\":1,\"min_peer_api\":1}\nMLC-BUILDINFO-END";
    for at in [(1usize << 20) - 5, (1 << 20), (2 << 20) - 1, 100] {
        let mut bytes = vec![0u8; 3 << 20];
        bytes[at..at + blob.len()].copy_from_slice(blob);
        let f = dir.join(format!("split-{at}"));
        std::fs::write(&f, &bytes).unwrap();
        let b = mlc_protocol::build::read_embedded(&f).unwrap_or_else(|| panic!("blob at {at}"));
        assert_eq!(b.version, "9.9.9", "blob at {at}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
