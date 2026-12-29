//! `pg_restore_relation_stats`, `pg_restore_attribute_stats` and their `pg_clear_*` counterparts: the
//! functions a dump uses to put back what `ANALYZE` had stored. A value that cannot be used is reported as
//! a WARNING and left out, and the function returns false; a missing or wrong target is an ERROR.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::builtin::is_shared_relation;
use pgarbor_catalog::model::stats::{self, ColumnStats, IndexStats, RelationStats, StatSlot};
use pgarbor_catalog::ddl::statistics::{default_operators, relkind_not_supported_detail};
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_catalog::model::relation::SYSTEM_COLUMNS;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::RelKind;
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use crate::runtime::Executor;
use crate::perm;

pub(crate) const NAMES: &[&str] =
    &["pg_restore_relation_stats", "pg_restore_attribute_stats", "pg_clear_relation_stats", "pg_clear_attribute_stats"];

/// A named argument with the type it must have.
type Spec = (&'static str, Oid);

const RELATION_ARGS: &[Spec] = &[
    ("schemaname", oids::TEXT),
    ("relname", oids::TEXT),
    ("relpages", oids::INT4),
    ("reltuples", oids::FLOAT4),
    ("relallvisible", oids::INT4),
    ("relallfrozen", oids::INT4),
];

const ATTRIBUTE_ARGS: &[Spec] = &[
    ("schemaname", oids::TEXT),
    ("relname", oids::TEXT),
    ("attname", oids::TEXT),
    ("attnum", oids::INT2),
    ("inherited", oids::BOOL),
    ("null_frac", oids::FLOAT4),
    ("avg_width", oids::INT4),
    ("n_distinct", oids::FLOAT4),
    ("most_common_vals", oids::TEXT),
    ("most_common_freqs", FLOAT4_ARRAY),
    ("histogram_bounds", oids::TEXT),
    ("correlation", oids::FLOAT4),
    ("most_common_elems", oids::TEXT),
    ("most_common_elem_freqs", FLOAT4_ARRAY),
    ("elem_count_histogram", FLOAT4_ARRAY),
    ("range_length_histogram", oids::TEXT),
    ("range_empty_frac", oids::FLOAT4),
    ("range_bounds_histogram", oids::TEXT),
];

const FLOAT4_ARRAY: Oid = 1021;
/// `float8 < float8`, the operator of the range length histogram.
const FLOAT8_LT: Oid = 672;
const DEFAULT_COLLATION: Oid = 100;

pub(crate) fn call(ex: &mut Executor, name: &str, args: &[Datum], arg_types: &[TypeId]) -> Result<Datum> {
    match name {
        "pg_restore_relation_stats" => {
            let (values, ok) = named_args(ex, RELATION_ARGS, args, arg_types)?;
            let set = relation_stats(ex, &values)?;
            Ok(Datum::Bool(set && ok))
        }
        "pg_restore_attribute_stats" => {
            let (values, ok) = named_args(ex, ATTRIBUTE_ARGS, args, arg_types)?;
            let set = attribute_stats(ex, &values)?;
            Ok(Datum::Bool(set && ok))
        }
        "pg_clear_relation_stats" => {
            let values = Args { specs: RELATION_ARGS, values: vec![arg(args, 0), arg(args, 1), Datum::Int4(0), Datum::Float4(-1.0), Datum::Int4(0), Datum::Int4(0)] };
            relation_stats(ex, &values)?;
            Ok(Datum::Null)
        }
        "pg_clear_attribute_stats" => {
            clear_attribute(ex, args)?;
            Ok(Datum::Null)
        }
        _ => Err(PgError::internal(format!("{name} is not a statistics import function"))),
    }
}

fn arg(args: &[Datum], i: usize) -> Datum {
    args.get(i).cloned().unwrap_or(Datum::Null)
}

/// The arguments by their position in `specs`; NULL = not given.
struct Args {
    specs: &'static [Spec],
    values: Vec<Datum>,
}

impl Args {
    fn name(&self, name: &str) -> &Datum {
        let at = self.specs.iter().position(|(n, _)| *n == name);
        at.and_then(|i| self.values.get(i)).unwrap_or(&Datum::Null)
    }

    fn given(&self, name: &str) -> bool {
        !self.name(name).is_null()
    }

    fn required(&self, name: &str) -> Result<&Datum> {
        let value = self.name(name);
        if value.is_null() {
            return Err(invalid(format!("argument \"{name}\" must not be null")));
        }
        Ok(value)
    }

    fn text(&self, name: &str) -> Result<&str> {
        match self.required(name)? {
            Datum::Text(s) => Ok(s),
            _ => Err(PgError::internal(format!("argument \"{name}\" is not text"))),
        }
    }

    fn float4(&self, name: &str) -> Option<f32> {
        match self.name(name) {
            Datum::Float4(v) => Some(*v),
            _ => None,
        }
    }

    fn int4(&self, name: &str) -> Option<i32> {
        match self.name(name) {
            Datum::Int4(v) => Some(*v),
            _ => None,
        }
    }
}

fn invalid(message: String) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn warn(ex: &mut Executor, warning: PgError) {
    ex.se().notice(warning.with_severity(Severity::Warning));
}

/// The name/value pairs of `VARIADIC "any"`; false = some pair could not be used.
fn named_args(ex: &mut Executor, specs: &'static [Spec], args: &[Datum], types: &[TypeId]) -> Result<(Args, bool)> {
    if !args.len().is_multiple_of(2) {
        return Err(invalid("variadic arguments must be name/value pairs".into())
            .with_hint("Provide an even number of variadic arguments that can be divided into pairs."));
    }
    let type_of = |i: usize| match types.get(i).map_or(oids::TEXT, |t| t.oid) {
        oids::UNKNOWN => oids::TEXT,
        other => other,
    };
    let mut values = vec![Datum::Null; specs.len()];
    let mut ok = true;
    for (i, pair) in args.chunks_exact(2).enumerate() {
        let [name, value] = pair else { continue };
        let position = i * 2 + 1;
        if name.is_null() {
            return Err(invalid(format!("name at variadic position {position} is null")));
        }
        let Datum::Text(name) = name else {
            let found = type_name(ex, type_of(i * 2))?;
            return Err(invalid(format!("name at variadic position {position} has type {found}, expected type text")));
        };
        if value.is_null() || name.eq_ignore_ascii_case("version") {
            continue;
        }
        let Some(at) = specs.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) else {
            warn(ex, invalid(format!("unrecognized argument name: \"{name}\"")));
            ok = false;
            continue;
        };
        let (expected, found) = (specs[at].1, type_of(i * 2 + 1));
        if found != expected {
            let found = type_name(ex, found)?;
            let expected = type_name(ex, expected)?;
            warn(ex, invalid(format!("argument \"{name}\" has type {found}, expected type {expected}")));
            ok = false;
            continue;
        }
        values[at] = value.clone();
    }
    Ok((Args { specs, values }, ok))
}

