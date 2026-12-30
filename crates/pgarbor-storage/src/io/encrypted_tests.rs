use super::*;
use crate::container::{Container, CreateOptions, OpenOptions, SyncMode, VerifyLevel};
use crate::io::MemVfs;
use pgarbor_common::{CommitSeq, KvRead, PageId};

fn from_hex(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() / 2);
    let bytes = clean.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16).expect("hex") as u8;
        let lo = (pair[1] as char).to_digit(16).expect("hex") as u8;
        out.push((hi << 4) | lo);
    }
    out
}

#[test]
fn rfc8439_chacha20_block_vector_2_3_2() {
    let key: [u8; 32] = from_hex(
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    )
    .try_into()
    .expect("len");
    let nonce: [u8; 12] = from_hex("000000090000004a00000000").try_into().expect("len");
    let expected = from_hex(
        "10f1e7e4d13b5915500fdd1fa32071c4\
         c7d1f4c733c068030422aa9ac3d46c4e\
         d2826446079faa0914c2d705d98b02a2\
         b5129cd1de164eb9cbd083e8a2503c4e",
    );
    assert_eq!(chacha20_block(&key, 1, &nonce).as_slice(), expected.as_slice());
}

#[test]
fn rfc8439_chacha20_cipher_vector_2_4_2() {
    let key: [u8; 32] = from_hex(
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    )
    .try_into()
    .expect("len");
    let nonce: [u8; 12] = from_hex("000000000000004a00000000").try_into().expect("len");
    let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let expected = from_hex(
        "6e2e359a2568f98041ba0728dd0d6981\
         e97e7aec1d4360c20a27afccfd9fae0b\
         f91b65c5524733ab8f593dabcd62b357\
         1639d624e65152ab8f530c359f0861d8\
         07ca0dbf500d6a6156a38e088a22b65e\
         52bc514d16ccf806818ce91ab7793736\
         5af90bbf74a35be6b40b8eedf2785e42\
         874d",
    );
    let mut buf = plaintext.to_vec();
    chacha20_xor(&key, 1, &nonce, &mut buf).expect("encrypt");
    assert_eq!(buf, expected);
    chacha20_xor(&key, 1, &nonce, &mut buf).expect("decrypt");
    assert_eq!(buf.as_slice(), plaintext.as_slice());
}

#[test]
fn rfc4231_hmac_sha256_vectors() {
    // Test Case 1
    assert_eq!(
        hmac_sha256(&[0x0b; 20], b"Hi There").as_slice(),
        from_hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
    );
    // Test Case 2
    assert_eq!(
        hmac_sha256(b"Jefe", b"what do ya want for nothing?").as_slice(),
        from_hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
    );
    // Test Case 3
    assert_eq!(
        hmac_sha256(&[0xaa; 20], &[0xdd; 50]).as_slice(),
        from_hex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
    );
    // Test Case 6 (key > 64-byte block size)
    assert_eq!(
        hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )
        .as_slice(),
        from_hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
    );
}

#[test]
fn pbkdf2_hmac_sha256_known_answer_vectors() {
    type Vector<'a> = (&'a [u8], &'a [u8], u32, usize, &'a str);
    let cases: &[Vector<'_>] = &[
        (
            b"password",
            b"salt",
            1,
            32,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
        ),
        (
            b"password",
            b"salt",
            2,
            32,
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
        ),
        (
            b"password",
            b"salt",
            4096,
            32,
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
        ),
        (
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            40,
            "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1c635518c7dac47e9",
        ),
        (
            b"pass\0word",
            b"sa\0lt",
            4096,
            16,
            "89b69d0516f829893c696226650a8687",
        ),
        // RFC 7914 §11
        (
            b"Password",
            b"NaCl",
            80_000,
            64,
            "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56\
             a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d",
        ),
    ];
    for &(pw, salt, iters, dklen, hex) in cases {
        let mut out = vec![0u8; dklen];
        pbkdf2_hmac_sha256(pw, salt, iters, &mut out).expect("pbkdf2");
        assert_eq!(out, from_hex(hex));
    }
    let mut tiny = [0u8; 32];
    assert_eq!(
        pbkdf2_hmac_sha256(b"pw", b"salt", 0, &mut tiny),
        Err(EncryptedPageError::InvalidParameters("PBKDF2 iterations must be >= 1"))
    );
    assert_eq!(
        pbkdf2_hmac_sha256(b"pw", b"salt", 1, &mut []),
        Err(EncryptedPageError::InvalidParameters("PBKDF2 output length must be >= 1"))
    );
}

