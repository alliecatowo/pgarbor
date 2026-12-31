//! Walsender replication command tokenizer and parser (extracted from `repl_proto.rs`).
use pgarbor_common::{PgError, Result, SqlState};

use super::{parse_lsn, pv, CreateSlotWireOptions, ReplCommand, SnapshotAction};

/// Tokenize a simple replication protocol command string (respecting single-quoted strings,
/// double-quoted identifiers, parentheses, and commas).
fn tokenize(input: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b';' {
            i += 1;
            continue;
        }
        if matches!(b, b'(' | b')' | b',') {
            tokens.push((b as char).to_string());
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            let mut buf = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if i + 1 < bytes.len() && bytes[i + 1] == quote {
                        buf.push(quote as char);
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = input[i..]
                        .chars()
                        .next()
                        .ok_or_else(|| pv("invalid UTF-8 in replication command"))?;
                    buf.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "unterminated quoted string in replication command"));
            }
            tokens.push(buf);
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'(' | b')' | b',' | b';' | b'\'' | b'"')
        {
            i += 1;
        }
        tokens.push(input[start..i].to_owned());
    }
    Ok(tokens)
}

fn syntax_err(cmd: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("syntax error in replication command \"{cmd}\""))
}

/// Parse a walsender replication command.
///
/// Returns `Ok(None)` for ordinary SQL queries that are not replication protocol commands,
/// and `Err(0A000)` for physical replication commands (`BASE_BACKUP`, `TIMELINE_HISTORY`,
/// physical slots, and physical `START_REPLICATION`).
pub fn parse_repl_command(input: &str) -> Result<Option<ReplCommand>> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Ok(None);
    }
    let head = tokens[0].to_ascii_uppercase();
    match head.as_str() {
        "IDENTIFY_SYSTEM" => {
            if tokens.len() != 1 {
                return Err(syntax_err(input));
            }
            Ok(Some(ReplCommand::IdentifySystem))
        }
        "SHOW" => {
            if tokens.len() != 2 {
                return Err(syntax_err(input));
            }
            Ok(Some(ReplCommand::Show(tokens[1].to_ascii_lowercase())))
        }
        "BASE_BACKUP" => Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "BASE_BACKUP and PostgreSQL physical replication are not supported",
        )),
        "TIMELINE_HISTORY" => Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "TIMELINE_HISTORY and PostgreSQL physical replication are not supported",
        )),
        "CREATE_REPLICATION_SLOT" => parse_create_slot(input, &tokens[1..]).map(Some),
        "DROP_REPLICATION_SLOT" => parse_drop_slot(input, &tokens[1..]).map(Some),
        "START_REPLICATION" => parse_start_replication(input, &tokens[1..]).map(Some),
        _ => Ok(None),
    }
}