/// The base type behind any chain of domains (the type itself when it is not a domain).
fn base_type(env: &dyn TypeEnv, oid: Oid) -> Oid {
    let mut base = oid;
    while let Some(t) = env.type_info(base).filter(|t| t.typtype == b'd') {
        base = t.basetype;
    }
    base
}

fn type_name(ex: &mut Executor, oid: Oid) -> Result<String> {
    pgarbor_types::names::format_type(&ex.se().env, oid, -1)
}

/// The relation whose statistics are written: `target` itself, and the table that owns them.
struct Target {
    target: Oid,
    table: Oid,
    name: String,
    is_index: bool,
}

/// PG `RangeVarCallbackForStats`: the relation, its kind and the privilege to change its statistics.
fn lookup_target(ex: &mut Executor, schema: &str, name: &str) -> Result<Target> {
    let env = &ex.cx.se.env;
    let namespace = env.namespace_for_use(schema)?;
    let found = env.lookup_class_in_namespace(namespace, name).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{schema}.{name}\" does not exist"))
    })?;
    let snap = env.snapshot();
    let refused = |relname: &str, kind: RelKind| {
        PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot modify statistics for relation \"{relname}\""))
            .with_detail(relkind_not_supported_detail(kind))
    };
    let (target, table, is_index) = match found {
        ClassRef::Relation(oid) => (oid, oid, false),
        ClassRef::Index(oid) => (oid, snap.index(oid).map_or(oid, |i| i.table), true),
        ClassRef::Sequence(_) => return Err(refused(name, RelKind::Sequence)),
        ClassRef::SystemIndex(oid) => {
            let ix = pgarbor_catalog::system_objects::index(oid)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for system index OID {oid}")))?;
            (oid, ix.table, true)
        }
    };
    // Held to the end of the transaction, as ANALYZE holds it.
    ex.cx.txn.lock_relation(table, LockMode::ShareUpdateExclusive, WaitPolicy::Block)?;
    if is_index {
        ex.cx.txn.lock_relation(target, LockMode::ShareUpdateExclusive, WaitPolicy::Block)?;
    }
    let env = &ex.cx.se.env;
    let snap = env.snapshot();
    let relation = snap.relation(table).ok_or_else(|| PgError::internal(format!("cache lookup failed for OID {table}")))?;
    if !matches!(relation.kind, RelKind::Table | RelKind::MatView | RelKind::ForeignTable | RelKind::PartitionedTable) {
        return Err(refused(&relation.name, relation.kind));
    }
    if is_shared_relation(table) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot modify statistics for shared relation"));
    }
    let database = env.database();
    let graph = RoleGraph::build(snap, database)?;
    let owns_database = match snap.database(database) {
        Some(d) => graph.has_privs_of_role(env.current_user(), d.owner)?,
        None => false,
    };
    if !owns_database {
        perm::require_relation_privilege(&ex.cx.se, table, acl_mode::MAINTAIN, &[])?;
    }
    Ok(Target { target, table, name: name.to_string(), is_index })
}

