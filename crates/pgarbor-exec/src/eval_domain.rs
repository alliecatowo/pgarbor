//! Domain-checking helpers extracted from `eval_cast.rs` (lease EXE-07).
//!
//! Enforces domain NOT NULL and CHECK constraints (PG `ExecEvalConstraintNotNull/Check` /
//! `domain_in`), caching bound CHECK expressions per execution in `ex.rt.domains`.

use std::rc::Rc;

use pgarbor_catalog::model::{StoredExpr, TypeDef};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::expr::bind_expr;
use pgarbor_sql::binder::stored::table_expr_scope;
use pgarbor_sql::ir::{BoundExpr, CoerceToDomain};
use pgarbor_sql::{parse_expr_with_markers, SourceMap};
use pgarbor_types::range::Range;
use pgarbor_types::{Datum, TypeEnv, TypeId};

use crate::context::{EngineServices, ExecContext, SessionEnv};
use crate::eval::eval;
use crate::runtime::{DomainCheckRt, DomainRt, Executor};
use crate::tabledesc::columns_to_input_refs;

/// Guard against corrupt catalogs whose domains are nested without end.
const MAX_DOMAIN_DEPTH: usize = 64;

/// `CoerceToDomain`: NOT NULL and CHECK enforcement of `c.domain` (module docs). The bound constraints
/// are cached per execution in `ex.rt.domains`.
pub fn eval_coerce_to_domain(ex: &mut Executor, c: &CoerceToDomain, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    let _ = result_type;
    let value = eval(ex, &c.arg, row)?;
    // A literal of a container type reports the error at the literal, as PG's input function does.
    check_value_domains(ex, c.domain, &value).map_err(PgError::from).map_err(|e| match c.pos {
        Some(p) => e.with_position(p),
        None => e,
    })?;
    Ok(value)
}

/// Input conversion may report a failed domain constraint softly; an error
/// raised by an expression evaluating the constraint remains a hard error.
pub(crate) enum DomainCheckError {
    Soft(PgError),
    Hard(PgError),
}

impl From<PgError> for DomainCheckError {
    fn from(error: PgError) -> Self { Self::Hard(error) }
}

impl From<DomainCheckError> for PgError {
    fn from(error: DomainCheckError) -> Self {
        match error {
            DomainCheckError::Soft(e) | DomainCheckError::Hard(e) => e,
        }
    }
}

pub(super) type DomainCheckResult = std::result::Result<(), DomainCheckError>;

/// The domain constraints an input function applies to its result (PG `domain_in`): `value` was read as
/// type `ty`, which may be a domain or hold domains in array elements or composite fields.
pub(crate) fn check_domain_input(ex: &mut Executor, ty: TypeId, value: &Datum) -> DomainCheckResult {
    check_value_domains(ex, ty.oid, value)
}

/// `domain_in(cstring, domainType oid, typmod int4)` (PG `src/backend/utils/adt/domains.c`).
/// The `typmod` argument is ignored because `getBaseTypeAndTypmod` reads `typtypmod` from the
/// domain chain itself.
pub(crate) fn eval_domain_in(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
    let domain = match args.get(1) {
        None | Some(Datum::Null) => return Ok(Datum::Null),
        Some(Datum::Oid(oid)) => *oid,
        Some(_) => return Err(PgError::internal("domain_in expected an oid argument")),
    };
    let info = ex.se().env.type_info(domain).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("type with OID {domain} does not exist"))
    })?;
    if info.typtype != b'd' {
        let shown = pgarbor_types::names::format_type(&ex.se().env, domain, -1)?;
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("type {shown} is not a domain")));
    }
    let (base_oid, base_typmod) = pgarbor_types::registry::base_type_and_typmod(&ex.se().env, domain, -1);
    if ex.se().env.type_info(base_oid).is_some_and(|t| t.typtype == b'd') {
        return Err(PgError::internal("domain type chain exceeded maximum depth"));
    }
    match args.first() {
        None | Some(Datum::Null) => {
            check_domain_input(ex, TypeId::of(domain), &Datum::Null).map_err(PgError::from)?;
            Ok(Datum::Null)
        }
        Some(Datum::Text(s)) => {
            let val = pgarbor_types::io::input(&ex.se().io_ctx(), TypeId { oid: base_oid, typmod: base_typmod }, s)?;
            check_domain_input(ex, TypeId::of(domain), &val).map_err(PgError::from)?;
            Ok(val)
        }
        Some(_) => Err(PgError::internal("domain_in expected a cstring argument")),
    }
}

