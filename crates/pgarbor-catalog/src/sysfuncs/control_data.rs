//! `pg_control_system`, `pg_control_checkpoint`, `pg_control_recovery` and `pg_control_init`
//! (PostgreSQL `utils/misc/pg_controldata.c`), from the database file's header and the engine's counters.
//!
//! There is one timeline and no recovery, so the recovery fields are what a primary that never recovered
//! has. No multixact and no commit timestamp is ever made: their counters stay where initdb leaves them.
//! `pg_walfile_name`'s name of the checkpoint's position stands for the segment; no segment file exists.
use super::CatalogCallCtx;
use pgarbor_common::{PgError, Result};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::Datum;

pub const NAMES: &[&str] = pgarbor_types::func::CONTROL_DATA_PROCS;

const TEMPLATE1: u32 = 1;

pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc) -> Result<Datum> {
    let data = ctx
        .session
        .control_data()?
        .ok_or_else(|| PgError::unimplemented("TYP-42", format!("{} without a database file", proc.name)))?;
    let setting = |name: &str| -> Result<i64> {
        ctx.session
            .setting(name)?
            .and_then(|v| bytes(&v))
            .ok_or_else(|| PgError::internal(format!("setting {name} is not a number")))
    };
    let int = |v: u64| Datum::Int4(i32::try_from(v).unwrap_or(i32::MAX));
    let lsn = |v: u64| Datum::Int8(v as i64);
    let time = Datum::TimestampTz(data.modified);
    let fields = match proc.name {
        "pg_control_system" => vec![
            int(u64::from(data.format_version)),
            // The version of the catalogs PGArbor's follow (`CATALOG_VERSION_NO`).
            Datum::Int4(202_506_291),
            Datum::Int8(data.system_identifier),
            time,
        ],
        "pg_control_checkpoint" => {
            let segment = data.commit_position / setting("wal_segment_size")?.max(1).unsigned_abs();
            let per_id = 0x1_0000_0000 / setting("wal_segment_size")?.max(1).unsigned_abs();
            vec![
                lsn(data.commit_position),
                lsn(data.commit_position),
                Datum::text(format!("{:08X}{:08X}{:08X}", 1, segment / per_id, segment % per_id)),
                Datum::Int4(1),
                Datum::Int4(1),
                Datum::Bool(true),
                Datum::text(format!("{}:{}", data.next_xid >> 32, data.next_xid & 0xffff_ffff)),
                Datum::Oid(data.next_oid),
                Datum::Oid(1),
                Datum::Oid(0),
                Datum::Oid(data.oldest_xid as u32),
                Datum::Oid(TEMPLATE1),
                Datum::Oid(data.oldest_active_xid as u32),
                Datum::Oid(1),
                Datum::Oid(TEMPLATE1),
                Datum::Oid(0),
                Datum::Oid(0),
                time,
            ]
        }
        "pg_control_recovery" => vec![lsn(0), Datum::Int4(0), lsn(0), lsn(0), Datum::Bool(false)],
        _ => vec![
            Datum::Int4(8),
            int(u64::from(data.page_size)),
            int(setting("segment_size")?.unsigned_abs() / u64::from(data.page_size.max(1))),
            int(setting("wal_block_size")?.unsigned_abs()),
            int(setting("wal_segment_size")?.unsigned_abs()),
            int(setting("max_identifier_length")?.unsigned_abs() + 1),
            int(setting("max_index_keys")?.unsigned_abs()),
            // TOAST_MAX_CHUNK_SIZE and LOBLKSIZE of 8 kB pages.
            Datum::Int4(1996),
            Datum::Int4(2048),
            Datum::Bool(true),
            Datum::Int4(i32::from(ctx.session.setting("data_checksums")?.as_deref() == Some("on"))),
            Datum::Bool(true),
        ],
    };
    Ok(Datum::record(fields))
}

/// A size as `SHOW` writes it (`16MB`), or a plain number.
fn bytes(shown: &str) -> Option<i64> {
    let digits = shown.find(|c: char| !c.is_ascii_digit()).unwrap_or(shown.len());
    let (number, unit) = shown.split_at(digits);
    let scale = match unit {
        "" | "B" => 1,
        "kB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        _ => return None,
    };
    number.parse::<i64>().ok()?.checked_mul(scale)
}
