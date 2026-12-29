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
        validate_value(&inner, idx, &text)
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

    /// Open the transaction level (BEGIN / implicit transaction start). Idempotent per transaction.
    pub fn at_txn_start(&self) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.levels.is_empty() {
            inner.levels.push(None);
        }
        Ok(())
    }

    /// Transaction end: commit keeps session assignments and drops SET LOCAL ones; abort restores
    /// everything saved. Queues ParameterStatus changes for reported parameters whose value changed.
    pub fn at_txn_end(&self, commit: bool) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if commit {
            // Subtransactions still open are released first (PG COMMIT releases them all).
            while inner.levels.len() > 1 {
                let level = inner.levels.len();
                merge_level(inner, level);
                inner.levels.pop();
            }
            let entries = std::mem::take(&mut inner.saved);
            for entry in entries {
                if !entry.local {
                    continue;
                }
                let (value, source) = match entry.masked {
                    Some(masked) => masked,
                    None => (entry.value, entry.source),
                };
                restore_value(inner, &entry.name, value, source)?;
            }
        } else {
            let entries = std::mem::take(&mut inner.saved);
            for entry in entries.into_iter().rev() {
                restore(inner, entry)?;
            }
        }
        inner.levels.clear();
        inner.saved.clear();
        Ok(())
    }

    /// SAVEPOINT: open a sub-level.
    pub fn at_savepoint(&self, name: &str) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.levels.is_empty() {
            inner.levels.push(None);
        }
        inner.levels.push(Some(name.to_string()));
        Ok(())
    }

    /// ROLLBACK TO SAVEPOINT: undo changes of the named level and everything above; the level stays
    /// open (PG restarts the subtransaction).
    pub fn at_rollback_to(&self, name: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let pos = savepoint_index(inner, name)?;
        undo_from(inner, pos + 1)?;
        inner.levels.truncate(pos + 1);
        Ok(())
    }

    /// A statement failed in a transaction block: undo the changes of the innermost level, which stays open
    /// for ROLLBACK or ROLLBACK TO.
    pub fn at_statement_error(&self) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let level = inner.levels.len();
        if level == 0 {
            return Ok(());
        }
        undo_from(inner, level)
    }

    /// RELEASE SAVEPOINT: merge the level into its parent.
    pub fn at_release(&self, name: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let pos = savepoint_index(inner, name)?;
        // RELEASE of an outer savepoint also releases every savepoint opened after it.
        while inner.levels.len() > pos {
            let level = inner.levels.len();
            merge_level(inner, level);
            inner.levels.pop();
        }
        Ok(())
    }

    /// Drain the queued ParameterStatus changes (module docs).
    pub fn take_reported_changes(&self) -> Vec<(String, String)> {
        let raw = std::mem::take(&mut self.inner.borrow_mut().reported);
        // One entry per name, keeping the last value, ordered by the position of that last change.
        let mut out: Vec<(String, String)> = Vec::with_capacity(raw.len());
        for (name, value) in raw.into_iter().rev() {
            if !out.iter().any(|(n, _)| *n == name) {
                out.push((name, value));
            }
        }
        out.reverse();
        out
    }

    /// Overwrite a value without validation or stack effects (session layer for `session_authorization`
    /// / `role` / `is_superuser` after it validated the role). Queues a report if `report`.
    pub fn force_value(&self, name: &str, value: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        put(inner, idx, value.to_string(), GucSource::Session);
        if name == "is_superuser" {
            // PG `superuser()` follows the current role (SET ROLE / SET SESSION AUTHORIZATION).
            inner.rights = ParameterRights { superuser: value == "on", granted: Vec::new() };
        }
        Ok(())
    }

    /// How text goes between the client and the database.
    pub fn text_codec(&self) -> Result<TextCodec> {
        Ok(self.inner.borrow().cached_codec)
    }

    /// The ParameterStatus set for a new connection, in `STARTUP_REPORT_ORDER`.
    pub fn startup_report(&self) -> Result<Vec<(String, String)>> {
        let inner = self.inner.borrow();
        let mut out = Vec::with_capacity(STARTUP_REPORT_ORDER.len());
        for name in STARTUP_REPORT_ORDER {
            let idx = lookup(&inner, name)?;
            let slot = &inner.slots[idx];
            out.push((slot.def.name.to_string(), slot.value.clone()));
        }
        Ok(out)
    }
}

/// `check_temp_buffers` (`storage/buffer/localbuf.c`).
fn check_temp_buffers(inner: &GucInner, idx: usize, value: &str) -> Result<()> {
    let slot = &inner.slots[idx];
    if !inner.temp_buffers_used || slot.def.name != "temp_buffers" || slot.value == value {
        return Ok(());
    }
    Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"temp_buffers\": \"{value}\""))
        .with_detail("\"temp_buffers\" cannot be changed after any temporary tables have been accessed in the session."))
}

impl pgarbor_exec::GucAccess for GucTable {
    fn explain_settings(&self) -> Result<Vec<(String, String)>> {
        let inner = self.inner.borrow();
        Ok(inner
            .nondefault
            .iter()
            .map(|idx| &inner.slots[*idx])
            .filter(|s| EXPLAIN_PARAMETERS.binary_search(&s.def.name).is_ok() && !has_boot_value(s))
            .map(|s| (s.def.name.to_string(), s.value.clone()))
            .collect())
    }

    fn take_seed(&self) -> Option<f64> {
        GucTable::take_seed(self)
    }

    fn held_memory(&self) -> (u64, u64) {
        let inner = self.inner.borrow();
        let slots = inner.slots.capacity() * std::mem::size_of::<GucSlot>();
        let values = inner.slots.iter().map(|s| s.value.capacity()).filter(|c| *c > 0);
        let (bytes, blocks) = values.fold((slots, 1u64), |(bytes, blocks), c| (bytes + c, blocks + 1));
        (bytes as u64, blocks)
    }

    fn temp_buffers_used(&self) {
        self.inner.borrow_mut().temp_buffers_used = true;
    }

