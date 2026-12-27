//! PostgreSQL `pg_hba.conf` default generator and loader wrapper.
//!
//! Enforced authentication rules use [`pgarbor_wire::hba::Rules`] directly so CLI and wire
//! layers share one rule model.
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

use pgarbor_common::Result;

/// Generate a default PostgreSQL 18-style `pg_hba.conf`.
pub fn default_hba_conf(auth_local: &str, auth_host: &str) -> String {
    format!(
        "# PGArbor Client Authentication Configuration File\n\
         # TYPE  DATABASE        USER            ADDRESS                 METHOD\n\
         \n\
         local   all             all                                     {auth_local}\n\
         host    all             all             127.0.0.1/32            {auth_host}\n\
         host    all             all             ::1/128                 {auth_host}\n"
    )
}

/// Load `pg_hba.conf` using the canonical wire rule engine.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_hba_file(path: &Path) -> Result<pgarbor_wire::hba::Rules> {
    pgarbor_wire::hba::Rules::load(path)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn default_hba_conf_loads_with_wire_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pg_hba.conf");
        std::fs::write(&path, default_hba_conf("trust", "scram-sha-256")).expect("write");
        assert!(load_hba_file(&path).is_ok());
    }
}
