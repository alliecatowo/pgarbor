//! PostgreSQL streaming logical replication wire protocol framing and command parser
//! (`src/backend/replication/repl_gram.y`, `walsender.c`, `docs/design/next-generation.md` §6).
//!
//! Covers:
//! - Startup `replication` parameter validation (`false` / `database`; rejects physical mode with `0A000`).
//! - Replication commands: `IDENTIFY_SYSTEM`, `SHOW`, `CREATE_REPLICATION_SLOT`,
//!   `DROP_REPLICATION_SLOT`, `START_REPLICATION` (rejects physical `BASE_BACKUP`,
//!   `TIMELINE_HISTORY`, physical slots, and physical `START_REPLICATION` with `0A000`).
//! - CopyBoth framing: `CopyBothResponse` (`W`), `XLogData` (`w`), `PrimaryKeepalive` (`k`),
//!   `StandbyStatusUpdate` (`r`), `HotStandbyFeedback` (`h`).

use pgarbor_common::{PgError, Result, SqlState};

use crate::buf::MsgReader;
use crate::consts::B_COPY_BOTH_RESPONSE;

pub const COPY_XLOG_DATA: u8 = b'w';
pub const COPY_KEEPALIVE: u8 = b'k';
pub const COPY_STANDBY_STATUS: u8 = b'r';
pub const COPY_HOT_STANDBY_FEEDBACK: u8 = b'h';

pub(super) fn pv(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, msg)
}

fn read_i64(r: &mut MsgReader<'_>) -> Result<i64> {
    let b = r.take(8)?;
    Ok(i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

fn read_u64(r: &mut MsgReader<'_>) -> Result<u64> {
    Ok(read_i64(r)? as u64)
}

/// Replication startup parameter mode (`replication=...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicationMode {
    /// Normal SQL session (`false`, `off`, `no`, `0`).
    False,
    /// Logical database-scoped walsender (`database`).
    Database,
}

/// Parse the startup `replication` parameter.
///
/// Physical replication (`true`, `yes`, `on`, `1`) is rejected with `0A000`.
pub fn parse_replication_mode(value: &str) -> Result<ReplicationMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "false" | "off" | "no" | "0" => Ok(ReplicationMode::False),
        "database" => Ok(ReplicationMode::Database),
        "true" | "on" | "yes" | "1" => Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "physical replication connections are not supported; use replication=database for logical replication",
        )),
        other => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"replication\": \"{other}\""),
        )
        .with_hint("Available values: database, false.")),
    }
}

/// Parse a PostgreSQL LSN string (`X/Y` hex format) into a `u64`.
pub fn parse_lsn(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    let Some((hi_s, lo_s)) = trimmed.split_once('/') else {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        ));
    };
    if hi_s.is_empty() || lo_s.is_empty() || hi_s.len() > 8 || lo_s.len() > 8 {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        ));
    }
    let hi = u32::from_str_radix(hi_s, 16).map_err(|_| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        )
    })?;
    let lo = u32::from_str_radix(lo_s, 16).map_err(|_| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        )
    })?;
    Ok((u64::from(hi) << 32) | u64::from(lo))
}

/// Format a `u64` LSN in PostgreSQL's `X/Y` uppercase hex notation.
pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", (lsn >> 32) as u32, lsn as u32)
}

/// Snapshot behavior option of `CREATE_REPLICATION_SLOT ... LOGICAL`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnapshotAction {
    #[default]
    Export,
    Use,
    Nothing,
}

/// Parsed options for `CREATE_REPLICATION_SLOT`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateSlotWireOptions {
    pub snapshot: SnapshotAction,
    pub two_phase: bool,
    pub failover: bool,
    pub reserve_wal: bool,
}

/// Parsed walsender replication command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplCommand {
    IdentifySystem,
    Show(String),
    CreateLogicalSlot {
        name: String,
        temporary: bool,
        plugin: String,
        options: CreateSlotWireOptions,
    },
    DropSlot {
        name: String,
        wait: bool,
    },
    StartLogicalReplication {
        slot_name: String,
        start_lsn: u64,
        plugin_options: Vec<(String, String)>,
    },
}

/// Result row for `IDENTIFY_SYSTEM`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentifySystemResult {
    pub systemid: String,
    pub timeline: i32,
    pub xlogpos: u64,
    pub dbname: Option<String>,
}

/// Result row for `CREATE_REPLICATION_SLOT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSlotWireResult {
    pub slot_name: String,
    pub consistent_point: u64,
    pub snapshot_name: Option<String>,
    pub output_plugin: String,
}

