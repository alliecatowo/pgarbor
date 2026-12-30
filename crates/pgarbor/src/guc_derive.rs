//! Typed views of the GUC table consumed by the engine layers (lease API-03). Pure functions over
//! [`GucTable`]; none caches (the table is cheap to read), the session calls them at statement start.
//!
//! * [`io_config`]: `pgarbor_types::IoConfig` from `DateStyle` (format + order), `IntervalStyle`,
//!   `extra_float_digits`, `bytea_output`, `TimeZone` (`pgarbor_types::datetime::tz::parse_timezone_setting`
//!   -> `TimeZoneSetting`; unparsable stored values fall back to UTC).
//! * [`search_path`]: `pgarbor_catalog::SearchPath::parse(show("search_path"))` (catalog `search_path.rs`).
//! * [`txn_defaults`]: `core::TxnOptions` for new transactions from `default_transaction_isolation`,
//!   `default_transaction_read_only`, `default_transaction_deferrable`.
//! * [`wait_limits`]: `core::WaitLimits{lock_timeout_ms, deadlock_timeout_ms, statement_deadline}` from
//!   `lock_timeout`, `deadlock_timeout`, and `statement_timeout` (deadline = `now + timeout`, 0 = none).
//! * [`plan_options`]: `pgarbor_plan::PlanOptions` from `enable_seqscan`, `enable_indexscan`,
//!   `enable_hashjoin`, `enable_mergejoin`, `enable_nestloop`, `enable_hashagg`, `enable_sort`,
//!   `enable_material`.
//! * `idle_in_transaction_timeout_ms`: `idle_in_transaction_session_timeout`.
//!
//! Values are read in their SHOW form, which the GUC layer (API-02) has already validated and
//! normalized on SET, so the parsers here only have to invert that normalization. A stored value that
//! does not parse is an internal inconsistency and is reported as XX000 rather than guessed at.
//! Reference: PG 18 `utils/adt/datetime.c` (`check_datestyle`), `utils/misc/guc.c` (`config_enum_lookup_by_name`,
//! boolean and integer GUC parsing), `access/transam/xact.c` (`DefaultXactIsoLevel`, `DefaultXactReadOnly`,
//! `DefaultXactDeferrable`).
use std::time::{Duration};
use pgarbor_common::time::{Instant};

use pgarbor_catalog::SearchPath;
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_core::{IsolationLevel, TxnKind, TxnOptions, WaitLimits};
use pgarbor_plan::context::ConstraintExclusion;
use pgarbor_plan::PlanOptions;
use pgarbor_types::context::{
    ByteaOutput, CompositeMismatch, DateOrder, DateStyle, IntervalStyle, TimeZoneSetting, TzAbbrevSet,
};
use pgarbor_types::datetime::tz::parse_timezone_setting;
use pgarbor_types::IoConfig;

use crate::guc::GucTable;
use crate::guc_def::{find_def, GucDef};
use crate::guc_value;

/// Typed view of the output-affecting GUCs (module docs).
pub fn io_config(g: &GucTable) -> Result<IoConfig> {
    let (date_style, date_order) = parse_date_style(&g.show("DateStyle")?)?;
    let interval_style = parse_interval_style(&g.show("IntervalStyle")?)?;
    let extra_float_digits = int_to_i32("extra_float_digits", int_setting(g, "extra_float_digits")?)?;
    let bytea_output = parse_bytea_output(&g.show("bytea_output")?)?;
    let time_zone = time_zone_setting(&g.show("TimeZone")?);
    let timezone_abbreviations = parse_tz_abbrev_set(&g.show("timezone_abbreviations")?)?;
    let xml_option_document = g.show("xmloption")?.eq_ignore_ascii_case("document");
    let xml_binary_hex = g.show("xmlbinary")?.eq_ignore_ascii_case("hex");
    Ok(IoConfig {
        date_style,
        date_order,
        interval_style,
        extra_float_digits,
        bytea_output,
        time_zone,
        xml_option_document,
        xml_binary_hex,
        client_encoding: g.text_codec()?.client,
        max_stack_depth_kb: u32::try_from(int_setting(g, "max_stack_depth")?).unwrap_or(u32::MAX),
        composite_mismatch: match g.show("composite_type_mismatch")?.as_str() {
            "warn" => CompositeMismatch::Warn,
            "disabled" => CompositeMismatch::Disabled,
            _ => CompositeMismatch::Error,
        },
        array_nulls: bool_setting(g, "array_nulls")?,
        quote_all_identifiers: bool_setting(g, "quote_all_identifiers")?,
        timezone_abbreviations,
    })
}

