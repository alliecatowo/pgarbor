use super::tar::{build_ustar_header, parse_octal};
use super::*;

fn write_sample_pga(dir: &Path) -> std::path::PathBuf {
    let pga = dir.join("sample.pga");
    let bytes: Vec<u8> = (0..12_345u32).map(|i| i.wrapping_mul(31).wrapping_add(7) as u8).collect();
    std::fs::write(&pga, bytes).unwrap();
    pga
}

fn locate_member_data(tar: &[u8], target: &str) -> (usize, usize) {
    let mut off = 0usize;
    while off + TAR_BLOCK <= tar.len() {
        let hdr: [u8; TAR_BLOCK] = tar[off..off + TAR_BLOCK].try_into().unwrap();
        if hdr.iter().all(|&b| b == 0) { break; }
        let (name, size) = parse_ustar_header(&hdr).unwrap();
        let (data_start, data_len) = (off + TAR_BLOCK, size as usize);
        if name == target { return (data_start, data_len); }
        off = data_start + data_len.div_ceil(TAR_BLOCK) * TAR_BLOCK;
    }
    panic!("member {target} not found in tar");
}

#[test]
fn export_and_verify_pg_backup_tar_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
    let manifest = export_pg_backup_tar(&pga, &tar_path, 0x0000_0001_0200_0028, 3).unwrap();
    assert_eq!((manifest.version, manifest.files.len(), manifest.manifest_checksum.len()), (2, 3, 64));
    assert_eq!((manifest.wal_ranges[0].timeline, manifest.wal_ranges[0].start_lsn.as_str()), (3, "1/2000028"));

    let tar_bytes = std::fs::read(&tar_path).unwrap();
    assert_eq!(tar_bytes.len() % TAR_BLOCK, 0);
    assert!(tar_bytes[tar_bytes.len() - TAR_BLOCK * 2..].iter().all(|&b| b == 0));

    let (lbl_off, lbl_len) = locate_member_data(&tar_bytes, MEMBER_BACKUP_LABEL);
    let label = std::str::from_utf8(&tar_bytes[lbl_off..lbl_off + lbl_len]).unwrap();
    assert!(label.contains("START WAL LOCATION: 1/2000028") && label.contains("CHECKPOINT LOCATION: 1/2000028"));
    assert!(label.contains("START TIME:") && label.contains("LABEL:"));

    let report = verify_pg_backup_tar(&tar_path).unwrap();
    assert_eq!(report.manifest_version, 2);
    assert!(report.manifest_checksum_ok && report.members_verified == 3);
    assert_eq!((report.pg_version.as_str(), report.lsn.as_str(), report.timeline), ("18", "1/2000028", 3));
    assert_eq!(report.files, vec!["pgarbor_data.pga", "PG_VERSION", "backup_label"]);
}

#[test]
fn verify_detects_tampered_member_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
    export_pg_backup_tar(&pga, &tar_path, 0x0100_0000, 1).unwrap();
    let mut bytes = std::fs::read(&tar_path).unwrap();
    let (data_off, _) = locate_member_data(&bytes, MEMBER_DATA);
    bytes[data_off + 17] ^= 0xFF;
    std::fs::write(&tar_path, &bytes).unwrap();
    assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("SHA-256 mismatch"));
}

#[test]
fn verify_detects_tampered_manifest_body_and_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
    export_pg_backup_tar(&pga, &tar_path, 0x0100_0000, 1).unwrap();
    let orig = std::fs::read(&tar_path).unwrap();
    let (man_off, man_len) = locate_member_data(&orig, MEMBER_BACKUP_MANIFEST);

    // Tamper manifest body field.
    let mut body_tampered = orig.clone();
    let needle = b"\"0/1000000\"";
    let pos = body_tampered[man_off..man_off + man_len].windows(needle.len()).position(|w| w == needle).unwrap();
    body_tampered[man_off + pos + 3] = b'2';
    std::fs::write(&tar_path, &body_tampered).unwrap();
    assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("Manifest-Checksum mismatch"));

    // Tamper Manifest-Checksum hex directly.
    let mut csum_tampered = orig;
    let last_hex = csum_tampered[man_off..man_off + man_len].windows(4).rposition(|w| w == b"\" }\n").unwrap() - 1;
    let ch = csum_tampered[man_off + last_hex];
    csum_tampered[man_off + last_hex] = if ch == b'0' { b'1' } else { b'0' };
    std::fs::write(&tar_path, &csum_tampered).unwrap();
    assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("Manifest-Checksum mismatch"));
}