#[test]
fn key_debug_is_redacted_zeroize_and_ct_eq() {
    let raw = [0xA5u8; 32];
    let key = EncryptionKey::from_raw(raw);
    let dbg = format!("{key:?}");
    assert_eq!(dbg, "EncryptionKey([REDACTED])");
    assert!(!dbg.contains("a5") && !dbg.contains("165"));
    let vfs_dbg = format!("{:?}", EncryptedVfs::new(MemVfs::new(), key));
    assert!(vfs_dbg.contains("[REDACTED]"));
    assert!(!vfs_dbg.contains("a5") && !vfs_dbg.contains("165"));

    let mut buf = [0x5Au8; 32];
    zeroize_bytes(&mut buf);
    assert!(buf.iter().all(|&b| b == 0));

    assert!(ct_eq(b"hello world", b"hello world"));
    assert!(!ct_eq(b"hello world", b"hello worlD"));
    assert!(!ct_eq(b"short", b"longer"));
}

#[test]
fn container_roundtrip_no_plaintext_leak_and_feature_flag() {
    let mem = MemVfs::new();
    let key = EncryptionKey::from_passphrase(b"correct-horse-battery-staple", b"pgarbor-salt", 1024)
        .expect("derive");
    let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key.clone()));
    let path = Path::new("/secret.pga");
    let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };

    let secret_key = b"TOP_SECRET_KEY_ALPHA_9f8e7d";
    let secret_val = b"CLASSIFIED_VALUE_BETA_0123456789_PAYLOAD";

    let c = Container::create_with(vfs.clone(), path, &copts).expect("create");
    let uuid = c.db_uuid();
    let mut w = c.begin_write().expect("begin");
    let dir = w.directory_root();
    let mut tree_root = PageId::NONE;
    for i in 0..40u32 {
        let k = format!("{}-{i:03}", std::str::from_utf8(secret_key).expect("utf8"));
        let v = format!("{}-{i:03}", std::str::from_utf8(secret_val).expect("utf8"));
        tree_root = w.put(tree_root, k.as_bytes(), v.as_bytes()).expect("put").root;
    }
    let new_dir = w.put(dir, b"Rmain", &tree_root.0.to_le_bytes()).expect("dir put").root;
    w.set_directory_root(new_dir);
    let committed_seq = w.commit().expect("commit");
    let page_count = c.superblock().page_count;
    assert!(page_count >= 2);
    c.close().expect("close");

    // Raw buffer checks: exact physical size, FEATURE_ENCRYPTED_PAGES set, ZERO plaintext leaks.
    let raw = mem.read_bytes(path).expect("raw bytes");
    assert_eq!(
        raw.len() as u64,
        PAGES_OFFSET + page_count * (4096 + PAGE_BLOCK_OVERHEAD as u64)
    );
    for needle in [secret_key.as_slice(), secret_val.as_slice(), b"PGAp"] {
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle),
            "raw container leaked plaintext bytes"
        );
    }
    let slot0 = Superblock::decode(&raw[..SUPERBLOCK_SLOT_SIZE]).expect("decode0");
    let slot1 = Superblock::decode(&raw[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]).expect("decode1");
    let sb0 = slot0.valid().expect("slot0 valid");
    let sb1 = slot1.valid().expect("slot1 valid");
    assert_ne!(sb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    assert_ne!(sb1.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    // Simulate logical/physical len bijective mapping and partial-tail clamping.
    assert_eq!(
        physical_to_logical_len(raw.len() as u64, 4096).expect("phys->log"),
        PAGES_OFFSET + page_count * 4096
    );
    assert_eq!(
        logical_to_physical_len(PAGES_OFFSET + page_count * 4096, 4096).expect("log->phys"),
        raw.len() as u64
    );
    assert_eq!(
        physical_to_logical_len(raw.len() as u64 - 1, 4096).expect("clamped"),
        PAGES_OFFSET + page_count * 4096 - 1
    );
    assert_eq!(
        physical_to_logical_len(raw.len() as u64 + 100, 4096).expect("tail"),
        PAGES_OFFSET + page_count * 4096 + 100
    );

    // Unencrypted read-only open fails closed on ciphertext page verification without modifying
    // the file (plain writable open would truncate the MAC tail before VerifyLevel runs).
    let unenc_ro = OpenOptions {
        read_only: true,
        verify: VerifyLevel::Roots,
        sync: SyncMode::Off,
        ..OpenOptions::default()
    };
    assert!(Container::open_with(Arc::new(mem.clone()), path, &unenc_ro).is_err());

    // Reopen through EncryptedVfs and read every key back intact.
    let oopts = OpenOptions { verify: VerifyLevel::Roots, sync: SyncMode::Off, ..OpenOptions::default() };
    let reopened = Container::open_with(vfs, path, &oopts).expect("reopen");
    assert_eq!(reopened.db_uuid(), uuid);
    assert_eq!(reopened.commit_seq(), committed_seq);
    assert_ne!(reopened.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    let snap = reopened.snapshot();
    let got_root = PageId(u64::from_le_bytes(
        snap.directory().get(b"Rmain").expect("dir get").expect("present").try_into().expect("u64"),
    ));
    let tree = snap.tree(got_root).expect("tree");
    for i in 0..40u32 {
        let k = format!("{}-{i:03}", std::str::from_utf8(secret_key).expect("utf8"));
        let v = format!("{}-{i:03}", std::str::from_utf8(secret_val).expect("utf8"));
        assert_eq!(tree.get(k.as_bytes()).expect("get"), Some(v.into_bytes()));
    }
    reopened.close().expect("close reopened");
}

#[test]
fn wrong_key_ciphertext_flip_tag_flip_and_truncation_fail_closed() {
    let mem = MemVfs::new();
    let good_key = EncryptionKey::from_raw([0x11u8; 32]);
    let bad_key = EncryptionKey::from_raw([0x22u8; 32]);
    let path = Path::new("/auth.pga");
    let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
    let good_vfs = Arc::new(EncryptedVfs::new(mem.clone(), good_key));
    let c = Container::create_with(good_vfs.clone(), path, &copts).expect("create");
    let mut w = c.begin_write().expect("begin");
    let new_dir = w.put(w.directory_root(), b"k", b"v-secret").expect("put").root;
    w.set_directory_root(new_dir);
    w.commit().expect("commit");
    c.close().expect("close");
    let original = mem.read_bytes(path).expect("raw");
    let oopts = OpenOptions { verify: VerifyLevel::Roots, sync: SyncMode::Off, ..OpenOptions::default() };

    // Wrong key.
    let bad_vfs = Arc::new(EncryptedVfs::new(mem.clone(), bad_key));
    let err = Container::open_with(bad_vfs, path, &oopts).expect_err("wrong key must fail");
    assert!(err.message.contains("authentication") || err.detail.as_deref().unwrap_or("").contains("authentication"));

    // 1-bit flip in nonce (first byte of page 1).
    let mut flipped_nonce = original.clone();
    flipped_nonce[PAGES_OFFSET as usize] ^= 0x01;
    mem.write_bytes(path, flipped_nonce);
    assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

    // 1-bit flip in ciphertext (first byte after nonce in page 1).
    let mut flipped_ct = original.clone();
    flipped_ct[PAGES_OFFSET as usize + PAGE_NONCE_LEN] ^= 0x01;
    mem.write_bytes(path, flipped_ct);
    assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

    // 1-bit flip in MAC tag (last byte of page 1's 32-byte tag).
    let mut flipped_tag = original.clone();
    let tag_last = PAGES_OFFSET as usize + 4096 + PAGE_BLOCK_OVERHEAD - 1;
    flipped_tag[tag_last] ^= 0x80;
    mem.write_bytes(path, flipped_tag);
    assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

    // Truncate 1 byte off the MAC tag -> recovery detects short committed file.
    let mut truncated = original.clone();
    truncated.pop();
    mem.write_bytes(path, truncated);
    assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

    // Direct read_at on a truncated page returns InvalidData.
    let f = good_vfs.open(path, OpenMode::ReadOnly).expect("open raw");
    let mut page_buf = vec![0u8; 4096];
    let io_err = f.read_at(PAGES_OFFSET, &mut page_buf).expect_err("truncated read must fail");
    assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
    drop(f);

    // Unaligned write and truncate rejected with InvalidInput.
    mem.write_bytes(path, original);
    let rw = good_vfs.open(path, OpenMode::ReadWrite).expect("open rw");
    assert_eq!(
        rw.write_at(PAGES_OFFSET + 1, &[0u8; 4096]).expect_err("unaligned write").kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        rw.set_len(PAGES_OFFSET + 10).expect_err("unaligned truncate").kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn dual_slot_recovery_after_torn_slot_on_encrypted_container() {
    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x42u8; 32]);
    let path = Path::new("/torn.pga");
    let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key));
    let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };

    let c = Container::create_with(vfs.clone(), path, &copts).expect("create");
    // Commit 2 writes slot 1.
    let mut w = c.begin_write().expect("w2");
    let d2 = w.put(w.directory_root(), b"alpha", b"commit-two").expect("put").root;
    w.set_directory_root(d2);
    let seq2 = w.commit().expect("c2");
    assert_eq!(seq2, CommitSeq(2));
    // Commit 3 writes slot 0.
    let mut w = c.begin_write().expect("w3");
    let d3 = w.put(w.directory_root(), b"alpha", b"commit-three").expect("put").root;
    w.set_directory_root(d3);
    let seq3 = w.commit().expect("c3");
    assert_eq!(seq3, CommitSeq(3));
    c.close().expect("close");

    // Simulate a torn superblock write in slot 0 (leaving slot 1 valid at commit 2).
    let mut raw = mem.read_bytes(path).expect("raw");
    raw[40..92].fill(0);
    mem.write_bytes(path, raw);

    let oopts = OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Off, ..OpenOptions::default() };
    let recovered = Container::open_with(vfs.clone(), path, &oopts).expect("recover slot 1");
    assert_eq!(recovered.commit_seq(), CommitSeq(2));
    assert_eq!(recovered.recovery_report().chosen_slot, 1);
    assert_eq!(
        recovered.snapshot().directory().get(b"alpha").expect("get"),
        Some(b"commit-two".to_vec())
    );
    recovered.close().expect("close recovered");

    // Unencrypted container remains completely unaffected (no FEATURE_ENCRYPTED_PAGES bit).
    let plain_mem = Arc::new(MemVfs::new());
    let plain_path = Path::new("/plain.pga");
    let plain = Container::create_with(plain_mem.clone(), plain_path, &copts).expect("plain create");
    assert_eq!(plain.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    let mut pw = plain.begin_write().expect("plain write");
    let pd = pw.put(pw.directory_root(), b"k", b"plain-v").expect("plain put").root;
    pw.set_directory_root(pd);
    pw.commit().expect("plain commit");
    plain.close().expect("plain close");
    let plain_reopen = Container::open_with(plain_mem, plain_path, &oopts).expect("plain reopen");
    assert_eq!(plain_reopen.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    assert_eq!(
        plain_reopen.snapshot().directory().get(b"k").expect("plain get"),
        Some(b"plain-v".to_vec())
    );
}

#[test]
fn partial_reads_and_page_swapping_behave_securely() {
    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x77u8; 32]);
    let path = Path::new("/swap.pga");
    let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key));
    let f = vfs.open(path, OpenMode::CreateNew).expect("create");
    let sb = Superblock::new_empty(4096, DatabaseUuid([9u8; 16]), 123);
    let mut hdr = sb.encode().expect("encode");
    hdr.resize(PAGES_OFFSET as usize, 0);
    f.write_all_at(0, &hdr).expect("hdr");
    let p1 = vec![0xAAu8; 4096];
    let p2 = vec![0xBBu8; 4096];
    f.write_all_at(PAGES_OFFSET, &p1).expect("p1");
    f.write_all_at(PAGES_OFFSET + 4096, &p2).expect("p2");

    // Partial read across the boundary between page 1 and page 2.
    let mut mid = [0u8; 16];
    assert_eq!(f.read_at(PAGES_OFFSET + 4088, &mut mid).expect("partial"), 16);
    assert_eq!(&mid[..8], &[0xAAu8; 8]);
    assert_eq!(&mid[8..], &[0xBBu8; 8]);

    // Swap encrypted physical blocks of page 1 and page 2 -> page_id binding rejects both.
    let mut raw = mem.read_bytes(path).expect("raw");
    let phys_ps = 4096 + PAGE_BLOCK_OVERHEAD;
    let off1 = PAGES_OFFSET as usize;
    let off2 = off1 + phys_ps;
    let b1 = raw[off1..off1 + phys_ps].to_vec();
    let b2 = raw[off2..off2 + phys_ps].to_vec();
    raw[off1..off1 + phys_ps].copy_from_slice(&b2);
    raw[off2..off2 + phys_ps].copy_from_slice(&b1);
    mem.write_bytes(path, raw);
    drop(f);

    // Reopen because `MemVfs::write_bytes` replaces the path with a new inode.
    let f2 = vfs.open(path, OpenMode::ReadOnly).expect("reopen swapped");
    let mut out = vec![0u8; 4096];
    assert_eq!(f2.read_at(PAGES_OFFSET, &mut out).expect_err("swapped p1").kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        f2.read_at(PAGES_OFFSET + 4096, &mut out).expect_err("swapped p2").kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn set_crypto_identity_validates_and_rejects_mismatch() {
    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x33u8; 32]);
    let vfs = Arc::new(EncryptedVfs::new(mem, key));
    let path = Path::new("/id.pga");
    let f = vfs.open(path, OpenMode::CreateNew).expect("create");
    assert_eq!(
        f.set_crypto_identity(DatabaseUuid([1u8; 16]), 1000).expect_err("bad ps").kind(),
        io::ErrorKind::InvalidInput
    );
    f.set_crypto_identity(DatabaseUuid([1u8; 16]), 4096).expect("seed");
    // Idempotent with matching identity.
    f.set_crypto_identity(DatabaseUuid([1u8; 16]), 4096).expect("same");
    // Reject mismatched UUID or page size.
    assert_eq!(
        f.set_crypto_identity(DatabaseUuid([2u8; 16]), 4096).expect_err("diff uuid").kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        f.set_crypto_identity(DatabaseUuid([1u8; 16]), 8192).expect_err("diff ps").kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn compact_and_export_preserve_encryption_and_leak_zero_plaintext() {
    use crate::container::CompactOptions;
    use crate::export::{ExportBuilder, ExportOptions};
    use crate::roots::NoNestedRoots;

    let mem = MemVfs::new();
    let good_key = EncryptionKey::from_raw([0x55u8; 32]);
    let wrong_key = EncryptionKey::from_raw([0x66u8; 32]);
    let base_dyn: Arc<dyn Vfs> = Arc::new(mem.clone());
    let enc_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(base_dyn.clone(), good_key.clone()));
    assert!(enc_vfs.is_encrypted());
    let wrong_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(base_dyn.clone(), wrong_key));
    let src_path = Path::new("/enc_compact.pga");
    let exp_path = Path::new("/enc_export.pga");
    let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
    let oopts = OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Off, ..OpenOptions::default() };

    let secret = b"SUPER_SECRET_COMPACT_EXPORT_PAYLOAD_12345";
    let old_secret = b"RETIRED_DEAD_PAGE_SECRET_MARKER_99999";

    let c = Container::create_with(enc_vfs.clone(), src_path, &copts).expect("create");
    {
        let mut w = c.begin_write().expect("w1");
        let d = w.put(w.directory_root(), b"dead", old_secret).expect("put dead").root;
        w.set_directory_root(d);
        w.commit().expect("c1");
    }
    {
        let mut w = c.begin_write().expect("w2");
        let d = w.put(w.directory_root(), b"live", secret).expect("put live").root;
        let d = w.put(d, b"dead", b"overwritten").expect("overwrite").root;
        w.set_directory_root(d);
        w.commit().expect("c2");
    }

    // Compact via Arc<dyn Vfs> wrapping EncryptedVfs.
    let _rep = c.compact(&NoNestedRoots, &CompactOptions::default()).expect("compact");
    c.close().expect("close");

    let compacted_raw = mem.read_bytes(src_path).expect("compacted raw");
    let sb0 = *Superblock::decode(&compacted_raw[..SUPERBLOCK_SLOT_SIZE])
        .expect("dec0")
        .valid()
        .expect("valid0");
    assert_ne!(sb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    for needle in [secret.as_slice(), old_secret.as_slice(), b"overwritten", b"PGAp"] {
        assert!(
            !compacted_raw.windows(needle.len()).any(|w| w == needle),
            "compacted raw file leaked plaintext"
        );
    }

    // Wrong key and missing key fail closed on compacted file.
    let wrong_err = Container::open_with(wrong_vfs.clone(), src_path, &oopts).expect_err("wrong key must fail");
    assert!(
        wrong_err.message.contains("authentication")
            || wrong_err.detail.as_deref().unwrap_or("").contains("authentication"),
        "unexpected wrong-key error: {wrong_err:?}"
    );
    assert_eq!(Container::open_with(base_dyn.clone(), src_path, &oopts).unwrap_err().sqlstate.code(), "XX001");
    assert_eq!(mem.read_bytes(src_path).expect("after reject"), compacted_raw);

    // Reopen compacted file with the right key and read rows.
    let reopened = Container::open_with(enc_vfs.clone(), src_path, &oopts).expect("reopen compacted");
    assert_eq!(reopened.snapshot().directory().get(b"live").expect("get"), Some(secret.to_vec()));
    assert_eq!(reopened.snapshot().directory().get(b"dead").expect("get"), Some(b"overwritten".to_vec()));

    // Export via ExportBuilder on EncryptedVfs (buffer small enough to trigger flush before finish).
    let snap = reopened.snapshot();
    let ex_opts = ExportOptions {
        page_size: 4096,
        sync: SyncMode::Off,
        buffer_bytes: 1024,
        ..ExportOptions::default()
    };
    let mut builder = ExportBuilder::create(enc_vfs.clone(), exp_path, &ex_opts).expect("export create");
    let new_dir = builder
        .copy_directory(&snap, snap.directory_root(), &NoNestedRoots)
        .expect("copy dir");
    builder.finish(new_dir).expect("export finish");
    reopened.close().expect("close reopened");

    let exported_raw = mem.read_bytes(exp_path).expect("exported raw");
    let esb0 = *Superblock::decode(&exported_raw[..SUPERBLOCK_SLOT_SIZE])
        .expect("edec0")
        .valid()
        .expect("evalid0");
    assert_ne!(esb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
    for needle in [secret.as_slice(), old_secret.as_slice(), b"overwritten", b"PGAp"] {
        assert!(
            !exported_raw.windows(needle.len()).any(|w| w == needle),
            "exported raw file leaked plaintext"
        );
    }

    // Wrong key and missing key fail closed on exported file.
    let wrong_exp_err = Container::open_with(wrong_vfs, exp_path, &oopts).expect_err("wrong key must fail");
    assert!(
        wrong_exp_err.message.contains("authentication")
            || wrong_exp_err.detail.as_deref().unwrap_or("").contains("authentication"),
        "unexpected wrong-key export error: {wrong_exp_err:?}"
    );
    assert_eq!(Container::open_with(base_dyn, exp_path, &oopts).unwrap_err().sqlstate.code(), "XX001");
    assert_eq!(mem.read_bytes(exp_path).expect("after exp reject"), exported_raw);

    // Reopen exported file with the right key.
    let exp_reopened = Container::open_with(enc_vfs, exp_path, &oopts).expect("reopen exported");
    assert_eq!(exp_reopened.snapshot().directory().get(b"live").expect("get"), Some(secret.to_vec()));
    assert_eq!(exp_reopened.snapshot().directory().get(b"dead").expect("get"), Some(b"overwritten".to_vec()));
    exp_reopened.close().expect("close exported");
}

#[test]
fn fresh_csprng_nonce_prevents_reuse_across_rewrites_and_compaction() {
    let key = EncryptionKey::from_raw([0x88u8; 32]);
    let uuid = DatabaseUuid([0x12u8; 16]);
    let (enc, mac) = derive_file_key_material(&key, uuid);
    let p1 = vec![0x41u8; 4096];
    let p2 = vec![0x42u8; 4096];
    let mut b1 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];
    let mut b2 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];
    let mut b3 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];

    encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p1, &mut b1).expect("enc1");
    encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p1, &mut b2).expect("enc2");
    encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p2, &mut b3).expect("enc3");

    assert_ne!(&b1[..PAGE_NONCE_LEN], &b2[..PAGE_NONCE_LEN]);
    assert_ne!(&b1[..PAGE_NONCE_LEN], &b3[..PAGE_NONCE_LEN]);
    assert_ne!(
        &b1[PAGE_NONCE_LEN..PAGE_NONCE_LEN + 4096],
        &b2[PAGE_NONCE_LEN..PAGE_NONCE_LEN + 4096]
    );

    let mut out = vec![0u8; 4096];
    decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b1, &mut out).expect("dec1");
    assert_eq!(out, p1);
    decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b3, &mut out).expect("dec3");
    assert_eq!(out, p2);

    // Tampering with the nonce alone must fail authentication and zeroize output.
    b1[0] ^= 0x01;
    out.fill(0xFF);
    assert_eq!(
        decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b1, &mut out),
        Err(EncryptedPageError::AuthenticationFailed { page_id: 1 })
    );
    assert!(out.iter().all(|&b| b == 0));
}

#[test]
fn write_at_spanning_pages_offset_works_on_new_file() {
    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x99u8; 32]);
    let path = Path::new("/span.pga");
    let vfs = Arc::new(EncryptedVfs::new(mem, key));
    let f = vfs.open(path, OpenMode::CreateNew).expect("create");
    let sb = Superblock::new_empty(4096, DatabaseUuid([0xABu8; 16]), 456);
    let mut combined = sb.encode().expect("encode");
    combined.resize(PAGES_OFFSET as usize, 0);
    let page1 = vec![0x5Au8; 4096];
    combined.extend_from_slice(&page1);
    assert_eq!(f.write_at(0, &combined).expect("spanning write"), combined.len());

    let mut got = vec![0u8; 4096];
    assert_eq!(f.read_at(PAGES_OFFSET, &mut got).expect("read p1"), 4096);
    assert_eq!(got, page1);
}