/// `search_path` as the catalog resolves names (`SearchPath::parse` of the SHOW form).
pub fn search_path(g: &GucTable) -> Result<SearchPath> {
    SearchPath::parse(&g.show("search_path")?)
}

/// Options for a new transaction, from the session defaults. `kind` is `Implicit`; the transaction
/// block code overrides it for BEGIN.
pub fn txn_defaults(g: &GucTable) -> Result<TxnOptions> {
    let iso_text = g.show("default_transaction_isolation")?;
    let isolation = IsolationLevel::parse(&iso_text)
        .map_err(|_| stored_error("default_transaction_isolation", &iso_text))?;
    let read_only = bool_setting(g, "default_transaction_read_only")?;
    let deferrable = bool_setting(g, "default_transaction_deferrable")?;
    Ok(TxnOptions { kind: TxnKind::Implicit, isolation, read_only, deferrable })
}

/// Lock and statement waits for a statement that started at `statement_start`. A `statement_timeout`
/// of 0 means no deadline; a deadline that cannot be represented as an `Instant` is treated as none.
pub fn wait_limits(g: &GucTable, statement_start: Instant) -> Result<WaitLimits> {
    let lock_timeout_ms = non_negative_ms(int_setting(g, "lock_timeout")?);
    let deadlock_timeout_ms = non_negative_ms(int_setting(g, "deadlock_timeout")?);
    let statement_ms = non_negative_ms(int_setting(g, "statement_timeout")?);
    let statement_deadline = if statement_ms == 0 {
        None
    } else {
        statement_start.checked_add(Duration::from_millis(statement_ms))
    };
    Ok(WaitLimits { lock_timeout_ms, deadlock_timeout_ms, statement_deadline })
}

/// Planner enable flags from the `enable_*` GUCs; the remaining planner options keep their defaults.
pub fn plan_options(g: &GucTable) -> Result<PlanOptions> {
    Ok(PlanOptions {
        parallel: pgarbor_plan::parallel::ParallelOptions::from_settings(|name| g.show(name).ok()),
        enable_seqscan: bool_setting(g, "enable_seqscan")?,
        enable_indexscan: bool_setting(g, "enable_indexscan")?,
        enable_self_join_elimination: bool_setting(g, "enable_self_join_elimination")?,
        enable_indexonlyscan: bool_setting(g, "enable_indexonlyscan")?,
        enable_bitmapscan: bool_setting(g, "enable_bitmapscan")?,
        enable_tidscan: bool_setting(g, "enable_tidscan")?,
        enable_hashjoin: bool_setting(g, "enable_hashjoin")?,
        enable_mergejoin: bool_setting(g, "enable_mergejoin")?,
        enable_nestloop: bool_setting(g, "enable_nestloop")?,
        enable_hashagg: bool_setting(g, "enable_hashagg")?,
        enable_sort: bool_setting(g, "enable_sort")?,
        enable_incremental_sort: bool_setting(g, "enable_incremental_sort")?,
        enable_presorted_aggregate: bool_setting(g, "enable_presorted_aggregate")?,
        enable_group_by_reordering: bool_setting(g, "enable_group_by_reordering")?,
        enable_distinct_reordering: bool_setting(g, "enable_distinct_reordering")?,
        enable_material: bool_setting(g, "enable_material")?,
        enable_memoize: bool_setting(g, "enable_memoize")?,
        from_collapse_limit: int_setting(g, "from_collapse_limit")? as usize,
        join_collapse_limit: int_setting(g, "join_collapse_limit")? as usize,
        geqo_threshold: if bool_setting(g, "geqo")? { int_setting(g, "geqo_threshold")? as usize } else { usize::MAX },
        enable_partition_pruning: bool_setting(g, "enable_partition_pruning")?,
        enable_partitionwise_join: bool_setting(g, "enable_partitionwise_join")?,
        enable_partitionwise_aggregate: bool_setting(g, "enable_partitionwise_aggregate")?,
        constraint_exclusion: ConstraintExclusion::named(&g.show("constraint_exclusion")?),
        work_mem: int_setting(g, "work_mem")? as f64 * 1024.0,
        hash_mem: int_setting(g, "work_mem")? as f64 * 1024.0 * g.show("hash_mem_multiplier")?.parse::<f64>().unwrap_or(2.0),
        cost: pgarbor_plan::context::CostParams {
            seq_page_cost: real_setting(g, "seq_page_cost")?,
            random_page_cost: real_setting(g, "random_page_cost")?,
            effective_cache_size: int_setting(g, "effective_cache_size")? as f64,
            cpu_tuple_cost: real_setting(g, "cpu_tuple_cost")?,
            cpu_index_tuple_cost: real_setting(g, "cpu_index_tuple_cost")?,
            cpu_operator_cost: real_setting(g, "cpu_operator_cost")?,
        },
        io_config: io_config(g)?,
        ..PlanOptions::default()
    })
}