fn store(ex: &mut Executor, table: Oid, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
    crate::analyze::store::store(ex.cx, table, f)
}

fn relation_stats(ex: &mut Executor, args: &Args) -> Result<bool> {
    let (schema, name) = (args.text("schemaname")?.to_string(), args.text("relname")?.to_string());
    let target = lookup_target(ex, &schema, &name)?;
    let mut ok = true;
    let pages = args.int4("relpages");
    let mut tuples = args.float4("reltuples");
    let refused = match tuples {
        Some(t) if !t.is_finite() => Some("argument \"reltuples\" must be a finite value"),
        Some(t) if t < -1.0 => Some("argument \"reltuples\" must not be less than -1.0"),
        _ => None,
    };
    if let Some(message) = refused {
        warn(ex, invalid(message.into()));
        tuples = None;
        ok = false;
    }
    let (all_visible, all_frozen) = (args.int4("relallvisible"), args.int4("relallfrozen"));
    let Target { target, table, is_index, .. } = target;
    store(ex, table, move |s| {
        if is_index {
            let at = match s.indexes.iter().position(|i| i.index == target) {
                Some(at) => at,
                None => {
                    s.indexes.push(IndexStats { index: target, pages: 0, tuples: -1.0, columns: Vec::new() });
                    s.indexes.len() - 1
                }
            };
            let index = &mut s.indexes[at];
            index.pages = pages.unwrap_or(index.pages);
            index.tuples = tuples.unwrap_or(index.tuples);
        } else {
            s.pages = pages.unwrap_or(s.pages);
            s.tuples = tuples.unwrap_or(s.tuples);
            s.all_visible = all_visible.unwrap_or(s.all_visible);
            s.all_frozen = all_frozen.unwrap_or(s.all_frozen);
        }
    })?;
    Ok(ok)
}