fn parse_create_slot(raw: &str, args: &[String]) -> Result<ReplCommand> {
    if args.len() < 2 {
        return Err(syntax_err(raw));
    }
    let name = args[0].clone();
    let mut i = 1;
    let mut temporary = false;
    if args[i].eq_ignore_ascii_case("TEMPORARY") {
        temporary = true;
        i += 1;
    }
    let Some(kind) = args.get(i) else {
        return Err(syntax_err(raw));
    };
    if kind.eq_ignore_ascii_case("PHYSICAL") {
        return Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "physical replication slots are not supported",
        ));
    }
    if !kind.eq_ignore_ascii_case("LOGICAL") {
        return Err(syntax_err(raw));
    }
    i += 1;
    let Some(plugin) = args.get(i).cloned() else {
        return Err(syntax_err(raw));
    };
    i += 1;
    let mut options = CreateSlotWireOptions::default();
    if i < args.len() {
        if args[i] == "(" {
            i += 1;
            while i < args.len() && args[i] != ")" {
                let opt = args[i].to_ascii_uppercase();
                i += 1;
                match opt.as_str() {
                    "TWO_PHASE" => options.two_phase = true,
                    "FAILOVER" => options.failover = true,
                    "RESERVE_WAL" => options.reserve_wal = true,
                    "SNAPSHOT" => {
                        let Some(val) = args.get(i) else {
                            return Err(syntax_err(raw));
                        };
                        options.snapshot = match val.to_ascii_lowercase().as_str() {
                            "export" => SnapshotAction::Export,
                            "use" => SnapshotAction::Use,
                            "nothing" => SnapshotAction::Nothing,
                            other => {
                                return Err(PgError::new(
                                    SqlState::INVALID_PARAMETER_VALUE,
                                    format!("invalid SNAPSHOT option value \"{other}\""),
                                ));
                            }
                        };
                        i += 1;
                    }
                    other => {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            format!("unrecognized CREATE_REPLICATION_SLOT option \"{other}\""),
                        ));
                    }
                }
                if args.get(i).is_some_and(|t| t == ",") {
                    i += 1;
                }
            }
            if args.get(i).map(String::as_str) != Some(")") {
                return Err(syntax_err(raw));
            }
            i += 1;
        } else {
            while i < args.len() {
                match args[i].to_ascii_uppercase().as_str() {
                    "EXPORT_SNAPSHOT" => options.snapshot = SnapshotAction::Export,
                    "USE_SNAPSHOT" => options.snapshot = SnapshotAction::Use,
                    "NOEXPORT_SNAPSHOT" => options.snapshot = SnapshotAction::Nothing,
                    "TWO_PHASE" => options.two_phase = true,
                    _ => return Err(syntax_err(raw)),
                }
                i += 1;
            }
        }
    }
    if i != args.len() {
        return Err(syntax_err(raw));
    }
    Ok(ReplCommand::CreateLogicalSlot { name, temporary, plugin, options })
}

fn parse_drop_slot(raw: &str, args: &[String]) -> Result<ReplCommand> {
    if args.is_empty() || args.len() > 2 {
        return Err(syntax_err(raw));
    }
    let name = args[0].clone();
    let wait = if let Some(flag) = args.get(1) {
        if flag.eq_ignore_ascii_case("WAIT") {
            true
        } else {
            return Err(syntax_err(raw));
        }
    } else {
        false
    };
    Ok(ReplCommand::DropSlot { name, wait })
}

fn parse_start_replication(raw: &str, args: &[String]) -> Result<ReplCommand> {
    if args.len() < 4
        || !args[0].eq_ignore_ascii_case("SLOT")
    {
        return Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "physical START_REPLICATION is not supported; use START_REPLICATION SLOT <name> LOGICAL <lsn>",
        ));
    }
    let slot_name = args[1].clone();
    if !args[2].eq_ignore_ascii_case("LOGICAL") {
        return Err(PgError::unimplemented(
            "REPL-PHYSICAL",
            "physical START_REPLICATION is not supported; use START_REPLICATION SLOT <name> LOGICAL <lsn>",
        ));
    }
    let start_lsn = parse_lsn(&args[3])?;
    let mut plugin_options = Vec::new();
    let mut i = 4;
    if i < args.len() {
        if args[i] != "(" {
            return Err(syntax_err(raw));
        }
        i += 1;
        while i < args.len() && args[i] != ")" {
            let key = args[i].clone();
            i += 1;
            let Some(val) = args.get(i).cloned() else {
                return Err(syntax_err(raw));
            };
            i += 1;
            plugin_options.push((key, val));
            if args.get(i).is_some_and(|t| t == ",") {
                i += 1;
            }
        }
        if args.get(i).map(String::as_str) != Some(")") {
            return Err(syntax_err(raw));
        }
        i += 1;
    }
    if i != args.len() {
        return Err(syntax_err(raw));
    }
    Ok(ReplCommand::StartLogicalReplication { slot_name, start_lsn, plugin_options })
}
