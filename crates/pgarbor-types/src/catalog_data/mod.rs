//! Compiled-in PostgreSQL 18.6 builtin catalog rows (TYPE-02, TYPE-12).
//!
//! Pure static tables and plain-data descriptor structs live in `pgarbor_pgdata::catalog_data` and
//! are re-exported here. Lookup functions over those tables live in this module.
//!
//! CONTRACT: the struct shapes and the enums re-exported below are frozen (v1).
use pgarbor_common::Oid;
use std::collections::HashMap;
use std::sync::OnceLock;

pub mod estimators;
pub mod proc_costs;
pub mod sql_bodies;

pub use pgarbor_pgdata::catalog_data::{
    aggregates, casts, operators, pgarbor_procs, procs, types, AggKind, BuiltinAggregate, BuiltinCast, BuiltinOperator,
    BuiltinProc, BuiltinType, CastContext, CastMethod, ImplModule, OprKind, ProcKind, Volatility, AGGREGATES,
    BUILTIN_PROBIN, BUILTIN_TYPMOD, CASTS, OPERATORS, PGARBOR_PROCS, PROCS, TABLE_AT_OID, TABLE_AT_SHAPED_OID, TYPES,
};

pub use proc_costs::{builtin_cost, builtin_leakproof, builtin_parallel, builtin_rows};
pub use sql_bodies::{builtin_sql_body, builtin_sql_source};

/// `aggnumdirectargs`. PostgreSQL's ordered-set aggregates each aggregate one column, and its
/// hypothetical-set ones declare a single `VARIADIC "any"` that covers the direct arguments.
pub fn aggregate_num_direct_args(agg: &BuiltinAggregate) -> i16 {
    let declared = builtin_proc(agg.oid).map_or(0, |p| p.arg_types.len() as i16);
    match agg.kind {
        AggKind::Normal => 0,
        AggKind::OrderedSet => (declared - 1).max(0),
        AggKind::Hypothetical => declared,
    }
}

/// Binary search a builtin type row by OID.
pub fn builtin_type(oid: Oid) -> Option<&'static BuiltinType> {
    TYPES.binary_search_by_key(&oid, |t| t.oid).ok().map(|i| &TYPES[i])
}

/// A builtin proc row by OID: PostgreSQL's, or one of PGArbor's own.
pub fn builtin_proc(oid: Oid) -> Option<&'static BuiltinProc> {
    match PROCS.binary_search_by_key(&oid, |p| p.oid) {
        Ok(i) => Some(&PROCS[i]),
        Err(_) => PGARBOR_PROCS.iter().find(|p| p.oid == oid),
    }
}

/// The builtin function whose C symbol (`prosrc`) is `symbol`, as `LANGUAGE internal` names it.
pub fn builtin_proc_by_symbol(symbol: &str) -> Option<&'static BuiltinProc> {
    /// `prolang` of functions compiled into the server.
    const INTERNAL: Oid = 12;
    static BY_SYMBOL: OnceLock<HashMap<&'static str, &'static BuiltinProc>> = OnceLock::new();
    let map = BY_SYMBOL.get_or_init(|| {
        // Several rows may share a symbol; the lowest OID is the function's own definition.
        PROCS.iter().rev().filter(|p| p.lang == INTERNAL).map(|p| (p.prosrc, p)).collect()
    });
    map.get(symbol).copied()
}

/// Binary search a builtin operator row by OID.
pub fn builtin_operator(oid: Oid) -> Option<&'static BuiltinOperator> {
    OPERATORS.binary_search_by_key(&oid, |o| o.oid).ok().map(|i| &OPERATORS[i])
}

/// Binary search a builtin aggregate row by aggfnoid.
pub fn builtin_aggregate(oid: Oid) -> Option<&'static BuiltinAggregate> {
    AGGREGATES.binary_search_by_key(&oid, |a| a.oid).ok().map(|i| &AGGREGATES[i])
}

/// The `pg_cast` row for exactly (source, target), if any.
pub fn builtin_cast(source: Oid, target: Oid) -> Option<&'static BuiltinCast> {
    CASTS.iter().find(|c| c.source == source && c.target == target)
}

/// All builtin procs with the given name (any namespace), PostgreSQL's (in OID order) then PGArbor's.
pub fn procs_named(name: &str) -> impl Iterator<Item = &'static BuiltinProc> + '_ {
    PROCS.iter().chain(PGARBOR_PROCS).filter(move |p| p.name == name)
}

/// Builtin internal-language (`prolang` 12) procs with the C symbol `prosrc`, in OID order: PG's
/// `fmgr_builtins` table, which `LANGUAGE internal` functions name.
pub fn procs_with_prosrc(prosrc: &str) -> impl Iterator<Item = &'static BuiltinProc> + '_ {
    PROCS.iter().filter(move |p| p.lang == 12 && p.prosrc == prosrc)
}

/// All builtin operators with the given name, in OID order.
pub fn operators_named(name: &str) -> impl Iterator<Item = &'static BuiltinOperator> + '_ {
    OPERATORS.iter().filter(move |o| o.name == name)
}
