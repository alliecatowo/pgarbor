//! `crypt` and `gen_salt` (`px-crypt.c`, `crypt-des.c`, `crypt-md5.c`, `crypt-blowfish.c`,
//! `crypt-sha.c`, `crypt-gensalt.c`).

use super::blowfish::Blowfish;
use super::des::Des;
use super::digest::Hash;
use super::{failed, invalid, random, Session};
use pgarbor_common::{PgError, Result, SqlState};

/// The digits of the DES, MD5 and SHA formats.
const ITOA64: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// The digits of the Blowfish format.
const BF64: &[u8; 64] = b"./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Append the `n` lowest base-64 digits of `value`, the lowest first.
fn low_first(out: &mut Vec<u8>, mut value: u32, n: usize) {
    for _ in 0..n {
        out.push(ITOA64[(value & 63) as usize]);
        value >>= 6;
    }
}

/// C reads password and salt up to the first zero byte.
fn c_string(s: &[u8]) -> &[u8] {
    s.split(|&b| b == 0).next().unwrap_or(s)
}

pub(super) fn crypt(session: &Session, password: &[u8], salt: &[u8]) -> Result<Vec<u8>> {
    let (password, salt) = (c_string(password), c_string(salt));
    let no_result = || PgError::new(SqlState(*b"39000"), "crypt(3) returned NULL");
    if salt.starts_with(b"$2a$") || salt.starts_with(b"$2x$") {
        bf(session, password, salt)
    } else if salt.starts_with(b"$2$") {
        Err(no_result())
    } else if salt.starts_with(b"$1$") {
        md5(password, &salt[3..])
    } else if salt.starts_with(b"$5$") || salt.starts_with(b"$6$") {
        sha(session, password, salt)
    } else {
        des(session, password, salt)?.ok_or_else(no_result)
    }
}

/// `ascii_to_bin` of `crypt-des.c`, which reads anything it does not know as 0.
fn from_digit(c: u8) -> u32 {
    u32::from(match c {
        b'a'..=b'z' => c - b'a' + 38,
        b'A'..=b'Z' => c - b'A' + 12,
        b'.'..=b'9' => c - b'.',
        _ => 0,
    })
}

fn des(session: &Session, password: &[u8], setting: &[u8]) -> Result<Option<Vec<u8>>> {
    // Seven bits of each byte, above the parity bit.
    let mut left = password.iter();
    let mut key = [0u8; 8];
    for b in &mut key {
        *b = left.next().map_or(0, |c| c << 1);
    }
    let (count, salt, mut out);
    if setting.first() == Some(&b'_') {
        if setting.len() < 9 {
            return Err(invalid("invalid salt"));
        }
        let number = |digits: &[u8]| digits.iter().rev().fold(0, |n, &c| (n << 6) | from_digit(c));
        count = number(&setting[1..5]);
        salt = number(&setting[5..9]);
        // A longer password is folded into the key.
        while left.len() > 0 {
            (session.check_interrupts)()?;
            key = Des::new(key).run(u64::from_be_bytes(key), false, 1, 0).to_be_bytes();
            for (k, &c) in key.iter_mut().zip(left.by_ref()) {
                *k ^= c << 1;
            }
        }
        out = setting[..9].to_vec();
    } else {
        if setting.len() < 2 {
            return Err(invalid("invalid salt"));
        }
        count = 25;
        salt = (from_digit(setting[1]) << 6) | from_digit(setting[0]);
        out = setting[..2].to_vec();
    }
    if count == 0 {
        return Ok(None);
    }
    let cipher = Des::new(key);
    let mut block = 0;
    let mut remaining = count;
    while remaining > 0 {
        (session.check_interrupts)()?;
        let step = remaining.min(1000);
        block = cipher.run(block, false, step, salt);
        remaining -= step;
    }
    // Eleven digits of six bits, the highest first, the last one padded.
    let wide = u128::from(block) << 2;
    out.extend((0..11).map(|i| ITOA64[((wide >> (60 - 6 * i)) & 63) as usize]));
    Ok(Some(out))
}