/// `row_security` (amendment pgarbor-catalog-policies-rules).
pub fn row_security(g: &GucTable) -> Result<bool> {
    bool_setting(g, "row_security")
}

/// `standard_conforming_strings`: plain literals of PL/pgSQL bodies keep their backslashes when on.
pub fn standard_conforming_strings(g: &GucTable) -> Result<bool> {
    bool_setting(g, "standard_conforming_strings")
}

pub fn escape_string_warning(g: &GucTable) -> Result<bool> {
    bool_setting(g, "escape_string_warning")
}

/// `session_replication_role` is `replica`.
pub fn replica_role(g: &GucTable) -> Result<bool> {
    Ok(g.show("session_replication_role")? == "replica")
}

/// `restrict_nonsystem_relation_kind`: views, foreign tables.
pub fn restricted_kinds(g: &GucTable) -> Result<(bool, bool)> {
    let value = g.show("restrict_nonsystem_relation_kind")?.to_ascii_lowercase();
    let named = |kind: &str| value.split(',').any(|item| item.trim().trim_matches('"') == kind);
    Ok((named("view"), named("foreign-table")))
}

/// `check_function_bodies`.
pub fn check_function_bodies(g: &GucTable) -> Result<bool> {
    bool_setting(g, "check_function_bodies")
}

/// A PL/pgSQL extra-check list GUC (`plpgsql.extra_errors`, `plpgsql.extra_warnings`) as bits of
/// `CatalogEnv::XCHECK_*`; `all` names every check. An unset or unreadable list checks nothing.
pub fn plpgsql_extra_checks(g: &GucTable, name: &str) -> u8 {
    use pgarbor_catalog::CatalogEnv;
    let Ok(text) = g.show(name) else { return 0 };
    text.split(',').fold(0, |bits, key| {
        bits | match key.trim().to_ascii_lowercase().as_str() {
            "all" => CatalogEnv::XCHECK_SHADOWVAR | CatalogEnv::XCHECK_TOOMANYROWS | CatalogEnv::XCHECK_STRICTMULTIASSIGNMENT,
            "shadowed_variables" => CatalogEnv::XCHECK_SHADOWVAR,
            "too_many_rows" => CatalogEnv::XCHECK_TOOMANYROWS,
            "strict_multi_assignment" => CatalogEnv::XCHECK_STRICTMULTIASSIGNMENT,
            _ => 0,
        }
    })
}

