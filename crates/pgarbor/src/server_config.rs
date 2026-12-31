//! The settings of the server: those given at start ([`crate::OpenOptions::settings`], PostgreSQL's `-c`)
//! and those `ALTER SYSTEM` stored in the file, which take effect at `pg_reload_conf()` and at the next
//! open. A running session follows a reload when its next statement starts.
use std::sync::{Arc, Mutex};

use pgarbor_catalog::acl;
use pgarbor_catalog::model::acl_mode;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::Engine;

use crate::guc::GucTable;
use crate::guc_def::{find_def, GucContext};
use crate::session::Session;

/// The `ALTER SYSTEM` settings in force, shared by all sessions of a database.
#[derive(Default)]
pub(crate) struct ServerSettings {
    /// Serializes full reload cycles (optional `auto_conf` file sync via `alter_auto_conf`,
    /// read `auto_conf`, validate, install) so concurrent reloads cannot interleave or overwrite
    /// newer state with older state.
    /// Lock order: `reload_lock` -> `container` write lock (released before `loaded` is acquired)
    /// and `reload_lock` -> `loaded` -> `container.inner.wal` (`branches().auto_conf()` runs before
    /// `loaded` is acquired). `reload_lock` is never acquired while holding `loaded`, the container
    /// write lock, or `container.inner.wal`.
    reload_lock: Mutex<()>,
    loaded: Mutex<Loaded>,
}

/// One load of the stored settings. `entries` merges `main_conf` (`postgresql.conf`, lowest
/// precedence) followed by `auto_conf` (`ALTER SYSTEM` / `postgresql.auto.conf`).
#[derive(Clone, Default)]
pub(crate) struct Loaded {
    generation: u64,
    main_conf: Arc<[(String, String)]>,
    auto_conf: Arc<[(String, String)]>,
    pub(crate) entries: Arc<[(String, String)]>,
}

fn merge_conf_layers(
    main_conf: &[(String, String)],
    auto_conf: &[(String, String)],
) -> Arc<[(String, String)]> {
    if main_conf.is_empty() {
        return Arc::from(auto_conf);
    }
    let mut out: Vec<(String, String)> = main_conf
        .iter()
        .filter(|(k, _)| !auto_conf.iter().any(|(ak, _)| ak.eq_ignore_ascii_case(k)))
        .cloned()
        .collect();
    out.extend(auto_conf.iter().cloned());
    Arc::from(out)
}

impl ServerSettings {
    /// Serialize a reload sequence across concurrent callers (with poison recovery).
    pub(crate) fn with_reload_lock<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let _guard = self.reload_lock.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// Install already-read `auto_conf` settings atomically (preserving `main_conf`) while
    /// holding the mutex across `f`.
    pub(crate) fn install_with<F, R>(&self, auto_conf: Vec<(String, String)>, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let auto_conf: Arc<[(String, String)]> = Arc::from(auto_conf);
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let entries = merge_conf_layers(&loaded.main_conf, &auto_conf);
        *loaded = Loaded {
            generation: loaded.generation + 1,
            main_conf: Arc::clone(&loaded.main_conf),
            auto_conf,
            entries,
        };
        f()
    }

    /// Replace the reloadable `postgresql.conf` fallback layer atomically (preserving `auto_conf`).
    pub(crate) fn set_main_conf(&self, main_conf: Vec<(String, String)>) {
        let main_conf: Arc<[(String, String)]> = Arc::from(main_conf);
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let entries = merge_conf_layers(&main_conf, &loaded.auto_conf);
        *loaded = Loaded {
            generation: loaded.generation + 1,
            main_conf,
            auto_conf: Arc::clone(&loaded.auto_conf),
            entries,
        };
    }

    /// Snapshot the current reloadable `postgresql.conf` fallback layer.
    pub(crate) fn main_conf_snapshot(&self) -> Arc<[(String, String)]> {
        Arc::clone(&self.loaded.lock().unwrap_or_else(|e| e.into_inner()).main_conf)
    }

    /// Install already-read settings atomically.
    pub(crate) fn install(&self, entries: Vec<(String, String)>) {
        self.install_with(entries, || {});
    }

    /// Read what is stored (PG `ProcessConfigFile`).
    pub(crate) fn load(&self, engine: &Engine) -> Result<()> {
        self.install(engine.branches().auto_conf()?);
        Ok(())
    }

