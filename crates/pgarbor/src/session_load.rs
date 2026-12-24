//! `LOAD` (PG `utility.c` `T_LoadStmt`, `dfmgr.c` `load_file`): PGArbor loads no shared libraries, so the
//! libraries PostgreSQL brings are accepted where their feature is built in.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::GucAccess as _;

use crate::session::Session;
use crate::StatementResult;

/// Libraries of a PostgreSQL 18 installation (besides the extensions in `CONTRIB_EXTENSIONS`) whose
/// feature PGArbor does not have.
const ABSENT_LIBRARIES: &[&str] = &[
    "auth_delay", "auto_explain", "basebackup_to_shell", "basic_archive", "dict_snowball", "libpqwalreceiver",
    "llvmjit", "passwordcheck", "pgoutput",
];

impl Session {
    pub(crate) fn exec_load(&mut self, file: &str) -> Result<StatementResult> {
        // Others than superusers may load from the plugins directory only.
        let plugin = file.strip_prefix("$libdir/plugins/");
        if self.guc.show("is_superuser")? != "on" && !plugin.is_some_and(|rest| !rest.contains('/')) {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("access to library \"{file}\" is not allowed")));
        }
        let name = file.strip_prefix("$libdir/").unwrap_or(file);
        let name = name.strip_suffix(".so").unwrap_or(name);
        if name == "plpgsql" {
            for warning in self.guc.reserve_prefix("plpgsql") {
                self.pending_notices.push(warning);
            }
        } else if ABSENT_LIBRARIES.contains(&name) || pgarbor_catalog::ddl::ext_misc::is_contrib_extension(name) {
            return Err(PgError::unimplemented("SQL-14", format!("LOAD '{file}'")));
        } else {
            let message = format!("could not access file \"{file}\": No such file or directory");
            return Err(PgError::new(SqlState::UNDEFINED_FILE, message));
        }
        Ok(StatementResult::Command { tag: "LOAD".into() })
    }
}