fn md5(password: &[u8], salt: &[u8]) -> Result<Vec<u8>> {
    let end = salt.iter().take(8).position(|&b| b == b'$').unwrap_or_else(|| salt.len().min(8));
    let salt = &salt[..end];
    let md5 = |data: &[u8]| crate::crypto::md5(data);
    let other = md5(&[password, salt, password].concat())?;
    let mut first = [password, b"$1$", salt].concat();
    for chunk in (0..password.len()).step_by(16) {
        first.extend_from_slice(&other[..(password.len() - chunk).min(16)]);
    }
    let mut bits = password.len();
    while bits > 0 {
        first.push(if bits & 1 != 0 { 0 } else { password[0] });
        bits >>= 1;
    }
    let mut sum = md5(&first)?;
    for i in 0..1000 {
        let mut data = Vec::new();
        data.extend_from_slice(if i & 1 != 0 { password } else { &sum });
        if i % 3 != 0 {
            data.extend_from_slice(salt);
        }
        if i % 7 != 0 {
            data.extend_from_slice(password);
        }
        data.extend_from_slice(if i & 1 != 0 { &sum } else { password });
        sum = md5(&data)?;
    }
    let mut out = [b"$1$", salt, b"$"].concat();
    for (a, b, c) in [(0, 6, 12), (1, 7, 13), (2, 8, 14), (3, 9, 15), (4, 10, 5)] {
        low_first(&mut out, (u32::from(sum[a]) << 16) | (u32::from(sum[b]) << 8) | u32::from(sum[c]), 4);
    }
    low_first(&mut out, u32::from(sum[11]), 2);
    Ok(out)
}

fn bf(session: &Session, password: &[u8], setting: &[u8]) -> Result<Vec<u8>> {
    let bad = || invalid("invalid salt");
    let Some(&[_, _, version, b'$', tens @ b'0'..=b'3', ones @ b'0'..=b'9', b'$']) = setting.get(..7) else {
        return Err(bad());
    };
    let log = u32::from(tens - b'0') * 10 + u32::from(ones - b'0');
    if setting.len() < 29 || !(4..=31).contains(&log) {
        return Err(bad());
    }
    let digits: Vec<u8> = setting[7..29]
        .iter()
        .map(|c| BF64.iter().position(|d| d == c).map(|i| i as u8).ok_or_else(bad))
        .collect::<Result<_>>()?;
    let decoded = from_sixes(&digits);
    let mut salt = [0u32; 4];
    for (word, chunk) in salt.iter_mut().zip(decoded.chunks_exact(4)) {
        *word = chunk.iter().fold(0, |w, &b| (w << 8) | u32::from(b));
    }
    let hash = Blowfish::crypt(password, salt, version == b'x', 1 << log, session.check_interrupts)?;
    let mut out = setting[..28].to_vec();
    out.push(BF64[usize::from(digits[21] & 0x30)]);
    out.extend(sixes(&hash[..23]).into_iter().map(|d| BF64[usize::from(d)]));
    Ok(out)
}

