//! The functions of `uuid-ossp` (`contrib/uuid-ossp/uuid-ossp.c`).
//!
//! PostgreSQL takes the node of a version 1 UUID from the operating system's UUID library. PGArbor
//! reads no hardware address: it does what that library does without one, a random node with the
//! multicast bit set.

use super::{arg, random, scalar, text, Output};
use crate::datum::Datum;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{PgError, Result};
use sha1::{Digest, Sha1};
use std::sync::atomic::{AtomicU64, Ordering};

/// The four name spaces of RFC 4122 differ in their fourth byte.
fn namespace(which: u8) -> [u8; 16] {
    [0x6b, 0xa7, 0xb8, which, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8]
}

/// 100 ns intervals from 1582-10-15, the origin of version 1, to 1970-01-01.
const GREGORIAN_OFFSET: u64 = 0x01B2_1DD2_1381_4000;

/// The timestamp of the last version 1 UUID: each one is later than the one before.
static LAST_TIME: AtomicU64 = AtomicU64::new(0);

/// Clock sequence and node, chosen once per process.
fn clock_and_node() -> Result<[u8; 8]> {
    static CHOSEN: AtomicU64 = AtomicU64::new(0);
    let mut chosen = CHOSEN.load(Ordering::Relaxed);
    if chosen == 0 {
        let mut fresh = [0u8; 8];
        random(&mut fresh)?;
        fresh[0] = (fresh[0] & 0x3f) | 0x80;
        fresh[2] |= 0x01;
        let fresh = u64::from_be_bytes(fresh);
        chosen = match CHOSEN.compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => fresh,
            Err(other) => other,
        };
    }
    Ok(chosen.to_be_bytes())
}

fn v1() -> Result<[u8; 16]> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() / 100).unwrap_or(0);
    let now = GREGORIAN_OFFSET.wrapping_add(since as u64);
    let previous = LAST_TIME.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| Some(now.max(last + 1)));
    let time = previous.map_or(now, |last| now.max(last + 1));
    let mut u = [0u8; 16];
    u[..4].copy_from_slice(&(time as u32).to_be_bytes());
    u[4..6].copy_from_slice(&((time >> 32) as u16).to_be_bytes());
    u[6..8].copy_from_slice(&(((time >> 48) as u16 & 0x0fff) | 0x1000).to_be_bytes());
    u[8..].copy_from_slice(&clock_and_node()?);
    Ok(u)
}

/// A name-based UUID: the start of `hash` with the version and variant bits.
fn named(hash: &[u8], version: u8) -> [u8; 16] {
    let mut u = [0u8; 16];
    for (to, from) in u.iter_mut().zip(hash) {
        *to = *from;
    }
    u[6] = (u[6] & 0x0f) | (version << 4);
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

pub(super) fn call(encoding: i32, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let name = || -> Result<Vec<u8>> {
        let Datum::Uuid(space) = arg(args, 0)? else {
            return Err(PgError::internal("extension function argument is not a uuid"));
        };
        let name = crate::text::encoding::server_bytes(encoding, text(args, 1)?);
        Ok([space.as_slice(), name.as_ref()].concat())
    };
    let u = match symbol {
        "uuid_nil" => [0; 16],
        "uuid_ns_dns" => namespace(0x10),
        "uuid_ns_url" => namespace(0x11),
        "uuid_ns_oid" => namespace(0x12),
        "uuid_ns_x500" => namespace(0x14),
        "uuid_generate_v1" => v1()?,
        "uuid_generate_v1mc" => {
            // A random node of its own for every value, marked as multicast and locally administered.
            let mut u = v1()?;
            random(&mut u[10..])?;
            u[10] |= 0x03;
            u
        }
        "uuid_generate_v3" => named(&crate::crypto::md5(&name()?)?, 3),
        "uuid_generate_v4" => {
            let mut u = [0; 16];
            random(&mut u)?;
            u[6] = (u[6] & 0x0f) | 0x40;
            u[8] = (u[8] & 0x3f) | 0x80;
            u
        }
        "uuid_generate_v5" => named(&Sha1::digest(name()?), 5),
        _ => return Ok(None),
    };
    scalar(Datum::Uuid(u))
}
