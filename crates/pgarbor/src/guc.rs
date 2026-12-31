//! The session's GUC table: SET / SET LOCAL / RESET / SHOW semantics with transactional rollback
//! and ParameterStatus reporting (lease API-02, north-star). PG: `utils/misc/guc.c`
//! (`set_config_option`, `AtEOXact_GUC`, `AtSubStart_GUC`, `AtEOSubXact_GUC`, `GUC_ACTION_*`),
//! `commands/variable.c` (check/assign hooks), `utils/misc/guc_funcs.c` (SHOW/SET statements).
//!
//! ## Model
//! One [`GucSlot`] per parameter (seeded from `guc_def::GUC_DEFS` + `HIDDEN_DEFS`), holding the
//! current value (SHOW form), its `source`, the session-start value (`reset_val`: what RESET restores:
//! the definition's boot value overridden by startup parameters, `ALTER ROLE ... SET` /
//! `ALTER DATABASE ... SET` settings are applied by `Session` at startup via `apply_startup`).
//! All state sits behind `RefCell` so `GucAccess` (shared reference, used by the executor for
//! `set_config`/`current_setting`) can mutate.
//!
//! ## Scopes and transactions (GUC stack, PG `GucStack`)
//! * `SET x = v` (session): takes effect immediately; if the enclosing transaction (or subtransaction)
//!   ABORTS the previous value is restored; if it commits the new value stays.
//! * `SET LOCAL x = v`: value is restored at the end of the current transaction (commit or abort); outside
//!   a transaction block it only produces WARNING 25P01 `SET LOCAL can only be used in transaction blocks`
//!   and has no lasting effect (the session layer issues the warning; in an implicit multi-statement
//!   transaction no warning is raised).
//! * `RESET x` / `SET x TO DEFAULT`: value := `reset_val` (a session-scope assignment).
//! * `RESET ALL`: every parameter back to `reset_val` except those with `GUC_NO_RESET_ALL`
//!   (`session_authorization`, `role`, `is_superuser`); inside a transaction it is rolled back on abort.
//! * Subtransactions: `at_savepoint(name)` pushes a level; `at_rollback_to(name)` undoes changes made
//!   after it; `at_release(name)` merges the level into its parent.
//! * `at_txn_start()` (BEGIN or implicit transaction start) opens level 1; `at_commit()` keeps session
//!   assignments and drops SET LOCAL ones (restoring the pre-local value); `at_abort()` undoes both.
//!
//! Changes to parameters with `report == true` (whenever the visible value changes, including by
//! rollback) are queued; `take_reported_changes()` drains `(name, value)` pairs in change order,
//! de-duplicated by name keeping the LAST value (PG sends one ParameterStatus per changed parameter
//! per statement).
//!
//! ## Validation (errors are exact PG wording, SQLSTATE 22023 unless stated)
//! * unknown name: 42704 `unrecognized configuration parameter "foo"` (SET, SHOW, RESET).
//! * `context`: `Internal` -> 55P02 `parameter "server_version" cannot be changed`; `Postmaster` ->
//!   55P02 `parameter "max_connections" cannot be changed without restarting the server`; `Sighup` ->
//!   55P02 `parameter "x" cannot be changed now`; `SuperuserBackend`/`Backend` -> 55P02 `parameter "x"
//!   cannot be set after connection start`; `Superuser` requires `is_superuser` (v1: the session user's
//!   `rolsuper`) else 42501 `permission denied to set parameter "x"`.
//! * value syntax by type: `guc_value::normalize`.
//! * hooks (after normalization): `DateStyle` (format ISO|SQL|Postgres|German and order MDY|DMY|YMD or
//!   `European`/`US`/`NonEuropean`/`DEFAULT`; unspecified part keeps the current one; stored as
//!   `ISO, MDY`; error `invalid value for parameter "DateStyle": "foo"` DETAIL `Unrecognized key
//!   word: "foo".`; conflicting -> DETAIL `Conflicting "datestyle" specifications.`), `TimeZone`
//!   (`pgarbor_types::datetime::tz::parse_timezone_setting`; failure: `invalid value for parameter
//!   "TimeZone": "Nowhere/Bad"`), `IntervalStyle`, `client_encoding` (any
//!   encoding that converts to the database's, stored under its canonical name), `standard_conforming_strings` (bool), `bytea_output`, `extra_float_digits` (range), `search_path`
//!   (any string; stored as given), `transaction_isolation` / `default_transaction_isolation`
//!   (`core::IsolationLevel::parse`), `statement_timeout` / `lock_timeout` /
//!   `idle_in_transaction_session_timeout` (ms >= 0), `application_name` (non-printable ASCII replaced by
//!   `?`), `role` / `session_authorization` (set by the session layer with checked role names).
//! ## SHOW
//! `show(name)` returns the stored SHOW-form value (`DateStyle` -> `ISO, MDY`; `TimeZone` -> `UTC`;
//! `transaction_isolation` is overridden by the session with the live transaction's level); `SHOW ALL`
//! rows `(name, setting, description)` sorted by name case-insensitively (hidden parameters excluded).
//! `rows()` produces `SettingRow`s for `pg_settings` (`source` `default`, `session`, `client`,
//! `configuration file`...; `reset_val`, `boot_val`, `pending_restart=false`).
use std::cell::RefCell;
use std::cmp::Ordering;