/// `icu_validation_level`: how to report a doubtful ICU locale, `None` = not at all.
pub fn icu_validation_level(g: &GucTable) -> Result<Option<Severity>> {
    Ok(match g.show("icu_validation_level")?.as_str() {
        "disabled" => None,
        "error" => Some(Severity::Error),
        "warning" => Some(Severity::Warning),
        "notice" => Some(Severity::Notice),
        "log" => Some(Severity::Log),
        _ => Some(Severity::Debug),
    })
}

/// `idle_in_transaction_session_timeout` in milliseconds (0 = disabled).
pub fn idle_in_transaction_timeout_ms(g: &GucTable) -> Result<u64> {
    Ok(non_negative_ms(int_setting(g, "idle_in_transaction_session_timeout")?))
}

/// `log_lock_waits`: whether lock waits exceeding `deadlock_timeout` are logged.
pub fn log_lock_waits(g: &GucTable) -> Result<bool> {
    bool_setting(g, "log_lock_waits")
}

/// `log_disconnections`: whether end of session (with duration) is logged.
pub fn log_disconnections(g: &GucTable) -> Result<bool> {
    bool_setting(g, "log_disconnections")
}

/// Parsed PostgreSQL 18 `log_connections` option flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogConnections {
    pub receipt: bool,
    pub authentication: bool,
    pub authorization: bool,
    pub setup_durations: bool,
}

impl LogConnections {
    pub const NONE: Self = Self {
        receipt: false,
        authentication: false,
        authorization: false,
        setup_durations: false,
    };

    pub const ALL: Self = Self {
        receipt: true,
        authentication: true,
        authorization: true,
        setup_durations: true,
    };

    pub fn is_empty(self) -> bool {
        !self.receipt && !self.authentication && !self.authorization && !self.setup_durations
    }
}

/// Parse PG 18 `log_connections` value (comma-separated stages, `all`, empty string, or legacy bool).
pub fn parse_log_connections(text: &str) -> Result<LogConnections> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(LogConnections::NONE);
    }
    let tokens: Vec<&str> = trimmed.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return Ok(LogConnections::NONE);
    }
    if tokens.len() == 1
        && let Ok(Some(b)) = guc_value::parse_bool(tokens[0])
    {
        return Ok(if b {
            LogConnections {
                receipt: true,
                authentication: true,
                authorization: true,
                setup_durations: false,
            }
        } else {
            LogConnections::NONE
        });
    }
    let mut cfg = LogConnections::NONE;
    for tok in tokens {
        match tok.to_ascii_lowercase().as_str() {
            "all" => cfg = LogConnections::ALL,
            "receipt" => cfg.receipt = true,
            "authentication" => cfg.authentication = true,
            "authorization" => cfg.authorization = true,
            "setup_durations" => cfg.setup_durations = true,
            _ => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for parameter \"log_connections\": \"{text}\""),
                )
                .with_detail(
                    "Valid options are \"all\", \"receipt\", \"authentication\", \"authorization\", \"setup_durations\", or a boolean value.",
                ));
            }
        }
    }
    Ok(cfg)
}

/// Effective `log_connections` flags from a `GucTable`.
pub fn log_connections(g: &GucTable) -> Result<LogConnections> {
    parse_log_connections(&g.show("log_connections")?)
}

// ---------------------------------------------------------------------------------------------
// Helpers

/// Error for a stored value that the GUC layer should never have accepted.
fn stored_error(name: &str, value: &str) -> PgError {
    PgError::new(SqlState::INTERNAL_ERROR, format!("invalid stored value for parameter \"{name}\": \"{value}\""))
}

/// Definition of a parameter by name (case-insensitive). Every name used here is in the generated table.
fn def_of(name: &str) -> Result<&'static GucDef> {
    find_def(name).ok_or_else(|| PgError::new(SqlState::INTERNAL_ERROR, format!("unknown parameter \"{name}\"")))
}

/// Integer parameter in its base unit (`guc_value::parse_int` accepts the stored form with its unit).
pub(crate) fn int_setting(g: &GucTable, name: &str) -> Result<i64> {
    let def = def_of(name)?;
    let text = g.show(name)?;
    guc_value::parse_int(def, &text)
}