    fn set_role(&self, name: &str, role_oid: Oid, is_superuser: bool, is_local: bool) -> Result<()> {
        let scope = if is_local { GucScope::Local } else { GucScope::Session };
        self.set_text("role", name, scope)?;
        self.set_internal("role_oid", &role_oid.to_string(), scope)?;
        // On the stack too, so an unwind inside the statement restores it with the role.
        self.set_internal("is_superuser", if is_superuser { "on" } else { "off" }, scope)
    }
    fn set_session_authorization(
        &self,
        name: &str,
        session_oid: Oid,
        role: &str,
        role_oid: Oid,
        is_superuser: bool,
        is_local: bool,
    ) -> Result<()> {
        let scope = if is_local { GucScope::Local } else { GucScope::Session };
        self.set_text("session_authorization", name, scope)?;
        self.set_internal("session_authorization_oid", &session_oid.to_string(), scope)?;
        self.set_text("role", role, scope)?;
        self.set_internal("role_oid", &role_oid.to_string(), scope)?;
        self.set_internal("is_superuser", if is_superuser { "on" } else { "off" }, scope)
    }
    fn set_resolved(&self, name: &str, value: &str, is_local: bool) -> Result<()> {
        self.set_internal(name, value, if is_local { GucScope::Local } else { GucScope::Session })
    }
    fn set_outlives_local(&self, name: &str) -> bool {
        // A plain SET entry at the current level (PG: a session value, not GUC_SET_LOCAL) replaced the
        // local one, so it is what stays in force.
        let inner = self.inner.borrow();
        let level = inner.levels.len();
        inner.saved.iter().any(|e| e.level == level && !e.local && e.name.eq_ignore_ascii_case(name))
    }
    fn reset_to_default(&self, name: &str, is_local: bool) -> Result<()> {
        self.reset(name, if is_local { GucScope::Local } else { GucScope::Session }).map(|_| ())
    }
    fn reset_all(&self) -> Result<()> {
        GucTable::reset_all(self)
    }
    fn show_all(&self) -> Result<Vec<(String, String, String)>> {
        GucTable::show_all(self)
    }
    fn reset_value(&self, name: &str) -> Option<String> {
        let inner = self.inner.borrow();
        lookup(&inner, name).ok().map(|i| inner.slots[i].reset_val.clone())
    }
    fn transaction_boundary(&self, committed: bool) -> Result<pgarbor_core::types::TxnOptions> {
        self.at_txn_end(committed)?;
        self.at_txn_start()?;
        crate::guc_derive::txn_defaults(self)
    }
    fn push_nest(&self) -> Result<()> {
        self.at_savepoint(NEST_LEVEL)
    }
    fn release_nest(&self) -> Result<()> {
        self.at_release(NEST_LEVEL)
    }
    fn pop_nest(&self) -> Result<()> {
        self.at_rollback_to(NEST_LEVEL)?;
        self.at_release(NEST_LEVEL)
    }
    fn get(&self, name: &str) -> Option<String> {
        self.show(name).ok()
    }
    fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
        if name.eq_ignore_ascii_case("role") || name.eq_ignore_ascii_case("session_authorization") {
            return Err(PgError::internal(format!("\"{name}\" set without a membership check")));
        }
        self.set_text(name, value, if is_local { GucScope::Local } else { GucScope::Session })
    }
    fn session_overrides(&self) -> Vec<(String, String)> {
        let inner = self.inner.borrow();
        let own = |name: &str| matches!(name, "role" | "session_authorization") || name.starts_with("transaction_") || name.starts_with("default_transaction_");
        let changed = inner.slots.iter().filter(|s| {
            !matches!(s.source, GucSource::Default) && matches!(s.def.context, GucContext::User) && !own(s.def.name)
        });
        let mut out: Vec<(String, String)> = changed.map(|s| (s.def.name.to_string(), s.value.clone())).collect();
        out.extend(inner.placeholders.iter().map(|(name, p)| (name.clone(), p.value.clone())));
        out
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        self.setting_rows()
    }
    fn routine_setting(&self, name: &str, values: &[String]) -> Result<String> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_stored_custom_name(inner, name)?;
            let [value] = values else {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("SET {name} takes only one argument")));
            };
            return Ok(format!("{name}={value}"));
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, values)?;
        validate_value(inner, idx, &text)?;
        Ok(format!("{}={text}", def.name))
    }

    fn connection_value(&self, name: &str) -> Option<String> {
        let inner = self.inner.borrow();
        lookup(&inner, name).ok().map(|idx| inner.slots[idx].reset_val.clone())
    }

    fn check_reset(&self, name: &str) -> Result<()> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_library_value(inner, name, None)?;
            return check_stored_custom_name(inner, name);
        }
        let idx = lookup(inner, name)?;
        check_settable(inner, inner.slots[idx].def, false)
    }

    fn check_parameter_name(&self, name: &str) -> Result<()> {
        if find_def(name).is_some() || is_old_name(name) {
            return Ok(());
        }
        if name.contains('.') { check_custom_name(name) } else { Err(unrecognized(name)) }
    }

    fn set_parameter_rights(&self, rights: ParameterRights) {
        self.inner.borrow_mut().rights = rights;
    }

    fn reserve_prefix(&self, prefix: &str) -> Vec<PgError> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let is_auto_explain = prefix.eq_ignore_ascii_case("auto_explain");
        if inner.reserved_prefixes.iter().any(|p| p.eq_ignore_ascii_case(prefix)) {
            return Vec::new();
        }
        inner.reserved_prefixes.push(prefix.to_string());
        let under = format!("{}.", prefix.to_ascii_lowercase());
        let removed: Vec<String> = inner.placeholders.keys().filter(|k| k.starts_with(&under) && !is_library_setting(k)).cloned().collect();
        inner.saved.retain(|e| !removed.contains(&e.name));
        let mut warnings: Vec<PgError> = removed
            .iter()
            .map(|name| {
                inner.placeholders.remove(name);
                inner.generation = inner.generation.wrapping_add(1);
                let mut warning = invalid_reserved_name(name);
                warning.message.push_str(", removing it");
                warning.with_severity(Severity::Warning).with_detail(format!("\"{prefix}\" is now a reserved prefix."))
            })
            .collect();
        if is_auto_explain {
            inner.auto_explain_loaded = true;
            for def in AUTO_EXPLAIN_DEFS {
                let boot = if matches!(def.vartype, GucType::Int | GucType::Real) {
                    guc_value::normalize(def, def.boot_val).unwrap_or_else(|_| def.boot_val.to_string())
                } else {
                    def.boot_val.to_string()
                };
                match inner.placeholders.get_mut(def.name) {
                    Some(existing) => match guc_value::normalize(def, &existing.value) {
                        Ok(normalized) => {
                            existing.value = normalized;
                            existing.reset = boot;
                        }
                        Err(err) => {
                            existing.value = boot.clone();
                            existing.reset = boot;
                            warnings.push(err.with_severity(Severity::Warning));
                        }
                    },
                    None => {
                        inner.placeholders.insert(
                            def.name.to_string(),
                            Placeholder { value: boot.clone(), reset: boot },
                        );
                    }
                }
            }
            inner.generation = inner.generation.wrapping_add(1);
        }
        warnings
    }

    fn define_placeholder(&self, name: &str) -> Result<()> {
        if is_placeholder_name(name) {
            let mut guard = self.inner.borrow_mut();
            let inner: &mut GucInner = &mut guard;
            check_new_custom_name(inner, name)?;
            inner.placeholders.entry(name.to_ascii_lowercase()).or_default();
            inner.generation = inner.generation.wrapping_add(1);
        }
        Ok(())
    }

    fn check_setting(&self, name: &str, value: &str) -> Result<()> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_library_value(inner, name, Some(value))?;
            return check_stored_custom_name(inner, name);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, &[value.to_string()])?;
        validate_value(inner, idx, &text)?;
        Ok(())
    }

}

// ---------------------------------------------------------------------------------------------
// Lookup and validation helpers
// ---------------------------------------------------------------------------------------------

/// A custom (placeholder) parameter name: contains a dot and is not a built-in.
fn is_placeholder_name(name: &str) -> bool {
    name.contains('.') && find_def(name).is_none()
}

/// guc.c `valid_custom_variable_name`: two or more simple identifiers separated by dots, else 42602.
fn check_custom_name(name: &str) -> Result<()> {
    let mut saw_sep = false;
    let mut name_start = true;
    let mut valid = true;
    for c in name.chars() {
        if c == '.' {
            if name_start {
                valid = false;
                break;
            }
            saw_sep = true;
            name_start = true;
        } else if c.is_ascii_alphabetic() || c == '_' || !c.is_ascii() {
            name_start = false;
        } else if !name_start && (c.is_ascii_digit() || c == '$') {
        } else {
            valid = false;
            break;
        }
    }
    if valid && !name_start && saw_sep {
        return Ok(());
    }
    Err(PgError::new(SqlState::INVALID_NAME, format!("invalid configuration parameter name \"{name}\""))
        .with_detail("Custom parameter names must be two or more simple identifiers separated by dots."))
}

/// A custom parameter about to be given a value: its prefix must not belong to a loaded library.
fn check_new_custom_name(inner: &GucInner, name: &str) -> Result<()> {
    check_custom_name(name)?;
    let Some((prefix, _)) = name.split_once('.') else { return Ok(()) };
    let reserved = inner.reserved_prefixes.iter().find(|p| p.eq_ignore_ascii_case(prefix));
    match reserved {
        Some(reserved) if !inner.placeholders.contains_key(&name.to_ascii_lowercase()) && !is_library_setting(name) => Err(invalid_reserved_name(name)
            .with_detail(format!("\"{reserved}\" is a reserved prefix."))),
        _ => Ok(()),
    }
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

const AUTO_EXPLAIN_FORMATS: &[&str] = &["text", "xml", "json", "yaml"];
const AUTO_EXPLAIN_LEVELS: &[&str] = &[
    "debug5", "debug4", "debug3", "debug2", "debug1", "info", "notice", "warning", "log",
];

/// PostgreSQL 18.7 `contrib/auto_explain` custom GUCs registered by `LOAD 'auto_explain'`.
const AUTO_EXPLAIN_DEFS: &[GucDef] = &[
    GucDef {
        name: "auto_explain.log_min_duration",
        category: "Customized Options",
        short_desc: "Sets the minimum execution time above which plans will be logged.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Int,
        unit: "ms",
        min_val: "-1",
        max_val: "2147483647",
        enumvals: &[],
        boot_val: "-1",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_analyze",
        category: "Customized Options",
        short_desc: "Use EXPLAIN ANALYZE for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_verbose",
        category: "Customized Options",
        short_desc: "Use EXPLAIN VERBOSE for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_buffers",
        category: "Customized Options",
        short_desc: "Log buffers usage.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_format",
        category: "Customized Options",
        short_desc: "EXPLAIN format to be used for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Enum,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: AUTO_EXPLAIN_FORMATS,
        boot_val: "text",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_nested_statements",
        category: "Customized Options",
        short_desc: "Log nested statements.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.sample_rate",
        category: "Customized Options",
        short_desc: "Fraction of queries to process.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Real,
        unit: "",
        min_val: "0",
        max_val: "1",
        enumvals: &[],
        boot_val: "1",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_level",
        category: "Customized Options",
        short_desc: "Log level for the plan.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Enum,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: AUTO_EXPLAIN_LEVELS,
        boot_val: "log",
        report: false,
    },
];

fn find_auto_explain_def(name: &str) -> Option<&'static GucDef> {
    AUTO_EXPLAIN_DEFS.iter().find(|d| d.name.eq_ignore_ascii_case(name))
}