use pgarbor_catalog::acl::parameter_acl_name;
use pgarbor_catalog::session::SettingRow;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::IsolationLevel;
use pgarbor_exec::context::ParameterRights;
use pgarbor_types::datetime::tz::{parse_timezone_setting, setting_display};
use pgarbor_types::text::encoding::{self, TextCodec};

use crate::guc_def::{find_def, GucContext, GucDef, GucType, HIDDEN_DEFS, STARTUP_REPORT_ORDER};
use crate::guc_value;

/// 55P02 `cannot_change_runtime_param`.
const CANT_CHANGE_PARAM: SqlState = SqlState(*b"55P02");
/// 3B001 `invalid_savepoint_specification`.
const INVALID_SAVEPOINT: SqlState = SqlState(*b"3B001");

/// Stack level of a maintenance operation; no savepoint can have this name.
const NEST_LEVEL: &str = "\0maintenance";

/// Parameters `RESET ALL` never touches (PG `GUC_NO_RESET_ALL`, `utils/misc/guc_tables.c`).
const NO_RESET_ALL: &[&str] = &[
    "seed",
    "role",
    "session_authorization",
    "is_superuser",
    "session_authorization_oid",
    "role_oid",
    "transaction_read_only",
    "transaction_deferrable",
    "transaction_isolation",
];

/// Where the current value came from (`pg_settings.source`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucSource {
    Default,
    /// Startup packet parameter (`client`).
    Client,
    /// Server start option `-c name=value` (`command line`).
    CommandLine,
    /// `ALTER ROLE/DATABASE ... SET` (`database` / `user`).
    Database,
    User,
    /// `ALTER ROLE ALL SET` (`global`) and `ALTER ROLE ... IN DATABASE ... SET` (`database user`).
    Global,
    DatabaseUser,
    /// `SET` by the session (`session`).
    Session,
    /// Internally forced (`override`).
    Override,
    /// Written by `initdb` (`configuration file`).
    ConfigurationFile,
}

impl GucSource {
    /// `pg_settings.source` text.
    pub fn as_str(self) -> &'static str {
        match self {
            GucSource::Default => "default",
            GucSource::ConfigurationFile => "configuration file",
            GucSource::Client => "client",
            GucSource::CommandLine => "command line",
            GucSource::Database => "database",
            GucSource::User => "user",
            GucSource::Global => "global",
            GucSource::DatabaseUser => "database user",
            GucSource::Session => "session",
            GucSource::Override => "override",
        }
    }
}

/// Scope of an assignment.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucScope {
    /// `SET`.
    Session,
    /// `SET LOCAL`.
    Local,
}

/// Current state of one parameter.
// CONTRACT
#[derive(Clone, Debug)]
pub struct GucSlot {
    pub def: &'static GucDef,
    pub value: String,
    pub source: GucSource,
    pub reset_val: String,
    pub reset_source: GucSource,
}