fn real_setting(g: &GucTable, name: &str) -> Result<f64> {
    let text = g.show(name)?;
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(stored_error(name, &text)),
    }
}

/// `transform_null_equals`: whether `expr = NULL` means `expr IS NULL` (binder).
pub fn transform_null_equals(g: &GucTable) -> Result<bool> {
    bool_setting(g, "transform_null_equals")
}

/// `cursor_tuple_fraction`.
pub(crate) fn cursor_fraction(g: &GucTable) -> Result<f64> {
    let text = g.show("cursor_tuple_fraction")?;
    text.parse().map_err(|_| stored_error("cursor_tuple_fraction", &text))
}

/// Boolean parameter; the stored form is `on` / `off`.
fn bool_setting(g: &GucTable, name: &str) -> Result<bool> {
    let text = g.show(name)?;
    match guc_value::parse_bool(&text)? {
        Some(b) => Ok(b),
        None => Err(stored_error(name, &text)),
    }
}

fn non_negative_ms(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn int_to_i32(name: &str, v: i64) -> Result<i32> {
    i32::try_from(v).map_err(|_| stored_error(name, &v.to_string()))
}

/// `DateStyle` SHOW form: `format, order`, e.g. `ISO, MDY`, `SQL, DMY`, `German, DMY`, `Postgres, YMD`.
/// Tokens are matched case-insensitively and in any order; the PG aliases `European` (DMY),
/// `US` and `NonEuropean` (MDY) are accepted as well. A part that is absent keeps its default
/// (ISO / MDY), as PG does for a partial SET.
fn parse_date_style(text: &str) -> Result<(DateStyle, DateOrder)> {
    let mut style = DateStyle::Iso;
    let mut order = DateOrder::Mdy;
    for token in text.split(',') {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        match t.to_ascii_lowercase().as_str() {
            "iso" => style = DateStyle::Iso,
            "sql" => style = DateStyle::Sql,
            "postgres" => style = DateStyle::Postgres,
            "german" => style = DateStyle::German,
            "mdy" | "us" | "noneuropean" => order = DateOrder::Mdy,
            "dmy" | "european" => order = DateOrder::Dmy,
            "ymd" => order = DateOrder::Ymd,
            _ => return Err(stored_error("DateStyle", text)),
        }
    }
    Ok((style, order))
}

/// `IntervalStyle` SHOW form (enum labels: `postgres`, `postgres_verbose`, `sql_standard`, `iso_8601`).
fn parse_interval_style(text: &str) -> Result<IntervalStyle> {
    match text.trim().to_ascii_lowercase().as_str() {
        "postgres" => Ok(IntervalStyle::Postgres),
        "postgres_verbose" => Ok(IntervalStyle::PostgresVerbose),
        "sql_standard" => Ok(IntervalStyle::SqlStandard),
        "iso_8601" => Ok(IntervalStyle::Iso8601),
        _ => Err(stored_error("IntervalStyle", text)),
    }
}

/// `bytea_output` SHOW form (`hex` or `escape`).
fn parse_bytea_output(text: &str) -> Result<ByteaOutput> {
    match text.trim().to_ascii_lowercase().as_str() {
        "hex" => Ok(ByteaOutput::Hex),
        "escape" => Ok(ByteaOutput::Escape),
        _ => Err(stored_error("bytea_output", text)),
    }
}

/// `TimeZone` as a session setting. A value that does not parse falls back to UTC (module docs).
fn time_zone_setting(text: &str) -> TimeZoneSetting {
    parse_timezone_setting(text).unwrap_or(TimeZoneSetting::Utc)
}

/// `timezone_abbreviations` SHOW form (`Default`, `Australia`, `India`).
fn parse_tz_abbrev_set(text: &str) -> Result<TzAbbrevSet> {
    TzAbbrevSet::parse(text).ok_or_else(|| stored_error("timezone_abbreviations", text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_style_text_maps_to_format_and_order() {
        assert_eq!(parse_date_style("ISO, MDY").unwrap(), (DateStyle::Iso, DateOrder::Mdy));
        assert_eq!(parse_date_style("SQL, DMY").unwrap(), (DateStyle::Sql, DateOrder::Dmy));
        assert_eq!(parse_date_style("German, DMY").unwrap(), (DateStyle::German, DateOrder::Dmy));
        assert_eq!(parse_date_style("Postgres, YMD").unwrap(), (DateStyle::Postgres, DateOrder::Ymd));
        assert_eq!(parse_date_style("iso, european").unwrap(), (DateStyle::Iso, DateOrder::Dmy));
        assert_eq!(parse_date_style("SQL, US").unwrap(), (DateStyle::Sql, DateOrder::Mdy));
        assert!(parse_date_style("foo").is_err());
    }

    #[test]
    fn interval_and_bytea_labels() {
        assert_eq!(parse_interval_style("postgres").unwrap(), IntervalStyle::Postgres);
        assert_eq!(parse_interval_style("postgres_verbose").unwrap(), IntervalStyle::PostgresVerbose);
        assert_eq!(parse_interval_style("sql_standard").unwrap(), IntervalStyle::SqlStandard);
        assert_eq!(parse_interval_style("iso_8601").unwrap(), IntervalStyle::Iso8601);
        assert!(parse_interval_style("verbose").is_err());
        assert_eq!(parse_bytea_output("hex").unwrap(), ByteaOutput::Hex);
        assert_eq!(parse_bytea_output("escape").unwrap(), ByteaOutput::Escape);
        assert!(parse_bytea_output("base64").is_err());
    }

    #[test]
    fn time_zone_utc_and_fallback() {
        assert_eq!(time_zone_setting("UTC"), TimeZoneSetting::Utc);
    }

    #[test]
    fn helpers_map_ranges() {
        assert_eq!(non_negative_ms(-5), 0);
        assert_eq!(non_negative_ms(1500), 1500);
        assert_eq!(int_to_i32("extra_float_digits", 3).unwrap(), 3);
        assert!(int_to_i32("extra_float_digits", i64::MAX).is_err());
    }

    #[test]
    fn default_table_gives_default_io_config() {
        let g = GucTable::new(true);
        assert_eq!(io_config(&g).unwrap(), IoConfig::default());
    }

    #[test]
    fn array_nulls_and_quote_all_identifiers_wire_into_io_config() {
        let g = GucTable::new(true);
        let d = io_config(&g).unwrap();
        assert!(d.array_nulls);
        assert!(!d.quote_all_identifiers);
        g.set("array_nulls", &["off".to_string()], crate::guc::GucScope::Session).unwrap();
        g.set("quote_all_identifiers", &["on".to_string()], crate::guc::GucScope::Session).unwrap();
        let cfg = io_config(&g).unwrap();
        assert!(!cfg.array_nulls);
        assert!(cfg.quote_all_identifiers);
    }

    #[test]
    fn timezone_abbreviations_wires_into_io_config() {
        let g = GucTable::new(true);
        assert_eq!(io_config(&g).unwrap().timezone_abbreviations, TzAbbrevSet::Default);
        g.set("timezone_abbreviations", &["india".to_string()], crate::guc::GucScope::Session).unwrap();
        assert_eq!(g.show("timezone_abbreviations").unwrap(), "India");
        assert_eq!(io_config(&g).unwrap().timezone_abbreviations, TzAbbrevSet::India);
        g.set("timezone_abbreviations", &["australia".to_string()], crate::guc::GucScope::Session).unwrap();
        assert_eq!(g.show("timezone_abbreviations").unwrap(), "Australia");
        assert_eq!(io_config(&g).unwrap().timezone_abbreviations, TzAbbrevSet::Australia);
        let err = g
            .set("timezone_abbreviations", &["Mars".to_string()], crate::guc::GucScope::Session)
            .unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "invalid value for parameter \"timezone_abbreviations\": \"Mars\"");
    }

    #[test]
    fn set_datestyle_changes_format_and_order() {
        let g = GucTable::new(true);
        g.set("DateStyle", &["SQL, DMY".to_string()], crate::guc::GucScope::Session).unwrap();
        let cfg = io_config(&g).unwrap();
        assert_eq!(cfg.date_style, DateStyle::Sql);
        assert_eq!(cfg.date_order, DateOrder::Dmy);
    }

    #[test]
    fn statement_timeout_gives_deadline() {
        let g = GucTable::new(true);
        g.set("statement_timeout", &["1s".to_string()], crate::guc::GucScope::Session).unwrap();
        let start = Instant::now();
        let limits = wait_limits(&g, start).unwrap();
        let deadline = limits.statement_deadline.unwrap();
        assert_eq!(deadline.duration_since(start), Duration::from_millis(1000));
    }

    #[test]
    fn serializable_default_isolation() {
        let g = GucTable::new(true);
        g.set("default_transaction_isolation", &["serializable".to_string()], crate::guc::GucScope::Session).unwrap();
        let opts = txn_defaults(&g).unwrap();
        assert_eq!(opts.isolation, IsolationLevel::Serializable);
        assert!(!opts.read_only);
        assert!(!opts.deferrable);
    }

    #[test]
    fn default_plan_options_and_timeouts() {
        let g = GucTable::new(true);
        let po = plan_options(&g).unwrap();
        assert_eq!(po.enable_seqscan, PlanOptions::default().enable_seqscan);
        assert_eq!(po.cost, pgarbor_plan::context::CostParams::DEFAULT);
        assert_eq!(idle_in_transaction_timeout_ms(&g).unwrap(), 0);
        let limits = wait_limits(&g, Instant::now()).unwrap();
        assert_eq!(limits.lock_timeout_ms, 0);
        assert_eq!(limits.deadlock_timeout_ms, 1000);
        assert!(limits.statement_deadline.is_none());
    }

    #[test]
    fn custom_cost_gucs_populate_plan_options() {
        let g = GucTable::new(true);
        for (name, val) in [
            ("seq_page_cost", "2.5"),
            ("random_page_cost", "1.1"),
            ("effective_cache_size", "64kB"),
            ("cpu_tuple_cost", "0.02"),
            ("cpu_index_tuple_cost", "0.009"),
            ("cpu_operator_cost", "0.004"),
        ] {
            g.set(name, &[val.to_string()], crate::guc::GucScope::Session).unwrap();
        }
        let po = plan_options(&g).unwrap();
        assert_eq!(po.cost.seq_page_cost, 2.5);
        assert_eq!(po.cost.random_page_cost, 1.1);
        assert_eq!(po.cost.effective_cache_size, 8.0);
        assert_eq!(po.cost.cpu_tuple_cost, 0.02);
        assert_eq!(po.cost.cpu_index_tuple_cost, 0.009);
        assert_eq!(po.cost.cpu_operator_cost, 0.004);
    }

    #[test]
    fn parse_log_connections_matches_pg18() {
        assert_eq!(parse_log_connections("").unwrap(), LogConnections::NONE);
        assert!(parse_log_connections("  ").unwrap().is_empty());
        assert_eq!(parse_log_connections("all").unwrap(), LogConnections::ALL);
        assert_eq!(
            parse_log_connections("on").unwrap(),
            LogConnections { receipt: true, authentication: true, authorization: true, setup_durations: false }
        );
        assert_eq!(parse_log_connections("off").unwrap(), LogConnections::NONE);
        assert_eq!(
            parse_log_connections("receipt, authorization").unwrap(),
            LogConnections { receipt: true, authentication: false, authorization: true, setup_durations: false }
        );
        assert_eq!(
            parse_log_connections("setup_durations").unwrap(),
            LogConnections { receipt: false, authentication: false, authorization: false, setup_durations: true }
        );
        let err = parse_log_connections("bogus").unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023");
        let mix = parse_log_connections("on, receipt").unwrap_err();
        assert_eq!(mix.sqlstate.code(), "22023");
    }
}
