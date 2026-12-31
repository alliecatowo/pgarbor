use super::*;
use pgarbor_common::SqlState;

#[test]
fn uuid_is_v4_and_unique() {
    let a = random_db_uuid();
    let b = random_db_uuid();
    assert_ne!(a, b);
    assert_eq!(a.0[6] >> 4, 4);
    assert_eq!(a.0[8] >> 6, 0b10);
}

fn sample() -> Superblock {
    Superblock {
        format_version: FORMAT_VERSION,
        feature_flags: 0,
        page_size: 8192,
        db_uuid: DatabaseUuid([0x5a; 16]),
        commit_seq: CommitSeq(4),
        directory_root: PageId(2),
        page_count: 3,
        freelist_root: PageId::NONE,
        created_unix_ms: 1_700_000_000_000,
    }
}

/// Recompute the crc over bytes 0..88 so a patched slot is still "checksum clean".
fn reseal(b: &mut [u8]) {
    let crc = crc32c::crc32c(&b[0..88]);
    b[88..92].copy_from_slice(&crc.to_le_bytes());
}

fn patch(b: &mut [u8], off: usize, bytes: &[u8]) {
    b[off..off + bytes.len()].copy_from_slice(bytes);
}

fn valid(sb: Superblock) -> SlotStatus {
    SlotStatus::Valid(sb)
}

#[test]
fn roundtrip() {
    let sb = sample();
    let img = sb.encode().unwrap();
    assert_eq!(img.len(), SUPERBLOCK_SLOT_SIZE);
    assert_eq!(&img[0..8], b"PGARBOR\0");
    assert!(img[92..].iter().all(|&x| x == 0));
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::Valid(sb));
    let fresh = Superblock::new_empty(4096, DatabaseUuid([1; 16]), 0);
    assert_eq!(Superblock::decode(&fresh.encode().unwrap()).unwrap(), valid(fresh));
}

#[test]
fn all_zero_is_empty() {
    assert_eq!(Superblock::decode(&[0u8; SUPERBLOCK_SLOT_SIZE]).unwrap(), SlotStatus::Empty);
}

#[test]
fn short_input_is_internal_error() {
    assert!(Superblock::decode(&[0u8; 91]).is_err());
}

#[test]
fn bad_magic() {
    let mut img = sample().encode().unwrap();
    img[0] = b'X';
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::BadMagic);
}

#[test]
fn bad_checksum_on_flipped_field() {
    let mut img = sample().encode().unwrap();
    img[40] ^= 0x01;
    match Superblock::decode(&img).unwrap() {
        SlotStatus::BadChecksum { stored, computed } => assert_ne!(stored, computed),
        other => panic!("expected BadChecksum, got {other:?}"),
    }
}

#[test]
fn any_flipped_byte_in_header_is_not_valid() {
    for i in 0..SUPERBLOCK_ENCODED_LEN {
        let mut img = sample().encode().unwrap();
        img[i] ^= 0xff;
        let st = Superblock::decode(&img).unwrap();
        assert!(!matches!(st, SlotStatus::Valid(_) | SlotStatus::Empty), "byte {i} gave {st:?}");
    }
}

#[test]
fn torn_slot_is_bad_checksum() {
    let mut img = sample().encode().unwrap();
    for b in &mut img[40..92] {
        *b = 0;
    }
    assert!(matches!(Superblock::decode(&img).unwrap(), SlotStatus::BadChecksum { .. }));
}

#[test]
fn unsupported_version() {
    let mut img = sample().encode().unwrap();
    patch(&mut img, 8, &2u32.to_le_bytes());
    reseal(&mut img);
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::UnsupportedVersion(2));
}

#[test]
fn unsupported_required_feature() {
    let mut img = sample().encode().unwrap();
    patch(&mut img, 16, &(1u64 << 41).to_le_bytes());
    reseal(&mut img);
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::UnsupportedFeatures(1u64 << 41));
}

#[test]
fn unknown_compatible_feature_is_ignored() {
    let mut img = sample().encode().unwrap();
    patch(&mut img, 16, &1u64.to_le_bytes());
    reseal(&mut img);
    let mut expect = sample();
    expect.feature_flags = 1;
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::Valid(expect));
}

#[test]
fn invalid_fields() {
    let mut img = sample().encode().unwrap();
    patch(&mut img, 24, &1000u32.to_le_bytes());
    reseal(&mut img);
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::Invalid("invalid page size 1000".into()));

    let mut img = sample().encode().unwrap();
    patch(&mut img, 48, &0u64.to_le_bytes());
    reseal(&mut img);
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::Invalid("invalid commit sequence 0".into()));

    let mut img = sample().encode().unwrap();
    patch(&mut img, 56, &9u64.to_le_bytes());
    reseal(&mut img);
    assert_eq!(
        Superblock::decode(&img).unwrap(),
        SlotStatus::Invalid("directory root 9 beyond page count 3".into())
    );

    let mut img = sample().encode().unwrap();
    patch(&mut img, 12, &1u32.to_le_bytes());
    reseal(&mut img);
    assert!(matches!(Superblock::decode(&img).unwrap(), SlotStatus::Invalid(_)));
}