/// CopyBoth stream message sent inside `CopyData` (`'d'`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyBothMessage {
    /// Backend -> frontend (`'w'`).
    XLogData {
        wal_start: u64,
        wal_end: u64,
        server_time_us: i64,
        data: Vec<u8>,
    },
    /// Backend -> frontend (`'k'`).
    PrimaryKeepalive {
        wal_end: u64,
        server_time_us: i64,
        reply_requested: bool,
    },
    /// Frontend -> backend (`'r'`).
    StandbyStatusUpdate {
        write_lsn: u64,
        flush_lsn: u64,
        apply_lsn: u64,
        client_time_us: i64,
        reply_requested: bool,
    },
    /// Frontend -> backend (`'h'`).
    HotStandbyFeedback {
        client_time_us: i64,
        global_xmin: u32,
        global_xmin_epoch: u32,
        catalog_xmin: u32,
        catalog_xmin_epoch: u32,
    },
}

/// Encode the `CopyBothResponse` (`'W'`) backend message for streaming replication.
///
/// Format: `'W'`, Int32 length (7), Int8 overall_format (0 = text), Int16 num_columns (0).
pub fn encode_copy_both_response() -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.push(B_COPY_BOTH_RESPONSE);
    out.extend_from_slice(&7i32.to_be_bytes());
    out.push(0);
    out.extend_from_slice(&0i16.to_be_bytes());
    out
}

/// Encode a [`CopyBothMessage`] body (to be wrapped inside a `CopyData` `'d'` frame).
pub fn encode_copy_both_message(msg: &CopyBothMessage) -> Vec<u8> {
    let mut out = Vec::new();
    match msg {
        CopyBothMessage::XLogData { wal_start, wal_end, server_time_us, data } => {
            out.reserve(25usize.saturating_add(data.len()));
            out.push(COPY_XLOG_DATA);
            out.extend_from_slice(&(*wal_start as i64).to_be_bytes());
            out.extend_from_slice(&(*wal_end as i64).to_be_bytes());
            out.extend_from_slice(&server_time_us.to_be_bytes());
            out.extend_from_slice(data);
        }
        CopyBothMessage::PrimaryKeepalive { wal_end, server_time_us, reply_requested } => {
            out.reserve(18);
            out.push(COPY_KEEPALIVE);
            out.extend_from_slice(&(*wal_end as i64).to_be_bytes());
            out.extend_from_slice(&server_time_us.to_be_bytes());
            out.push(u8::from(*reply_requested));
        }
        CopyBothMessage::StandbyStatusUpdate {
            write_lsn,
            flush_lsn,
            apply_lsn,
            client_time_us,
            reply_requested,
        } => {
            out.reserve(34);
            out.push(COPY_STANDBY_STATUS);
            out.extend_from_slice(&(*write_lsn as i64).to_be_bytes());
            out.extend_from_slice(&(*flush_lsn as i64).to_be_bytes());
            out.extend_from_slice(&(*apply_lsn as i64).to_be_bytes());
            out.extend_from_slice(&client_time_us.to_be_bytes());
            out.push(u8::from(*reply_requested));
        }
        CopyBothMessage::HotStandbyFeedback {
            client_time_us,
            global_xmin,
            global_xmin_epoch,
            catalog_xmin,
            catalog_xmin_epoch,
        } => {
            out.reserve(25);
            out.push(COPY_HOT_STANDBY_FEEDBACK);
            out.extend_from_slice(&client_time_us.to_be_bytes());
            out.extend_from_slice(&global_xmin.to_be_bytes());
            out.extend_from_slice(&global_xmin_epoch.to_be_bytes());
            out.extend_from_slice(&catalog_xmin.to_be_bytes());
            out.extend_from_slice(&catalog_xmin_epoch.to_be_bytes());
        }
    }
    out
}

/// Decode a [`CopyBothMessage`] from a `CopyData` (`'d'`) body.
pub fn decode_copy_both_message(body: &[u8]) -> Result<CopyBothMessage> {
    let mut r = MsgReader::new(body);
    let tag = r.read_u8()?;
    let msg = match tag {
        COPY_XLOG_DATA => {
            let wal_start = read_u64(&mut r)?;
            let wal_end = read_u64(&mut r)?;
            let server_time_us = read_i64(&mut r)?;
            let data = r.read_rest().to_vec();
            CopyBothMessage::XLogData { wal_start, wal_end, server_time_us, data }
        }
        COPY_KEEPALIVE => {
            let wal_end = read_u64(&mut r)?;
            let server_time_us = read_i64(&mut r)?;
            let reply = r.read_u8()?;
            if reply > 1 {
                return Err(pv(format!("invalid PrimaryKeepalive reply flag: {reply}")));
            }
            r.finish()?;
            CopyBothMessage::PrimaryKeepalive { wal_end, server_time_us, reply_requested: reply == 1 }
        }
        COPY_STANDBY_STATUS => {
            let write_lsn = read_u64(&mut r)?;
            let flush_lsn = read_u64(&mut r)?;
            let apply_lsn = read_u64(&mut r)?;
            let client_time_us = read_i64(&mut r)?;
            let reply = r.read_u8()?;
            if reply > 1 {
                return Err(pv(format!("invalid StandbyStatusUpdate reply flag: {reply}")));
            }
            r.finish()?;
            CopyBothMessage::StandbyStatusUpdate {
                write_lsn,
                flush_lsn,
                apply_lsn,
                client_time_us,
                reply_requested: reply == 1,
            }
        }
        COPY_HOT_STANDBY_FEEDBACK => {
            let client_time_us = read_i64(&mut r)?;
            let global_xmin = r.read_u32()?;
            let global_xmin_epoch = r.read_u32()?;
            let catalog_xmin = r.read_u32()?;
            let catalog_xmin_epoch = r.read_u32()?;
            r.finish()?;
            CopyBothMessage::HotStandbyFeedback {
                client_time_us,
                global_xmin,
                global_xmin_epoch,
                catalog_xmin,
                catalog_xmin_epoch,
            }
        }
        other => {
            return Err(pv(format!("unknown replication CopyData message type: 0x{other:02x}")));
        }
    };
    Ok(msg)
}

