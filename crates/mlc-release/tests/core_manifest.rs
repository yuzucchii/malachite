//! Manifest parsing and validation (docs/specs/updates.md §5.2). Work package A.

mod core_support;

use core_support::*;
use mlc_release::manifest::{
    Artifact, ArtifactKind, BINARIES, MAX_ARTIFACT_BYTES, MAX_ARTIFACTS, MAX_MANIFEST_BYTES, MAX_TOTAL_BYTES, Manifest, ReleaseId, check_artifact_path,
    current_platform,
};
use mlc_release::{ReleaseError, verify::sha256_hex};

fn asset(name: &str, path: &str) -> Artifact {
    Artifact { name: name.into(), kind: ArtifactKind::Asset, path: path.into(), size: 10, sha256: sha256_hex(name.as_bytes()), mode: 0o644, url: None }
}

/// The valid manifest plus one asset at `path`.
fn with_path(path: &str) -> Manifest {
    let mut m = valid_manifest();
    m.artifacts.push(asset("extra", path));
    m
}

fn assert_bad_manifest(m: &Manifest, needle: &str) {
    match Manifest::parse(&bytes_of(m)) {
        Err(ReleaseError::BadManifest(why)) => assert!(why.contains(needle), "expected {needle:?} in {why:?}"),
        other => panic!("expected BadManifest containing {needle:?}, got {other:?}"),
    }
    assert!(matches!(m.validate(), Err(ReleaseError::BadManifest(_))));
}

#[test]
fn a_valid_manifest_parses_and_round_trips() {
    let m = valid_manifest();
    let parsed = Manifest::parse(&bytes_of(&m)).unwrap();
    assert_eq!(parsed, m);
    assert!(m.validate().is_ok());
    assert_eq!(parsed.id().unwrap().as_str(), "0.3.0+a1b2c3d4e5f6");
    assert_eq!(parsed.version().unwrap(), ver("0.3.0"));
    assert_eq!(parsed.binaries().count(), 5);
    assert!(parsed.artifact("mlcd").is_some());
    assert!(parsed.artifact("nope").is_none());
    assert_eq!(parsed.total_size(), 5 * 1000 + 42);
}

#[test]
fn unknown_fields_are_ignored_and_optional_ones_default() {
    let mut v: serde_json::Value = serde_json::to_value(valid_manifest()).unwrap();
    v["future_field"] = serde_json::json!({"anything": [1, 2, 3]});
    v["artifacts"][0]["future"] = "x".into();
    let obj = v.as_object_mut().unwrap();
    obj.remove("store_schema");
    obj.remove("min_updater");
    obj.remove("notes");
    let m = Manifest::parse(&serde_json::to_vec(&v).unwrap()).unwrap();
    assert_eq!(m.store_schema, 0);
    assert_eq!(m.min_updater, None);
    assert_eq!(m.notes, "");
}

#[test]
fn format_and_product_are_checked() {
    for format in [0u32, 2, 99, u32::MAX] {
        let mut m = valid_manifest();
        m.format = format;
        assert_bad_manifest(&m, "format");
    }
    for product in ["", "Malachite", "malachite ", "other", "malachite\n"] {
        let mut m = valid_manifest();
        m.product = product.into();
        assert_bad_manifest(&m, "product");
    }
}

#[test]
fn channel_and_platform_must_be_short_plain_words() {
    for bad in ["", "a b", "x/y", "macOS\u{1b}[31m", "é", &"a".repeat(65), "a\0b"] {
        let mut m = valid_manifest();
        m.channel = bad.into();
        assert_bad_manifest(&m, "channel");
        let mut m = valid_manifest();
        m.platform = bad.into();
        assert_bad_manifest(&m, "platform");
    }
    for ok in ["stable", "beta", "macos-x86_64", "a.b_c-d", &"a".repeat(64)] {
        let mut m = valid_manifest();
        m.channel = ok.into();
        m.platform = ok.into();
        assert!(m.validate().is_ok(), "{ok}");
    }
}