#[test]
fn encode_refuses_invalid_superblocks() {
    let mut sb = sample();
    sb.page_size = 1000;
    assert!(sb.encode().is_err());
    let mut sb = sample();
    sb.commit_seq = CommitSeq(0);
    assert!(sb.encode().is_err());
}

#[test]
fn choose_slot_rules() {
    let p = Path::new("t.pga");
    let mut newer = sample();
    newer.commit_seq = CommitSeq(5);
    let mut older = sample();
    older.commit_seq = CommitSeq(4);
    let mut other_db = sample();
    other_db.db_uuid = DatabaseUuid([9; 16]);
    other_db.commit_seq = CommitSeq(6);
    let bad = SlotStatus::BadChecksum { stored: 1, computed: 2 };

    let c = choose_slot(p, &[valid(older), valid(newer)]).unwrap();
    assert_eq!(c.slot, 1);
    assert_eq!(c.next_slot(), 0);
    assert!(c.other_valid);

    let c = choose_slot(p, &[valid(newer), SlotStatus::Empty]).unwrap();
    assert_eq!((c.slot, c.other_valid), (0, false));

    let c = choose_slot(p, &[bad.clone(), valid(sample())]).unwrap();
    assert_eq!(c.slot, 1);
    assert!(!c.other_valid);

    let e = choose_slot(p, &[SlotStatus::Empty, SlotStatus::Empty]).unwrap_err();
    assert!(e.message.contains("is not a PGArbor database"));
    assert_eq!(e.sqlstate, SqlState::DATA_CORRUPTED);

    let e = choose_slot(p, &[bad.clone(), bad.clone()]).unwrap_err();
    assert!(e.message.contains("could not find a valid superblock"));
    assert_eq!(e.sqlstate, SqlState::DATA_CORRUPTED);

    let e = choose_slot(p, &[valid(sample()), SlotStatus::UnsupportedVersion(2)]).unwrap_err();
    assert!(e.message.contains("unsupported format version 2"));
    let e = choose_slot(p, &[SlotStatus::UnsupportedVersion(2), valid(sample())]).unwrap_err();
    assert!(e.message.contains("unsupported format version 2"));

    let e = choose_slot(p, &[valid(sample()), SlotStatus::UnsupportedFeatures(1 << 41)]).unwrap_err();
    assert!(e.message.contains("requires unsupported features"));

    let e = choose_slot(p, &[valid(older), valid(other_db)]).unwrap_err();
    assert!(e.message.contains("disagree on database identity"));

    let c = choose_slot(p, &[valid(sample()), valid(sample())]).unwrap();
    assert_eq!(c.slot, 0);
    assert!(c.other_valid);

    let mut differ = sample();
    differ.page_count = 2;
    let e = choose_slot(p, &[valid(sample()), valid(differ)]).unwrap_err();
    assert!(e.message.contains("same commit sequence 4 but different contents"));
}

#[test]
fn history_reclaim_feature_bit_keeps_crc_rule_and_fails_closed() {
    let fresh = Superblock::new_empty(8192, DatabaseUuid([3; 16]), 1_700_000_000_000);
    assert_eq!(fresh.feature_flags & FEATURE_HISTORY_RECLAIM, 0);
    assert_eq!(fresh.feature_flags, FEATURE_ROW_PLACEMENT);

    let mut sb = fresh;
    sb.feature_flags |= FEATURE_HISTORY_RECLAIM;
    let img = sb.encode().unwrap();
    assert_eq!(u32::from_le_bytes(img[88..92].try_into().unwrap()), crc32c::crc32c(&img[0..88]));
    assert!(img[92..].iter().all(|&b| b == 0));
    assert_eq!(Superblock::decode(&img).unwrap(), SlotStatus::Valid(sb));

    // Simulate an older binary whose KNOWN_FEATURES omits a required bit: choose_slot rule 1
    // must fail closed even if the other slot is valid.
    let mut future = img.clone();
    patch(&mut future, 16, &(FEATURE_ROW_PLACEMENT | (1u64 << 63)).to_le_bytes());
    reseal(&mut future);
    let st = Superblock::decode(&future).unwrap();
    assert_eq!(st, SlotStatus::UnsupportedFeatures(1u64 << 63));
    let err = choose_slot(Path::new("hist.pga"), &[SlotStatus::Valid(fresh), st]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("requires unsupported features"));
}