/// What the statistics of one column depend on.
struct Attribute {
    attnum: i16,
    name: String,
    ty: TypeId,
    collation: Oid,
}

fn no_column(column: &str, relation: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("column {column} of relation \"{relation}\" does not exist"))
}

/// The column `name` or number `attnum` of the table or index.
fn attribute(ex: &mut Executor, target: &Target, name: Option<&str>, attnum: Option<i16>) -> Result<Attribute> {
    let snap = ex.cx.se.env.snapshot();
    let columns: Vec<Attribute> = if target.is_index {
        let keys = snap
            .index(target.target)
            .or_else(|| pgarbor_catalog::system_objects::index(target.target))
            .map(|i| i.keys.as_slice())
            .unwrap_or_default();
        keys.iter()
            .zip(1i16..)
            .map(|(k, attnum)| Attribute { attnum, name: k.name.clone(), ty: k.type_id, collation: k.collation })
            .collect()
    } else {
        let columns = snap.relation(target.table).map(|r| r.columns.as_slice()).unwrap_or_default();
        columns
            .iter()
            .filter(|c| !c.dropped)
            .map(|c| Attribute { attnum: c.attnum, name: c.name.clone(), ty: c.type_id, collation: c.collation })
            .collect()
    };
    let system = match (name, attnum) {
        (Some(name), _) => !target.is_index && SYSTEM_COLUMNS.iter().any(|(_, n)| *n == name),
        (None, Some(n)) => n < 0,
        (None, None) => false,
    };
    if system {
        let shown = name.map_or_else(|| attnum.unwrap_or_default().to_string(), str::to_string);
        let message = format!("cannot modify statistics on system column \"{shown}\"");
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
    }
    let found = columns.into_iter().find(|c| name.map_or(Some(c.attnum) == attnum, |n| c.name == n));
    found.ok_or_else(|| match name {
        Some(name) => no_column(&format!("\"{name}\""), &target.name),
        None => no_column(&attnum.unwrap_or_default().to_string(), &target.name),
    })
}

/// A `real[]` argument as PG checks it: one dimension and no NULLs.
fn number_array(ex: &mut Executor, args: &Args, name: &str, ok: &mut bool) -> Option<Vec<f32>> {
    let Datum::Array(a) = args.name(name) else { return None };
    let problem = if a.dims.len() != 1 {
        Some(format!("argument \"{name}\" must not be a multidimensional array"))
    } else if a.items.iter().any(Datum::is_null) {
        Some(format!("argument \"{name}\" array must not contain null values"))
    } else {
        None
    };
    if let Some(message) = problem {
        warn(ex, invalid(message));
        *ok = false;
        return None;
    }
    Some(a.items.iter().filter_map(|d| if let Datum::Float4(v) = d { Some(*v) } else { None }).collect())
}

/// The text of an array of `element` values, as `array_in` reads it; `None` (with a WARNING) if unusable.
/// The domain constraints of the elements run here, so this calls user code.
fn values_array(ex: &mut Executor, args: &Args, name: &str, element: TypeId, ok: &mut bool) -> Result<Option<Vec<Datum>>> {
    let Datum::Text(text) = args.name(name) else { return Ok(None) };
    let mut input = pgarbor_types::array::io::input_of(&ex.cx.se.io_ctx(), element, text);
    if let Ok(Datum::Array(a)) = &input {
        // A violated constraint is a soft error like any other bad value; an error that the
        // constraint's expression raises is not.
        let violation = a.items.iter().find_map(|item| crate::eval_cast::check_domain_input(ex, element, item).err());
        match violation {
            Some(crate::eval_cast::DomainCheckError::Soft(e)) => input = Err(e),
            Some(crate::eval_cast::DomainCheckError::Hard(e)) => return Err(e),
            None => {}
        }
    }
    let problem = match input {
        Ok(Datum::Array(a)) if a.dims.len() != 1 => invalid(format!("\"{name}\" must be a one-dimensional array")),
        Ok(Datum::Array(a)) if a.items.iter().any(Datum::is_null) => {
            invalid(format!("\"{name}\" array must not contain null values"))
        }
        Ok(Datum::Array(a)) => return Ok(Some(a.items)),
        Ok(_) => PgError::internal("array input did not return an array"),
        Err(e) => e,
    };
    warn(ex, problem);
    *ok = false;
    Ok(None)
}