/// One saved value on the transaction stack.
///
/// Entries are unique per (name, level). `value`/`source` hold the value in force before the first
/// change made at `level`: the value an abort (or a commit of a `local` entry) restores.
/// `local` marks a `SET LOCAL` in force at that level; `masked` holds the session value that a
/// `SET LOCAL` replaced after a `SET` in the same level (PG `GUC_SET_LOCAL` + `masked`), restored at
/// commit instead of `value`.
#[derive(Clone, Debug)]
pub(crate) struct GucSaved {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) source: GucSource,
    /// Stack level (1 = transaction, 2.. = savepoints) at which the change was made.
    pub(crate) level: usize,
    /// The change was a `SET LOCAL` (undone at level end regardless of commit).
    pub(crate) local: bool,
    /// Session value masked by a later `SET LOCAL` in the same level (see type docs).
    pub(crate) masked: Option<(String, GucSource)>,
}

/// Dotted settings are not catalog slots, but use the same transaction stack.
#[derive(Debug, Default)]
struct Placeholder {
    value: String,
    reset: String,
}

/// Interior state of [`GucTable`].
#[derive(Debug, Default)]
pub struct GucInner {
    pub(crate) slots: Vec<GucSlot>,
    pub(crate) saved: Vec<GucSaved>,
    /// Open stack levels with the savepoint name that opened them (`None` for the transaction level).
    pub(crate) levels: Vec<Option<String>>,
    pub(crate) reported: Vec<(String, String)>,
    /// What the current user may set in the superuser context.
    rights: ParameterRights,
    /// Custom placeholder parameters (`a.b`, lower-cased name, value); known after the first SET/RESET.
    placeholders: std::collections::BTreeMap<String, Placeholder>,
    /// Prefixes of loaded libraries: no custom parameter may be made under them.
    pub(crate) reserved_prefixes: Vec<String>,
    /// True after `LOAD 'auto_explain'` has registered `auto_explain.*` GUCs.
    auto_explain_loaded: bool,
    /// Slots whose value does not come from the built-in default, oldest first (PG `guc_nondef_list`).
    nondefault: Vec<usize>,
    /// The session has accessed a temporary table.
    temp_buffers_used: bool,
    /// Value of the last `seed` assignment the session PRNG has not applied yet.
    pending_seed: Option<f64>,
    /// Monotonic counter bumped whenever any slot, placeholder, or prefix state changes.
    generation: u64,
    /// Cached `(client, server)` text encoding codec, kept in sync whenever either encoding slot changes.
    cached_codec: TextCodec,
}

/// The table (module docs).
#[derive(Debug, Default)]
pub struct GucTable {
    pub(crate) inner: RefCell<GucInner>,
}

impl GucTable {
    /// Table seeded with every definition at its boot value (`reset_val = boot_val`, source
    /// `Default`). `superuser`: whether the session user may set `Superuser`-context parameters.
    pub fn new(superuser: bool) -> GucTable {
        struct DefaultTemplate {
            slots: Vec<GucSlot>,
            is_superuser_idx: Option<usize>,
            cached_codec: TextCodec,
        }
        static DEFAULT_TEMPLATE: std::sync::OnceLock<DefaultTemplate> = std::sync::OnceLock::new();
        let template = DEFAULT_TEMPLATE.get_or_init(|| {
            let mut slots: Vec<GucSlot> = crate::guc_def::GUC_DEFS
                .iter()
                .chain(crate::guc_def::HIDDEN_DEFS.iter())
                .map(|d| {
                    // Integer boot values are in base units; SHOW form uses the largest exact unit (`4MB`).
                    // Real boot values with a unit (`2` ms) also take their SHOW form (`2ms`).
                    let boot = if matches!(d.vartype, GucType::Int | GucType::Real) {
                        guc_value::normalize(d, d.boot_val).unwrap_or_else(|_| d.boot_val.to_string())
                    } else {
                        d.boot_val.to_string()
                    };
                    GucSlot {
                        def: d,
                        value: boot.clone(),
                        source: GucSource::Default,
                        reset_val: boot,
                        reset_source: GucSource::Default,
                    }
                })
                .collect();
            let is_superuser_idx = slots.iter().position(|s| s.def.name == "is_superuser");
            // What `initdb` writes into postgresql.conf for an English locale: the built-in value stays
            // `pg_catalog.simple`, but sessions start (and RESET returns) with `english`.
            if let Some(idx) = slots.iter().position(|s| s.def.name == "default_text_search_config") {
                let slot = &mut slots[idx];
                slot.value = "pg_catalog.english".to_string();
                slot.reset_val = slot.value.clone();
                slot.source = GucSource::ConfigurationFile;
                slot.reset_source = GucSource::ConfigurationFile;
            }
            let tmp = GucInner { slots, ..GucInner::default() };
            let cached_codec = match (encoding_setting(&tmp, "client_encoding"), encoding_setting(&tmp, "server_encoding")) {
                (Ok(client), Ok(server)) => TextCodec { client, server },
                _ => TextCodec::default(),
            };
            DefaultTemplate { slots: tmp.slots, is_superuser_idx, cached_codec }
        });
        let mut slots = template.slots.clone();
        // `is_superuser` reflects the session user (read-only, reported at startup).
        if let Some(idx) = template.is_superuser_idx {
            let su = if superuser { "on" } else { "off" };
            slots[idx].value = su.to_string();
            slots[idx].reset_val = su.to_string();
        }
        let inner = GucInner {
            slots,
            rights: ParameterRights { superuser, granted: Vec::new() },
            generation: 1,
            cached_codec: template.cached_codec,
            ..GucInner::default()
        };
        GucTable { inner: RefCell::new(inner) }
    }