#[test]
fn the_version_must_be_plain_semver() {
    for bad in ["", "1", "1.0", "v1.0.0", "1.0.0.0", "01.0.0", "1.0.0-", "1.0.0+build.5", "a.b.c", " 1.0.0", "1.0.0 ", "-1.0.0", &format!("1.0.0-{}", "x".repeat(200))] {
        let mut m = valid_manifest();
        m.version = bad.into();
        assert_bad_manifest(&m, "version");
    }
    for ok in ["0.0.1", "10.20.30", "1.0.0-rc.1", "1.0.0-alpha-2", "0.3.0"] {
        let mut m = valid_manifest();
        m.version = ok.into();
        assert!(m.validate().is_ok(), "{ok}: {:?}", m.validate());
        assert_eq!(m.id().unwrap().as_str(), format!("{ok}+a1b2c3d4e5f6"));
    }
}

#[test]
fn the_commit_is_7_to_40_lowercase_hex() {
    for bad in ["", "abcdef", &"a".repeat(41), "A1B2C3D4E5F6", "a1b2c3d4e5fg", "a1b2c3d4e5f ", "a1b2c3d4e5f\n", "../../etc", "dev", "０１２３４５６"] {
        let mut m = valid_manifest();
        m.commit = bad.into();
        assert_bad_manifest(&m, "commit");
    }
    for ok in ["abcdef0", &"f".repeat(40), "0123456789abcdef", "a1b2c3d4e5f6"] {
        let mut m = valid_manifest();
        m.commit = ok.into();
        assert!(m.validate().is_ok(), "{ok}");
    }
}

#[test]
fn min_updater_must_be_a_version_when_present() {
    for bad in ["", "1", "latest", "1.0.0.0", "^1.0"] {
        let mut m = valid_manifest();
        m.min_updater = Some(bad.into());
        assert_bad_manifest(&m, "min_updater");
    }
    let mut m = valid_manifest();
    m.min_updater = None;
    assert!(m.validate().is_ok());
}

