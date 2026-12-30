//! POSIX ustar tar writer/reader and PostgreSQL timestamp/LSN formatting helpers for `pg_bridge`.

use std::io::{Read, Write};
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

use crate::error;

pub(super) const TAR_BLOCK: usize = 512;
const MAX_USTAR_NAME: usize = 100;
const MAX_USTAR_PREFIX: usize = 155;
pub(super) const MAX_USTAR_SIZE: u64 = 0o777_7777_7777; // 8 GiB - 1
const WAL_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct TarWriter<W: Write> { pub(super) out: W, pub(super) mtime: u64 }

impl<W: Write> TarWriter<W> {
    pub(super) fn write_bytes(&mut self, name: &str, data: &[u8], out_path: &Path) -> Result<String> {
        let header = build_ustar_header(name, data.len() as u64, self.mtime)?;
        self.out.write_all(&header).map_err(|e| error::write_failed(out_path, &e))?;
        self.out.write_all(data).map_err(|e| error::write_failed(out_path, &e))?;
        self.write_padding(data.len() as u64, out_path)?;
        Ok(hex_lower(&Sha256::digest(data)))
    }
    pub(super) fn write_reader<R: Read>(&mut self, name: &str, mut reader: R, size: u64, src_path: &Path, out_path: &Path) -> Result<String> {
        let header = build_ustar_header(name, size, self.mtime)?;
        self.out.write_all(&header).map_err(|e| error::write_failed(out_path, &e))?;
        let (mut hasher, mut written, mut buf) = (Sha256::new(), 0u64, vec![0u8; 32 * 1024]);
        loop {
            let n = reader.read(&mut buf).map_err(|e| error::read_failed(src_path, &e))?;
            if n == 0 { break; }
            written = written.saturating_add(n as u64);
            if written > size {
                return Err(error::corrupt(format!("source file \"{name}\" grew during tar export")));
            }
            hasher.update(&buf[..n]);
            self.out.write_all(&buf[..n]).map_err(|e| error::write_failed(out_path, &e))?;
        }
        if written != size {
            return Err(error::corrupt(format!("source file \"{name}\" shrank during tar export")));
        }
        self.write_padding(size, out_path)?;
        Ok(hex_lower(&hasher.finalize()))
    }
    fn write_padding(&mut self, size: u64, out_path: &Path) -> Result<()> {
        let pad = (TAR_BLOCK - ((size as usize) % TAR_BLOCK)) % TAR_BLOCK;
        if pad > 0 {
            self.out.write_all(&[0u8; TAR_BLOCK][..pad]).map_err(|e| error::write_failed(out_path, &e))?;
        }
        Ok(())
    }
    pub(super) fn finish(mut self, out_path: &Path) -> Result<W> {
        self.out.write_all(&[0u8; TAR_BLOCK * 2]).map_err(|e| error::write_failed(out_path, &e))?;
        self.out.flush().map_err(|e| error::write_failed(out_path, &e))?;
        Ok(self.out)
    }
}

pub(super) fn validate_member_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('/') || name.contains(['\0', '\\'])
        || name.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unsafe tar member path \"{name}\"")));
    }
    Ok(())
}

fn split_ustar_name(name: &str) -> Result<(&str, &str)> {
    validate_member_name(name)?;
    if name.len() <= MAX_USTAR_NAME { return Ok(("", name)); }
    for (idx, b) in name.bytes().enumerate().rev() {
        if b == b'/' {
            let (prefix, tail) = (&name[..idx], &name[idx + 1..]);
            if prefix.len() <= MAX_USTAR_PREFIX && tail.len() <= MAX_USTAR_NAME && !tail.is_empty() {
                return Ok((prefix, tail));
            }
        }
    }
    Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("tar member path \"{name}\" exceeds POSIX ustar name limit")))
}

pub(super) fn build_ustar_header(name: &str, size: u64, mtime: u64) -> Result<[u8; TAR_BLOCK]> {
    if size > MAX_USTAR_SIZE {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("tar member \"{name}\" exceeds ustar size limit")));
    }
    let (prefix, short_name) = split_ustar_name(name)?;
    let mut hdr = [0u8; TAR_BLOCK];
    hdr[..short_name.len()].copy_from_slice(short_name.as_bytes());
    write_octal(&mut hdr[100..108], 0o644);
    write_octal(&mut hdr[108..116], 0);
    write_octal(&mut hdr[116..124], 0);
    write_octal(&mut hdr[124..136], size);
    write_octal(&mut hdr[136..148], mtime);
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    hdr[265..273].copy_from_slice(b"postgres");
    hdr[297..305].copy_from_slice(b"postgres");
    write_octal(&mut hdr[329..337], 0);
    write_octal(&mut hdr[337..345], 0);
    if !prefix.is_empty() { hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes()); }
    let chksum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
    hdr[148..156].copy_from_slice(format!("{chksum:06o}\0 ").as_bytes());
    Ok(hdr)
}