/// Whether a value of type `ty` is, or can hold, a value of a domain.
pub fn holds_domain(env: &dyn TypeEnv, ty: Oid) -> bool {
    let Some(info) = env.type_info(ty) else { return false };
    if info.is_domain() {
        return true;
    }
    if info.is_array() {
        return holds_domain(env, info.elem);
    }
    if info.is_composite() {
        return env
            .composite_fields(ty)
            .is_some_and(|cols| cols.iter().any(|col| !col.dropped && holds_domain(env, col.type_id.oid)));
    }
    pgarbor_types::range::range_subtype_of(env, ty).is_some_and(|sub| holds_domain(env, sub))
}

/// The domain constraints on a parameter value read as type `ty` (PG `exec_bind_message`, which applies
/// them in the type's input or receive function, NULL included).
pub fn check_param_domains(cx: &mut ExecContext, ty: TypeId, value: &Datum) -> Result<()> {
    let mut rt = crate::runtime::Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    Ok(check_domain_input(&mut ex, ty, value)?)
}

/// Checks every domain value held by `value`, of type `ty`: `ty` itself when it is a domain (its
/// constraints, then the base type's parts), and the elements and fields of arrays and composites at
/// any depth. PG checks these while building the value, so NULL elements and fields are checked too.
pub(super) fn check_value_domains(ex: &mut Executor, ty: Oid, value: &Datum) -> DomainCheckResult {
    let Some(info) = ex.se().env.type_info(ty) else { return Ok(()) };
    if info.is_domain() {
        check_domain_value(ex, ty, value)?;
        let base = pgarbor_types::registry::base_type(&ex.se().env, ty);
        return check_container_parts(ex, base, value);
    }
    check_container_parts(ex, ty, value)
}