/// The settings PL/pgSQL and `auto_explain` define: reserving their prefix keeps their values,
/// and they can still be set.
fn is_library_setting(name: &str) -> bool {
    const PLPGSQL: [&str; 5] = [
        "plpgsql.check_asserts",
        "plpgsql.extra_errors",
        "plpgsql.extra_warnings",
        "plpgsql.print_strict_params",
        "plpgsql.variable_conflict",
    ];
    PLPGSQL.iter().any(|known| known.eq_ignore_ascii_case(name)) || find_auto_explain_def(name).is_some()
}

/// What pgcrypto and loaded `auto_explain` require when setting their custom GUCs.
fn check_library_value(inner: &GucInner, name: &str, value: Option<&str>) -> Result<()> {
    check_library_value_as(inner.auto_explain_loaded, name, value, &inner.rights)
}

fn check_library_value_as(auto_explain_loaded: bool, name: &str, value: Option<&str>, rights: &ParameterRights) -> Result<()> {
    if name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
        check_superuser_context(name, rights)?;
        return match value {
            Some(value) if !["on", "off", "fips"].iter().any(|word| word.eq_ignore_ascii_case(value)) => {
                let message = format!("invalid value for parameter \"{name}\": \"{value}\"");
                Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message).with_hint("Available values: on, off, fips."))
            }
            _ => Ok(()),
        };
    }
    if auto_explain_loaded
        && let Some(def) = find_auto_explain_def(name) {
            check_superuser_context(def.name, rights)?;
            if let Some(value) = value {
                guc_value::normalize(def, value)?;
            }
        }
    Ok(())
}

fn normalize_library_value(auto_explain_loaded: bool, name: &str, value: &str) -> Result<String> {
    if name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
        return Ok(value.to_ascii_lowercase());
    }
    if auto_explain_loaded
        && let Some(def) = find_auto_explain_def(name) {
            return guc_value::normalize(def, value);
        }
    Ok(value.to_string())
}

fn invalid_reserved_name(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_NAME, format!("invalid configuration parameter name \"{name}\""))
}

/// A custom parameter named in a stored setting (`ALTER ROLE` / `DATABASE` / `FUNCTION .. SET`). Its context is not
/// known, so PostgreSQL asks for the rights that a superuser-context parameter needs.
fn check_stored_custom_name(inner: &GucInner, name: &str) -> Result<()> {
    check_new_custom_name(inner, name)?;
    check_superuser_context(name, &inner.rights)
}

/// A former parameter name that stands for its current one.
fn is_old_name(name: &str) -> bool {
    parameter_acl_name(name) != name.to_ascii_lowercase()
}

fn assign_placeholder(inner: &mut GucInner, name: &str, value: String, scope: GucScope) {
    let key = name.to_ascii_lowercase();
    let slot = inner.placeholders.entry(key.clone()).or_default();
    let prior = (slot.value.clone(), GucSource::Session);
    if record_assignment(&mut inner.saved, inner.levels.len(), key, prior, scope) {
        slot.value = value;
        inner.generation = inner.generation.wrapping_add(1);
    }
}

fn unrecognized(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("unrecognized configuration parameter \"{name}\""))
}

/// O(1) slot index lookup (zero allocation when `name` is already lowercase ASCII).
fn lookup_opt(name: &str) -> Option<usize> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static SLOT_INDEX: OnceLock<HashMap<String, usize>> = OnceLock::new();
    let map = SLOT_INDEX.get_or_init(|| {
        crate::guc_def::GUC_DEFS
            .iter()
            .chain(crate::guc_def::HIDDEN_DEFS.iter())
            .enumerate()
            .map(|(idx, def)| (def.name.to_ascii_lowercase(), idx))
            .collect()
    });
    if name.bytes().all(|b| !b.is_ascii_uppercase()) {
        map.get(name).copied()
    } else {
        map.get(&name.to_ascii_lowercase()).copied()
    }
}

/// Slot index of a parameter (case-insensitive name, hidden parameters included).
fn lookup(inner: &GucInner, name: &str) -> Result<usize> {
    let idx = lookup_opt(name).ok_or_else(|| unrecognized(name))?;
    if idx < inner.slots.len() {
        Ok(idx)
    } else {
        Err(PgError::internal(format!("no GUC slot for \"{name}\"")))
    }
}

fn refresh_codec_if_encoding(inner: &mut GucInner, idx: usize) {
    let name = inner.slots[idx].def.name;
    if name == "client_encoding" {
        if let Some(id) = encoding::encoding_id(&inner.slots[idx].value) {
            inner.cached_codec.client = id;
        }
    } else if name == "server_encoding"
        && let Some(id) = encoding::encoding_id(&inner.slots[idx].value) {
            inner.cached_codec.server = id;
        }
}

fn is_hidden(def: &GucDef) -> bool {
    HIDDEN_DEFS.iter().any(|h| h.name == def.name)
}

fn name_cmp(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// Context check of a write (PG `set_config_option` permission checks). `startup` allows the
/// connection-start-only contexts.
fn check_settable(inner: &GucInner, def: &GucDef, startup: bool) -> Result<()> {
    check_settable_as(def, startup, &inner.rights)
}

/// [`check_settable`] for a writer whose rights are given (stored entries are checked as superuser).
fn check_settable_as(def: &GucDef, startup: bool, rights: &ParameterRights) -> Result<()> {
    let name = def.name;
    match def.context {
        GucContext::Internal => {
            Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be changed")))
        }
        GucContext::Postmaster => Err(PgError::new(
            CANT_CHANGE_PARAM,
            format!("parameter \"{name}\" cannot be changed without restarting the server"),
        )),
        GucContext::Sighup => Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be changed now"))),
        GucContext::SuperuserBackend | GucContext::Backend => {
            if startup && def.context == GucContext::SuperuserBackend {
                check_superuser_context(name, rights)
            } else if startup {
                Ok(())
            } else {
                Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be set after connection start")))
            }
        }
        GucContext::Superuser => check_superuser_context(name, rights),
        GucContext::User => Ok(()),
    }
}

/// The `PGC_SUSET` permission check: a superuser-context parameter takes a superuser or the `SET` privilege.
fn check_superuser_context(name: &str, rights: &ParameterRights) -> Result<()> {
    if rights.may_set(name) {
        Ok(())
    } else {
        Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to set parameter \"{name}\""),
        ))
    }
}

/// Startup assignment shared by [`GucTable::apply_startup`] and [`GucTable::apply_stored`]: the context
/// check runs with `rights`, then the value is validated and stored as the session's reset value.
fn apply_startup_as(inner: &mut GucInner, name: &str, value: &str, source: GucSource, rights: &ParameterRights) -> Result<()> {
    if is_placeholder_name(name) {
        check_new_custom_name(inner, name)?;
        check_library_value_as(inner.auto_explain_loaded, name, Some(value), rights)?;
        let value = normalize_library_value(inner.auto_explain_loaded, name, value)?;
        inner.placeholders.insert(name.to_ascii_lowercase(), Placeholder {
            value: value.clone(),
            reset: value,
        });
        inner.generation = inner.generation.wrapping_add(1);
        return Ok(());
    }
    let idx = lookup(inner, name)?;
    let def = inner.slots[idx].def;
    check_settable_as(def, true, rights)?;
    let text = validate_value(inner, idx, value)?;
    let slot = &mut inner.slots[idx];
    slot.value = text.clone();
    slot.reset_val = text;
    slot.reset_source = source;
    refresh_codec_if_encoding(inner, idx);
    set_source(inner, idx, source);
    Ok(())
}

