//! Unit tests for `bundle`.
use super::*;

#[test]
fn sha256_matches_nist_vectors() {
    assert_eq!(
        hex_encode(&pgarbor_common::crypto::sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex_encode(&pgarbor_common::crypto::sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex_encode(&pgarbor_common::crypto::sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    // Verify chunked streaming across the 64-byte block boundary.
    let mut h = Sha256::new();
    h.update(b"abcdbcdecdefdefgefghfghighij");
    h.update(b"hijkijkljklmklmnlmnomnopnopq");
    assert_eq!(
        hex_encode(&h.finalize()),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn bundle_header_round_trip_and_corruption_detection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let payload = dir.path().join("fake.pga");
    let bundle = dir.path().join("out.pgabundle");
    std::fs::write(&payload, b"hello world payload").expect("write payload");
    let pack = write_bundle_file(
        &payload,
        &bundle,
        Some("seed".to_string()),
        vec!["main".to_string()],
        vec![BundleTableEntry {
            branch: "main".to_string(),
            table: "users".to_string(),
            rows: 3,
        }],
    )
    .expect("pack");
    assert_eq!(pack.manifest.media_type, BUNDLE_MEDIA_TYPE);

    let (mut f, manifest, _) = open_and_read_manifest(&bundle).expect("read");
    assert_eq!(manifest, pack.manifest);
    let (sha, len) = hash_remaining(&mut f).expect("hash");
    assert_eq!(sha, manifest.sha256);
    assert_eq!(len, manifest.payload_bytes);

    // Bad magic rejected.
    let bad = dir.path().join("bad.pgabundle");
    std::fs::write(&bad, b"NOTABNDL\x02\x00\x00\x00{}").expect("write bad");
    assert_eq!(open_and_read_manifest(&bad).unwrap_err().exit, Exit::CORRUPT);

    // Flip one payload byte and confirm digest check detects it.
    let mut raw = std::fs::read(&bundle).expect("read raw");
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    let tampered = dir.path().join("tampered.pgabundle");
    std::fs::write(&tampered, &raw).expect("write tampered");
    let (mut tf, tm, _) = open_and_read_manifest(&tampered).expect("header still valid");
    let (tsha, _) = hash_remaining(&mut tf).expect("hash tampered");
    assert_ne!(tsha, tm.sha256);

    // oci-manifest computes exact full-bundle SHA-256 and size in a single pass.
    #[derive(Clone, Default)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let out_buf = SharedBuf::default();
    let mut ok_ctx = Ctx::with_sinks(true, Box::new(out_buf.clone()), Box::new(Vec::new()));
    run_oci_manifest(
        &mut ok_ctx,
        &BundleOciManifestArgs {
            bundle: bundle.clone(),
            reference: "ghcr.io/example/db:v1".to_string(),
        },
    )
    .expect("valid bundle oci-manifest");
    let orig_raw = std::fs::read(&bundle).expect("read orig raw");
    let expected_sha = format!("sha256:{}", hex_encode(&pgarbor_common::crypto::sha256(&orig_raw)));
    let doc: serde_json::Value = serde_json::from_slice(&out_buf.0.lock().unwrap()).expect("oci json");
    assert_eq!(doc["blob_digest"].as_str(), Some(expected_sha.as_str()));
    assert_eq!(doc["blob_size"].as_u64(), Some(orig_raw.len() as u64));
    assert_eq!(doc["manifest"]["layers"][0]["digest"].as_str(), Some(expected_sha.as_str()));
    assert_eq!(doc["manifest"]["layers"][0]["size"].as_u64(), Some(orig_raw.len() as u64));

    // oci-manifest rejects tampered payload.
    let mut ctx = Ctx::with_sinks(false, Box::new(Vec::new()), Box::new(Vec::new()));
    let oci_err = run_oci_manifest(
        &mut ctx,
        &BundleOciManifestArgs {
            bundle: tampered,
            reference: "ghcr.io/example/db:v1".to_string(),
        },
    )
    .expect_err("tampered payload must fail oci-manifest");
    assert_eq!(oci_err.exit, Exit::CORRUPT);

    // Unsupported format_version rejected.
    let mut bad_manifest = manifest.clone();
    bad_manifest.format_version = BUNDLE_FORMAT_VERSION + 1;
    let bad_json = serde_json::to_vec(&bad_manifest).expect("json");
    let mut bad_ver = Vec::new();
    bad_ver.extend_from_slice(BUNDLE_MAGIC);
    bad_ver.extend_from_slice(&(bad_json.len() as u32).to_le_bytes());
    bad_ver.extend_from_slice(&bad_json);
    bad_ver.extend_from_slice(b"hello world payload");
    let bad_ver_path = dir.path().join("v2.pgabundle");
    std::fs::write(&bad_ver_path, bad_ver).expect("write v2");
    assert_eq!(open_and_read_manifest(&bad_ver_path).unwrap_err().exit, Exit::CORRUPT);
    let mut hasher = Sha256::new();
    assert_eq!(open_and_read_manifest_hashed(&bad_ver_path, Some(&mut hasher)).unwrap_err().exit, Exit::CORRUPT);
    assert_eq!(hasher.finalize(), Sha256::new().finalize());
}

#[test]
fn shell_quote_escapes_special_characters() {
    assert_eq!(shell_quote("ghcr.io/org/db:1.0"), "ghcr.io/org/db:1.0");
    assert_eq!(shell_quote("my dir/db$(id).pgabundle"), "'my dir/db$(id).pgabundle'");
    assert_eq!(shell_quote("it's.pgabundle"), "'it'\\''s.pgabundle'");
}