/// The bytes that six-bit digits, the highest first, spell. Bits left over are dropped.
fn from_sixes(digits: &[u8]) -> Vec<u8> {
    let (mut bits, mut have, mut out) = (0u32, 0, Vec::new());
    for &d in digits {
        bits = ((bits << 6) | u32::from(d)) & 0x3fff;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    out
}

fn sixes(data: &[u8]) -> Vec<u8> {
    let (mut bits, mut have, mut out) = (0u32, 0, Vec::new());
    for &b in data {
        bits = ((bits << 8) | u32::from(b)) & 0x3fff;
        have += 8;
        while have >= 6 {
            have -= 6;
            out.push(((bits >> have) & 63) as u8);
        }
    }
    if have > 0 {
        out.push(((bits << (6 - have)) & 63) as u8);
    }
    out
}

const ROUNDS_DEFAULT: i64 = 5000;
const ROUNDS_MIN: i64 = 1000;
const ROUNDS_MAX: i64 = 999_999_999;
const SHA_SALT: usize = 16;

/// The number at the start of `s` as PG `strtoint` reads it, and the bytes after it.
fn strtoint(s: &[u8]) -> (i32, &[u8]) {
    let mut i = s.iter().take_while(|b| matches!(b, b' ' | 9..=13)).count();
    let negative = s.get(i) == Some(&b'-');
    if matches!(s.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let digits = s[i..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return (0, s);
    }
    let value = s[i..i + digits].iter().fold(0i64, |n, &d| n.saturating_mul(10).saturating_add(i64::from(d - b'0')));
    let value = if negative { value.saturating_neg() } else { value };
    let clamped = value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    (clamped, &s[i + digits..])
}

fn sha(session: &Session, password: &[u8], setting: &[u8]) -> Result<Vec<u8>> {
    let (hash, size) = if setting.starts_with(b"$5$") { (Hash::Sha256, 32) } else { (Hash::Sha512, 64) };
    let mut out = setting[..3].to_vec();
    let mut rest = &setting[3..];
    let mut rounds = ROUNDS_DEFAULT;
    if let Some(number) = rest.strip_prefix(b"rounds=") {
        let (written, after) = strtoint(number);
        let Some(after) = after.strip_prefix(b"$") else {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "could not parse salt options"));
        };
        rest = after;
        rounds = i64::from(written);
        let notice = |message: String| {
            (session.notice)(PgError::notice(message));
        };
        if rounds > ROUNDS_MAX {
            notice(format!("rounds={rounds} exceeds maximum supported value ({ROUNDS_MAX}), using {ROUNDS_MAX} instead"));
            rounds = ROUNDS_MAX;
        } else if rounds < ROUNDS_MIN {
            notice(format!("rounds={rounds} is below supported value ({ROUNDS_MIN}), using {ROUNDS_MIN} instead"));
            rounds = ROUNDS_MIN;
        }
        out.extend_from_slice(format!("rounds={rounds}$").as_bytes());
    }
    let has = |needle: &[u8]| rest.windows(needle.len()).any(|w| w == needle);
    let mut salt = Vec::new();
    for (i, &c) in rest.iter().take(SHA_SALT).enumerate() {
        if has(b"$5$") || has(b"$6$") {
            return Err(PgError::internal("bogus magic byte found in salt string"));
        }
        if has(b"rounds=") {
            return Err(PgError::internal("invalid rounds option specified in salt string"));
        }
        if c == b'$' {
            if !salt.is_empty() {
                break;
            }
        } else if ITOA64.contains(&c) {
            salt.push(c);
        } else {
            let character = String::from_utf8_lossy(&rest[i..]).chars().next().unwrap_or('?');
            return Err(invalid(format!("invalid character in salt string: \"{character}\"")));
        }
    }
    out.extend_from_slice(&salt);
    // PostgreSQL hashes as many bytes of the text as written as there are salt characters.
    let raw = &rest[..salt.len()];
    let sum = |data: &[u8]| hash.digest(&[data]);
    // `data` repeated to `n` bytes.
    let stretch = |data: &[u8], n: usize| data.iter().copied().cycle().take(n).collect::<Vec<u8>>();

    let other = sum(&[password, raw, password].concat())?;
    let mut first = [password, &salt].concat();
    first.extend(stretch(&other, password.len()));
    let mut bits = password.len();
    while bits > 0 {
        first.extend_from_slice(if bits & 1 != 0 { &other } else { password });
        bits >>= 1;
    }
    let mut digest = sum(&first)?;
    // The digest of the password written as often as it is long.
    let long = hash.repeated(password, password.len(), session.check_interrupts)?;
    let p = stretch(&long, password.len());
    let times = 16 + usize::from(digest[0]);
    let s = stretch(&sum(&raw.repeat(times))?, salt.len());
    for round in 0..rounds {
        (session.check_interrupts)()?;
        let mut data = Vec::with_capacity(2 * p.len() + s.len() + size);
        data.extend_from_slice(if round & 1 != 0 { &p } else { &digest });
        if round % 3 != 0 {
            data.extend_from_slice(&s);
        }
        if round % 7 != 0 {
            data.extend_from_slice(&p);
        }
        data.extend_from_slice(if round & 1 != 0 { &digest } else { &p });
        digest = sum(&data)?;
    }
    out.push(b'$');
    // Three bytes a time, a third of the digest apart, turning with each group.
    let groups = size / 3;
    let turn = if size == 32 { 2 } else { 1 };
    for g in 0..groups {
        let mut at = [g, g + groups, g + 2 * groups];
        at.rotate_left((g * turn) % 3);
        let [a, b, c] = at.map(|i| u32::from(digest[i]));
        low_first(&mut out, (a << 16) | (b << 8) | c, 4);
    }
    if size == 32 {
        low_first(&mut out, (u32::from(digest[31]) << 8) | u32::from(digest[30]), 3);
    } else {
        low_first(&mut out, u32::from(digest[63]), 2);
    }
    Ok(out)
}