/// Both or neither of two arguments must be given.
fn pair(ex: &mut Executor, args: &Args, a: &str, b: &str, ok: &mut bool) -> bool {
    if args.given(a) == args.given(b) {
        return args.given(a);
    }
    let (missing, other) = if args.given(a) { (b, a) } else { (a, b) };
    warn(ex, invalid(format!("argument \"{missing}\" must be specified when argument \"{other}\" is specified")));
    *ok = false;
    false
}

/// PG `set_stats_slot`: replace the slot of the same kind, else take the next free one.
fn set_slot(column: &mut ColumnStats, slot: StatSlot) -> Result<()> {
    match column.slots.iter().position(|s| s.kind == slot.kind) {
        Some(at) => column.slots[at] = slot,
        None if column.slots.len() < 5 => column.slots.push(slot),
        None => return Err(PgError::internal("maximum number of statistics slots exceeded")),
    }
    Ok(())
}

fn attribute_stats(ex: &mut Executor, args: &Args) -> Result<bool> {
    let (schema, name) = (args.text("schemaname")?.to_string(), args.text("relname")?.to_string());
    let target = lookup_target(ex, &schema, &name)?;
    // Reading the values can run a domain's check, which must not alter the table (PG keeps it open).
    let _open = crate::in_use::InUse::new(ex.cx.se.services.session_key(), vec![target.table]);
    let attname = match args.name("attname") {
        Datum::Text(s) => Some(s.to_string()),
        _ => None,
    };
    let attnum = match args.name("attnum") {
        Datum::Int2(n) => Some(*n),
        _ => None,
    };
    if attname.is_some() && attnum.is_some() {
        return Err(invalid("cannot specify both \"attname\" and \"attnum\"".into()));
    }
    if attname.is_none() && attnum.is_none() {
        return Err(invalid("must specify either \"attname\" or \"attnum\"".into()));
    }
    let att = attribute(ex, &target, attname.as_deref(), attnum)?;
    let inherited = matches!(args.required("inherited")?, Datum::Bool(true));

    let mut ok = true;
    let mcv_freqs = number_array(ex, args, "most_common_freqs", &mut ok);
    let elem_freqs = number_array(ex, args, "most_common_elem_freqs", &mut ok);
    let dechist = number_array(ex, args, "elem_count_histogram", &mut ok);
    let do_mcv = pair(ex, args, "most_common_vals", "most_common_freqs", &mut ok);
    let mut do_elems = pair(ex, args, "most_common_elems", "most_common_elem_freqs", &mut ok);
    let mut do_lengths = pair(ex, args, "range_length_histogram", "range_empty_frac", &mut ok);
    let mut dechist = dechist;
    let mut do_bounds = args.given("range_bounds_histogram");
    let mut do_histogram = args.given("histogram_bounds");
    let mut correlation = args.float4("correlation");

    let env = ex.cx.se.env.clone();
    // Statistics kinds depend on the base type behind any domain, as in PostgreSQL 18.7.
    let base = base_type(&env, att.ty.oid);
    let info = env
        .type_info(base)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for type {}", base)))?;
    let collation = if base == oids::TSVECTOR { DEFAULT_COLLATION } else { att.collation };
    let operators = default_operators(&env, att.ty.oid);
    let (eq, lt) = (operators.map_or(0, |o| o.eq), operators.and_then(|o| o.lt));

    let mut element = None;
    if do_elems || dechist.is_some() {
        let ty = match base {
            oids::TSVECTOR => Some(oids::TEXT),
            _ => env.type_info(base).filter(|t| t.len == -1 && t.elem != 0).map(|t| t.elem),
        };
        element = ty.and_then(|ty| default_operators(&env, ty).map(|o| (ty, o.eq)));
        if element.is_none() {
            warn(ex, invalid(format!("could not determine element type of column \"{}\"", att.name))
                .with_detail("Cannot set STATISTIC_KIND_MCELEM or STATISTIC_KIND_DECHIST."));
            (do_elems, dechist, ok) = (false, None, false);
        }
    }
    if (do_histogram || correlation.is_some()) && lt.is_none() {
        warn(ex, invalid(format!("could not determine less-than operator for column \"{}\"", att.name))
            .with_detail("Cannot set STATISTIC_KIND_HISTOGRAM or STATISTIC_KIND_CORRELATION."));
        (do_histogram, correlation, ok) = (false, None, false);
    }
    if (do_lengths || do_bounds) && !matches!(info.typtype, b'r' | b'm') {
        warn(ex, invalid(format!("column \"{}\" is not a range type", att.name))
            .with_detail("Cannot set STATISTIC_KIND_RANGE_LENGTH_HISTOGRAM or STATISTIC_KIND_BOUNDS_HISTOGRAM."));
        (do_lengths, do_bounds, ok) = (false, false, false);
    }

    let slot = |kind, op, collation, numbers: Vec<f32>, value_type, values: Vec<Datum>| StatSlot {
        kind,
        op,
        collation,
        numbers,
        value_type: if values.is_empty() { 0 } else { value_type },
        values,
    };
    let mut slots = Vec::new();
    if let (true, Some(freqs)) = (do_mcv, mcv_freqs)
        && let Some(values) = values_array(ex, args, "most_common_vals", att.ty, &mut ok)? {
            if values.len() == freqs.len() {
                slots.push(slot(stats::KIND_MCV, eq, collation, freqs, att.ty.oid, values));
            } else {
                warn(ex, invalid("could not parse \"most_common_vals\": incorrect number of elements (same as \"most_common_freqs\" required)".into()));
                ok = false;
            }
        }
    if do_histogram
        && let Some(values) = values_array(ex, args, "histogram_bounds", att.ty, &mut ok)? {
            slots.push(slot(stats::KIND_HISTOGRAM, lt.unwrap_or(0), collation, Vec::new(), att.ty.oid, values));
        }
    if let Some(c) = correlation {
        slots.push(slot(stats::KIND_CORRELATION, lt.unwrap_or(0), collation, vec![c], 0, Vec::new()));
    }
    if let (true, Some(freqs), Some((ty, elem_eq))) = (do_elems, elem_freqs, element)
        && let Some(values) = values_array(ex, args, "most_common_elems", TypeId::new(ty, att.ty.typmod), &mut ok)? {
            slots.push(slot(stats::KIND_MCELEM, elem_eq, collation, freqs, ty, values));
        }
    if let (Some(numbers), Some((_, elem_eq))) = (dechist, element) {
        slots.push(slot(stats::KIND_DECHIST, elem_eq, collation, numbers, 0, Vec::new()));
    }
    if do_bounds {
        // A multirange has the bounds of ranges.
        let ty = pgarbor_types::range::range_of_multirange(&env, base).unwrap_or(base);
        if let Some(values) = values_array(ex, args, "range_bounds_histogram", TypeId::of(ty), &mut ok)? {
            slots.push(slot(stats::KIND_BOUNDS_HISTOGRAM, 0, 0, Vec::new(), ty, values));
        }
    }
    if let (true, Some(empty)) = (do_lengths, args.float4("range_empty_frac"))
        && let Some(values) = values_array(ex, args, "range_length_histogram", TypeId::of(oids::FLOAT8), &mut ok)? {
            slots.push(slot(stats::KIND_RANGE_LENGTH_HISTOGRAM, FLOAT8_LT, 0, vec![empty], oids::FLOAT8, values));
        }

    // User code ran since the column was looked up, and may have dropped it (PG
    // `attribute_statistics_update`).
    if attribute(ex, &target, None, Some(att.attnum)).is_err() {
        return Err(PgError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("could not restore statistics for column \"{}\": it was dropped during the import", att.name),
        ));
    }

    let (null_frac, width, distinct) = (args.float4("null_frac"), args.int4("avg_width"), args.float4("n_distinct"));
    let Target { target, table, is_index, .. } = target;
    let attnum = att.attnum;
    let mut column = column_of(ex, table, is_index.then_some(target), attnum, inherited).unwrap_or(ColumnStats {
        attnum,
        inherited,
        null_frac: 0.0,
        width: 0,
        distinct: 0.0,
        slots: Vec::new(),
    });
    column.null_frac = null_frac.unwrap_or(column.null_frac);
    column.width = width.unwrap_or(column.width);
    column.distinct = distinct.unwrap_or(column.distinct);
    for s in slots {
        set_slot(&mut column, s)?;
    }
    store(ex, table, move |s| {
        if !is_index {
            s.put_column(column);
            return;
        }
        let at = match s.indexes.iter().position(|i| i.index == target) {
            Some(at) => at,
            None => {
                s.indexes.push(IndexStats { index: target, pages: 0, tuples: -1.0, columns: Vec::new() });
                s.indexes.len() - 1
            }
        };
        let columns = &mut s.indexes[at].columns;
        columns.retain(|c| (c.attnum, c.inherited) != (column.attnum, column.inherited));
        columns.push(column);
        columns.sort_by_key(|c| (c.attnum, c.inherited));
    })?;
    Ok(ok)
}

