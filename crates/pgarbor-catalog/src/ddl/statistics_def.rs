//! Definition helpers and ruleutils printing for extended statistics objects.
use super::{address, missing, unsupported};
use crate::ddl::ext_spec::{ExtObjRef, QName};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::stats::{STATS_EXT_DEPENDENCIES, STATS_EXT_MCV, STATS_EXT_NDISTINCT};
use crate::model::{Column, GeneratedKind, IndexMethod, ObjectAddress};
use crate::printer::{PrintStyle, TextOwner};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{TypeEnv, TypeId};

pub(super) fn system_columns() -> PgError {
    unsupported("statistics creation on system columns is not supported")
}

pub(super) fn virtual_columns() -> PgError {
    unsupported("statistics creation on virtual generated columns is not supported")
}

pub(super) fn errors_invalid_definition(message: &str) -> PgError {
    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, message)
}

/// PG `CheckAttributeType` (flags 0) below a statistics expression's type: a composite's attributes, a
/// domain's base type, an array's element. Any pseudo-type found is named by the attribute holding it.
pub(super) fn check_pseudo_within(env: &CatalogEnv, ty: Oid) -> Result<()> {
    let info = pgarbor_types::registry::type_info(env, ty)?;
    if info.typtype == b'd' {
        return check_pseudo_within(env, info.basetype);
    }
    if info.typtype == b'c'
        && let Some(rel) = env.snapshot().relation(info.relid) {
            for col in rel.visible_columns() {
                let cinfo = pgarbor_types::registry::type_info(env, col.type_id.oid)?;
                if cinfo.is_pseudo() {
                    let name = format_type(env, col.type_id.oid, -1)?;
                    let message = format!("column \"{}\" has pseudo-type {name}", col.name);
                    return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, message));
                }
                check_pseudo_within(env, col.type_id.oid)?;
            }
        }
    if info.is_array() && info.elem != 0 && info.elem != ty {
        return check_pseudo_within(env, info.elem);
    }
    Ok(())
}

/// An expression of a multivariate object needs a type with a default btree operator class.
pub(super) fn check_expression_type(env: &CatalogEnv, ty: TypeId) -> Result<()> {
    if pgarbor_types::compare::is_orderable(env, ty)? {
        return Ok(());
    }
    Err(unsupported(format!(
        "expression cannot be used in multivariate statistics because its type {} has no default btree operator \
         class",
        pgarbor_types::names::display_name(env, ty.oid)
    )))
}

/// A plain column key: not virtual, and of a type with a default btree operator class.
pub(super) fn checked_column(env: &CatalogEnv, col: &Column) -> Result<i16> {
    if col.generated == Some(GeneratedKind::Virtual) {
        return Err(virtual_columns());
    }
    if !pgarbor_types::compare::is_orderable(env, col.type_id)? {
        return Err(unsupported(format!(
            "column \"{}\" cannot be used in statistics because its type {} has no default btree operator class",
            col.name,
            pgarbor_types::names::display_name(env, col.type_id.oid)
        )));
    }
    Ok(col.attnum)
}

/// `COMMENT ON STATISTICS` target.
pub(crate) fn resolve(env: &CatalogEnv, name: &QName, missing_ok: bool) -> Result<Option<ObjectAddress>> {
    match env.lookup_statistic(name)? {
        Some(oid) => Ok(Some(address(oid))),
        None if missing_ok => Ok(None),
        None => Err(missing(name)),
    }
}

/// `ExtObjRef` for a statistics object name.
pub fn object_ref(name: QName) -> ExtObjRef {
    ExtObjRef::Statistic(name)
}

// ------------------------------------------------------------------------------------------------
// ruleutils: pg_get_statisticsobjdef*

/// Text of one expression as ruleutils prints it in a list: a bare function call stays as it is,
/// anything else is parenthesized (the stored text already carries its parentheses).
fn expression_item(sql: &str) -> String {
    if looks_like_function(sql) || is_enclosed(sql) {
        sql.to_string()
    } else {
        format!("({sql})")
    }
}

/// `name(...)` spanning the whole text (PG `looks_like_function`).
fn looks_like_function(sql: &str) -> bool {
    let Some(open) = sql.find('(') else { return false };
    let name = &sql[..open];
    !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '$'))
        && is_enclosed(&sql[open..])
}

/// The first parenthesis closes at the very end.
fn is_enclosed(sql: &str) -> bool {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in sql.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1 == sql.len();
                }
            }
            (None, _) if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

/// The `=` and `<` operators of a type (PG `get_sort_group_operators`): from its default btree operator
/// class, else `=` alone from the default hash class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortOperators {
    pub eq: Oid,
    pub lt: Option<Oid>,
}