    /// Monotonic mutation generation for fast cache-invalidation checks.
    pub fn generation(&self) -> u64 {
        self.inner.borrow().generation
    }

    /// Whether any custom placeholder parameter (`a.b`) has been defined or set in this session.
    pub fn has_placeholders(&self) -> bool {
        !self.inner.borrow().placeholders.is_empty()
    }

    /// Apply startup assignments (`application_name`, `options -c`, role/database settings) as the
    /// session's reset values: value and `reset_val` both change, with `source`.
    pub fn apply_startup(&self, name: &str, value: &str, source: GucSource) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let rights = inner.rights.clone();
        apply_startup_as(inner, name, value, source, &rights)
    }

    /// Apply one server-start `-c name=value` setting: the value and `reset_val` become the
    /// command-line value, which `RESET` returns to. Unlike a client startup parameter, the setting
    /// may be in any context (PostgreSQL applies these before any client connects).
    pub fn apply_command_line(&self, name: &str, value: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if is_placeholder_name(name) {
            check_new_custom_name(inner, name)?;
            let su = ParameterRights { superuser: true, granted: Vec::new() };
            check_library_value_as(inner.auto_explain_loaded, name, Some(value), &su)?;
            let stored = normalize_library_value(inner.auto_explain_loaded, name, value)?;
            inner.placeholders.insert(name.to_ascii_lowercase(), Placeholder {
                value: stored.clone(),
                reset: stored,
            });
            inner.generation = inner.generation.wrapping_add(1);
            return Ok(());
        }
        let idx = lookup(inner, name)?;
        let text = validate_value(inner, idx, value)?;
        check_log_stats(inner, idx, &text)?;
        let slot = &mut inner.slots[idx];
        slot.value = text.clone();
        slot.reset_val = text;
        slot.reset_source = GucSource::CommandLine;
        refresh_codec_if_encoding(inner, idx);
        set_source(inner, idx, GucSource::CommandLine);
        Ok(())
    }

    /// The value `ALTER SYSTEM SET name = values` stores: the list joined and checked.
    pub(crate) fn file_value(&self, name: &str, values: &[String]) -> Result<String> {
        if is_placeholder_name(name) {
            check_custom_name(name)?;
            return Ok(values.join(", "));
        }
        let inner = self.inner.borrow();
        let idx = lookup(&inner, name)?;
        let text = guc_value::join_set_values(inner.slots[idx].def, values)?;
        let value = validate_value(&inner, idx, &text)?;
        check_log_stats(&inner, idx, &value)?;
        Ok(value)
    }

    /// 42704 unless `name` is a parameter or a well-formed custom one.
    pub(crate) fn show_known(&self, name: &str) -> Result<()> {
        if is_placeholder_name(name) {
            return check_custom_name(name);
        }
        lookup(&self.inner.borrow(), name).map(|_| ())
    }

    /// The stored server settings went from `old` to `new` (both empty at session start: then `new` is all).
    /// A parameter whose reset value comes from a stronger source keeps it, and what the session SET stays.
    pub(crate) fn reload_file_settings(&self, old: &[(String, String)], new: &[(String, String)]) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        for (name, _) in old.iter().chain(new) {
            let value = new.iter().find(|(n, _)| n == name).map(|(_, v)| v);
            if is_placeholder_name(name) {
                if let Some(value) = value {
                    let placeholder = Placeholder { value: value.clone(), reset: value.clone() };
                    inner.placeholders.entry(name.to_ascii_lowercase()).or_insert(placeholder);
                    inner.generation = inner.generation.wrapping_add(1);
                }
                continue;
            }
            let idx = lookup(inner, name)?;
            let slot = &inner.slots[idx];
            if !matches!(slot.reset_source, GucSource::Default | GucSource::ConfigurationFile) {
                continue;
            }
            let (text, source) = match value {
                Some(value) => (validate_value(inner, idx, value)?, GucSource::ConfigurationFile),
                None => (GucTable::new(true).show(name)?, GucSource::Default),
            };
            let follows = inner.slots[idx].source == inner.slots[idx].reset_source;
            if follows {
                check_log_stats(inner, idx, &text)?;
            }
            let slot = &mut inner.slots[idx];
            slot.reset_val = text.clone();
            slot.reset_source = source;
            if follows {
                slot.value = text;
                refresh_codec_if_encoding(inner, idx);
                set_source(inner, idx, source);
            }
        }
        Ok(())
    }

    /// Apply one stored `ALTER DATABASE/ROLE ... SET` entry at connection start. PostgreSQL applies
    /// these as superuser with WARNING elevel (`ProcessGUCArray`). For PGArbor this requires
    /// persisted proof of a setter with the right to set it (legacy entries are treated as unprivileged). An entry that
    /// cannot be applied is skipped. Returns the WARNING notice for a skipped entry.
    pub fn apply_stored(&self, name: &str, value: &str, source: GucSource, authorized: bool) -> Option<PgError> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let rights = if authorized {
            ParameterRights { superuser: true, granted: Vec::new() }
        } else {
            inner.rights.clone()
        };
        apply_startup_as(inner, name, value, source, &rights).err().map(|e| e.with_severity(Severity::Warning))
    }

    /// Current value in SHOW form; unknown -> 42704.
    pub fn show(&self, name: &str) -> Result<String> {
        let inner = self.inner.borrow();
        if let Some(idx) = lookup_opt(name) {
            return Ok(display_value(&inner.slots, &inner.slots[idx]));
        }
        if !inner.placeholders.is_empty()
            && let Some(slot) = inner.placeholders.get(&name.to_ascii_lowercase()) {
                return Ok(slot.value.clone());
            }
        if name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
            return Ok("on".to_string());
        }
        Err(unrecognized(name))
    }

    /// `SET [LOCAL] name = values...` (values already rendered, `SetValue::Values`). Returns the new
    /// stored value.
    pub fn set(&self, name: &str, values: &[String], scope: GucScope) -> Result<String> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if is_placeholder_name(name) {
            check_new_custom_name(inner, name)?;
            let value = values.join(", ");
            check_library_value(inner, name, Some(&value))?;
            let value = normalize_library_value(inner.auto_explain_loaded, name, &value)?;
            assign_placeholder(inner, name, value.clone(), scope);
            return Ok(value);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, values)?;
        let value = validate_value(inner, idx, &text)?;
        check_temp_buffers(inner, idx, &value)?;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), GucSource::Session, scope);
        Ok(value)
    }

    /// The `seed` assignment still waiting to reach the session PRNG, if any.
    pub(crate) fn take_seed(&self) -> Option<f64> {
        self.inner.borrow_mut().pending_seed.take()
    }

    /// `set_config()` and saved settings: `text` is the whole stored value (PG takes it verbatim), so
    /// a list such as `a, b` is not quoted as one element the way a `SET` value would be.
    fn set_text(&self, name: &str, text: &str, scope: GucScope) -> Result<String> {
        if is_placeholder_name(name) {
            return self.set(name, &[text.to_string()], scope);
        }
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let value = validate_value(inner, idx, text)?;
        check_temp_buffers(inner, idx, &value)?;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), GucSource::Session, scope);
        Ok(if def.name == "seed" { inner.slots[idx].value.clone() } else { value })
    }

    /// Assignment of an `Internal` parameter by the session layer: no validation, but saved on the
    /// stack like `SET` so that transaction and savepoint ends restore it.
    pub(crate) fn set_internal(&self, name: &str, value: &str, scope: GucScope) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        assign(inner, idx, value.to_string(), GucSource::Session, scope);
        Ok(())
    }

    /// Give `name` its value for the whole connection: the current one and the one RESET returns to.
    pub(crate) fn set_connection_value(&self, name: &str, value: &str, source: GucSource) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        inner.slots[idx].reset_val = value.to_string();
        inner.slots[idx].reset_source = source;
        put(inner, idx, value.to_string(), source);
        Ok(())
    }

    /// RESET of a parameter the session keeps itself (no settable-context check).
    pub(crate) fn reset_internal(&self, name: &str, scope: GucScope) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        let (value, source) = (inner.slots[idx].reset_val.clone(), inner.slots[idx].reset_source);
        assign(inner, idx, value, source, scope);
        Ok(())
    }

    /// `RESET name` / `SET name TO DEFAULT`.
    pub fn reset(&self, name: &str, scope: GucScope) -> Result<String> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if is_placeholder_name(name) {
            check_new_custom_name(inner, name)?;
            check_library_value(inner, name, None)?;
            let value = inner.placeholders.get(&name.to_ascii_lowercase()).map(|p| p.reset.clone()).unwrap_or_default();
            // The default pgcrypto gives its setting.
            let value = match value.is_empty() && name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
                true => "on".to_string(),
                false => value,
            };
            assign_placeholder(inner, name, value.clone(), scope);
            return Ok(value);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let value = inner.slots[idx].reset_val.clone();
        let source = inner.slots[idx].reset_source;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), source, scope);
        Ok(value)
    }

    /// `RESET ALL`.
    pub fn reset_all(&self) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        // Even a local value equal to its reset value may mask a prior SET.
        let resets: Vec<_> = inner.placeholders.iter().map(|(name, p)| (name.clone(), p.reset.clone())).collect();
        for (name, value) in resets {
            assign_placeholder(inner, &name, value, GucScope::Session);
        }
        for idx in 0..inner.slots.len() {
            let def = inner.slots[idx].def;
            // PG 18.7 `src/backend/utils/misc/guc.c::ResetAllOptions`: reset session-modified
            // PGC_USERSET and PGC_SUSET parameters back to `reset_val` without checking
            // superuser rights, while skipping `GUC_NO_RESET_ALL` exclusions (e.g. `role`,
            // `session_authorization`).
            if inner.slots[idx].source != GucSource::Session {
                continue;
            }
            if !matches!(def.context, GucContext::User | GucContext::Superuser) {
                continue;
            }
            if NO_RESET_ALL.iter().any(|n| n.eq_ignore_ascii_case(def.name)) {
                continue;
            }
            let value = inner.slots[idx].reset_val.clone();
            let source = inner.slots[idx].reset_source;
            assign(inner, idx, value, source, GucScope::Session);
        }
        Ok(())
    }

    /// `SHOW ALL` rows `(name, setting, description)` sorted by name (hidden excluded).
    pub fn show_all(&self) -> Result<Vec<(String, String, String)>> {
        let inner = self.inner.borrow();
        let mut rows: Vec<(String, String, String)> = inner
            .slots
            .iter()
            .filter(|s| !is_hidden(s.def))
            .map(|s| (s.def.name.to_string(), display_value(&inner.slots, s), s.def.short_desc.to_string()))
            .collect();
        if inner.auto_explain_loaded {
            for def in AUTO_EXPLAIN_DEFS {
                let setting = inner
                    .placeholders
                    .get(def.name)
                    .map(|p| p.value.clone())
                    .unwrap_or_else(|| def.boot_val.to_string());
                rows.push((def.name.to_string(), setting, def.short_desc.to_string()));
            }
        }
        rows.sort_by(|a, b| name_cmp(&a.0, &b.0));
        Ok(rows)
    }

    /// `pg_settings` rows.
    pub fn setting_rows(&self) -> Result<Vec<SettingRow>> {
        let inner = self.inner.borrow();
        let archive_off = !archive_active(&inner.slots);
        let mut rows: Vec<SettingRow> = inner
            .slots
            .iter()
            .filter(|s| !is_hidden(s.def))
            .map(|s| setting_row(s, archive_off))
            .collect();
        if inner.auto_explain_loaded {
            for def in AUTO_EXPLAIN_DEFS {
                let (val, reset_val) = inner
                    .placeholders
                    .get(def.name)
                    .map(|p| (p.value.clone(), p.reset.clone()))
                    .unwrap_or_else(|| (def.boot_val.to_string(), def.boot_val.to_string()));
                let source = if val == reset_val { GucSource::Default } else { GucSource::Session };
                let slot = GucSlot { def, value: val, source, reset_val, reset_source: GucSource::Default };
                rows.push(setting_row(&slot, archive_off));
            }
        }
        Ok(rows)
    }

    /// Read and validate the engine's compiled-in PG 18.7 preset options
    /// (`block_size`, `max_function_args`, `debug_assertions`).
    pub fn engine_presets(&self) -> Result<EnginePresetGucs> {
        let block_size = self.show("block_size")?.parse::<usize>().map_err(|_| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"block_size\"")
        })?;
        let expected_block_size = pgarbor_storage::format::consts::DEFAULT_PAGE_SIZE as usize;
        if block_size != expected_block_size {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("preset \"block_size\" ({block_size}) does not match engine page size ({expected_block_size})"),
            ));
        }
        let max_function_args = self.show("max_function_args")?.parse::<usize>().map_err(|_| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"max_function_args\"")
        })?;
        if max_function_args != 100 {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("preset \"max_function_args\" ({max_function_args}) does not match expected value (100)"),
            ));
        }
        let debug_raw = self.show("debug_assertions")?;
        let debug_assertions = guc_value::parse_bool(&debug_raw)?.ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"debug_assertions\"")
        })?;
        Ok(EnginePresetGucs { block_size, max_function_args, debug_assertions })
    }

    /// Return the active `auto_explain` configuration when loaded and enabled (`log_min_duration >= 0`
    /// and `sample_rate > 0`). Returns `None` immediately when not loaded or disabled.
    pub(crate) fn auto_explain_config(&self) -> Option<AutoExplainConfig> {
        let inner = self.inner.borrow();
        if !inner.auto_explain_loaded {
            return None;
        }
        let get = |name: &str, default: &'static str| {
            inner.placeholders.get(name).map(|p| p.value.as_str()).unwrap_or(default)
        };
        let min_dur_def = find_auto_explain_def("auto_explain.log_min_duration")?;
        let log_min_duration_ms = guc_value::parse_int(min_dur_def, get(min_dur_def.name, min_dur_def.boot_val)).ok()?;
        if log_min_duration_ms < 0 {
            return None;
        }
        let sample_def = find_auto_explain_def("auto_explain.sample_rate")?;
        let sample_rate = guc_value::parse_real(sample_def, get(sample_def.name, sample_def.boot_val)).ok()?;
        if sample_rate <= 0.0 {
            return None;
        }
        let log_analyze = get("auto_explain.log_analyze", "off") == "on";
        let log_verbose = get("auto_explain.log_verbose", "off") == "on";
        let log_buffers = get("auto_explain.log_buffers", "off") == "on";
        let log_format = match get("auto_explain.log_format", "text") {
            "xml" => "xml",
            "json" => "json",
            "yaml" => "yaml",
            _ => "text",
        };
        let log_level = match get("auto_explain.log_level", "log") {
            "notice" => Severity::Notice,
            "warning" => Severity::Warning,
            "info" => Severity::Info,
            "debug1" | "debug2" | "debug3" | "debug4" | "debug5" => Severity::Debug,
            _ => Severity::Log,
        };
        Some(AutoExplainConfig {
            log_min_duration_ms,
            log_analyze,
            log_verbose,
            log_buffers,
            log_format,
            sample_rate,
            log_level,
        })
    }
}

/// Compiled-in PG 18.7 preset options (`block_size`, `max_function_args`, `debug_assertions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnginePresetGucs {
    pub block_size: usize,
    pub max_function_args: usize,
    pub debug_assertions: bool,
}

/// Active `auto_explain` runtime settings read by `Session::run_statement`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AutoExplainConfig {
    pub(crate) log_min_duration_ms: i64,
    pub(crate) log_analyze: bool,
    pub(crate) log_verbose: bool,
    pub(crate) log_buffers: bool,
    pub(crate) log_format: &'static str,
    pub(crate) sample_rate: f64,
    pub(crate) log_level: Severity,
}

#[path = "guc_txn.rs"]
mod guc_txn;
#[path = "guc_validate.rs"]
mod guc_validate;
#[path = "guc_state.rs"]
mod guc_state;
#[cfg(test)]
#[path = "guc_tests.rs"]
mod tests;

use guc_state::*;
use guc_validate::*;