fn column_of(ex: &mut Executor, table: Oid, index: Option<Oid>, attnum: i16, inherited: bool) -> Option<ColumnStats> {
    let stats = ex.cx.se.env.snapshot().relation_stats(table)?;
    match index {
        None => stats.column(attnum, inherited).cloned(),
        Some(index) => stats.index(index)?.columns.iter().find(|c| (c.attnum, c.inherited) == (attnum, inherited)).cloned(),
    }
}

fn clear_attribute(ex: &mut Executor, args: &[Datum]) -> Result<()> {
    let args = Args {
        specs: &ATTRIBUTE_ARGS_CLEAR,
        values: (0..4).map(|i| arg(args, i)).collect(),
    };
    let (schema, name) = (args.text("schemaname")?.to_string(), args.text("relname")?.to_string());
    let target = lookup_target(ex, &schema, &name)?;
    let attname = args.text("attname")?.to_string();
    let att = attribute(ex, &target, Some(&attname), None)?;
    let inherited = matches!(args.required("inherited")?, Datum::Bool(true));
    let Target { target, table, is_index, .. } = target;
    if column_of(ex, table, is_index.then_some(target), att.attnum, inherited).is_none() {
        return Ok(());
    }
    let key = (att.attnum, inherited);
    store(ex, table, move |s| {
        if !is_index {
            s.columns.retain(|c| (c.attnum, c.inherited) != key);
        } else if let Some(index) = s.indexes.iter_mut().find(|i| i.index == target) {
            index.columns.retain(|c| (c.attnum, c.inherited) != key);
        }
    })
}

const ATTRIBUTE_ARGS_CLEAR: [Spec; 4] =
    [("schemaname", oids::TEXT), ("relname", oids::TEXT), ("attname", oids::TEXT), ("inherited", oids::BOOL)];