/// `None` = the type has no equality operator.
pub fn default_operators(env: &CatalogEnv, ty: Oid) -> Option<SortOperators> {
    const BTREE: IndexMethod = IndexMethod::Btree;
    const HASH: IndexMethod = IndexMethod::Hash;
    let member = |method: IndexMethod, strategy: i16| {
        let class = crate::index_am::default_opclass(env, ty, method)?;
        let row = crate::builtin::OPCLASSES.rows.iter().find(|r| oid_cell(r, 0) == Some(class))?;
        let (family, input) = (oid_cell(row, 5)?, oid_cell(row, 6)?);
        crate::builtin::ext_rows::AMOPS
            .iter()
            .find(|a| (a.1, a.2, a.3, a.4, a.5) == (family, input, input, strategy, b's'))
            .map(|a| a.6)
    };
    // The container classes (arrays, composites) only work when the types inside do.
    if pgarbor_types::compare::is_orderable(env, TypeId::of(ty)).unwrap_or(false)
        && let (Some(eq), lt @ Some(_)) = (member(BTREE, 3), member(BTREE, 1)) {
            return Some(SortOperators { eq, lt });
        }
    let container = env.type_info(ty).is_some_and(|i| matches!(i.category, b'A' | b'C'));
    (!container).then(|| member(HASH, 1)).flatten().map(|eq| SortOperators { eq, lt: None })
}

fn oid_cell(row: &[Option<&str>], col: usize) -> Option<Oid> {
    row.get(col).copied().flatten()?.parse().ok()
}

/// `pg_get_statisticsobjdef(oid)`; `columns_only` = `pg_get_statisticsobjdef_columns`.
pub fn statistics_definition(env: &CatalogEnv, oid: Oid, columns_only: bool) -> Result<Option<String>> {
    let snap = env.snapshot();
    let Some(s) = snap.statistic_ext(oid) else { return Ok(None) };
    let rel = snap.relation(s.relation).ok_or_else(|| errors::cache_lookup_failed("relation", s.relation))?;
    let mut items = Vec::new();
    for key in &s.keys {
        let name = rel.column(*key).map(|c| c.name.as_str()).unwrap_or_default();
        items.push(quote_identifier(name)?);
    }
    for e in &s.exprs {
        // PG prints a statistics definition without redundant parentheses.
        items.push(expression_item(&env.print_stored(TextOwner::Relation(s.relation), e, PrintStyle::new(true))?));
    }
    let items = items.join(", ");
    if columns_only {
        return Ok(Some(items));
    }
    let schema = snap.namespace(s.namespace).map(|n| n.name.as_str()).unwrap_or_default();
    let all = [(STATS_EXT_NDISTINCT, "ndistinct"), (STATS_EXT_DEPENDENCIES, "dependencies"), (STATS_EXT_MCV, "mcv")];
    let on: Vec<&str> = all.iter().filter(|(k, _)| s.has_kind(*k)).map(|(_, w)| *w).collect();
    // PG leaves the kinds out when all are enabled, and for a single expression, which has none.
    let kinds = if on.is_empty() || on.len() == all.len() { String::new() } else { format!(" ({})", on.join(", ")) };
    Ok(Some(format!(
        "CREATE STATISTICS {}.{}{kinds} ON {items} FROM {}",
        quote_identifier(schema)?,
        quote_identifier(&s.name)?,
        env.reg_name_impl(pgarbor_types::context::RegKind::Class, s.relation)?.unwrap_or_default()
    )))
}

/// `pg_get_statisticsobjdef_expressions(oid)`: NULL without expressions.
pub fn statistics_expressions(env: &CatalogEnv, oid: Oid) -> Result<Option<Vec<String>>> {
    let Some(s) = env.snapshot().statistic_ext(oid).filter(|s| !s.exprs.is_empty()) else { return Ok(None) };
    let print = |e| env.print_stored(TextOwner::Relation(s.relation), e, PrintStyle::default());
    s.exprs.iter().map(|e| Ok(print(e)?.into_owned())).collect::<Result<_>>().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::check_statistics_target;

    #[test]
    fn expression_items_follow_ruleutils() {
        assert_eq!(expression_item("lower(c)"), "lower(c)");
        assert_eq!(expression_item("date_trunc('day'::text, d)"), "date_trunc('day'::text, d)");
        assert_eq!(expression_item("(a + 1)"), "(a + 1)");
        assert_eq!(expression_item("(a)::text"), "((a)::text)");
        assert_eq!(expression_item("lower(')') || x"), "(lower(')') || x)");
    }

    #[test]
    fn default_operators_follow_the_operator_classes() {
        let (_, env) = crate::testing::bootstrapped().unwrap();
        let ops = |ty| default_operators(&env, ty).map(|o| (o.eq, o.lt));
        assert_eq!(ops(23), Some((96, Some(97))));
        assert_eq!(ops(1043), Some((98, Some(664))), "varchar uses the text operators");
        assert_eq!(ops(1007), Some((1070, Some(1072))));
        assert_eq!(ops(28), Some((352, None)), "xid has equality only");
        assert_eq!(ops(114), None, "json has neither");
        assert_eq!(ops(199), None, "json[] neither");
    }

    #[test]
    fn targets_are_range_checked() {
        assert_eq!(check_statistics_target(-2).unwrap_err().message, "statistics target -2 is too low");
        assert_eq!(check_statistics_target(-1).unwrap().0, None);
        assert_eq!(check_statistics_target(0).unwrap().0, Some(0));
        let (n, w) = check_statistics_target(20_000).unwrap();
        assert_eq!((n, w.map(|w| w.into_inner().message)), (Some(10_000), Some("lowering statistics target to 10000".into())));
    }
}