/// `default_text_search_config` hook (ts_cat.c `check_default_text_search_config`). Only the builtin
/// `pg_catalog` configurations exist (CREATE TEXT SEARCH CONFIGURATION is unsupported), and PostgreSQL
/// stores the canonical `pg_catalog.<name>` form. Unquoted names fold to lower case; quoted
/// identifiers retain their case, including quoted schema names.
fn text_search_config_value(text: &str) -> Result<String> {
    // Sorted (binary search): the `pg_catalog` text search configurations of PostgreSQL 18.
    const BUILTIN_CONFIGS: &[&str] = &[
        "arabic", "armenian", "basque", "catalan", "danish", "dutch", "english", "estonian", "finnish", "french",
        "german", "greek", "hindi", "hungarian", "indonesian", "irish", "italian", "lithuanian", "nepali",
        "norwegian", "portuguese", "romanian", "russian", "serbian", "simple", "spanish", "swedish", "tamil",
        "turkish", "yiddish",
    ];
    fn identifiers(text: &str) -> Option<Vec<String>> {
        let mut chars = text.chars().peekable();
        let mut out = Vec::new();
        loop {
            while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) { chars.next(); }
            let mut name = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                loop {
                    match chars.next()? {
                        '"' if chars.peek() == Some(&'"') => { chars.next(); name.push('"'); }
                        '"' => break,
                        c => name.push(c),
                    }
                }
            } else {
                while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$' || !c.is_ascii()) {
                    name.push(chars.next()?.to_ascii_lowercase());
                }
            }
            if name.is_empty() { return None; }
            out.push(name);
            while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) { chars.next(); }
            match chars.next() {
                None => return Some(out),
                Some('.') if out.len() == 1 => {}
                _ => return None,
            }
        }
    }
    if let Some(parts) = identifiers(text) {
        let name = parts.last().map(String::as_str).unwrap_or("");
        if (parts.len() == 1 || parts[0] == "pg_catalog") && BUILTIN_CONFIGS.binary_search(&name).is_ok() {
            return Ok(format!("pg_catalog.{name}"));
        }
    }
    Err(PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("invalid value for parameter \"default_text_search_config\": \"{text}\""),
    ))
}

/// Validate and canonicalize a value for `def` (hooks by name, else `guc_value::normalize`).
/// `current` is the present SHOW-form value (`DateStyle` keeps the parts not mentioned).
fn validate_value(inner: &GucInner, idx: usize, text: &str) -> Result<String> {
    let (def, current) = (inner.slots[idx].def, inner.slots[idx].value.as_str());
    let name = def.name;
    if name.eq_ignore_ascii_case("DateStyle") {
        return parse_datestyle(text, current);
    }
    if name.eq_ignore_ascii_case("TimeZone") {
        return timezone_value(text);
    }
    if name.eq_ignore_ascii_case("client_encoding") {
        return client_encoding_value(text, encoding_setting(inner, "server_encoding")?);
    }
    if name.eq_ignore_ascii_case("default_text_search_config") {
        return text_search_config_value(text);
    }
    if name.eq_ignore_ascii_case("transaction_isolation") || name.eq_ignore_ascii_case("default_transaction_isolation") {
        return isolation_value(def, text);
    }
    if name.eq_ignore_ascii_case("createrole_self_grant") {
        check_key_words(def, text, &["set", "inherit"])?;
    }
    if name.eq_ignore_ascii_case("output_plugin_libraries") {
        check_list_syntax(def, text)?;
    }
    let value = guc_value::normalize(def, text)?;
    // PG `check_default_with_oids`: tables cannot be declared WITH OIDS, so only `off` is accepted.
    if name.eq_ignore_ascii_case("default_with_oids") && value == "on" {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "tables declared WITH OIDS are not supported"));
    }
    if name.eq_ignore_ascii_case("application_name") {
        return Ok(clean_ascii(&value));
    }
    Ok(value)
}

/// The hook of a list of names that only has its syntax checked (PG `check_output_plugin_libraries`): the
/// plugins themselves are not looked for.
fn check_list_syntax(def: &GucDef, text: &str) -> Result<()> {
    match pgarbor_catalog::search_path::split_identifier_string(text) {
        Some(_) => Ok(()),
        None => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{text}\"", def.name))
            .with_detail("List syntax is invalid.")),
    }
}

/// The hook of a setting that lists key words (PG `check_createrole_self_grant`).
fn check_key_words(def: &GucDef, text: &str, words: &[&str]) -> Result<()> {
    let invalid = |detail: String| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{text}\"", def.name))
            .with_detail(detail)
    };
    let list = pgarbor_catalog::search_path::split_identifier_string(text)
        .ok_or_else(|| invalid("List syntax is invalid.".to_string()))?;
    match list.iter().find(|item| !words.iter().any(|w| item.eq_ignore_ascii_case(w))) {
        Some(item) => Err(invalid(format!("Unrecognized key word: \"{item}\"."))),
        None => Ok(()),
    }
}

/// `TimeZone` hook: the types crate resolves the zone and its SHOW form is returned. The keywords
/// `LOCAL` and `DEFAULT` never get here; the same words as strings are zone names.
fn timezone_value(text: &str) -> Result<String> {
    let setting = parse_timezone_setting(text)?;
    Ok(setting_display(&setting))
}

/// `client_encoding` hook (PG `check_client_encoding`): the canonical name of an encoding that the server can
/// convert to and from the database's.
fn client_encoding_value(text: &str, server: i32) -> Result<String> {
    let invalid = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"client_encoding\": \"{text}\""),
        )
    };
    let client = encoding::encoding_id(text).ok_or_else(invalid)?;
    let (from, to) = (encoding::name_of(client), encoding::name_of(server));
    encoding::check_client_encoding(client, server)
        .map_err(|_| {
            let mut e = invalid().with_detail(format!("Conversion between {from} and {to} is not supported."));
            e.sqlstate = SqlState::FEATURE_NOT_SUPPORTED;
            e
        })?;
    Ok(from.to_string())
}

/// `pg_enc` number of the encoding that the setting `name` holds.
fn encoding_setting(inner: &GucInner, name: &str) -> Result<i32> {
    let value = &inner.slots[lookup(inner, name)?].value;
    encoding::encoding_id(value).ok_or_else(|| PgError::internal(format!("unknown encoding \"{value}\"")))
}

/// `transaction_isolation` / `default_transaction_isolation` hook (`core::IsolationLevel::parse`
/// with the parameter name of the variable being set).
fn isolation_value(def: &GucDef, text: &str) -> Result<String> {
    match IsolationLevel::parse(text) {
        Ok(level) => Ok(level.as_pg_str().to_string()),
        Err(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{}\": \"{text}\"", def.name),
        )
        .with_hint("Available values: serializable, repeatable read, read committed, read uncommitted.")),
    }
}

/// `application_name` hook: each non-printable (or non-ASCII) byte becomes `?` (PG `pg_clean_ascii`).
fn clean_ascii(text: &str) -> String {
    text.bytes().map(|b| if (0x20..0x7f).contains(&b) { b as char } else { '?' }).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DsStyle {
    Iso,
    Sql,
    Postgres,
    German,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DsOrder {
    Ymd,
    Dmy,
    Mdy,
}

impl DsStyle {
    fn as_str(self) -> &'static str {
        match self {
            DsStyle::Iso => "ISO",
            DsStyle::Sql => "SQL",
            DsStyle::Postgres => "Postgres",
            DsStyle::German => "German",
        }
    }
}

impl DsOrder {
    fn as_str(self) -> &'static str {
        match self {
            DsOrder::Ymd => "YMD",
            DsOrder::Dmy => "DMY",
            DsOrder::Mdy => "MDY",
        }
    }
}

fn ds_style_word(word: &str) -> Option<DsStyle> {
    match word {
        "iso" => Some(DsStyle::Iso),
        "sql" => Some(DsStyle::Sql),
        "postgres" => Some(DsStyle::Postgres),
        "german" => Some(DsStyle::German),
        _ => None,
    }
}

fn ds_order_word(word: &str) -> Option<DsOrder> {
    match word {
        "ymd" => Some(DsOrder::Ymd),
        "dmy" | "european" | "euro" => Some(DsOrder::Dmy),
        "mdy" | "us" | "noneuropean" | "noneuro" => Some(DsOrder::Mdy),
        _ => None,
    }
}

/// Words of a list value: separated by commas or whitespace.
fn ds_words<'a>(text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|w| !w.is_empty())
}

fn ds_conflict(text: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"DateStyle\": \"{text}\""))
        .with_detail("Conflicting \"datestyle\" specifications.")
}