fn write_octal(field: &mut [u8], value: u64) {
    let digits = field.len().saturating_sub(1);
    let text = format!("{value:0digits$o}");
    let bytes = text.as_bytes();
    let copy_len = bytes.len().min(digits);
    field[..copy_len].copy_from_slice(&bytes[bytes.len() - copy_len..]);
    if let Some(last) = field.last_mut() { *last = 0; }
}

pub(super) fn parse_ustar_header(hdr: &[u8; TAR_BLOCK]) -> Result<(String, u64)> {
    let stored = parse_octal(&hdr[148..156], "checksum")?;
    let calc: u64 = hdr.iter().enumerate()
        .map(|(i, &b)| if (148..156).contains(&i) { u64::from(b' ') } else { u64::from(b) }).sum();
    if stored != calc {
        return Err(error::corrupt(format!("tar header checksum mismatch (expected {calc:06o}, got {stored:06o})")));
    }
    if &hdr[257..263] != b"ustar\0" && &hdr[257..263] != b"ustar " {
        return Err(error::corrupt("invalid POSIX ustar magic in tar header"));
    }
    if !matches!(hdr[156], b'0' | 0) {
        return Err(error::corrupt(format!("unsupported tar header typeflag 0x{:02x}", hdr[156])));
    }
    let short_name = parse_cstr(&hdr[..100], "name")?;
    let prefix = parse_cstr(&hdr[345..500], "prefix")?;
    let full_name = if prefix.is_empty() { short_name } else { format!("{prefix}/{short_name}") };
    validate_member_name(&full_name)?;
    Ok((full_name, parse_octal(&hdr[124..136], "size")?))
}

fn parse_cstr(field: &[u8], label: &str) -> Result<String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map(str::to_string)
        .map_err(|_| error::corrupt(format!("invalid UTF-8 in tar header {label}")))
}

pub(super) fn parse_octal(field: &[u8], label: &str) -> Result<u64> {
    let mut rest = field;
    while let Some(&b' ') = rest.first() { rest = &rest[1..]; }
    let digits_len = rest.iter().take_while(|&&b| (b'0'..=b'7').contains(&b)).count();
    let (digits, tail) = rest.split_at(digits_len);
    if tail.iter().any(|&b| b != 0 && b != b' ') {
        return Err(error::corrupt(format!("invalid octal digit in {label}")));
    }
    if digits.is_empty() { return Ok(0); }
    let s = std::str::from_utf8(digits).map_err(|_| error::corrupt(format!("invalid octal in {label}")))?;
    u64::from_str_radix(s, 8).map_err(|_| error::corrupt(format!("invalid octal \"{s}\" in {label}")))
}

pub(super) fn read_header_or_eof<R: Read>(reader: &mut R, buf: &mut [u8; TAR_BLOCK], path: &Path) -> Result<bool> {
    let got = read_exact_or_eof(reader, buf, path)?;
    if got == 0 { return Ok(false); }
    if got != TAR_BLOCK { return Err(error::corrupt("truncated tar header block")); }
    Ok(true)
}

pub(super) fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8], path: &Path) -> Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = reader.read(&mut buf[total..]).map_err(|e| error::read_failed(path, &e))?;
        if n == 0 { break; }
        total += n;
    }
    Ok(total)
}

pub(super) fn format_lsn(lsn: u64) -> String { format!("{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF) }

pub(super) fn format_wal_filename(timeline: u32, lsn: u64) -> String {
    let seg_no = lsn / WAL_SEGMENT_BYTES;
    format!("{timeline:08X}{:08X}{:08X}", (seg_no >> 8) as u32, (seg_no & 0xFF) as u32)
}

pub(super) fn format_pg_timestamp(unix_secs: u64, tz: &str) -> String {
    let (days, rem) = ((unix_secs / 86_400) as i64, unix_secs % 86_400);
    let (hour, min, sec) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (yoe as i64) + era * 400 + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} {tz}")
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