#[test]
fn the_artifact_count_is_bounded() {
    let mut m = valid_manifest();
    m.artifacts.clear();
    assert_bad_manifest(&m, "no artifacts");

    // Exactly MAX_ARTIFACTS passes (checked on the struct: the bytes would not fit the 1 MiB cap anyway).
    let mut m = valid_manifest();
    let have = m.artifacts.len();
    for i in 0..(MAX_ARTIFACTS - have) {
        m.artifacts.push(asset(&format!("a{i}"), &format!("assets/f{i}")));
    }
    assert_eq!(m.artifacts.len(), MAX_ARTIFACTS);
    assert!(m.validate().is_ok());
    m.artifacts.push(asset("one-more", "assets/one-more"));
    match m.validate() {
        Err(ReleaseError::BadManifest(why)) => assert!(why.contains("4097"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn names_are_unique_and_sane() {
    let mut m = valid_manifest();
    m.artifacts.push(asset("mlcd", "assets/other"));
    assert_bad_manifest(&m, "two artifacts");

    let mut m = valid_manifest();
    m.artifacts.push(asset("dup", "assets/a"));
    m.artifacts.push(asset("dup", "assets/b"));
    assert_bad_manifest(&m, "two artifacts");

    for bad in ["", "tab\there", "new\nline", "esc\u{1b}[2J", "nul\0", &"n".repeat(201)] {
        let mut m = valid_manifest();
        m.artifacts.push(asset(bad, "assets/x"));
        assert_bad_manifest(&m, "name");
    }
    // Names are not paths: slashes and spaces are fine, case differences are different names.
    let mut m = valid_manifest();
    m.artifacts.push(asset("defaults/a file.kdl", "assets/a"));
    m.artifacts.push(asset("Defaults/A file.kdl", "assets/b"));
    assert!(m.validate().is_ok());
}

#[test]
fn bad_paths_are_refused_one_by_one() {
    let long = "a".repeat(201);
    let cases: Vec<(&str, &str)> = vec![
        ("", "empty"),
        ("/etc/passwd", "absolute"),
        ("/", "absolute"),
        ("..", "component"),
        (".", "component"),
        ("../x", "component"),
        ("a/../b", "component"),
        ("a/..", "component"),
        ("./a", "component"),
        ("a/./b", "component"),
        ("a//b", "empty component"),
        ("a/", "empty component"),
        ("//", "absolute"),
        ("a\\b", "not allowed"),
        ("..\\..\\x", "not allowed"),
        ("a\0b", "not allowed"),
        ("a b", "not allowed"),
        (" a", "not allowed"),
        ("a ", "not allowed"),
        ("a\tb", "not allowed"),
        ("a\nb", "not allowed"),
        ("a\r\nb", "not allowed"),
        ("a\u{1b}[31mb", "not allowed"),
        ("~/x", "not allowed"),
        ("$HOME/x", "not allowed"),
        ("a:b", "not allowed"),
        ("C:/x", "not allowed"),
        ("a*b", "not allowed"),
        ("a?b", "not allowed"),
        ("a%2e%2e/b", "not allowed"),
        ("a;b", "not allowed"),
        ("a|b", "not allowed"),
        ("a'b", "not allowed"),
        ("a\"b", "not allowed"),
        ("a`b`", "not allowed"),
        // Unicode: accents, a full-width letter, a Cyrillic "a", a right-to-left override, dot look-alikes, an
        // ideographic space, a combining character.
        ("caf\u{e9}", "not allowed"),
        ("\u{ff41}/b", "not allowed"),
        ("\u{430}/b", "not allowed"),
        ("a\u{202e}b", "not allowed"),
        ("\u{2024}\u{2024}/x", "not allowed"),
        ("\u{ff0e}\u{ff0e}/x", "not allowed"),
        ("\u{ff0f}etc", "not allowed"),
        ("a\u{3000}b", "not allowed"),
        ("a\u{301}", "not allowed"),
        ("a\u{200b}b", "not allowed"),
        ("\u{feff}a", "not allowed"),
        (&long, "201 bytes"),
    ];
    for (path, needle) in cases {
        match check_artifact_path(path) {
            Err(ReleaseError::BadPath(why)) => assert!(why.contains(needle), "{path:?}: expected {needle:?} in {why:?}"),
            other => panic!("{path:?} must be refused, got {other:?}"),
        }
        // And through a whole manifest: a BadManifest naming the artifact.
        assert_bad_manifest(&with_path(path), "artifact");
    }
}

#[test]
fn good_paths_are_accepted() {
    let exactly_200 = format!("{}/{}", "d".repeat(99), "f".repeat(100));
    assert_eq!(exactly_200.len(), 200);
    for path in [
        "assets/defaults/widgets/hello2.kdl",
        "a",
        "a.b",
        "a/b/c/d/e/f",
        "A-Z_a-z.0-9+x/y",
        "...",
        "a/.../b",
        "..a",
        "a..",
        "-dash",
        ".hidden",
        "ui-source.tar.zst",
        "bin/meta.json",
        "bin/tool",
        &exactly_200,
    ] {
        assert!(check_artifact_path(path).is_ok(), "{path}");
        assert!(with_path(path).validate().is_ok(), "{path}: {:?}", with_path(path).validate());
    }
}

#[test]
fn error_messages_never_echo_raw_control_characters_or_long_text() {
    let hostile = format!("\u{1b}]0;pwned\u{7}{}\n", "x".repeat(10_000));
    let e = check_artifact_path(&hostile).unwrap_err().to_string();
    assert!(!e.contains('\u{1b}') && !e.contains('\u{7}') && !e.contains('\n'), "{e:?}");
    assert!(e.len() < 400, "{} bytes", e.len());
    let mut m = valid_manifest();
    m.commit = hostile.clone();
    let e = m.validate().unwrap_err().to_string();
    assert!(!e.contains('\u{1b}') && e.len() < 400, "{e:?}");
}

#[test]
fn paths_that_collide_once_case_is_folded_are_refused() {
    let mut m = valid_manifest();
    m.artifacts.push(asset("one", "assets/Readme.txt"));
    m.artifacts.push(asset("two", "assets/readme.TXT"));
    assert_bad_manifest(&m, "case");
    // A binary's path against another spelling.
    let mut m = valid_manifest();
    m.artifacts.push(asset("sneaky", "BIN/MLCD"));
    assert_bad_manifest(&m, "case");
    // Same name of a directory in two spellings is fine as long as the files differ.
    let mut m = valid_manifest();
    m.artifacts.push(asset("one", "Assets/a"));
    m.artifacts.push(asset("two", "assets/b"));
    assert!(m.validate().is_ok());
    // Exact duplicates too.
    let mut m = valid_manifest();
    m.artifacts.push(asset("one", "assets/same"));
    m.artifacts.push(asset("two", "assets/same"));
    assert_bad_manifest(&m, "same file");
}

#[test]
fn a_file_cannot_also_be_a_directory() {
    let mut m = valid_manifest();
    m.artifacts.push(asset("one", "assets/x"));
    m.artifacts.push(asset("two", "assets/x/y"));
    assert_bad_manifest(&m, "both a file and a directory");
    // Through the binaries, with a different case.
    let mut m = valid_manifest();
    m.artifacts.push(asset("under", "bin/MLCD/payload"));
    assert_bad_manifest(&m, "both a file and a directory");
    // Siblings with a common prefix of characters are fine.
    let mut m = valid_manifest();
    m.artifacts.push(asset("one", "assets/x"));
    m.artifacts.push(asset("two", "assets/xy"));
    m.artifacts.push(asset("three", "assets/x.d/y"));
    assert!(m.validate().is_ok());
}

#[test]
fn the_release_directorys_own_files_cannot_be_overwritten() {
    for path in ["release.json", "release.json.sig", "meta.json", "Release.JSON", "META.json", "meta.json/x", "release.json.SIG/y"] {
        assert_bad_manifest(&with_path(path), "reserved");
    }
    for ok in ["bin/release.json", "assets/meta.json", "release.json.bak", "meta.jsonl", "xrelease.json"] {
        assert!(with_path(ok).validate().is_ok(), "{ok}");
    }
}

#[test]
fn sha256_must_be_64_lowercase_hex() {
    let good = sha256_hex(b"x");
    for bad in [
        String::new(),
        good[..63].to_string(),
        format!("{good}0"),
        good.to_uppercase(),
        format!("{}g", &good[..63]),
        format!(" {}", &good[..63]),
        format!("{}\n", &good[..63]),
        format!("0x{}", &good[..62]),
        "z".repeat(64),
        "\u{ff10}".repeat(64),
        format!("sha256:{good}"),
    ] {
        let mut m = valid_manifest();
        m.artifacts[0].sha256 = bad.clone();
        assert_bad_manifest(&m, "sha256");
    }
    let mut m = valid_manifest();
    m.artifacts[0].sha256 = good;
    assert!(m.validate().is_ok());
}

#[test]
fn sizes_are_capped_per_artifact_and_in_total() {
    let mut m = valid_manifest();
    m.artifacts[0].size = MAX_ARTIFACT_BYTES;
    assert!(m.validate().is_ok());
    m.artifacts[0].size = MAX_ARTIFACT_BYTES + 1;
    assert_bad_manifest(&m, "limit");
    m.artifacts[0].size = u64::MAX;
    assert_bad_manifest(&m, "limit");

    // Total: 2 x 2 GiB is exactly 4 GiB (allowed); one more byte anywhere is not.
    let mut m = valid_manifest();
    for a in &mut m.artifacts {
        a.size = 0;
    }
    m.artifacts[0].size = MAX_ARTIFACT_BYTES;
    m.artifacts[1].size = MAX_ARTIFACT_BYTES;
    assert_eq!(m.total_size(), MAX_TOTAL_BYTES);
    assert!(m.validate().is_ok());
    m.artifacts[2].size = 1;
    assert_eq!(m.total_size(), MAX_TOTAL_BYTES + 1);
    assert_bad_manifest(&m, "add up");

    // The sum of huge values saturates instead of wrapping around to a small number.
    let mut m = valid_manifest();
    for a in &mut m.artifacts {
        a.size = u64::MAX;
    }
    assert_eq!(m.total_size(), u64::MAX);
    assert!(m.validate().is_err());
    let mut m = valid_manifest();
    m.artifacts[0].size = MAX_ARTIFACT_BYTES;
    m.artifacts[1].size = MAX_ARTIFACT_BYTES;
    m.artifacts[2].size = MAX_ARTIFACT_BYTES;
    assert_bad_manifest(&m, "add up");
}

#[test]
fn modes_are_644_or_755() {
    for ok in [0o644u32, 0o755, 420, 493] {
        let mut m = valid_manifest();
        m.artifacts[0].mode = ok;
        assert!(m.validate().is_ok(), "{ok:o}");
    }
    for bad in [0u32, 0o600, 0o700, 0o750, 0o777, 0o4755, 0o2755, 0o1755, 0o100755, 0o444, 0o555, 755, 644, u32::MAX] {
        let mut m = valid_manifest();
        m.artifacts[0].mode = bad;
        assert_bad_manifest(&m, "mode");
    }
}

#[test]
fn urls_must_be_absolute_https_without_credentials() {
    let ok = [
        "https://example.com/a",
        "https://example.com",
        "https://cdn.example.com:8443/f/g?x=1&y=2#frag",
        "https://a-b.example.com/x",
        "https://example.com:65535/x",
        "https://example.com/%E2%9C%93",
        "https://example.com?q=1",
    ];
    for url in ok {
        let mut m = valid_manifest();
        m.artifacts[0].url = Some(url.into());
        assert!(m.validate().is_ok(), "{url}: {:?}", m.validate());
    }
    let long = format!("https://example.com/{}", "a".repeat(2100));
    let bad = [
        "",
        "http://example.com/a",
        "ftp://example.com/a",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/plain,hi",
        "//example.com/a",
        "/a/b",
        "a/b",
        "https:/example.com/a",
        "https:example.com",
        "https://",
        "https:///a",
        "https://user@example.com/a",
        "https://user:pw@example.com/a",
        "https://trusted.com@evil.com/a",
        // Addresses of any spelling and internal names (adversarial review 6): a signed url names a public host.
        "https://127.0.0.1/x",
        "https://localhost/x",
        "https://example.com\\@evil.com/",
        "https://example.com\\a",
        "https://exa mple.com/a",
        "https://example.com/a b",
        "https://example.com/\n",
        "https://example.com/\0",
        "https://example.com/\u{e9}",
        "https://[::1]/x",
        "https://example.com:0/x",
        "https://example.com:65536/x",
        "https://example.com:99999999999/x",
        "https://example.com:+80/x",
        "https://example.com:/x",
        "https://example.com:80:80/x",
        "https://example.com:ab/x",
        "https://-bad.example.com/",
        "https://bad-.example.com/",
        "https://bad..example.com/",
        "https://.example.com/",
        "https://example.com./",
        "https://exa_mple.com/",
        "https://exam\u{e9}ple.com/",
        "HTTPS://example.com/a",
        "Https://example.com/a",
        " https://example.com/a",
        "https://example.com/a ",
        "https://\u{ff45}xample.com/",
        &long,
    ];
    for url in bad {
        let mut m = valid_manifest();
        m.artifacts[0].url = Some(url.into());
        assert_bad_manifest(&m, "url");
    }
}

#[test]
fn the_five_binaries_must_be_present_as_binaries_at_bin_name() {
    for name in BINARIES {
        // Missing.
        let mut m = valid_manifest();
        m.artifacts.retain(|a| a.name != name);
        assert_bad_manifest(&m, &format!("{name} is missing"));
        // An asset of that name.
        let mut m = valid_manifest();
        m.artifacts.iter_mut().find(|a| a.name == name).unwrap().kind = ArtifactKind::Asset;
        assert_bad_manifest(&m, "must be a binary");
        // A source archive of that name.
        let mut m = valid_manifest();
        m.artifacts.iter_mut().find(|a| a.name == name).unwrap().kind = ArtifactKind::Source;
        assert_bad_manifest(&m, "must be a binary");
        // Installed somewhere else.
        for path in ["bin/other", "bin/mlcd2", "assets/x", "mlcd", "bin/MLCD", "sbin/x", "bin/x/y"] {
            if path == format!("bin/{name}") {
                continue;
            }
            let mut m = valid_manifest();
            m.artifacts.iter_mut().find(|a| a.name == name).unwrap().path = path.into();
            assert!(m.validate().is_err(), "{name} at {path}");
        }
    }
    // A sixth binary is allowed (the maintainer's call), and sources are allowed.
    let mut m = valid_manifest();
    let mut extra = asset("helper", "bin/helper");
    extra.kind = ArtifactKind::Binary;
    extra.mode = 0o755;
    m.artifacts.push(extra);
    let mut src = asset("ui-source", "ui-source.tar.zst");
    src.kind = ArtifactKind::Source;
    m.artifacts.push(src);
    assert!(m.validate().is_ok());
    assert_eq!(m.binaries().count(), 6);
}

#[test]
fn parse_enforces_the_size_cap_exactly() {
    let base = bytes_of(&valid_manifest());
    // Pad `notes` so that the whole document is exactly MAX_MANIFEST_BYTES long.
    let mut m = valid_manifest();
    m.notes = String::new();
    let without = bytes_of(&m).len();
    m.notes = "n".repeat(MAX_MANIFEST_BYTES - without);
    let exact = bytes_of(&m);
    assert_eq!(exact.len(), MAX_MANIFEST_BYTES);
    assert!(Manifest::parse(&exact).is_ok());
    m.notes.push('n');
    let over = bytes_of(&m);
    match Manifest::parse(&over) {
        Err(ReleaseError::TooLarge { size, limit, .. }) => {
            assert_eq!(size, MAX_MANIFEST_BYTES as u64 + 1);
            assert_eq!(limit, MAX_MANIFEST_BYTES as u64);
        }
        other => panic!("{other:?}"),
    }
    assert!(base.len() < MAX_MANIFEST_BYTES);
    // Far too large and not even JSON: still a clean TooLarge, decided before parsing.
    assert!(matches!(Manifest::parse(&vec![b'x'; MAX_MANIFEST_BYTES * 3]), Err(ReleaseError::TooLarge { .. })));
}

#[test]
fn parse_refuses_malformed_json_cleanly() {
    let good = bytes_of(&valid_manifest());
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&good);
    let mut trailing = good.clone();
    trailing.extend_from_slice(b" {}");
    let mut dup = String::from_utf8(good.clone()).unwrap();
    dup = dup.replacen("\"version\":\"0.3.0\"", "\"version\":\"0.3.0\",\"version\":\"9.9.9\"", 1);
    let deep = format!("{{\"x\":{}{}}}", "[".repeat(100_000), "]".repeat(100_000));
    let mut deep_valid: serde_json::Value = serde_json::from_slice(&good).unwrap();
    deep_valid["unknown"] = "placeholder".into();
    let mut deep_bytes = serde_json::to_string(&deep_valid).unwrap();
    deep_bytes = deep_bytes.replace("\"placeholder\"", &format!("{}{}", "[".repeat(5000), "]".repeat(5000)));

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("whitespace", b"   \n".to_vec()),
        ("null", b"null".to_vec()),
        ("array", b"[]".to_vec()),
        ("manifest as a positional array", b"[1,\"malachite\",\"stable\",\"macos-aarch64\",\"0.3.0\",\"a1b2c3d\",0,1,1,1,4,null,\"\",[]]".to_vec()),
        ("string", b"\"manifest\"".to_vec()),
        ("number", b"1".to_vec()),
        ("empty object", b"{}".to_vec()),
        ("invalid utf-8", vec![0xFF, 0xFE, b'{', b'}']),
        ("bom", bom),
        ("truncated", good[..good.len() / 2].to_vec()),
        ("trailing garbage", trailing),
        ("duplicate known field", dup.into_bytes()),
        ("deep nesting in a known field", deep.into_bytes()),
        ("nul bytes", vec![0u8; 2000]),
    ];
    // Deep nesting in a field nobody reads is skipped without recursion (no stack overflow) and the rest of
    // the manifest is judged as usual; the signature, not the parser, decides whether the bytes are trusted.
    assert!(Manifest::parse(deep_bytes.as_bytes()).is_ok());
    for (what, bytes) in cases {
        match Manifest::parse(&bytes) {
            Err(ReleaseError::BadManifest(_)) => {}
            other => panic!("{what}: expected BadManifest, got {other:?}"),
        }
    }
}

#[test]
fn parse_refuses_wrong_types_and_numbers() {
    let base: serde_json::Value = serde_json::to_value(valid_manifest()).unwrap();
    let mutate = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = base.clone();
        f(&mut v);
        Manifest::parse(&serde_json::to_vec(&v).unwrap())
    };
    for (what, result) in [
        ("negative size", mutate(&|v| v["artifacts"][0]["size"] = (-1).into())),
        ("float size", mutate(&|v| v["artifacts"][0]["size"] = 1.5.into())),
        ("string size", mutate(&|v| v["artifacts"][0]["size"] = "10".into())),
        ("size over u64", mutate(&|v| v["artifacts"][0]["size"] = serde_json::Value::from(18446744073709551615u64))),
        ("negative published", mutate(&|v| v["published_ms"] = (-5).into())),
        ("string published", mutate(&|v| v["published_ms"] = "now".into())),
        ("null artifacts", mutate(&|v| v["artifacts"] = serde_json::Value::Null)),
        ("unknown kind", mutate(&|v| v["artifacts"][0]["kind"] = "script".into())),
        ("uppercase kind", mutate(&|v| v["artifacts"][0]["kind"] = "Binary".into())),
        ("missing sha", mutate(&|v| {
            v["artifacts"][0].as_object_mut().unwrap().remove("sha256");
        })),
        ("missing version", mutate(&|v| {
            v.as_object_mut().unwrap().remove("version");
        })),
        ("api too big", mutate(&|v| v["api"] = 5_000_000_000u64.into())),
        ("null url is fine but a number is not", mutate(&|v| v["artifacts"][0]["url"] = 5.into())),
    ] {
        match result {
            Err(ReleaseError::BadManifest(_)) => {}
            other => panic!("{what}: expected BadManifest, got {other:?}"),
        }
    }
    // A null url (what other tools write for "absent") is accepted as absent.
    assert!(mutate(&|v| v["artifacts"][0]["url"] = serde_json::Value::Null).is_ok());
    // size u64::MAX parses and is then refused by the size rule.
    match mutate(&|v| v["artifacts"][0]["size"] = serde_json::Value::from(u64::MAX)) {
        Err(ReleaseError::BadManifest(why)) => assert!(why.contains("limit"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn release_ids_cannot_escape_the_releases_directory() {
    for ok in ["0.3.0+a1b2c3d4e5f6", "0.1.0+dev1234", "1.0.0-rc.1+abcdef0", "a", "0", &"a".repeat(100)] {
        assert_eq!(ReleaseId::parse(ok).unwrap().as_str(), ok);
    }
    for bad in [
        "", ".", "..", "...", ".hidden", "-rf", "current", "previous", "Current", "PREVIOUS", "a/b", "/abs", "../x", "a\\b", "a b", "a\0", "a\n", "é", "a:b", &"a".repeat(101), "a/../b", "x\u{1b}",
    ] {
        assert!(ReleaseId::parse(bad).is_err(), "{bad:?}");
    }
    // Only the exact names are reserved.
    for ok in ["currents", "current+1", "previous-1", "precurrent"] {
        assert!(ReleaseId::parse(ok).is_ok(), "{ok}");
    }
    assert!(ReleaseId::new("0.3.0", "abcdef0").is_ok());
    assert!(ReleaseId::new("../x", "abcdef0").is_err());
    // Serde goes through the same validation.
    assert!(serde_json::from_str::<ReleaseId>("\"0.3.0+abc\"").is_ok());
    assert!(serde_json::from_str::<ReleaseId>("\"../../etc\"").is_err());
    assert_eq!(serde_json::to_string(&ReleaseId::parse("0.3.0+abc").unwrap()).unwrap(), "\"0.3.0+abc\"");
    assert_eq!(ReleaseId::parse("0.3.0+abc").unwrap().to_string(), "0.3.0+abc");
}

#[test]
fn a_version_that_is_too_long_for_a_release_id_is_a_manifest_error() {
    let mut m = valid_manifest();
    m.version = format!("1.0.0-{}", "a".repeat(95));
    assert_bad_manifest(&m, "release id");
}

#[test]
fn current_platform_names_this_machine() {
    let p = current_platform();
    assert!(!p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')), "{p}");
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert_eq!(p, "macos-aarch64");
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert_eq!(p, "linux-x86_64");
    }
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        assert_eq!(p, "linux-aarch64");
    }
}
