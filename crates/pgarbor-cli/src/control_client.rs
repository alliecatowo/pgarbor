//! Client side of the control socket (lease CLI-25), used by `branch exec` when the database is
//! locked by a running `pgarbor serve`.
//!
//! [`request_listener`] connects to `info.control.unix_path`, sends
//! `{"op":"listen","branch":"<branch>"}\n`, reads one response line (timeout 10 s) and returns a
//! [`ListenLease`] that owns the open connection. Dropping the lease closes the connection, which
//! releases the on-demand listener on the server side (protocol in `control.rs`).
//!
//! Errors: no control endpoint in `info` (older serve / `--no-registry`): exit 4 `database file
//! "<db>" is in use by pgarbor serve (pid N) which does not accept control connections`; connect
//! failure: exit 4 with the OS error; `{"ok":false,...}` response: `CliError::new(Exit(exit), error)`
//! (unknown branch -> exit 5); malformed response: exit 1 `invalid response from serve control socket`.
//! Non-unix targets: exit 8 unsupported.
use crate::ctx::CliError;
use crate::exit::Exit;
use crate::reports::{BranchRow, ServeInfo};

/// A granted listener; the TCP endpoint to put into the URL.
pub struct ListenLease {
    pub host: String,
    pub port: u16,
    pub branch: String,
    /// The server had to start a new listener for this branch (false = reused the primary).
    pub on_demand: bool,
    /// Keeps the lease alive (a `UnixStream` on unix).
    pub(crate) _conn: Box<dyn std::any::Any>,
}

/// Ask the serving process for a listener on `branch` (module docs).
pub fn request_listener(info: &ServeInfo, branch: &str) -> Result<ListenLease, CliError> {
    #[cfg(unix)]
    {
        let mut stream = connect(info)?;
        let response_line = round_trip(&mut stream, &serde_json::json!({"op": "listen", "branch": branch}))?;
        parse_listener_response(&response_line).map(|(host, port, on_demand)| ListenLease {
            host,
            port,
            branch: branch.to_owned(),
            on_demand,
            _conn: Box::new(stream),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (info, branch);
        Err(CliError::new(Exit::UNSUPPORTED, "control sockets are not supported on this platform"))
    }
}

/// Branch rows of a served database (`op: branches`, protocol in `control.rs`). The serving process
/// answers from its own open handle, so `branch list` works while the file is locked by `serve`.
/// `served` is left unset; the caller fills it from the listeners in `info`.
pub fn request_branches(info: &ServeInfo, include_deleted: bool) -> Result<Vec<BranchRow>, CliError> {
    #[cfg(unix)]
    {
        let mut stream = connect(info)?;
        let response_line = round_trip(&mut stream, &serde_json::json!({"op": "branches", "all": include_deleted}))?;
        parse_branch_rows(&response_line)
    }
    #[cfg(not(unix))]
    {
        let _ = (info, include_deleted);
        Err(CliError::new(Exit::UNSUPPORTED, "control sockets are not supported on this platform"))
    }
}

#[cfg(unix)]
fn connect(info: &ServeInfo) -> Result<std::os::unix::net::UnixStream, CliError> {
    {
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let endpoint = info.control.as_ref().ok_or_else(|| {
            CliError::new(
                Exit::LOCKED,
                format!(
                    "database file \"{}\" is in use by pgarbor serve (pid {}) which does not accept control connections",
                    info.db_path, info.pid
                ),
            )
        })?;
        let mut stream = UnixStream::connect(&endpoint.unix_path).map_err(|error| {
            CliError::new(
                Exit::LOCKED,
                format!("could not connect to serve control socket: {error}"),
            )
        })?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|error| CliError::new(Exit::FAILURE, format!("could not set control socket timeout: {error}")))?;
        Ok(stream)
    }
}

/// Writes one request line and reads one response line.
#[cfg(unix)]
fn round_trip(stream: &mut std::os::unix::net::UnixStream, request: &serde_json::Value) -> Result<String, CliError> {
    use std::io::{BufRead, BufReader, Write};

    writeln!(stream, "{request}")
        .map_err(|error| CliError::new(Exit::FAILURE, format!("could not write serve control request: {error}")))?;
    let mut response_line = String::new();
    BufReader::new(&mut *stream).read_line(&mut response_line).map_err(|_| invalid_response())?;
    Ok(response_line)
}

fn invalid_response() -> CliError {
    CliError::new(Exit::FAILURE, "invalid response from serve control socket")
}

/// `{"ok":false,...}` -> the server's message and exit code; anything but `ok: true` is invalid.
fn check_ok(value: &serde_json::Value) -> Result<(), CliError> {
    if value.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        let message = value
            .get("error")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(invalid_response)?;
        let exit = value
            .get("exit")
            .and_then(serde_json::Value::as_u64)
            .and_then(|code| u8::try_from(code).ok())
            .map(Exit)
            .unwrap_or(Exit::FAILURE);
        return Err(CliError::new(exit, message));
    }
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(invalid_response());
    }
    Ok(())
}