/// `DateStyle` hook (PG `check_datestyle`): `ISO|SQL|Postgres|German` and `MDY|DMY|YMD` (with the
/// synonyms `US`, `NonEuropean`, `European`, `Euro`, `DEFAULT`), in any order. Parts not mentioned keep
/// the current value; `German` without an explicit order implies `DMY`. Stored as `Style, Order`.
fn parse_datestyle(text: &str, current: &str) -> Result<String> {
    let mut style = DsStyle::Iso;
    let mut order = DsOrder::Mdy;
    for word in ds_words(current) {
        let lower = word.to_ascii_lowercase();
        if let Some(s) = ds_style_word(&lower) {
            style = s;
        } else if let Some(o) = ds_order_word(&lower) {
            order = o;
        }
    }

    let mut have_style: Option<DsStyle> = None;
    let mut have_order: Option<DsOrder> = None;
    for word in ds_words(text) {
        let lower = word.to_ascii_lowercase();
        if lower == "default" {
            if have_style.is_none() {
                have_style = Some(DsStyle::Iso);
            }
            if have_order.is_none() {
                have_order = Some(DsOrder::Mdy);
            }
        } else if let Some(s) = ds_style_word(&lower) {
            if have_style.is_some_and(|prev| prev != s) {
                return Err(ds_conflict(text));
            }
            have_style = Some(s);
        } else if let Some(o) = ds_order_word(&lower) {
            if have_order.is_some_and(|prev| prev != o) {
                return Err(ds_conflict(text));
            }
            have_order = Some(o);
        } else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"DateStyle\": \"{text}\""),
            )
            .with_detail(format!("Unrecognized key word: \"{lower}\".")));
        }
    }

    if let Some(s) = have_style {
        style = s;
        if s == DsStyle::German && have_order.is_none() {
            order = DsOrder::Dmy;
        }
    }
    if let Some(o) = have_order {
        order = o;
    }
    Ok(format!("{}, {}", style.as_str(), order.as_str()))
}

// ---------------------------------------------------------------------------------------------
// Stack maintenance
// ---------------------------------------------------------------------------------------------

/// Store a value in a slot, queueing a ParameterStatus change when a reported parameter changes.
fn put(inner: &mut GucInner, idx: usize, value: String, source: GucSource) {
    let slot = &mut inner.slots[idx];
    if slot.value != value && slot.def.report {
        inner.reported.push((slot.def.name.to_string(), value.clone()));
    }
    slot.value = value;
    refresh_codec_if_encoding(inner, idx);
    set_source(inner, idx, source);
}

fn set_source(inner: &mut GucInner, idx: usize, source: GucSource) {
    inner.slots[idx].source = source;
    if source == GucSource::Default {
        inner.nondefault.retain(|i| *i != idx);
    } else if !inner.nondefault.contains(&idx) {
        inner.nondefault.push(idx);
    }
    inner.generation = inner.generation.wrapping_add(1);
}

/// The value is the built-in default, whatever its source.
fn has_boot_value(slot: &GucSlot) -> bool {
    match slot.def.vartype {
        GucType::Int => guc_value::normalize(slot.def, slot.def.boot_val).is_ok_and(|boot| boot == slot.value),
        GucType::Real => match (slot.def.boot_val.parse::<f64>(), slot.value.parse::<f64>()) {
            (Ok(boot), Ok(value)) => boot == value,
            _ => guc_value::normalize(slot.def, slot.def.boot_val).is_ok_and(|boot| boot == slot.value),
        },
        _ => slot.def.boot_val == slot.value,
    }
}

/// Parameters that influence planning (PG flag `GUC_EXPLAIN`), sorted.
const EXPLAIN_PARAMETERS: &[&str] = &[
    "constraint_exclusion",
    "cpu_index_tuple_cost",
    "cpu_operator_cost",
    "cpu_tuple_cost",
    "cursor_tuple_fraction",
    "debug_parallel_query",
    "effective_cache_size",
    "effective_io_concurrency",
    "enable_async_append",
    "enable_bitmapscan",
    "enable_distinct_reordering",
    "enable_gathermerge",
    "enable_group_by_reordering",
    "enable_hashagg",
    "enable_hashjoin",
    "enable_incremental_sort",
    "enable_indexonlyscan",
    "enable_indexscan",
    "enable_material",
    "enable_memoize",
    "enable_mergejoin",
    "enable_nestloop",
    "enable_parallel_append",
    "enable_parallel_hash",
    "enable_partition_pruning",
    "enable_partitionwise_aggregate",
    "enable_partitionwise_join",
    "enable_presorted_aggregate",
    "enable_self_join_elimination",
    "enable_seqscan",
    "enable_sort",
    "enable_tidscan",
    "from_collapse_limit",
    "geqo",
    "geqo_effort",
    "geqo_generations",
    "geqo_pool_size",
    "geqo_seed",
    "geqo_selection_bias",
    "geqo_threshold",
    "hash_mem_multiplier",
    "jit",
    "jit_above_cost",
    "jit_inline_above_cost",
    "jit_optimize_above_cost",
    "join_collapse_limit",
    "maintenance_io_concurrency",
    "max_parallel_workers",
    "max_parallel_workers_per_gather",
    "min_parallel_index_scan_size",
    "min_parallel_table_scan_size",
    "parallel_leader_participation",
    "parallel_setup_cost",
    "parallel_tuple_cost",
    "plan_cache_mode",
    "random_page_cost",
    "recursive_worktable_factor",
    "search_path",
    "seq_page_cost",
    "temp_buffers",
    "work_mem",
];

/// Undo one saved entry: the slot gets back its prior value and source.
fn restore(inner: &mut GucInner, entry: GucSaved) -> Result<()> {
    restore_value(inner, &entry.name, entry.value, entry.source)
}

fn restore_value(inner: &mut GucInner, name: &str, value: String, source: GucSource) -> Result<()> {
    if let Some(slot) = inner.placeholders.get_mut(name) {
        slot.value = value;
        inner.generation = inner.generation.wrapping_add(1);
    } else {
        let idx = lookup(inner, name)?;
        put(inner, idx, value, source);
    }
    Ok(())
}

/// Level index of the most recent savepoint called `name` (>= 1; the transaction level is never named).
fn savepoint_index(inner: &GucInner, name: &str) -> Result<usize> {
    inner
        .levels
        .iter()
        .rposition(|l| l.as_deref() == Some(name))
        .filter(|&i| i >= 1)
        .ok_or_else(|| PgError::new(INVALID_SAVEPOINT, format!("savepoint \"{name}\" does not exist")))
}

/// Record and apply an assignment at the current level (PG `set_config_option` + `push_old_value`).
/// Outside any transaction a session assignment is permanent; `SET LOCAL` has no lasting effect.
fn assign(inner: &mut GucInner, idx: usize, value: String, source: GucSource, scope: GucScope) {
    let slot = &inner.slots[idx];
    // `seed` only acts: nothing is stored, so there is nothing to roll back either.
    if slot.def.name == "seed" {
        inner.pending_seed = value.parse().ok();
        return;
    }
    let prior = (slot.value.clone(), slot.source);
    if record_assignment(&mut inner.saved, inner.levels.len(), slot.def.name.to_string(), prior, scope) {
        put(inner, idx, value, source);
    }
}

/// Save the prior value for rollback. A local assignment outside a transaction is a no-op.
fn record_assignment(saved: &mut Vec<GucSaved>, level: usize, name: String, prior: (String, GucSource), scope: GucScope) -> bool {
    if level > 0 {
        let found = saved.iter().position(|e| e.level == level && e.name == name);
        match (found, scope) {
            (Some(i), GucScope::Session) => {
                // Session value wins over an earlier SET LOCAL at this level: commit keeps it.
                let e = &mut saved[i];
                e.local = false;
                e.masked = None;
            }
            (Some(i), GucScope::Local) => {
                // First SET LOCAL after a SET masks the session value; later ones change nothing.
                let e = &mut saved[i];
                if !e.local {
                    e.local = true;
                    e.masked = Some(prior);
                }
            }
            (None, GucScope::Session) => {
                saved.push(GucSaved { name, value: prior.0, source: prior.1, level, local: false, masked: None });
            }
            (None, GucScope::Local) => {
                saved.push(GucSaved { name, value: prior.0, source: prior.1, level, local: true, masked: None });
            }
        }
    } else if scope == GucScope::Local {
        return false;
    }
    true
}