#[path = "repl_proto_cmd.rs"]
mod cmd;
pub use cmd::parse_repl_command;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_both_roundtrip_and_errors() {
        let msgs = vec![
            CopyBothMessage::XLogData {
                wal_start: 0x1000,
                wal_end: 0x2000,
                server_time_us: 999,
                data: vec![b'B', 1, 2, 3],
            },
            CopyBothMessage::PrimaryKeepalive {
                wal_end: 0x3000,
                server_time_us: 1000,
                reply_requested: true,
            },
            CopyBothMessage::StandbyStatusUpdate {
                write_lsn: 0x1000,
                flush_lsn: 0x1000,
                apply_lsn: 0x0800,
                client_time_us: 1001,
                reply_requested: false,
            },
            CopyBothMessage::HotStandbyFeedback {
                client_time_us: 1002,
                global_xmin: 10,
                global_xmin_epoch: 0,
                catalog_xmin: 11,
                catalog_xmin_epoch: 0,
            },
        ];
        for m in msgs {
            let encoded = encode_copy_both_message(&m);
            assert_eq!(decode_copy_both_message(&encoded).unwrap(), m);
        }
        assert_eq!(encode_copy_both_response(), vec![b'W', 0, 0, 0, 7, 0, 0, 0]);
        assert_eq!(decode_copy_both_message(b"r\x00").unwrap_err().sqlstate.code(), "08P01");
        assert_eq!(decode_copy_both_message(b"x").unwrap_err().sqlstate.code(), "08P01");
    }

    #[test]
    fn parse_logical_and_reject_physical_commands() {
        assert_eq!(parse_repl_command("IDENTIFY_SYSTEM").unwrap(), Some(ReplCommand::IdentifySystem));
        assert_eq!(
            parse_repl_command("CREATE_REPLICATION_SLOT s1 TEMPORARY LOGICAL pgoutput (TWO_PHASE, SNAPSHOT 'export')").unwrap(),
            Some(ReplCommand::CreateLogicalSlot {
                name: "s1".to_owned(),
                temporary: true,
                plugin: "pgoutput".to_owned(),
                options: CreateSlotWireOptions {
                    snapshot: SnapshotAction::Export,
                    two_phase: true,
                    failover: false,
                    reserve_wal: false,
                },
            })
        );
        assert_eq!(
            parse_repl_command("DROP_REPLICATION_SLOT s1 WAIT").unwrap(),
            Some(ReplCommand::DropSlot { name: "s1".to_owned(), wait: true })
        );
        assert_eq!(
            parse_repl_command(
                "START_REPLICATION SLOT s1 LOGICAL 0/1A2B3C (proto_version '4', publication_names 'pub1', origin 'none')"
            )
            .unwrap(),
            Some(ReplCommand::StartLogicalReplication {
                slot_name: "s1".to_owned(),
                start_lsn: 0x1A2B3C,
                plugin_options: vec![
                    ("proto_version".to_owned(), "4".to_owned()),
                    ("publication_names".to_owned(), "pub1".to_owned()),
                    ("origin".to_owned(), "none".to_owned()),
                ],
            })
        );
        assert_eq!(parse_repl_command("CREATE_REPLICATION_SLOT p1 PHYSICAL").unwrap_err().sqlstate.code(), "0A000");
        assert_eq!(parse_repl_command("START_REPLICATION 0/1000").unwrap_err().sqlstate.code(), "0A000");
        assert_eq!(parse_repl_command("BASE_BACKUP").unwrap_err().sqlstate.code(), "0A000");
        assert_eq!(parse_replication_mode("true").unwrap_err().sqlstate.code(), "0A000");
        assert_eq!(parse_replication_mode("database").unwrap(), ReplicationMode::Database);
        assert_eq!(parse_replication_mode("false").unwrap(), ReplicationMode::False);
        assert_eq!(format_lsn(0x1A2B3C), "0/1A2B3C");
        assert_eq!(parse_lsn("0/1A2B3C").unwrap(), 0x1A2B3C);
    }
}