fn parse_listener_response(line: &str) -> Result<(String, u16, bool), CliError> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|_| invalid_response())?;
    check_ok(&value)?;
    let host = value
        .get("host")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(invalid_response)?
        .to_owned();
    let port = value
        .get("port")
        .and_then(serde_json::Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .ok_or_else(invalid_response)?;
    let on_demand = value
        .get("on_demand")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(invalid_response)?;
    Ok((host, port, on_demand))
}

fn parse_branch_rows(line: &str) -> Result<Vec<BranchRow>, CliError> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|_| invalid_response())?;
    check_ok(&value)?;
    value
        .get("branches")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(invalid_response)?
        .iter()
        .map(branch_row_from_json)
        .collect()
}

/// One element of a `branches` response: the fields of `reports::BranchRow` as the server serializes them.
fn branch_row_from_json(item: &serde_json::Value) -> Result<BranchRow, CliError> {
    use serde_json::Value;
    let text = |key: &str| item.get(key).and_then(Value::as_str).map(str::to_owned).ok_or_else(invalid_response);
    let number = |key: &str| item.get(key).and_then(Value::as_u64).ok_or_else(invalid_response);
    let snapshots = item
        .get("snapshots")
        .and_then(Value::as_array)
        .ok_or_else(invalid_response)?
        .iter()
        .map(|label| label.as_str().map(str::to_owned).ok_or_else(invalid_response))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BranchRow {
        name: text("name")?,
        id: text("id")?,
        parent: item.get("parent").and_then(Value::as_str).map(str::to_owned),
        is_default: item.get("is_default").and_then(Value::as_bool).ok_or_else(invalid_response)?,
        state: text("state")?,
        created_unix_ms: number("created_unix_ms")?,
        updated_unix_ms: number("updated_unix_ms")?,
        head_seq: number("head_seq")?,
        snapshots,
        space: None,
        served: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_response() {
        let parsed = parse_listener_response(
            r#"{"ok":true,"host":"127.0.0.1","port":41873,"on_demand":true}"#,
        );
        assert!(matches!(parsed, Ok((host, 41873, true)) if host == "127.0.0.1"));
    }

    #[test]
    fn parses_error_response_and_exit() {
        let parsed = parse_listener_response(r#"{"ok":false,"error":"unknown branch","exit":5}"#);
        assert!(matches!(parsed, Err(error) if error.exit == Exit::NOT_FOUND && error.message == "unknown branch"));
    }

    #[test]
    fn rejects_malformed_success_response() {
        let parsed = parse_listener_response(r#"{"ok":true,"host":"localhost"}"#);
        assert_eq!(parsed.err().map(|error| error.message), Some("invalid response from serve control socket".to_owned()));
    }

    #[test]
    fn parses_branch_rows_and_rejects_missing_fields() {
        let line = r#"{"ok":true,"branches":[{"name":"main","id":"0-1","parent":null,"is_default":true,"state":"active","created_unix_ms":5,"updated_unix_ms":6,"head_seq":7,"snapshots":["s1"],"space":null}]}"#;
        let rows = parse_branch_rows(line).unwrap_or_default();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].name.as_str(), rows[0].parent.clone(), rows[0].is_default, rows[0].head_seq), ("main", None, true, 7));
        assert_eq!(rows[0].snapshots, vec!["s1".to_owned()]);
        let broken = parse_branch_rows(r#"{"ok":true,"branches":[{"name":"main"}]}"#);
        assert_eq!(broken.err().map(|error| error.message), Some("invalid response from serve control socket".to_owned()));
        let refused = parse_branch_rows(r#"{"ok":false,"error":"database is busy","exit":4}"#);
        assert!(matches!(refused, Err(error) if error.exit == Exit::LOCKED && error.message == "database is busy"));
    }
}