/// Undo every entry at `level` or above (ROLLBACK TO), newest first.
fn undo_from(inner: &mut GucInner, level: usize) -> Result<()> {
    let all = std::mem::take(&mut inner.saved);
    let (undo, keep): (Vec<GucSaved>, Vec<GucSaved>) = all.into_iter().partition(|e| e.level >= level);
    inner.saved = keep;
    for entry in undo.into_iter().rev() {
        restore(inner, entry)?;
    }
    Ok(())
}

/// Merge the entries of `level` into its parent level (RELEASE, and COMMIT of open subtransactions).
fn merge_level(inner: &mut GucInner, level: usize) {
    let all = std::mem::take(&mut inner.saved);
    let (children, mut rest): (Vec<GucSaved>, Vec<GucSaved>) = all.into_iter().partition(|e| e.level == level);
    let parent_level = level - 1;
    for child in children {
        let found = rest.iter().position(|e| e.level == parent_level && e.name == child.name);
        match found {
            Some(i) => {
                let merged = merge_entries(&rest[i], child);
                rest[i] = merged;
            }
            None => {
                let mut moved = child;
                moved.level = parent_level;
                rest.push(moved);
            }
        }
    }
    inner.saved = rest;
}

/// Combine a child-level entry into the parent-level entry for the same variable. The prior value
/// is the parent's; the resulting commit behaviour follows the newest session value.
fn merge_entries(parent: &GucSaved, child: GucSaved) -> GucSaved {
    let (local, masked) = if !child.local {
        (false, None)
    } else if let Some(m) = child.masked.clone() {
        (true, Some(m))
    } else if parent.local {
        (true, parent.masked.clone())
    } else {
        (true, Some((child.value.clone(), child.source)))
    };
    GucSaved {
        name: parent.name.clone(),
        value: parent.value.clone(),
        source: parent.source,
        level: parent.level,
        local,
        masked,
    }
}

// ---------------------------------------------------------------------------------------------
// Row builders
// ---------------------------------------------------------------------------------------------

/// Integer parameters are reported in base units (`pg_settings.setting`), others as stored.
fn base_text(def: &GucDef, text: &str) -> String {
    if def.vartype == GucType::Int
        && let Ok(v) = guc_value::parse_int(def, text) {
            return v.to_string();
        }
    text.to_string()
}

fn opt_text(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn context_str(context: GucContext) -> &'static str {
    match context {
        GucContext::Internal => "internal",
        GucContext::Postmaster => "postmaster",
        GucContext::Sighup => "sighup",
        GucContext::SuperuserBackend => "superuser-backend",
        GucContext::Backend => "backend",
        GucContext::Superuser => "superuser",
        GucContext::User => "user",
    }
}

fn vartype_str(vartype: GucType) -> &'static str {
    match vartype {
        GucType::Bool => "bool",
        GucType::Int => "integer",
        GucType::Real => "real",
        GucType::String => "string",
        GucType::Enum => "enum",
    }
}

/// `archive_mode` is `on` or `always` (PG `XLogArchivingActive`).
fn archive_active(slots: &[GucSlot]) -> bool {
    slots
        .iter()
        .find(|s| s.def.name == "archive_mode")
        .is_some_and(|s| matches!(s.value.as_str(), "on" | "always"))
}

/// The SHOW form of a slot: the stored value, except where PostgreSQL's show hook changes it.
fn display_value(slots: &[GucSlot], slot: &GucSlot) -> String {
    match guc_value::show_hook(slot.def) {
        Some(guc_value::ShowHook::ArchiveCommand) if !archive_active(slots) => "(disabled)".to_string(),
        _ => slot.value.clone(),
    }
}

/// A value as `pg_settings` reports it: integers in base units, reals with a unit in that unit.
fn raw_text(def: &GucDef, text: &str) -> String {
    if def.vartype == GucType::Real && !def.unit.is_empty()
        && let Ok(v) = guc_value::parse_real(def, text) {
            return guc_value::format_g(v);
        }
    base_text(def, text)
}