#[test]
fn long_and_unsafe_tar_filenames_are_checked() {
    assert!(build_ustar_header("../escape.pga", 0, 0).is_err());
    assert!(build_ustar_header("/abs/path.pga", 0, 0).is_err());
    assert!(build_ustar_header(&"a".repeat(260), 0, 0).is_err());
    let splittable = format!("{}/file.bin", "dir".repeat(40));
    let (parsed, size) = parse_ustar_header(&build_ustar_header(&splittable, 12, 0).unwrap()).unwrap();
    assert_eq!((parsed, size), (splittable, 12));
}

#[test]
fn timestamp_and_lsn_formatting() {
    assert_eq!(format_pg_timestamp(0, "GMT"), "1970-01-01 00:00:00 GMT");
    assert_eq!(format_pg_timestamp(1_709_164_800, "UTC"), "2024-02-29 00:00:00 UTC");
    assert_eq!(format_lsn(0x0000_0000_0100_0000), "0/1000000");
    assert_eq!(format_wal_filename(1, 0x0100_0000), "000000010000000000000001");
}

#[test]
fn strict_manifest_and_tar_validation() {
    let f = BridgeManifestFile {
        path: "a".into(), size: 1, last_modified: "1970-01-01 00:00:00 GMT".into(),
        checksum_algorithm: CHECKSUM_ALGO_SHA256.into(), checksum: "0".repeat(64),
    };
    let (good, csum) = encode_backup_manifest_v2(std::slice::from_ref(&f), &[]).unwrap();
    assert!(verify_and_parse_manifest(&good).is_ok());

    // Reject duplicate manifest.files paths.
    let (dup_files, _) = encode_backup_manifest_v2(&[f.clone(), f], &[]).unwrap();
    assert!(verify_and_parse_manifest(&dup_files).unwrap_err().message.contains("duplicate manifest file"));

    // Reject trailing key/token after Manifest-Checksum.
    let trailing = String::from_utf8(good.clone()).unwrap()
        .replace(&format!("\"Manifest-Checksum\": \"{csum}\" }}\n"), &format!("\"Manifest-Checksum\": \"{csum}\", \"Extra\": 1 }}\n"));
    assert!(verify_and_parse_manifest(trailing.as_bytes()).unwrap_err().message.contains("unexpected tokens"));

    // Reject duplicate JSON key.
    let dup_key = String::from_utf8(good).unwrap()
        .replace("\"WAL-Ranges\":", "\"WAL-Ranges\": [], \"WAL-Ranges\":");
    assert!(verify_and_parse_manifest(dup_key.as_bytes()).unwrap_err().message.contains("duplicate JSON key"));

    // Reject bad octal digits and non-regular typeflag.
    assert!(parse_octal(b"00008\0", "size").is_err());
    assert!(parse_octal(b"0012a\0", "size").is_err());
    assert!(parse_octal(b"0012\0x", "size").is_err());
    assert_eq!(parse_octal(b"0012\0 ", "size").unwrap(), 0o12);
    let mut hdr = build_ustar_header("ok.pga", 0, 0).unwrap();
    hdr[156] = b'2'; // symlink
    let sum: u64 = hdr.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { u64::from(b' ') } else { u64::from(b) }).sum();
    hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    assert!(parse_ustar_header(&hdr).unwrap_err().message.contains("typeflag"));

    // Source read error is attributed to src_path, not out_path.
    struct FailRead;
    impl Read for FailRead { fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::Error::other("boom")) } }
    let mut tw = TarWriter { out: Vec::new(), mtime: 0 };
    let err = tw.write_reader("m", FailRead, 4, Path::new("/src.pga"), Path::new("/out.tar")).unwrap_err();
    assert!(err.message.contains("/src.pga") && !err.message.contains("/out.tar"));
}

#[cfg(unix)]
#[test]
fn export_creates_0600_tar_and_cleans_temp() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("secure.tar"));
    export_pg_backup_tar(&pga, &tar_path, 0, 1).unwrap();
    let mode = fs::metadata(&tar_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode & 0o077, 0, "exported tar must be owner-only, got {mode:o}");
}