    pub(crate) fn current(&self) -> Loaded {
        self.loaded.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Refuse to open with a setting that does not exist or has a value it cannot take.
pub(crate) fn check_start_settings(settings: &[(String, String)]) -> Result<()> {
    if settings.is_empty() {
        return Ok(());
    }
    let table = GucTable::new(true);
    settings.iter().try_for_each(|(name, value)| table.apply_command_line(name, value))
}

impl Session {
    /// Take over what a reload changed since the last statement.
    pub(crate) fn follow_server_settings(&mut self) -> Result<()> {
        let now = self.db.inner.server.current();
        if now.generation != self.server_settings.generation {
            self.guc.reload_file_settings(&self.server_settings.entries, &now.entries)?;
            self.server_settings = now;
        }
        Ok(())
    }

    /// `ALTER SYSTEM SET name = value` (`values` None: `RESET name`; `name` None: `RESET ALL`).
    pub(crate) fn alter_system(&mut self, name: Option<&str>, values: Option<&[String]>) -> Result<()> {
        self.prevent_in_transaction_block("ALTER SYSTEM")?;
        if self.guc.show("allow_alter_system")? == "off" {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "ALTER SYSTEM is not allowed in this environment"));
        }
        let env = self.refresh_env()?;
        let graph = acl::RoleGraph::build(env.snapshot(), self.database_oid)?;
        let Some(name) = name else {
            if !graph.is_superuser(self.user_oid) {
                return Err(denied("permission denied to perform ALTER SYSTEM RESET ALL".into()));
            }
            return self.db.engine().branches().alter_auto_conf(Vec::clear);
        };
        if !acl::has_parameter_privilege(env.snapshot(), &graph, self.user_oid, name, acl_mode::ALTER_SYSTEM)? {
            return Err(denied(format!("permission denied to set parameter \"{name}\"")));
        }
        // Custom parameters (`extension.name`) have no definition and are stored as given.
        let def = find_def(name);
        if def.is_some_and(|d| NOT_IN_FILES.contains(&d.name)) {
            return Err(PgError::new(SqlState(*b"55P02"), format!("parameter \"{name}\" cannot be changed")));
        }
        match def.map(|d| d.context) {
            Some(GucContext::Internal) => {
                return Err(PgError::new(
                    SqlState(*b"55P02"),
                    format!("parameter \"{name}\" cannot be changed"),
                ));
            }
            Some(GucContext::Postmaster) => {
                return Err(PgError::unimplemented(
                    "GUC-ALTER-SYSTEM-RESTART",
                    format!("ALTER SYSTEM for parameter \"{name}\", which takes a restart,"),
                ));
            }
            _ => {}
        }
        let name = def.map_or_else(|| name.to_ascii_lowercase(), |d| d.name.to_string());
        // Validated, and stored in the form SHOW gives.
        let value = match values {
            Some(values) => Some(GucTable::new(true).file_value(&name, values)?),
            None => {
                GucTable::new(true).show_known(&name)?;
                None
            }
        };
        self.db.engine().branches().alter_auto_conf(|settings| {
            settings.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
            settings.extend(value.map(|v| (name, v)));
        })
    }
}

/// The parameters that are set in a session and never in a configuration file: those `guc_tables.c`
/// marks `GUC_DISALLOW_IN_FILE` or `GUC_DISALLOW_IN_AUTO_FILE`, besides the internal ones.
const NOT_IN_FILES: &[&str] = &[
    "allow_alter_system",
    "config_file",
    "data_directory",
    "role",
    "seed",
    "session_authorization",
    "transaction_deferrable",
    "transaction_isolation",
    "transaction_read_only",
];

fn denied(message: String) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_with_holds_lock_across_callback() {
        let settings = ServerSettings::default();
        let locked_during_cb = settings.install_with(vec![("work_mem".into(), "8MB".into())], || {
            settings.loaded.try_lock().is_err()
        });
        assert!(locked_during_cb);
        let loaded = settings.current();
        assert_eq!(loaded.generation, 1);
        assert_eq!(&*loaded.entries, &[("work_mem".into(), "8MB".into())]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn with_reload_lock_serializes_concurrent_callers_and_recovers_from_poison() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Barrier;
        use std::thread;
        use std::time::Duration;

        let settings = Arc::new(ServerSettings::default());
        let barrier = Arc::new(Barrier::new(2));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let saw_loaded_unlocked = Arc::new(AtomicBool::new(true));

        let mut handles = Vec::new();
        for mb in 1..=2u64 {
            let settings = Arc::clone(&settings);
            let barrier = Arc::clone(&barrier);
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let completed = Arc::clone(&completed);
            let saw_loaded_unlocked = Arc::clone(&saw_loaded_unlocked);
            handles.push(thread::spawn(move || {
                barrier.wait();
                settings.with_reload_lock(|| {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(cur, Ordering::SeqCst);
                    // `loaded` is not held on entry to `with_reload_lock`, so `install_with`
                    // nests cleanly without deadlocking.
                    if settings.loaded.try_lock().is_err() {
                        saw_loaded_unlocked.store(false, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(15));
                    settings.install_with(vec![("work_mem".into(), format!("{mb}MB"))], || {});
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                });
            }));
        }
        for h in handles {
            h.join().expect("reload thread");
        }
        assert_eq!(completed.load(Ordering::SeqCst), 2);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        assert!(saw_loaded_unlocked.load(Ordering::SeqCst));
        assert_eq!(settings.current().generation, 2);

        // Poison `reload_lock` and verify subsequent reloads still run cleanly.
        let poisoned = Arc::clone(&settings);
        let j = thread::spawn(move || {
            poisoned.with_reload_lock(|| std::panic::resume_unwind(Box::new(())));
        });
        assert!(j.join().is_err());
        assert!(settings.reload_lock.is_poisoned());
        let val = settings.with_reload_lock(|| {
            settings.install_with(vec![("work_mem".into(), "64MB".into())], || 42)
        });
        assert_eq!(val, 42);
        assert_eq!(settings.current().generation, 3);
        assert_eq!(&*settings.current().entries, &[("work_mem".into(), "64MB".into())]);
    }
}