fn setting_row(slot: &GucSlot, archive_off: bool) -> SettingRow {
    let def = slot.def;
    let setting = match guc_value::show_hook(def) {
        // The octal value is the setting, and pg_settings shows it in the same form as SHOW.
        Some(guc_value::ShowHook::Octal) => slot.value.clone(),
        Some(guc_value::ShowHook::ArchiveCommand) if archive_off => "(disabled)".to_string(),
        _ => raw_text(def, &slot.value),
    };
    SettingRow {
        name: def.name.to_string(),
        setting: Some(setting),
        unit: opt_text(def.unit),
        category: def.category.to_string(),
        short_desc: def.short_desc.to_string(),
        extra_desc: opt_text(def.extra_desc),
        context: context_str(def.context).to_string(),
        vartype: vartype_str(def.vartype).to_string(),
        source: slot.source.as_str().to_string(),
        min_val: opt_text(def.min_val),
        max_val: opt_text(def.max_val),
        enumvals: if def.vartype == GucType::Enum {
            Some(def.enumvals.iter().map(|s| s.to_string()).collect())
        } else {
            None
        },
        boot_val: Some(raw_text(def, def.boot_val)),
        reset_val: Some(raw_text(def, &slot.reset_val)),
        sourcefile: None,
        sourceline: None,
        pending_restart: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect_err_sqlstate(result: Result<String>, code: &str) -> PgError {
        match result {
            Ok(v) => panic!("expected error {code}, got Ok({v})"),
            Err(e) => {
                assert_eq!(e.sqlstate.code(), code);
                e
            }
        }
    }

    #[test]
    fn createrole_self_grant_lists_set_and_inherit() {
        let g = GucTable::new(true);
        let set = |v: &str| g.set("createrole_self_grant", &[v.to_string()], GucScope::Session);
        assert!(set("Set, inherit").is_ok() && set("").is_ok());
        let detail = |r: Result<String>| r.expect_err("rejected").into_inner().detail.unwrap_or_default();
        assert_eq!(detail(set("set,foo")), "Unrecognized key word: \"foo\".");
        assert_eq!(detail(set(",set")), "List syntax is invalid.");
    }

    #[test]
    fn datestyle_parts_and_defaults() {
        assert_eq!(parse_datestyle("SQL, DMY", "ISO, MDY").expect("valid"), "SQL, DMY");
        assert_eq!(parse_datestyle("SQL", "ISO, MDY").expect("valid"), "SQL, MDY");
        assert_eq!(parse_datestyle("postgres, dmy", "ISO, MDY").expect("valid"), "Postgres, DMY");
        assert_eq!(parse_datestyle("German", "ISO, MDY").expect("valid"), "German, DMY");
        assert_eq!(parse_datestyle("German, MDY", "ISO, DMY").expect("valid"), "German, MDY");
        assert_eq!(parse_datestyle("US", "ISO, DMY").expect("valid"), "ISO, MDY");
        assert_eq!(parse_datestyle("European", "SQL, MDY").expect("valid"), "SQL, DMY");
        assert_eq!(parse_datestyle("DEFAULT", "SQL, DMY").expect("valid"), "ISO, MDY");
        assert_eq!(parse_datestyle("", "SQL, DMY").expect("valid"), "SQL, DMY");
    }

    #[test]
    fn datestyle_errors() {
        let e = expect_err_sqlstate(parse_datestyle("foo", "ISO, MDY").map(|_| String::new()), "22023");
        assert_eq!(e.message, "invalid value for parameter \"DateStyle\": \"foo\"");
        assert_eq!(e.detail.as_deref(), Some("Unrecognized key word: \"foo\"."));
        let c = expect_err_sqlstate(parse_datestyle("iso, sql", "ISO, MDY").map(|_| String::new()), "22023");
        assert_eq!(c.detail.as_deref(), Some("Conflicting \"datestyle\" specifications."));
    }

    #[test]
    fn client_encoding_aliases() {
        assert_eq!(client_encoding_value("UTF-8", encoding::UTF8).expect("alias"), "UTF8");
        assert_eq!(client_encoding_value("unicode", encoding::UTF8).expect("alias"), "UTF8");
        assert_eq!(client_encoding_value("latin1", encoding::UTF8).expect("latin1"), "LATIN1");
        let e = expect_err_sqlstate(client_encoding_value("NO_SUCH_ENCODING", encoding::UTF8).map(|_| String::new()), "22023");
        assert_eq!(e.message, "invalid value for parameter \"client_encoding\": \"NO_SUCH_ENCODING\"");
    }

    #[test]
    fn isolation_names() {
        let def = find_def("transaction_isolation").expect("defined");
        assert_eq!(isolation_value(def, "Serializable").expect("level"), "serializable");
        let e = expect_err_sqlstate(isolation_value(def, "bogus").map(|_| String::new()), "22023");
        assert_eq!(e.hint.as_deref(), Some("Available values: serializable, repeatable read, read committed, read uncommitted."));
    }

    #[test]
    fn application_name_is_cleaned() {
        assert_eq!(clean_ascii("a\u{1}b c"), "a?b c");
        assert_eq!(clean_ascii("é"), "??");
    }

    #[test]
    fn merge_session_parent_with_local_child_masks_session_value() {
        let parent = GucSaved {
            name: "x".to_string(),
            value: "1".to_string(),
            source: GucSource::Default,
            level: 1,
            local: false,
            masked: None,
        };
        let child = GucSaved {
            name: "x".to_string(),
            value: "2".to_string(),
            source: GucSource::Session,
            level: 2,
            local: true,
            masked: None,
        };
        let merged = merge_entries(&parent, child);
        assert_eq!(merged.level, 1);
        assert_eq!(merged.value, "1");
        assert!(merged.local);
        assert_eq!(merged.masked, Some(("2".to_string(), GucSource::Session)));
    }

    #[test]
    fn startup_report_has_fifteen_entries_in_order() {
        let table = GucTable::new(true);
        let report = table.startup_report().expect("report");
        assert_eq!(report.len(), STARTUP_REPORT_ORDER.len());
        for (got, want) in report.iter().zip(STARTUP_REPORT_ORDER.iter()) {
            assert_eq!(got.0.to_ascii_lowercase(), want.to_ascii_lowercase());
        }
        let server_version = report.iter().find(|(n, _)| n == "server_version").map(|(_, v)| v.as_str());
        assert_eq!(server_version, Some("18.7"));
    }

    #[test]
    fn is_superuser_reflects_session_user() {
        assert_eq!(GucTable::new(true).show("is_superuser").expect("known"), "on");
        assert_eq!(GucTable::new(false).show("is_superuser").expect("known"), "off");
    }

    #[test]
    fn unknown_parameter_is_42704() {
        let table = GucTable::new(true);
        let e = table.show("foo").expect_err("unknown");
        assert_eq!(e.sqlstate.code(), "42704");
        assert_eq!(e.message, "unrecognized configuration parameter \"foo\"");
    }

    #[test]
    fn command_line_value_is_what_reset_returns_to() {
        let table = GucTable::new(true);
        table.apply_command_line("work_mem", "8MB").expect("command line value");
        assert_eq!(table.show("work_mem").expect("known"), "8MB");
        table.set("work_mem", &["1MB".to_string()], GucScope::Session).expect("set");
        table.reset("work_mem", GucScope::Session).expect("reset");
        assert_eq!(table.show("work_mem").expect("known"), "8MB");
        let rows = table.setting_rows().expect("rows");
        let row = rows.iter().find(|r| r.name == "work_mem").expect("row");
        assert_eq!(row.source, "command line");
        assert!(table.apply_command_line("no_such_parameter", "1").is_err());
    }

    #[test]
    fn show_hooks_match_postgres_display() {
        // Expectations recorded from PostgreSQL 18.6: SHOW and pg_settings.setting.
        let table = GucTable::new(true);
        assert_eq!(table.show("autovacuum_vacuum_cost_delay").expect("known"), "2ms");
        assert_eq!(table.show("data_directory_mode").expect("known"), "0700");
        assert_eq!(table.show("log_file_mode").expect("known"), "0600");
        assert_eq!(table.show("unix_socket_permissions").expect("known"), "0777");
        assert_eq!(table.show("archive_command").expect("known"), "(disabled)");
        let rows = table.setting_rows().expect("rows");
        let setting = |name: &str| rows.iter().find(|r| r.name == name).and_then(|r| r.setting.clone());
        assert_eq!(setting("autovacuum_vacuum_cost_delay").as_deref(), Some("2"));
        assert_eq!(setting("data_directory_mode").as_deref(), Some("0700"));
        assert_eq!(setting("archive_command").as_deref(), Some("(disabled)"));
        let boot = |name: &str| rows.iter().find(|r| r.name == name).and_then(|r| r.boot_val.clone());
        assert_eq!(boot("log_file_mode").as_deref(), Some("384"));
    }

    #[test]
    fn work_mem_boot_value_uses_units_and_placeholders_work() {
        let table = GucTable::new(true);
        assert_eq!(table.show("work_mem").expect("known"), "4MB");
        assert!(table.show("custom.my_guc").is_err());
        table.set("custom.my_guc", &["42".to_string()], GucScope::Session).expect("placeholder set");
        assert_eq!(table.show("custom.my_guc").expect("known now"), "42");
        table.reset("custom.my_guc", GucScope::Session).expect("placeholder reset");
        assert_eq!(table.show("custom.my_guc").expect("still known"), "");
    }

    #[test]
    fn show_all_excludes_hidden_and_is_sorted() {
        let rows = GucTable::new(true).show_all().expect("rows");
        assert_eq!(rows.len(), 400);
        assert!(rows.iter().all(|r| r.0 != "is_superuser"));
        assert!(rows.windows(2).all(|w| name_cmp(&w[0].0, &w[1].0) != Ordering::Greater));
    }

    #[test]
    fn take_reported_changes_keeps_last_value_per_name() {
        let table = GucTable::new(true);
        {
            let mut inner = table.inner.borrow_mut();
            inner.reported.push(("a".to_string(), "1".to_string()));
            inner.reported.push(("b".to_string(), "2".to_string()));
            inner.reported.push(("a".to_string(), "3".to_string()));
        }
        assert_eq!(
            table.take_reported_changes(),
            vec![("b".to_string(), "2".to_string()), ("a".to_string(), "3".to_string())]
        );
        assert!(table.take_reported_changes().is_empty());
    }

    #[test]
    fn savepoint_errors_are_3b001() {
        let table = GucTable::new(true);
        table.at_txn_start().expect("begin");
        let e = table.at_release("nope").expect_err("missing");
        assert_eq!(e.sqlstate.code(), "3B001");
        assert_eq!(e.message, "savepoint \"nope\" does not exist");
    }

    #[test]
    fn custom_local_setting_reverts_to_known_empty_placeholder() -> Result<()> {
        let table = GucTable::new(true);
        table.at_txn_start()?;
        table.set("app.Flag", &["x".into()], GucScope::Local)?;
        assert_eq!(table.show("APP.flag")?, "x");
        table.at_txn_end(true)?;
        assert_eq!(table.show("app.flag")?, "");
        Ok(())
    }

    #[test]
    fn custom_settings_follow_savepoint_and_session_scope() -> Result<()> {
        let table = GucTable::new(true);
        table.set("app.key", &["outer".into()], GucScope::Session)?;
        table.at_txn_start()?;
        table.set("App.Key", &["saved".into()], GucScope::Session)?;
        table.at_savepoint("s")?;
        table.reset("app.key", GucScope::Session)?;
        table.at_rollback_to("s")?;
        assert_eq!(table.show("app.key")?, "saved");
        table.set("APP.KEY", &["local".into()], GucScope::Local)?;
        table.at_release("s")?;
        assert_eq!(table.show("app.key")?, "local");
        table.at_txn_end(true)?;
        assert_eq!(table.show("app.key")?, "saved");
        table.at_txn_start()?;
        table.set("app.key", &["discard".into()], GucScope::Session)?;
        table.at_txn_end(false)?;
        assert_eq!(table.show("app.key")?, "saved");
        Ok(())
    }

    #[test]
    fn custom_reset_all_restores_startup_values_and_rolls_back() -> Result<()> {
        let table = GucTable::new(true);
        table.apply_startup("app.mode", "startup", GucSource::Client)?;
        table.set("app.mode", &["session".into()], GucScope::Session)?;
        table.at_txn_start()?;
        table.reset_all()?;
        assert_eq!(table.show("app.mode")?, "startup");
        table.at_txn_end(false)?;
        assert_eq!(table.show("app.mode")?, "session");
        assert_eq!(table.reset("app.mode", GucScope::Session)?, "startup");
        assert!(table.take_reported_changes().is_empty());
        Ok(())
    }

    #[test]
    fn set_show_and_session_abort() {
        let table = GucTable::new(true);
        table.set("work_mem", &["4MB".to_string()], GucScope::Session).expect("set");
        assert_eq!(table.show("work_mem").expect("show"), "4MB");
        table.at_txn_start().expect("begin");
        table.set("work_mem", &["9MB".to_string()], GucScope::Session).expect("set");
        table.at_txn_end(false).expect("abort");
        assert_eq!(table.show("work_mem").expect("show"), "4MB");
    }

    #[test]
    fn set_local_reverts_at_commit() {
        let table = GucTable::new(true);
        table.at_txn_start().expect("begin");
        table.set("work_mem", &["8MB".to_string()], GucScope::Local).expect("set local");
        assert_eq!(table.show("work_mem").expect("show"), "8MB");
        table.at_txn_end(true).expect("commit");
        assert_eq!(table.show("work_mem").expect("show"), "4MB");
    }

    #[test]
    fn set_then_set_local_commit_keeps_session_value() {
        let table = GucTable::new(true);
        table.at_txn_start().expect("begin");
        table.set("work_mem", &["2MB".to_string()], GucScope::Session).expect("set");
        table.set("work_mem", &["8MB".to_string()], GucScope::Local).expect("set local");
        table.at_txn_end(true).expect("commit");
        assert_eq!(table.show("work_mem").expect("show"), "2MB");
    }

    #[test]
    fn savepoint_rollback_restores_inner_change() {
        let table = GucTable::new(true);
        table.at_txn_start().expect("begin");
        table.at_savepoint("s").expect("savepoint");
        table.set("work_mem", &["2MB".to_string()], GucScope::Session).expect("set");
        table.at_rollback_to("s").expect("rollback to");
        assert_eq!(table.show("work_mem").expect("show"), "4MB");
        table.at_txn_end(true).expect("commit");
    }

    #[test]
    fn set_errors_match_pg() {
        let table = GucTable::new(true);
        let e = table.set("foo", &["1".to_string()], GucScope::Session).expect_err("unknown");
        assert_eq!(e.sqlstate.code(), "42704");
        let e = table.set("max_connections", &["5".to_string()], GucScope::Session).expect_err("postmaster");
        assert_eq!(e.sqlstate.code(), "55P02");
        assert_eq!(e.message, "parameter \"max_connections\" cannot be changed without restarting the server");
        let e = table.set("server_version", &["x".to_string()], GucScope::Session).expect_err("internal");
        assert_eq!(e.message, "parameter \"server_version\" cannot be changed");
    }

    #[test]
    fn stored_superuser_setting_applies_to_non_superuser() {
        let table = GucTable::new(false);
        assert!(table.apply_stored("log_statement", "all", GucSource::User, true).is_none());
        assert_eq!(table.show("log_statement").expect("known"), "all");
    }

    #[test]
    fn legacy_stored_superuser_setting_is_skipped_with_warning() {
        let table = GucTable::new(false);
        let w = table.apply_stored("log_statement", "all", GucSource::User, false).expect("warning");
        assert_eq!(w.sqlstate.code(), "42501");
        assert_eq!(w.severity, Severity::Warning);
        assert_eq!(table.show("log_statement").expect("known"), "none");
        assert!(table.apply_stored("work_mem", "8MB", GucSource::User, false).is_none());
        assert_eq!(table.show("work_mem").expect("known"), "8MB");
    }

    #[test]
    fn legacy_stored_setting_applies_to_superuser_login() {
        let table = GucTable::new(true);
        assert!(table.apply_stored("log_statement", "all", GucSource::User, false).is_none());
        assert_eq!(table.show("log_statement").expect("known"), "all");
    }

    #[test]
    fn stored_unappliable_setting_is_skipped_with_warning() {
        let table = GucTable::new(false);
        let w = table.apply_stored("no_such_param", "1", GucSource::Database, false).expect("warning");
        assert_eq!(w.sqlstate.code(), "42704");
        assert_eq!(w.severity, Severity::Warning);
        assert_eq!(table.show("is_superuser").expect("known"), "off");
    }

    #[test]
    fn non_superuser_cannot_store_superuser_setting() {
        use pgarbor_exec::GucAccess;
        let table = GucTable::new(false);
        let e = table.check_setting("log_statement", "all").expect_err("permission");
        assert_eq!(e.sqlstate.code(), "42501");
        assert_eq!(e.message, "permission denied to set parameter \"log_statement\"");
        assert!(GucTable::new(true).check_setting("log_statement", "all").is_ok());
    }

    #[test]
    fn stored_settings_reject_parameters_fixed_at_connection_start() {
        use pgarbor_exec::GucAccess;
        let table = GucTable::new(true);
        for name in ["max_connections", "server_version", "ignore_system_indexes"] {
            let e = table.check_setting(name, "1").expect_err(name);
            assert_eq!(e.sqlstate.code(), "55P02");
            assert_eq!(table.check_reset(name).expect_err(name).sqlstate.code(), "55P02");
        }
        assert_eq!(GucTable::new(false).check_reset("log_statement").expect_err("permission").sqlstate.code(), "42501");
        assert_eq!(table.check_reset("no_such").expect_err("unknown").sqlstate.code(), "42704");
    }

    #[test]
    fn application_name_reports_cleaned_value() {
        let table = GucTable::new(true);
        table.set("application_name", &["x y".to_string()], GucScope::Session).expect("set");
        assert_eq!(table.take_reported_changes(), vec![("application_name".to_string(), "x y".to_string())]);
    }

    #[test]
    fn default_with_oids_accepts_only_off() {
        let table = GucTable::new(true);
        table.set("default_with_oids", &["off".to_string()], GucScope::Session).expect("off is accepted");
        let err = table.set("default_with_oids", &["on".to_string()], GucScope::Session).expect_err("on is refused");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "tables declared WITH OIDS are not supported");
    }

    #[test]
    fn generation_and_has_placeholders_track_mutations() {
        let table = GucTable::new(true);
        let g0 = table.generation();
        assert!(g0 >= 1);
        assert!(!table.has_placeholders());
        table.set("work_mem", &["16MB".to_string()], GucScope::Session).expect("set work_mem");
        let g1 = table.generation();
        assert!(g1 > g0);
        assert!(!table.has_placeholders());
        table.set("app.tenant", &["acme".to_string()], GucScope::Session).expect("set placeholder");
        let g2 = table.generation();
        assert!(g2 > g1);
        assert!(table.has_placeholders());
        table.reset("app.tenant", GucScope::Session).expect("reset placeholder");
        assert!(table.generation() > g2);
        assert!(table.has_placeholders());
    }

    #[test]
    fn cached_codec_and_case_insensitive_lookup_stay_exact() {
        let table = GucTable::new(true);
        let initial = table.text_codec().expect("initial codec");
        assert_eq!(initial.client, encoding::encoding_id("UTF8").expect("utf8"));
        assert_eq!(initial.server, encoding::encoding_id("UTF8").expect("utf8"));
        table.set("client_encoding", &["LATIN1".to_string()], GucScope::Session).expect("set latin1");
        let updated = table.text_codec().expect("updated codec");
        assert_eq!(updated.client, encoding::encoding_id("LATIN1").expect("latin1"));
        assert_eq!(updated.server, initial.server);
        assert_eq!(table.show("DateStyle").expect("DateStyle"), table.show("datestyle").expect("datestyle"));
        assert_eq!(table.show("CLIENT_ENCODING").expect("CLIENT_ENCODING"), "LATIN1");
    }

    #[test]
    fn reset_all_resets_suset_for_non_superuser_and_preserves_no_reset_all() {
        let table = GucTable::new(true);
        table.set("log_min_messages", &["debug1".to_string()], GucScope::Session).expect("set suset");
        table.set_internal("session_authorization", "app_auth", GucScope::Session).expect("set session_auth");
        table.set_internal("role", "app_role", GucScope::Session).expect("set role");
        table.force_value("is_superuser", "off").expect("drop superuser");
        let denied = table
            .set("log_min_messages", &["info".to_string()], GucScope::Session)
            .expect_err("non-superuser must not be allowed to set log_min_messages");
        assert_eq!(denied.sqlstate, pgarbor_common::SqlState::INSUFFICIENT_PRIVILEGE);
        table.reset_all().expect("reset all");
        assert_eq!(table.show("log_min_messages").expect("log_min_messages"), "warning");
        assert_eq!(table.show("role").expect("role"), "app_role");
        assert_eq!(table.show("session_authorization").expect("session_authorization"), "app_auth");
        assert_eq!(table.show("is_superuser").expect("is_superuser"), "off");
    }
}
