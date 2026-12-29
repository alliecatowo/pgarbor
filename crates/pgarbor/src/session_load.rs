//! `LOAD` (PG `utility.c` `T_LoadStmt`, `dfmgr.c` `load_file`): PGArbor loads no shared libraries, so the
//! libraries PostgreSQL brings are accepted where their feature is built in.

use std::io::ErrorKind;
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::GucAccess;
use crate::session::Session;
use crate::StatementResult;

/// Libraries of a PostgreSQL 18 installation (besides the extensions in `CONTRIB_EXTENSIONS`) whose
/// feature PGArbor does not have.
const ABSENT_LIBRARIES: &[&str] = &[
    "auth_delay", "basebackup_to_shell", "basic_archive", "dict_snowball", "libpqwalreceiver",
    "llvmjit", "passwordcheck",
];

/// Validate and load a built-in library, returning any warnings produced by `reserve_prefix`.
pub(crate) fn load_library(guc: &dyn GucAccess, is_superuser: bool, file: &str) -> Result<Vec<PgError>> {
    // Others than superusers may load from the plugins directory only.
    let plugin = file.strip_prefix("$libdir/plugins/");
    if !is_superuser && !plugin.is_some_and(|rest| !rest.contains('/')) {
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("access to library \"{file}\" is not allowed")));
    }
    let name = file.strip_prefix("$libdir/").unwrap_or(file);
    let name = name.strip_suffix(".so").unwrap_or(name);
    if pgarbor_catalog::native::library(file).is_some() {
        return Ok(Vec::new());
    }
    let mut warnings = Vec::new();
    if name == "plpgsql" {
        warnings.extend(guc.reserve_prefix("plpgsql"));
    } else if name == "auto_explain" {
        warnings.extend(guc.reserve_prefix("auto_explain"));
    } else if name == "pgoutput" {
        return Ok(Vec::new());
    } else if name == "pg_stat_statements" {
        crate::pg_stat_statements::global().set_enabled(true);
    } else if ABSENT_LIBRARIES.contains(&name) || pgarbor_catalog::ddl::ext_misc::is_contrib_extension(name) {
        return Err(PgError::unimplemented("SQL-14", format!("LOAD '{file}'")));
    } else if names_a_file(file) {
        // PostgreSQL would hand the file to the dynamic loader, which there is none of here.
        return Err(PgError::unimplemented("SQL-14", format!("LOAD '{file}'")));
    } else {
        let message = format!("could not access file \"{file}\": No such file or directory");
        return Err(PgError::new(SqlState::UNDEFINED_FILE, message));
    }
    Ok(warnings)
}

impl Session {
    pub(crate) fn exec_load(&mut self, file: &str) -> Result<StatementResult> {
        let is_superuser = self.guc.show("is_superuser")? == "on";
        let warnings = load_library(&self.guc, is_superuser, file)?;
        self.pending_notices.extend(warnings);
        Ok(StatementResult::Command { tag: "LOAD".into() })
    }
}

/// Whether something is, or may be, at the path: PG `expand_dynamic_library_name` tries the name as it is and
/// with the library suffix. There is no data directory, so only an absolute path names a file.
fn names_a_file(file: &str) -> bool {
    let missing = |path: &str| {
        matches!(std::fs::metadata(path), Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
    };
    Path::new(file).is_absolute() && !(missing(file) && missing(&format!("{file}.so")))
}