pub(super) fn gen_salt(name: &str, rounds: i32) -> Result<Vec<u8>> {
    // The name is read into a buffer of `PX_MAX_SALT_LEN` bytes.
    let name = name.to_ascii_lowercase();
    let unknown = || invalid("gen_salt: Unknown salt algorithm");
    let bad_rounds = || invalid("gen_salt: Incorrect number of rounds");
    let (bytes, default, range) = match name.as_str() {
        "des" => (2, 0, 0..=0),
        "md5" => (6, 0, 0..=0),
        "xdes" => (3, 29 * 25, 1..=0x00ff_ffff),
        "bf" => (16, 6, 4..=31),
        "sha256crypt" | "sha512crypt" => (SHA_SALT, ROUNDS_DEFAULT as i32, ROUNDS_MIN as i32..=ROUNDS_MAX as i32),
        _ => return Err(unknown()),
    };
    let mut count = rounds;
    if default != 0 {
        if count == 0 {
            count = default;
        }
        if !range.contains(&count) {
            return Err(bad_rounds());
        }
    }
    let mut r = [0u8; 16];
    random(&mut r[..bytes])?;
    let word = |b: &[u8]| u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
    let mut out = Vec::new();
    match name.as_str() {
        "des" => {
            if count != 0 && count != 25 {
                return Err(bad_rounds());
            }
            out.extend(r[..2].iter().map(|&b| ITOA64[usize::from(b & 63)]));
        }
        "md5" => {
            if count != 0 && count != 1000 {
                return Err(bad_rounds());
            }
            out.extend_from_slice(b"$1$");
            low_first(&mut out, word(&r), 4);
            low_first(&mut out, word(&r[3..]), 4);
        }
        "xdes" => {
            // An even count makes weak DES keys easier to find.
            if count % 2 == 0 {
                return Err(bad_rounds());
            }
            out.push(b'_');
            low_first(&mut out, count as u32, 4);
            low_first(&mut out, word(&r), 4);
        }
        "bf" => {
            out.extend_from_slice(format!("$2a${count:02}$").as_bytes());
            out.extend(sixes(&r).into_iter().map(|d| BF64[usize::from(d)]));
        }
        _ => {
            let magic = if name == "sha256crypt" { '5' } else { '6' };
            out.extend_from_slice(format!("${magic}$rounds={count}$").as_bytes());
            out.extend(r.iter().map(|&b| ITOA64[usize::from(b & 63)]));
        }
    }
    if out.is_empty() {
        return Err(failed("gen_salt failed"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtoint_clamps_to_i32_bounds() {
        assert_eq!(strtoint(b"99999999999999999999$salt"), (i32::MAX, b"$salt".as_slice()));
        assert_eq!(strtoint(b"-99999999999999999999$salt"), (i32::MIN, b"$salt".as_slice()));
        assert_eq!(strtoint(b"5000$salt"), (5000, b"$salt".as_slice()));
    }
}