/// The element or field checks of a non-domain `ty` (arrays and composites); scalars have none.
pub(super) fn check_container_parts(ex: &mut Executor, ty: Oid, value: &Datum) -> DomainCheckResult {
    if value.is_null() {
        return Ok(());
    }
    let Some(info) = ex.se().env.type_info(ty) else { return Ok(()) };
    match value {
        Datum::Array(arr) if info.is_array() => {
            for item in &arr.items {
                check_value_domains(ex, info.elem, item)?;
            }
        }
        Datum::Record(fields) if info.is_composite() => {
            if let Some(cols) = ex.se().env.composite_fields(ty) {
                for (col, field) in cols.iter().zip(fields) {
                    if !col.dropped {
                        check_value_domains(ex, col.type_id.oid, field)?;
                    }
                }
            }
        }
        Datum::Range(range) if info.is_range() => check_range_bounds(ex, ty, range)?,
        Datum::Multirange(multi) if info.is_multirange() => {
            for range in &multi.ranges {
                check_range_bounds(ex, range.type_oid, range)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The bounds of a range are values of its subtype, which may be or hold a domain.
fn check_range_bounds(ex: &mut Executor, ty: Oid, range: &Range) -> DomainCheckResult {
    if let Some(subtype) = pgarbor_types::range::range_subtype_of(&ex.se().env, ty) {
        for bound in range.values() {
            check_value_domains(ex, subtype, bound)?;
        }
    }
    Ok(())
}

/// PG `ExecEvalConstraintNotNull` / `ExecEvalConstraintCheck` for `domain` over `value`: NOT NULL
/// violations and CHECK results of FALSE are errors; a NULL check result passes.
pub(super) fn check_domain_value(ex: &mut Executor, domain: Oid, value: &Datum) -> DomainCheckResult {
    let rt = domain_rt(ex, domain)?;
    if rt.not_null && value.is_null() {
        let name = domain_name(ex, domain)?;
        let shown = domain_shown(ex, domain)?;
        let msg = format!("domain {shown} does not allow null values");
        let mut err = PgError::new(SqlState::NOT_NULL_VIOLATION, msg).with_datatype(name);
        err.schema = domain_schema(ex, domain);
        return Err(DomainCheckError::Soft(err));
    }
    for check in &rt.checks {
        let result = eval(ex, &check.expr, std::slice::from_ref(value))?;
        if matches!(result, Datum::Bool(false)) {
            let name = domain_name(ex, domain)?;
            let shown = domain_shown(ex, domain)?;
            let msg = format!("value for domain {shown} violates check constraint \"{}\"", check.name);
            let mut err = PgError::new(SqlState::CHECK_VIOLATION, msg)
                .with_datatype(name)
                .with_constraint(check.name.clone());
            err.schema = domain_schema(ex, domain);
            return Err(DomainCheckError::Soft(err));
        }
    }
    Ok(())
}

/// Name of a domain for error messages (`format_type_be` in PG; the unqualified type name here).
pub(super) fn domain_name(ex: &Executor, domain: Oid) -> Result<String> {
    ex.se()
        .env
        .snapshot()
        .type_obj(domain)
        .map(|t| t.name.clone())
        .or_else(|| pgarbor_types::catalog_data::builtin_type(domain).map(|t| t.name.to_string()))
        .ok_or_else(|| PgError::internal(format!("domain type {domain} does not exist")))
}

/// Domain as PG `format_type_be` prints it in messages: schema-qualified unless the schema is on
/// the search path (the DATATYPE field stays the bare name, see `domain_name`).
fn domain_shown(ex: &Executor, domain: Oid) -> Result<String> {
    pgarbor_types::names::format_type(&ex.se().env, domain, -1)
}

/// Schema name of a domain for error fields (PG `errdatatype` sets `schema_name` from the type's namespace).
fn domain_schema(ex: &Executor, domain: Oid) -> Option<String> {
    let snap = ex.se().env.snapshot();
    let ns = snap.type_obj(domain)?.namespace;
    snap.namespace(ns).map(|n| n.name.clone())
}

/// Bound constraints of `domain`, from the per-execution cache or freshly bound and cached.
pub(super) fn domain_rt(ex: &mut Executor, domain: Oid) -> Result<Rc<DomainRt>> {
    if let Some(found) = ex.rt.domains.get(&domain) {
        return Ok(found.clone());
    }
    let built = Rc::new(build_domain_rt(ex.se(), domain)?);
    ex.rt.domains.insert(domain, built.clone());
    Ok(built)
}

/// Bind every domain's CHECK constraints again after a composite type's attribute changed its type,
/// so that one which no longer binds refuses the change.
pub(crate) fn rebind_domain_checks(se: &SessionEnv) -> Result<()> {
    for domain in se.env.snapshot().user_domains() {
        build_domain_rt(se, domain).map_err(|mut e| {
            e.position = None;
            e
        })?;
    }
    Ok(())
}

/// Collect the NOT NULL flags and bound CHECKs of `domain` and of every domain it is built on,
/// base-first (module docs).
fn build_domain_rt(se: &SessionEnv, domain: Oid) -> Result<DomainRt> {
    let snap = se.env.snapshot();
    // (domain oid, base type, not_null), outermost domain first.
    let mut levels: Vec<(Oid, TypeId, bool)> = Vec::new();
    let mut cur = domain;
    loop {
        if levels.len() >= MAX_DOMAIN_DEPTH {
            return Err(PgError::internal(format!("domain {domain} nests too deeply")));
        }
        let (base, not_null) = match snap.type_obj(cur) {
            Some(obj) => match &obj.def {
                TypeDef::Domain { base, not_null, .. } => (*base, *not_null),
                _ => return Err(PgError::internal(format!("type {cur} is not a domain"))),
            },
            // Builtin information_schema domains (sql_identifier, character_data, ...) live in the
            // static type table, not in the user-type catalog; they carry no enforced NOT NULL.
            None => match pgarbor_types::catalog_data::builtin_type(cur) {
                Some(t) if t.typtype == b'd' => (TypeId::new(t.basetype, t.typmod), false),
                _ => return Err(PgError::internal(format!("domain type {cur} does not exist"))),
            },
        };
        levels.push((cur, base, not_null));
        let base_is_domain = snap.type_obj(base.oid).is_some_and(|t| t.is_domain());
        if !base_is_domain {
            break;
        }
        cur = base.oid;
    }

    let mut out = DomainRt { not_null: false, checks: Vec::new() };
    for &(dom, base, not_null) in levels.iter().rev() {
        if not_null {
            out.not_null = true;
        }
        // PG `load_domaintype_info` applies one domain's CHECKs in constraint-name order (`dcs_cmp`,
        // strcmp), so the first failing name is the one reported.
        let mut cons = snap.domain_constraints(dom);
        cons.sort_by(|a, b| a.name.cmp(&b.name));
        for con in cons {
            if con.kind != pgarbor_catalog::ConstraintKind::Check || !con.enforced {
                continue;
            }
            let stored = con
                .check
                .as_ref()
                .ok_or_else(|| PgError::internal(format!("check constraint {} has no expression", con.name)))?;
            let expr = bind_domain_check(se, base, stored)?;
            out.checks.push(DomainCheckRt { name: con.name.clone(), expr });
        }
    }
    Ok(out)
}

/// Parse and bind one stored CHECK text whose `VALUE` is a column of type `base`, then rewrite it to
/// read the value from `InputRef(0)`.
fn bind_domain_check(se: &SessionEnv, base: TypeId, stored: &StoredExpr) -> Result<BoundExpr> {
    let sql = stored.sql.as_str();
    let env = se.stored_text_env();
    let _names = env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = env.enter_stored_casts(stored);
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: EngineServices::database_name(se.services) },
        io_config: se.io.clone(),
        statement_timestamp: se.statement_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    table_expr_scope(&mut b, "domain", &[("value".to_string(), base)])?;
    let (parsed, markers) = parse_expr_with_markers(sql)?;
    let bound = b.with_extra_markers(markers, |b| bind_expr(b, &parsed, ExprCtx::check()))?;
    b.scopes.pop();
    columns_to_input_refs(bound)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_catalog::ddl::spec::{CreateDomainSpec, DomainConstraintSpec};
    use pgarbor_catalog::model::StoredExpr;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::oids;

    const PUBLIC_NS: Oid = 2200;
    const SUPERUSER: Oid = 10;

    fn with_exec<T>(env: pgarbor_catalog::env::CatalogEnv, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn domain_spec(name: &str, base: TypeId, not_null: bool, check_sql: Option<(&str, &str)>) -> CreateDomainSpec {
        let checks = check_sql
            .into_iter()
            .map(|(cname, sql)| DomainConstraintSpec {
                name: Some(cname.to_string()),
                expr: StoredExpr::new(sql),
                not_valid: false,
            })
            .collect();
        CreateDomainSpec {
            namespace: PUBLIC_NS,
            name: name.to_string(),
            owner: SUPERUSER,
            base,
            collation: None,
            default: None,
            not_null: not_null.then_some(None),
            checks,
            ndims: 0,
        }
    }

    #[test]
    fn domain_in_valid_check_and_not_null() {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut pos_int = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            pos_int = t.create_domain(&domain_spec("pos_int", TypeId::INT4, true, Some(("pos_chk", "VALUE > 0"))))?;
            Ok(())
        })
        .expect("create pos_int");

        let ok = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("42"), Datum::Oid(pos_int), Datum::Int4(-1)])
        })
        .expect("valid input");
        assert_eq!(ok, Datum::Int4(42));

        let chk_err = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("0"), Datum::Oid(pos_int), Datum::Int4(-1)])
        })
        .err()
        .expect("check violation");
        assert_eq!(chk_err.sqlstate, SqlState::CHECK_VIOLATION);

        let nn_err = with_exec(env, |ex| {
            eval_domain_in(ex, &[Datum::Null, Datum::Oid(pos_int), Datum::Int4(-1)])
        })
        .err()
        .expect("not null violation");
        assert_eq!(nn_err.sqlstate, SqlState::NOT_NULL_VIOLATION);
    }

    #[test]
    fn domain_in_nested_typmod_and_error_cases() {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut outer = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            // varchar(5) -> typmod = 5 + VARHDRSZ (4) = 9
            let inner = t.create_domain(&domain_spec("short_str", TypeId::new(oids::VARCHAR, 9), false, None))?;
            outer = t.create_domain(&domain_spec("outer_str", TypeId::of(inner), false, None))?;
            Ok(())
        })
        .expect("create nested domain");

        let ok = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("hello"), Datum::Oid(outer), Datum::Int4(-1)])
        })
        .expect("fits varchar(5)");
        assert_eq!(ok, Datum::text("hello"));

        let too_long = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("toolong"), Datum::Oid(outer), Datum::Int4(-1)])
        })
        .err()
        .expect("exceeds varchar(5)");
        assert_eq!(too_long.sqlstate, SqlState::STRING_DATA_RIGHT_TRUNCATION);

        let not_domain = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("1"), Datum::Oid(oids::INT4), Datum::Int4(-1)])
        })
        .err()
        .expect("non-domain must fail");
        assert_eq!(not_domain.sqlstate, SqlState::DATATYPE_MISMATCH);

        let missing = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("1"), Datum::Oid(0), Datum::Int4(-1)])
        })
        .err()
        .expect("oid 0 must fail");
        assert_eq!(missing.sqlstate, SqlState::UNDEFINED_OBJECT);

        let null_oid = with_exec(env, |ex| {
            eval_domain_in(ex, &[Datum::text("1"), Datum::Null, Datum::Int4(-1)])
        })
        .expect("null domain oid");
        assert_eq!(null_oid, Datum::Null);
    }

    #[test]
    fn domain_check_preserves_syntax_markers() {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut sym_dom = 0;
        let mut json_dom = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            sym_dom = t.create_domain(&domain_spec(
                "sym_range",
                TypeId::INT4,
                false,
                Some(("sym_chk", "VALUE BETWEEN SYMMETRIC 10 AND 1")),
            ))?;
            json_dom = t.create_domain(&domain_spec(
                "json_text",
                TypeId::of(oids::TEXT),
                false,
                Some(("json_chk", "VALUE IS JSON")),
            ))?;
            Ok(())
        })
        .expect("create domains with marker CHECKs");

        let ok_sym = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("5"), Datum::Oid(sym_dom), Datum::Int4(-1)])
        })
        .expect("5 is between symmetric 10 and 1");
        assert_eq!(ok_sym, Datum::Int4(5));

        let bad_sym = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("20"), Datum::Oid(sym_dom), Datum::Int4(-1)])
        })
        .err()
        .expect("20 fails symmetric check");
        assert_eq!(bad_sym.sqlstate, SqlState::CHECK_VIOLATION);

        let ok_json = with_exec(env.clone(), |ex| {
            eval_domain_in(ex, &[Datum::text("{\"a\":1}"), Datum::Oid(json_dom), Datum::Int4(-1)])
        })
        .expect("valid json");
        assert_eq!(ok_json, Datum::text("{\"a\":1}"));

        let bad_json = with_exec(env, |ex| {
            eval_domain_in(ex, &[Datum::text("not-json"), Datum::Oid(json_dom), Datum::Int4(-1)])
        })
        .err()
        .expect("invalid json fails check");
        assert_eq!(bad_json.sqlstate, SqlState::CHECK_VIOLATION);
    }
}
